//! Which clients a server talks to.

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;

use axum::Router;
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::IntoResponse as _;

/// An IP address or CIDR block, such as `10.8.0.2` or `fd00::/64`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpBlock {
    addr: IpAddr,
    prefix: u8,
}

impl IpBlock {
    pub fn contains(&self, ip: IpAddr) -> bool {
        // `checked_shr` is `None` for a zero-length prefix, which matches all.
        match (self.addr, ip.to_canonical()) {
            (IpAddr::V4(a), IpAddr::V4(b)) => (a.to_bits() ^ b.to_bits())
                .checked_shr(32 - u32::from(self.prefix))
                .is_none_or(|differing| differing == 0),
            (IpAddr::V6(a), IpAddr::V6(b)) => (a.to_bits() ^ b.to_bits())
                .checked_shr(128 - u32::from(self.prefix))
                .is_none_or(|differing| differing == 0),
            _ => false,
        }
    }
}

impl FromStr for IpBlock {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let (addr, prefix) = match s.split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix)),
            None => (s, None),
        };
        let addr: IpAddr = addr
            .parse()
            .map_err(|_| format!("`{addr}` is not an IP address"))?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            None => max,
            Some(p) => p
                .parse()
                .ok()
                .filter(|p| *p <= max)
                .ok_or_else(|| format!("prefix length must be 0 to {max}, got `{p}`"))?,
        };
        Ok(Self { addr, prefix })
    }
}

impl fmt::Display for IpBlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

/// The clients a server accepts. Empty means everyone.
#[derive(Debug, Clone, Default)]
pub struct AllowList(Arc<[IpBlock]>);

impl From<Vec<IpBlock>> for AllowList {
    fn from(blocks: Vec<IpBlock>) -> Self {
        Self(blocks.into())
    }
}

impl AllowList {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn permits(&self, ip: IpAddr) -> bool {
        let permitted = self.0.is_empty() || self.0.iter().any(|block| block.contains(ip));
        if !permitted {
            tracing::debug!("refused {ip}: not in the --allow list");
        }
        permitted
    }

    /// Answer clients that aren't permitted with 403. The router must be
    /// served with `into_make_service_with_connect_info::<SocketAddr>()`.
    pub fn guard(&self, router: Router) -> Router {
        let allow = self.clone();
        router.layer(axum::middleware::from_fn(
            move |ConnectInfo(peer): ConnectInfo<SocketAddr>, request: Request, next: Next| {
                let permitted = allow.permits(peer.ip());
                async move {
                    if permitted {
                        next.run(request).await
                    } else {
                        let reason = format!("{} is not in the server's --allow list\n", peer.ip());
                        (StatusCode::FORBIDDEN, reason).into_response()
                    }
                }
            },
        ))
    }
}

/// Whether `ip` can only be reached from networks the operator controls.
pub fn is_private(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn matches_addresses_and_blocks() {
        let allow = AllowList::from(vec![
            "10.8.0.2".parse().unwrap(),
            "192.168.4.0/22".parse().unwrap(),
            "fd00:1::/32".parse().unwrap(),
        ]);
        for yes in ["10.8.0.2", "::ffff:10.8.0.2", "192.168.7.255", "fd00:1::9"] {
            assert!(allow.permits(ip(yes)), "{yes}");
        }
        for no in ["10.8.0.3", "192.168.8.0", "fd00:2::9", "::1"] {
            assert!(!allow.permits(ip(no)), "{no}");
        }
        assert!(AllowList::default().permits(ip("203.0.113.5")));
        let all_v4: IpBlock = "0.0.0.0/0".parse().unwrap();
        assert!(all_v4.contains(ip("203.0.113.5")) && !all_v4.contains(ip("::1")));
    }

    #[test]
    fn rejects_nonsense() {
        for bad in ["wg0", "10.0.0.0/33", "10.0.0.0/", "fd00::/129", ""] {
            assert!(bad.parse::<IpBlock>().is_err(), "{bad}");
        }
    }
}
