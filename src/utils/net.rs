//! Socket construction helpers shared by every listener and client
//! connection: SO_REUSEADDR on server sockets (Unix), optional fixed
//! socket buffers, and user-facing hints when the kernel clamps a
//! buffer request.
//!
//! Policy notes, so call sites don't have to re-derive them:
//!
//! - **SO_REUSEADDR, Unix only.** Lets a restarted server rebind its
//!   fixed control/test ports while old connections linger in
//!   TIME_WAIT. Not set on Windows, where SO_REUSEADDR has different,
//!   hijack-prone semantics (and rebinding after close works without
//!   it).
//! - **SO_REUSEPORT: deliberately not set.** Its purpose is multi
//!   accept-loop scaling, which this tool doesn't need — and it would
//!   let a second server instance silently steal a fraction of
//!   connections on the same port, a correctness hazard for a
//!   measurement tool. See ROADMAP.md.
//! - **Fixed buffers only on request.** On Linux, setting SO_RCVBUF /
//!   SO_SNDBUF disables receive-buffer autotuning, which usually grows
//!   buffers beyond any fixed value on high-BDP paths. `None` therefore
//!   means "leave the kernel alone" and is the right default for TCP.
//!   Buffers are applied *before* bind/connect so accepted sockets
//!   inherit them and the SYN's window scaling is computed from them.

use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Once;

use serde::{Deserialize, Serialize};
use socket2::SockRef;
use tokio::net::{TcpListener, TcpSocket, TcpStream};

/// Accept backlog for test listeners. Far above anything the tool
/// generates; the kernel clamps it to `net.core.somaxconn` anyway.
const LISTEN_BACKLOG: u32 = 1024;

fn new_socket_for(addr: SocketAddr) -> io::Result<TcpSocket> {
    match addr {
        SocketAddr::V4(_) => TcpSocket::new_v4(),
        SocketAddr::V6(_) => TcpSocket::new_v6(),
    }
}

fn apply_buffers(socket: &TcpSocket, socket_buffer: Option<usize>) {
    let Some(requested) = socket_buffer else {
        return;
    };
    let requested_u32 = u32::try_from(requested).unwrap_or(u32::MAX);
    if let Err(e) = socket.set_recv_buffer_size(requested_u32) {
        tracing::debug!("TCP set_recv_buffer_size({requested}) failed: {e}");
    }
    if let Err(e) = socket.set_send_buffer_size(requested_u32) {
        tracing::debug!("TCP set_send_buffer_size({requested}) failed: {e}");
    }
    let granted_recv = socket.recv_buffer_size().unwrap_or(0) as usize;
    let granted_send = socket.send_buffer_size().unwrap_or(0) as usize;
    warn_once_on_clamp("TCP socket buffers", requested, granted_recv, granted_send);
}

/// Bind a TCP listener with server-appropriate options: SO_REUSEADDR on
/// Unix and an optional fixed socket buffer (`None` = kernel
/// autotuning, the usual right answer for TCP).
pub fn bind_tcp_listener(
    addr: SocketAddr,
    socket_buffer: Option<usize>,
) -> io::Result<TcpListener> {
    let socket = new_socket_for(addr)?;
    #[cfg(unix)]
    socket.set_reuseaddr(true)?;
    apply_buffers(&socket, socket_buffer);
    socket.bind(addr)?;
    socket.listen(LISTEN_BACKLOG)
}

/// Same policy as [`bind_tcp_listener`] but yields a blocking std
/// listener — the axum-server HTTPS path wants one.
pub fn bind_std_tcp_listener(
    addr: SocketAddr,
    socket_buffer: Option<usize>,
) -> io::Result<std::net::TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    if let Some(requested) = socket_buffer {
        if let Err(e) = socket.set_recv_buffer_size(requested) {
            tracing::debug!("TCP set_recv_buffer_size({requested}) failed: {e}");
        }
        if let Err(e) = socket.set_send_buffer_size(requested) {
            tracing::debug!("TCP set_send_buffer_size({requested}) failed: {e}");
        }
        warn_once_on_clamp(
            "TCP socket buffers",
            requested,
            socket.recv_buffer_size().unwrap_or(0),
            socket.send_buffer_size().unwrap_or(0),
        );
    }
    socket.bind(&addr.into())?;
    socket.listen(LISTEN_BACKLOG as i32)?;
    Ok(socket.into())
}

