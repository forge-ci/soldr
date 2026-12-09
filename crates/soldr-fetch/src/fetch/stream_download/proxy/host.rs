//! Opt-in host listener. The node supplies the signing material and policy.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kernal_api::rt::tokio::net::{TcpListener, TcpStream};
use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, Issuer, KeyPair};
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert};
use tokio_rustls::rustls::sign::CertifiedKey;
use tokio_rustls::{rustls::ServerConfig, TlsAcceptor};

use super::{handle_download, read_head, respond_status, stats, DownloadSocket, Inner};
use crate::platform::sync::Mutex;

/// Node-provisioned host-mode inputs.
pub struct HostOptions {
    pub ca_cert: PathBuf,
    /// A PEM file path, or a numeric inherited descriptor on Unix.
    pub ca_key: PathBuf,
    pub job_map: Option<PathBuf>,
    pub apt_listen: Option<SocketAddr>,
    pub upstream_resolver: Option<SocketAddr>,
}

pub(super) struct HostMode {
    context: Arc<Context>,
    pub(super) apt: Option<TcpListener>,
}

pub(super) struct Context {
    hosts: BTreeSet<String>,
    acceptor: TlsAcceptor,
    job_map: Option<PathBuf>,
}

struct Leaf {
    issued: Instant,
    key: Arc<CertifiedKey>,
}

struct Certificates {
    hosts: BTreeSet<String>,
    issuer: Issuer<'static, KeyPair>,
    leaves: Mutex<BTreeMap<String, Leaf>>,
}

impl std::fmt::Debug for Certificates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Certificates")
            .field("hosts", &self.hosts)
            .finish_non_exhaustive()
    }
}

impl Certificates {
    fn mint(&self, host: &str) -> io::Result<Arc<CertifiedKey>> {
        let now = time::OffsetDateTime::now_utc();
        let mut params = CertificateParams::new(vec![host.to_owned()]).map_err(io::Error::other)?;
        params.not_before = now - time::Duration::minutes(1);
        params.not_after = params.not_before + time::Duration::hours(24);
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let key = KeyPair::generate().map_err(io::Error::other)?;
        let leaf = params
            .signed_by(&key, &self.issuer)
            .map_err(io::Error::other)?;
        let private = PrivatePkcs8KeyDer::from(key.serialize_der()).into();
        let signer = ring::sign::any_supported_type(&private).map_err(io::Error::other)?;
        Ok(Arc::new(CertifiedKey::new(
            vec![leaf.der().clone()],
            signer,
        )))
    }
}

impl ResolvesServerCert for Certificates {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let host = hello.server_name()?.to_ascii_lowercase();
        if !self.hosts.contains(&host) {
            return None;
        }
        let mut leaves = self.leaves.lock();
        if let Some(leaf) = leaves
            .get(&host)
            .filter(|leaf| leaf.issued.elapsed() < Duration::from_secs(23 * 3600))
        {
            return Some(Arc::clone(&leaf.key));
        }
        let key = self.mint(&host).ok()?;
        leaves.insert(
            host,
            Leaf {
                issued: Instant::now(),
                key: Arc::clone(&key),
            },
        );
        Some(key)
    }
}

pub(super) fn upstream_client(
    server: SocketAddr,
    max_redirects: u8,
) -> io::Result<kernal_api::http::Client> {
    use crate::fetch::stream_download as assets;
    use n0_dns_resolver::{DnsProtocol, DnsResolver, Nameserver};
    crate::fetch::net_guard::ensure_network_allowed("soldr proxy upstream")
        .map_err(io::Error::other)?;
    let resolver = Arc::new(
        DnsResolver::builder()
            .nameserver(Nameserver::new(server, DnsProtocol::Udp))
            .build(),
    );
    let limits = kernal_api::http::Limits {
        max_redirects,
        max_body_bytes: u64::MAX,
        read_timeout: assets::ASSET_SAFETY_TIMEOUT + assets::ASSET_IDLE_TIMEOUT,
        total_timeout: assets::ASSET_SAFETY_TIMEOUT
            + assets::ASSET_HEADER_TIMEOUT
            + assets::ASSET_IDLE_TIMEOUT,
        ..Default::default()
    };
    kernal_api::http::Client::with_resolver(limits, move |host| {
        let resolver = Arc::clone(&resolver);
        async move {
            let (ipv4, ipv6) = kernal_api::rt::tokio::join!(
                resolver.lookup_ipv4(&host),
                resolver.lookup_ipv6(&host)
            );
            let addresses: Vec<_> = ipv4
                .into_iter()
                .flatten()
                .map(IpAddr::from)
                .chain(ipv6.into_iter().flatten().map(IpAddr::from))
                .map(|ip| SocketAddr::new(ip, 0))
                .collect();
            if addresses.is_empty() {
                return Err(io::Error::other(format!(
                    "host resolver returned no addresses for {host}"
                )));
            }
            Ok(addresses)
        }
    })
}

