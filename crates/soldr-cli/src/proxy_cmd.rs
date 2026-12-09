//! `soldr proxy`: the read-through download cache for
//! `SOLDR_DOWNLOAD_MIRROR` clients (forge-ci/soldr#4316).

use std::net::{SocketAddr, SocketAddrV4};
use std::path::PathBuf;

use crate::fetch::extract_cache;
use crate::fetch::proxy::{
    peer_listen_addr, peer_probe, quota, routes::Routes, store, HostOptions, PeerOptions, Proxy,
};

#[derive(clap::Subcommand)]
pub(crate) enum ProxyCommand {
    /// Serve `<base>/<host>/<path>` mirror requests, caching verified objects.
    Serve {
        /// Address to listen on.
        #[arg(long)]
        listen: Option<SocketAddr>,
        /// Content-addressed blob store directory.
        #[arg(long)]
        store: PathBuf,
        /// Origin base replacing `https://` (fetches `<upstream>/<host>/<path>`).
        #[arg(long)]
        upstream: Option<String>,
        /// Fleet or standalone YAML policy, or legacy routes TOML.
        #[arg(long)]
        routes: Option<PathBuf>,
        /// Terminate TLS only for origins listed in the policy.
        #[arg(long, requires_all = ["ca_cert", "ca_key_fd"])]
        host_mode: bool,
        /// Node CA certificate (PEM).
        #[arg(long, requires = "host_mode")]
        ca_cert: Option<PathBuf>,
        /// Node CA private key as an inherited descriptor number or PEM path.
        #[arg(long, requires = "host_mode")]
        ca_key_fd: Option<PathBuf>,
        /// Source IP to job ID JSON map, updated by the node.
        #[arg(long, requires = "host_mode")]
        job_map: Option<PathBuf>,
        /// Plain HTTP listener for configured apt origins.
        #[arg(long, requires = "host_mode")]
        apt_listen: Option<SocketAddr>,
        /// DNS server IP and port for origin lookups (defaults to the host resolver).
        #[arg(long, requires = "host_mode")]
        upstream_resolver: Option<SocketAddr>,
        #[command(flatten)]
        peer: Box<PeerArgs>,
    },
    /// Check a tailnet archive peer and report its direct or relay path.
    PeerProbe {
        /// Peer's tailnet IP and archive port.
        address: SocketAddr,
        /// Tailscale LocalAPI socket for a manually managed daemon.
        #[arg(long)]
        peer_localapi: Option<PathBuf>,
    },
    /// Print a containerd hosts.toml for a supported non-Hub OCI registry.
    ContainerdHosts {
        /// Registry namespace (ghcr.io, quay.io, mcr.microsoft.com, public.ecr.aws).
        #[arg(long)]
        registry: String,
        /// Base HTTP(S) URL of the Soldr proxy.
        #[arg(long)]
        mirror: String,
    },
    /// Print store size, entry counts and the last server's counters.
    Stats {
        #[arg(long)]
        store: PathBuf,
        /// Emit one JSON report.
        #[arg(long)]
        json: bool,
        /// Select counters for this job ID.
        #[arg(long, requires = "json")]
        job: Option<String>,
    },
    /// Re-hash every stored blob and delete the corrupt ones.
    Verify {
        #[arg(long)]
        store: PathBuf,
    },
    /// Evict least recently used entries within each configured tier.
    Gc {
        #[arg(long)]
        store: PathBuf,
        /// Quota in bytes; `K`/`M`/`G`/`T` suffixes (powers of 1024) allowed.
        #[arg(long, value_parser = parse_size)]
        max_size: Option<u64>,
        /// Independent extracted-tree quota in bytes.
        #[arg(long, value_parser = parse_size, conflicts_with = "routes")]
        tree_max_size: Option<u64>,
        /// Fleet or standalone YAML policy.
        #[arg(long, conflicts_with = "max_size")]
        routes: Option<PathBuf>,
    },
}

#[derive(clap::Args)]
pub(crate) struct PeerArgs {
    /// Bind the peer archive listener to a Tailscale IP or use tailnet:<port>.
    #[arg(long)]
    peer_listen: Option<String>,
    /// Tailscale LocalAPI Unix socket.
    #[arg(long, requires = "peer_listen")]
    peer_localapi: Option<PathBuf>,
    /// Permit callers tagged tag:soldr-canary.
    #[arg(long, requires = "peer_listen")]
    peer_allow_canary: bool,
    /// Start the upstream request after this many milliseconds without peer bytes.
    #[arg(long, requires = "peer_listen")]
    peer_hedge_ms: Option<u64>,
}