/// `host:port`, with the brackets an IPv6 literal needs.
pub fn host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Where a client's traffic leaves this machine.
///
/// Both parts are optional and combine. The address alone picks the source IP
/// but not, on Linux, the route; the interface pins the route.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalBind {
    #[serde(default)]
    pub addr: Option<IpAddr>,
    #[serde(default)]
    pub interface: Option<String>,
}

impl fmt::Display for LocalBind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.addr, &self.interface) {
            (Some(addr), Some(interface)) => write!(f, "{addr} via {interface}"),
            (Some(addr), None) => write!(f, "{addr}"),
            (None, Some(interface)) => write!(f, "{interface}"),
            (None, None) => f.write_str("chosen by the OS"),
        }
    }
}

impl LocalBind {
    pub fn is_unset(&self) -> bool {
        self.addr.is_none() && self.interface.is_none()
    }

    /// Try the binding on a throwaway socket, so a typo or a missing
    /// permission is one clear error instead of a failure in every test.
    pub fn check(&self) -> eyre::Result<()> {
        if self.is_unset() {
            return Ok(());
        }
        let family = match self.addr {
            Some(IpAddr::V6(_)) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            _ => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        };
        self.udp_socket(SocketAddr::new(family, 0))
            .map(drop)
            .map_err(|e| {
                let hint = match (e.kind(), &self.interface) {
                    (io::ErrorKind::Unsupported, _) => "use --bind <address> instead",
                    (io::ErrorKind::PermissionDenied, Some(_)) => {
                        "Linux before 5.7 needs root for --interface; use --bind <address> instead"
                    }
                    (io::ErrorKind::AddrNotAvailable, _) => {
                        "that address doesn't belong to this machine"
                    }
                    (_, Some(_)) => "check the interface name with `ip link`",
                    _ => "check the address",
                };
                eyre::eyre!("cannot send from {self}: {e} ({hint})")
            })
    }

    /// Resolve `host:port`, keeping only addresses reachable from the chosen
    /// source address's family.
    pub async fn resolve(&self, addr: &str) -> io::Result<Vec<SocketAddr>> {
        let found: Vec<_> = tokio::net::lookup_host(addr)
            .await?
            .filter(|a| self.addr.is_none_or(|own| own.is_ipv4() == a.is_ipv4()))
            .collect();
        if found.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("no usable address for {addr} when sending from {self}"),
            ));
        }
        Ok(found)
    }

    fn bind_device(&self, socket: SockRef<'_>) -> io::Result<()> {
        let Some(interface) = &self.interface else {
            return Ok(());
        };
        #[cfg(any(target_os = "linux", target_os = "android"))]
        return socket.bind_device(Some(interface.as_bytes()));
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let _ = (socket, interface);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "--interface is only available on Linux",
            ))
        }
    }

    /// A non-blocking UDP socket for talking to `remote`.
    pub fn udp_socket(&self, remote: SocketAddr) -> io::Result<std::net::UdpSocket> {
        use socket2::{Domain, Protocol, Socket, Type};
        let socket = Socket::new(
            Domain::for_address(remote),
            Type::DGRAM,
            Some(Protocol::UDP),
        )?;
        self.bind_device(SockRef::from(&socket))?;
        let any = match remote {
            SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        };
        socket.bind(&SocketAddr::new(self.addr.unwrap_or(any), 0).into())?;
        socket.set_nonblocking(true)?;
        Ok(socket.into())
    }
}

/// Connect a TCP socket, applying an optional fixed buffer size before
/// the SYN (SO_RCVBUF must be set pre-connect to influence the
/// advertised window scaling). Tries every resolved address in order,
/// like `TcpStream::connect`.
pub async fn connect_tcp(
    addr: &str,
    socket_buffer: Option<usize>,
    local: &LocalBind,
) -> io::Result<TcpStream> {
    let mut last_err = None;
    for sockaddr in local.resolve(addr).await? {
        let socket = new_socket_for(sockaddr)?;
        apply_buffers(&socket, socket_buffer);
        local.bind_device(SockRef::from(&socket))?;
        if let Some(own) = local.addr {
            socket.bind(SocketAddr::new(own, 0))?;
        }
        match socket.connect(sockaddr).await {
            Ok(stream) => return Ok(stream),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| io::ErrorKind::AddrNotAvailable.into()))
}