impl HostMode {
    pub(super) async fn new(hosts: &BTreeSet<String>, options: HostOptions) -> io::Result<Self> {
        if hosts.is_empty() {
            return Err(io::Error::other(
                "host mode requires url_cache.hosts in the proxy policy",
            ));
        }
        let key_path = options
            .ca_key
            .to_str()
            .and_then(|value| value.parse::<u32>().ok())
            .map_or(options.ca_key, |fd| PathBuf::from(format!("/dev/fd/{fd}")));
        let cert = std::fs::read_to_string(options.ca_cert)?;
        let key =
            KeyPair::from_pem(&std::fs::read_to_string(key_path)?).map_err(io::Error::other)?;
        let issuer = Issuer::from_ca_cert_pem(&cert, key).map_err(io::Error::other)?;
        let resolver = Certificates {
            hosts: hosts.clone(),
            issuer,
            leaves: Mutex::default(),
        };
        let config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(resolver));
        let apt = match options.apt_listen {
            Some(addr) => Some(TcpListener::bind(addr).await?),
            None => None,
        };
        Ok(Self {
            context: Arc::new(Context {
                hosts: hosts.clone(),
                acceptor: Arc::new(config).into(),
                job_map: options.job_map,
            }),
            apt,
        })
    }

    pub(super) fn context(&self) -> Arc<Context> {
        Arc::clone(&self.context)
    }
}

impl Context {
    pub(super) async fn handle(
        &self,
        inner: &Inner,
        mut socket: TcpStream,
        source: IpAddr,
        tls: bool,
        private: &std::sync::atomic::AtomicBool,
    ) -> io::Result<()> {
        if tls {
            let mut socket = kernal_api::rt::tokio::time::timeout(
                Duration::from_secs(10),
                self.acceptor.accept(socket),
            )
            .await??;
            let host = socket
                .get_ref()
                .1
                .server_name()
                .unwrap_or_default()
                .to_ascii_lowercase();
            self.download(inner, &mut socket, source, Some(host), private)
                .await
        } else {
            self.download(inner, &mut socket, source, None, private)
                .await
        }
    }

    async fn download(
        &self,
        inner: &Inner,
        socket: &mut impl DownloadSocket,
        source: IpAddr,
        sni: Option<String>,
        private: &std::sync::atomic::AtomicBool,
    ) -> io::Result<()> {
        let head = kernal_api::rt::tokio::time::timeout(Duration::from_secs(10), read_head(socket))
            .await??;
        let authority = head.header("host").unwrap_or_default();
        let host = authority
            .split_once(':')
            .map_or(authority, |(host, port)| {
                if port.parse::<u16>().is_ok() {
                    host
                } else {
                    authority
                }
            })
            .to_ascii_lowercase();
        let allowed = match &sni {
            Some(sni) => *sni == host,
            None => super::archive_indexes::APT_ARCHIVES
                .iter()
                .any(|(apt, _)| *apt == host),
        };
        if !allowed
            || !self.hosts.contains(&host)
            || !head.target.starts_with('/')
            || head.target.contains("/../")
        {
            return respond_status(socket, 400).await;
        }
        let job = self
            .job_map
            .as_deref()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|data| serde_json::from_slice::<BTreeMap<IpAddr, String>>(&data).ok())
            .and_then(|mut jobs| jobs.remove(&source));
        let request_host = host.clone();
        let request = handle_download(
            inner,
            socket,
            &head,
            (request_host, head.target.clone(), false),
            true,
            private,
        );
        match job {
            Some(job) => stats::JOB.scope((job, host), request).await,
            None => request.await,
        }
    }
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod tests;