impl PeerArgs {
    async fn configure(self, proxy: Proxy) -> std::io::Result<Proxy> {
        let Some(listen) = self.peer_listen else {
            return Ok(proxy);
        };
        let (localapi, socks5) = peer_transport(self.peer_localapi)?;
        let listen = if let Some(port) = listen.strip_prefix("tailnet:") {
            let port = port
                .parse::<u16>()
                .ok()
                .filter(|&port| port != 0)
                .ok_or_else(|| std::io::Error::other("expected tailnet:<nonzero port>"))?;
            peer_listen_addr(&localapi, port, socks5.is_some()).await?
        } else {
            listen.parse().map_err(std::io::Error::other)?
        };
        proxy
            .with_peer_listener(PeerOptions {
                listen,
                localapi,
                socks5,
                allow_canary: self.peer_allow_canary,
                hedge_ms: self.peer_hedge_ms.unwrap_or(300),
            })
            .await
    }
}

fn peer_transport(localapi: Option<PathBuf>) -> std::io::Result<(PathBuf, Option<SocketAddrV4>)> {
    let endpoint = crate::tailnet_cmd::proxy_endpoint()?;
    let localapi = localapi
        .or_else(|| std::env::var_os("SOLDR_TAILNET_LOCALAPI").map(PathBuf::from))
        .or_else(|| endpoint.as_ref().map(|(socket, _)| socket.clone()))
        .unwrap_or_else(|| PathBuf::from("/var/run/tailscale/tailscaled.sock"));
    let socks5 = endpoint
        .filter(|(socket, _)| *socket == localapi)
        .and_then(|(_, socks5)| socks5);
    Ok((localapi, socks5))
}

fn parse_size(raw: &str) -> Result<u64, String> {
    let raw = raw.trim();
    let (digits, shift) = match raw.char_indices().last() {
        Some((at, unit)) if unit.is_ascii_alphabetic() => {
            let shift = match unit.to_ascii_uppercase() {
                'K' => 10,
                'M' => 20,
                'G' => 30,
                'T' => 40,
                _ => return Err(format!("unknown size unit in {raw:?}")),
            };
            (&raw[..at], shift)
        }
        _ => (raw, 0),
    };
    let value: u64 = digits
        .parse()
        .map_err(|_| format!("invalid size {raw:?}"))?;
    value
        .checked_mul(1u64 << shift)
        .ok_or_else(|| format!("size {raw:?} overflows"))
}

#[expect(clippy::too_many_lines, reason = "pre-existing PR #4723 baseline")]
pub(crate) async fn run(command: ProxyCommand) -> std::io::Result<i32> {
    match command {
        ProxyCommand::Serve {
            listen,
            store,
            upstream,
            routes,
            host_mode,
            ca_cert,
            ca_key_fd,
            job_map,
            apt_listen,
            upstream_resolver,
            peer,
        } => {
            let routes = Routes::load(routes.as_deref(), &store).map_err(std::io::Error::other)?;
            let proxy = if host_mode {
                let invalid =
                    || std::io::Error::other("host mode requires --ca-cert and --ca-key-fd");
                Proxy::bind_host(
                    listen.unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 443))),
                    store,
                    upstream,
                    routes,
                    HostOptions {
                        ca_cert: ca_cert.ok_or_else(invalid)?,
                        ca_key: ca_key_fd.ok_or_else(invalid)?,
                        job_map,
                        upstream_resolver,
                        apt_listen: apt_listen.or_else(|| {
                            listen
                                .is_none()
                                .then(|| SocketAddr::from(([127, 0, 0, 1], 80)))
                        }),
                    },
                )
                .await?
            } else {
                Proxy::bind_with_routes(
                    listen.unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 3128))),
                    store,
                    upstream,
                    routes,
                )
                .await?
            };
            let proxy = peer.configure(proxy).await?;
            let scheme = if host_mode { "https" } else { "http" };
            eprintln!(
                "soldr proxy listening at {scheme}://{}",
                proxy.local_addr()?
            );
            let terminate = soldr_platform::process::signal::wait_for_terminate_signal();
            proxy.serve_until(async {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = async { if !terminate.await { std::future::pending::<()>().await } } => {}
                }
            }).await?;
            Ok(0)
        }
        ProxyCommand::PeerProbe {
            address,
            peer_localapi,
        } => {
            let (localapi, socks5) = peer_transport(peer_localapi)?;
            let path = peer_probe(&localapi, socks5, address).await?;
            println!("peer {address} reachable ({path})");
            Ok(0)
        }
        ProxyCommand::ContainerdHosts { registry, mirror } => {
            print!(
                "{}",
                crate::fetch::proxy::containerd_hosts_toml(&mirror, &registry)?
            );
            Ok(0)
        }
        ProxyCommand::Stats { store, json, job } => run_stats(store, json, job),
        ProxyCommand::Verify { store: dir } => {
            let report = store::verify(&dir)?;
            for digest in &report.removed {
                println!("removed corrupt blob {digest}");
            }
            println!(
                "verified {} blobs, removed {}",
                report.checked,
                report.removed.len()
            );
            if let Some(root) = extract_cache::root(dir.join("trees")) {
                for key in extract_cache::verify(&root).map_err(std::io::Error::other)? {
                    println!("removed corrupt extracted tree {key}");
                }
            }
            Ok(0)
        }
        ProxyCommand::Gc {
            store: dir,
            max_size,
            tree_max_size,
            routes,
        } => {
            run_gc(&dir, max_size, tree_max_size, routes.as_deref())?;
            Ok(0)
        }
    }
}

