//! One small client interface over the two HTTP stacks the tests use:
//! reqwest for the TCP-based versions, h3 on our own QUIC endpoint for
//! HTTP/3. Owning the endpoint is what lets HTTP/3 size its UDP socket for
//! fast paths and be tied to an interface, neither of which reqwest offers.

use std::net::SocketAddr;

use axum::http::{HeaderMap, Method, Request, StatusCode};
use bytes::{Buf as _, Bytes};
use eyre::{Result, eyre};
use futures::{Stream, StreamExt as _};

use crate::performance::quic::client::dial;
use crate::report::{ConnectionError, HttpTestConfig};

type Outcome<T> = std::result::Result<T, ConnectionError>;
type H3Stream = h3::client::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>;

#[derive(Clone)]
pub enum HttpClient {
    Tcp(reqwest::Client),
    Quic(H3Client),
}

#[derive(Clone)]
pub struct H3Client {
    requests: h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
    remote: SocketAddr,
    /// Keeps the UDP socket open for as long as any clone is in use.
    _endpoint: quinn::Endpoint,
}

/// A successful response, up to but not including its body.
pub struct Head {
    pub headers: HeaderMap,
    pub remote_addr: Option<SocketAddr>,
}

pub enum Body {
    Tcp(reqwest::Response),
    Quic(Box<H3Stream>),
}

impl Body {
    /// The next piece of the body, or `None` at its end.
    pub async fn chunk(&mut self) -> Outcome<Option<Bytes>> {
        match self {
            Body::Tcp(response) => response.chunk().await.map_err(tcp_error),
            Body::Quic(stream) => {
                let data = stream.recv_data().await.map_err(quic_error)?;
                Ok(data.map(|mut data| data.copy_to_bytes(data.remaining())))
            }
        }
    }

    async fn collect(mut self) -> Outcome<Bytes> {
        let mut all = Vec::new();
        while let Some(chunk) = self.chunk().await? {
            all.extend_from_slice(&chunk);
        }
        Ok(all.into())
    }
}

impl HttpClient {
    /// Open the QUIC connection every HTTP/3 request will share.
    pub async fn connect_h3(config: &HttpTestConfig) -> Result<Self> {
        let target = config
            .server_url
            .strip_prefix("https://")
            .ok_or_else(|| eyre!("HTTP/3 needs an https URL, got {}", config.server_url))?;
        let (endpoint, conn) = dial(target, &config.local, config.congestion, b"h3").await?;
        let remote = conn.remote_address();
        let (mut driver, requests) = h3::client::new(h3_quinn::Connection::new(conn))
            .await
            .map_err(|e| eyre!("HTTP/3 connection setup: {e}"))?;
        tokio::spawn(async move {
            let ended = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
            tracing::debug!("HTTP/3 connection ended: {ended}");
        });
        Ok(Self::Quic(H3Client {
            requests,
            remote,
            _endpoint: endpoint,
        }))
    }

    pub async fn head(&self, url: &str) -> Outcome<Head> {
        Ok(self.request(Method::HEAD, url).await?.0)
    }

    pub async fn get(&self, url: &str) -> Outcome<(Head, Body)> {
        self.request(Method::GET, url).await
    }

    async fn request(&self, method: Method, url: &str) -> Outcome<(Head, Body)> {
        match self {
            Self::Tcp(client) => tcp_response(client.request(method, url)).await,
            Self::Quic(client) => {
                let mut stream = client.open(method, url).await?;
                stream.finish().await.map_err(quic_error)?;
                client.response(stream).await
            }
        }
    }

    /// POST `body` and return the response body.
    pub async fn post(
        &self,
        url: &str,
        body: impl Stream<Item = Bytes> + Send + 'static,
    ) -> Outcome<Bytes> {
        let (_, reply) = match self {
            Self::Tcp(client) => {
                // No Content-Length: the body may stop at the deadline.
                let body = reqwest::Body::wrap_stream(body.map(Ok::<_, std::io::Error>));
                tcp_response(client.post(url).body(body)).await?
            }
            Self::Quic(client) => {
                let mut stream = client.open(Method::POST, url).await?;
                let mut body = std::pin::pin!(body);
                while let Some(chunk) = body.next().await {
                    stream.send_data(chunk).await.map_err(quic_error)?;
                }
                stream.finish().await.map_err(quic_error)?;
                client.response(stream).await?
            }
        };
        reply.collect().await
    }
}

impl H3Client {
    async fn open(&self, method: Method, url: &str) -> Outcome<H3Stream> {
        let request = Request::builder()
            .method(method)
            .uri(url)
            .body(())
            .map_err(|e| ConnectionError::TransferFailed(e.to_string()))?;
        let mut requests = self.requests.clone();
        requests.send_request(request).await.map_err(quic_error)
    }

    async fn response(&self, mut stream: H3Stream) -> Outcome<(Head, Body)> {
        let response = stream.recv_response().await.map_err(quic_error)?;
        check(response.status())?;
        let head = Head {
            headers: response.into_parts().0.headers,
            remote_addr: Some(self.remote),
        };
        Ok((head, Body::Quic(Box::new(stream))))
    }
}

async fn tcp_response(request: reqwest::RequestBuilder) -> Outcome<(Head, Body)> {
    let response = request.send().await.map_err(tcp_error)?;
    check(response.status())?;
    let head = Head {
        headers: response.headers().clone(),
        remote_addr: response.remote_addr(),
    };
    Ok((head, Body::Tcp(response)))
}

fn check(status: StatusCode) -> Outcome<()> {
    if status.is_success() {
        return Ok(());
    }
    let e = format!("the server answered {status}");
    Err(ConnectionError::TransferFailed(e))
}

fn quic_error(e: impl std::fmt::Display) -> ConnectionError {
    ConnectionError::TransferFailed(e.to_string())
}

fn tcp_error(e: reqwest::Error) -> ConnectionError {
    let cause = root_cause(&e);
    if e.is_connect() {
        ConnectionError::ConnectionFailed(cause)
    } else {
        ConnectionError::TransferFailed(cause)
    }
}

/// The innermost error: reqwest's own message only repeats the URL, while the
/// reason (refused, timed out, no route) sits at the bottom of the chain.
pub fn root_cause(e: &reqwest::Error) -> String {
    let mut cause: &dyn std::error::Error = e;
    while let Some(source) = cause.source() {
        cause = source;
    }
    cause.to_string()
}