/// Actionable message when the kernel granted less than the requested
/// socket buffer, or `None` when the request was honored. Pure, so it
/// is unit-testable; `granted_*` are raw `getsockopt` readbacks (on
/// Linux those report double the usable value for kernel bookkeeping,
/// which this accounts for).
pub fn buffer_clamp_hint(
    requested: usize,
    granted_recv: usize,
    granted_send: usize,
) -> Option<String> {
    let effective = |granted: usize| {
        if cfg!(target_os = "linux") {
            granted / 2
        } else {
            granted
        }
    };
    let recv = effective(granted_recv);
    let send = effective(granted_send);
    if recv >= requested && send >= requested {
        return None;
    }
    let granted_min = recv.min(send);
    let advice = if cfg!(target_os = "linux") {
        format!(
            "raise the kernel caps: sudo sysctl -w net.core.rmem_max={requested} net.core.wmem_max={requested}"
        )
    } else if cfg!(target_os = "macos") {
        // maxsockbuf bounds rcv+snd together; ask for both directions.
        format!(
            "raise the kernel cap: sudo sysctl -w kern.ipc.maxsockbuf={}",
            requested.saturating_mul(2)
        )
    } else {
        "the OS clamped the requested size".to_string()
    };
    Some(format!(
        "kernel granted {granted_min} B of the requested {requested} B socket buffer \
         (throughput may be limited on high-bandwidth paths); {advice}"
    ))
}

/// Emit the clamp hint as a warning, once per process. Tests run many
/// parallel streams; one warning is signal, thirty are noise.
pub fn warn_once_on_clamp(kind: &str, requested: usize, granted_recv: usize, granted_send: usize) {
    static ONCE: Once = Once::new();
    if let Some(hint) = buffer_clamp_hint(requested, granted_recv, granted_send) {
        ONCE.call_once(|| tracing::warn!("{kind}: {hint}"));
    }
}

#[cfg(test)]
mod tests {
    use super::{LocalBind, buffer_clamp_hint, host_port};

    #[test]
    fn local_bind_check_accepts_loopback_and_explains_failures() {
        LocalBind::default().check().unwrap();
        let own = |addr: &str| LocalBind {
            addr: Some(addr.parse().unwrap()),
            interface: None,
        };
        own("127.0.0.1").check().unwrap();
        // TEST-NET-1 is never assigned to a real interface.
        let err = own("192.0.2.1").check().unwrap_err().to_string();
        assert!(err.contains("192.0.2.1"), "{err}");

        let missing = LocalBind {
            addr: None,
            interface: Some("nope0".into()),
        };
        let err = missing.check().unwrap_err().to_string();
        assert!(err.contains("nope0"), "{err}");
    }

    #[tokio::test]
    async fn source_address_restricts_the_family() {
        let local = LocalBind {
            addr: Some("127.0.0.1".parse().unwrap()),
            interface: None,
        };
        assert!(local.resolve("127.0.0.1:9").await.is_ok());
        assert!(local.resolve("[::1]:9").await.is_err());
    }

    #[test]
    fn ipv6_literals_get_brackets() {
        assert_eq!(host_port("10.0.0.1", 9), "10.0.0.1:9");
        assert_eq!(host_port("fd00::1", 9), "[fd00::1]:9");
        assert_eq!(host_port("[fd00::1]", 9), "[fd00::1]:9");
    }

    const MIB8: usize = 8 * 1024 * 1024;

    #[test]
    fn honored_request_yields_no_hint() {
        // Linux reports double the usable value; a 16 MiB readback of an
        // 8 MiB request is fully honored on every platform.
        assert!(buffer_clamp_hint(MIB8, 2 * MIB8, 2 * MIB8).is_none());
    }

    #[test]
    fn clamped_request_names_the_sysctl() {
        let hint = buffer_clamp_hint(MIB8, 416 * 1024, 416 * 1024)
            .expect("a clamped grant must produce a hint");
        assert!(hint.contains(&MIB8.to_string()));
        if cfg!(target_os = "linux") {
            assert!(hint.contains("net.core.rmem_max"));
        }
    }

    #[test]
    fn one_clamped_direction_is_enough_to_warn() {
        assert!(buffer_clamp_hint(MIB8, 2 * MIB8, 416 * 1024).is_some());
    }
}
