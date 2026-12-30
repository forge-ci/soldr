//! No-redirect cache tracker and byte-range requests. The origin never
//! receives an OIDC token, and Signal never receives artifact data.
use kernal_api::http::{Client, Limits, Method, Request};
use serde_json::Value;
use std::io;
use std::time::Duration;

const BASE: &str = "https://signal.forge-ci.com/v1/cache";

#[derive(Clone)]
pub struct TrackerHttp {
    http: Client,
    authorization: String,
}

impl TrackerHttp {
    pub fn new(token: &str) -> io::Result<Self> {
        super::super::net_guard::ensure_network_allowed("cache tracker")
            .map_err(io::Error::other)?;
        let http = Client::new(Limits {
            max_redirects: 0,
            max_body_bytes: 512 * 1024,
            connect_timeout: Duration::from_secs(2),
            total_timeout: Duration::from_secs(4),
            ..Limits::default()
        })?;
        Ok(Self {
            http,
            authorization: format!("Bearer {token}"),
        })
    }
    pub async fn request(&self, path: &str, body: Option<Value>) -> io::Result<Vec<u8>> {
        let url = format!("{BASE}/{path}");
        let method = if body.is_some() {
            Method::Post
        } else {
            Method::Get
        };
        let data = body.map(|v| v.to_string()).unwrap_or_default();
        let response = self
            .http
            .execute(Request {
                method,
                url: &url,
                headers: &[
                    ("Authorization", &self.authorization),
                    ("Content-Type", "application/json"),
                ],
                body: data.as_bytes(),
            })
            .await?;
        match response.status() {
            200..=299 => response.into_bytes().await,
            401 | 403 => Err(io::ErrorKind::PermissionDenied.into()),
            status => Err(io::Error::other(format!("Signal cache HTTP {status}"))),
        }
    }
}

#[derive(Clone)]
pub struct RangeOrigin {
    http: Client,
    url: String,
}

impl RangeOrigin {
    pub fn new(url: String) -> io::Result<Self> {
        super::super::net_guard::ensure_network_allowed("cache origin")
            .map_err(io::Error::other)?;
        if !url.starts_with("https://") {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(Self {
            http: Client::new(Limits {
                max_body_bytes: 4 << 20,
                max_redirects: 0,
                ..Limits::default()
            })?,
            url,
        })
    }

    pub async fn read(&self, start: u64, length: u64) -> io::Result<Vec<u8>> {
        let end = length
            .checked_sub(1)
            .and_then(|n| start.checked_add(n))
            .ok_or(io::ErrorKind::InvalidInput)?;
        let range = format!("bytes={start}-{end}");
        let response = self
            .http
            .execute(Request {
                method: Method::Get,
                url: &self.url,
                headers: &[("range", &range), ("accept-encoding", "identity")],
                body: &[],
            })
            .await?;
        if response.status() != 206 && !(start == 0 && response.status() == 200) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        response.into_bytes().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::rt::tokio::{
        self,
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    };

    #[tokio::test(crate = "kernal_api::rt::tokio")]
    async fn swarm_origin_requests_missing_slice_without_credentials() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/immutable", listener.local_addr().unwrap());
        assert!(RangeOrigin::new(url.clone()).is_err());
        let origin = RangeOrigin {
            http: Client::new(Limits::default()).unwrap(),
            url,
        };
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let mut request = String::new();
            while !request.ends_with("\r\n\r\n") {
                assert_ne!(stream.read_line(&mut request).await.unwrap(), 0);
            }
            let request = request.to_ascii_lowercase();
            assert!(request.contains("range: bytes=4-7\r\n"));
            assert!(request.contains("accept-encoding: identity\r\n"));
            assert!(!request.contains("authorization:"));
            stream.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-7/8\r\nContent-Length: 4\r\n\r\n5678").await.unwrap();
        });
        assert!(origin.read(0, 0).await.is_err());
        assert!(origin.read(u64::MAX, 2).await.is_err());
        assert_eq!(origin.read(4, 4).await.unwrap(), b"5678");
        server.await.unwrap();
    }
}
