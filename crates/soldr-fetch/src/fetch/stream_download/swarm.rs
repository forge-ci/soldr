//! No-redirect cache tracker and byte-range requests. The origin never
//! receives an OIDC token, and Signal never receives artifact data.
use super::{
    asset_http_client_no_redirect, get_request, post_request, read_forge_body,
    send_control_request_with_timeout, with_json_body, Client,
};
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
        let http = asset_http_client_no_redirect("cache tracker").map_err(io::Error::other)?;
        Ok(Self {
            http,
            authorization: format!("Bearer {token}"),
        })
    }
    pub async fn request(&self, path: &str, body: Option<Value>) -> io::Result<Vec<u8>> {
        let url = format!("{BASE}/{path}");
        let request = match body {
            Some(value) => with_json_body(post_request(&self.http, &url), &value),
            None => get_request(&self.http, &url),
        }
        .header("authorization", &self.authorization);
        let response = send_control_request_with_timeout(request, &url, Duration::from_secs(2))
            .await
            .map_err(io::Error::other)?;
        match response.status() {
            200..=299 => {
                read_forge_body(
                    response,
                    512 * 1024,
                    "oversize Signal response",
                    std::convert::identity,
                )
                .await
            }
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
        if !url.starts_with("https://") {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(Self {
            http: asset_http_client_no_redirect("cache origin").map_err(io::Error::other)?,
            url,
        })
    }

    pub async fn read(&self, start: u64, length: u64) -> io::Result<Vec<u8>> {
        let end = length
            .checked_sub(1)
            .and_then(|n| start.checked_add(n))
            .ok_or(io::ErrorKind::InvalidInput)?;
        let range = format!("bytes={start}-{end}");
        let response = get_request(&self.http, &self.url)
            .header("range", range)
            .header("accept-encoding", "identity")
            .execute(&self.url, &[])
            .await?;
        if response.status() != 206 && !(start == 0 && response.status() == 200) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        read_forge_body(
            response,
            4 << 20,
            "oversize cache piece",
            std::convert::identity,
        )
        .await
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
            http: asset_http_client_no_redirect("loopback").unwrap(),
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