fn run_stats(dir: PathBuf, json: bool, job: Option<String>) -> std::io::Result<i32> {
    let report = store::stats(&dir);
    let counters = std::fs::read_to_string(dir.join("stats.json")).ok();
    if let Some(job) = job {
        let stats: serde_json::Value = counters
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or_default();
        let counters = &stats["jobs"][&job];
        let routes = counters
            .get("routes")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        let requests = counters
            .get("requests")
            .cloned()
            .unwrap_or_else(|| serde_json::json!([]));
        println!(
            "{}",
            serde_json::json!({ "job": job, "routes": routes, "requests": requests })
        );
        return Ok(0);
    }
    let tree_root = extract_cache::root(dir.join("trees"));
    let (tree_entries, tree_bytes) = tree_root
        .as_deref()
        .map(extract_cache::stats)
        .unwrap_or_default();
    let tree_counters =
        tree_root.and_then(|root| std::fs::read_to_string(root.join("stats.json")).ok());
    if json {
        let parse = |data: Option<String>| -> serde_json::Value {
            data.and_then(|data| serde_json::from_str(&data).ok())
                .unwrap_or_default()
        };
        println!(
            "{}",
            serde_json::json!({
                "blobs": report.blobs,
                "blob_bytes": report.blob_bytes,
                "index_entries": report.index_entries,
                "mutable_files": report.mutable_files,
                "counters": parse(counters),
                "tree_entries": tree_entries,
                "tree_bytes": tree_bytes,
                "tree_counters": parse(tree_counters),
            })
        );
        return Ok(0);
    }
    println!("blobs: {}", report.blobs);
    println!("blob_bytes: {}", report.blob_bytes);
    println!("index_entries: {}", report.index_entries);
    println!("mutable_files: {}", report.mutable_files);
    println!("tree_entries: {tree_entries}");
    println!("tree_bytes: {tree_bytes}");
    if let Some(counters) = counters {
        println!("counters: {counters}");
    }
    if let Some(counters) = tree_counters {
        println!("tree_counters: {counters}");
    }
    Ok(0)
}

fn run_gc(
    dir: &std::path::Path,
    max_size: Option<u64>,
    tree_max_size: Option<u64>,
    routes: Option<&std::path::Path>,
) -> std::io::Result<()> {
    let mut report = if max_size.is_some() || tree_max_size.is_some() {
        max_size
            .map(|quota| store::gc(dir, quota))
            .transpose()?
            .unwrap_or_default()
    } else {
        let routes = Routes::load(routes, dir).map_err(std::io::Error::other)?;
        if routes.quotas.tiers.is_empty() {
            return Err(std::io::Error::other(
                "configure tier quotas or pass --max-size",
            ));
        }
        quota::gc(dir, &routes.quotas)?
    };
    if let (Some(max_bytes), Some(root)) = (tree_max_size, extract_cache::root(dir.join("trees"))) {
        let trees = extract_cache::gc(&root, max_bytes)?;
        report.evicted.extend(trees.evicted);
        report.freed_bytes += trees.freed_bytes;
        report.kept_bytes += trees.kept_bytes;
        report.busy |= trees.busy;
    }
    if report.busy {
        eprintln!("soldr proxy WARN: GC deferred for tiers in use");
    }
    println!(
        "evicted {} entries ({} bytes); {} bytes kept",
        report.evicted.len(),
        report.freed_bytes,
        report.kept_bytes
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_sizes() {
        assert_eq!(super::parse_size("512").unwrap(), 512);
        assert_eq!(super::parse_size("2K").unwrap(), 2048);
        assert_eq!(super::parse_size("1g").unwrap(), 1 << 30);
        assert!(super::parse_size("1X").is_err());
    }
}
