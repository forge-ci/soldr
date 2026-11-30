//! `soldr proxy`: the read-through download cache for
//! `SOLDR_DOWNLOAD_MIRROR` clients (forge-ci/soldr#4316).

use std::net::SocketAddr;
use std::path::PathBuf;

use crate::fetch::extract_cache;
use crate::fetch::proxy::{quota, routes::Routes, store, Proxy};

#[derive(clap::Subcommand)]
pub(crate) enum ProxyCommand {
    /// Serve `<base>/<host>/<path>` mirror requests, caching verified objects.
    Serve {
        /// Address to listen on.
        #[arg(long, default_value = "127.0.0.1:3128")]
        listen: SocketAddr,
        /// Content-addressed blob store directory.
        #[arg(long)]
        store: PathBuf,
        /// Origin base replacing `https://` (fetches `<upstream>/<host>/<path>`).
        #[arg(long)]
        upstream: Option<String>,
        /// Fleet or standalone YAML policy, or legacy routes TOML.
        #[arg(long)]
        routes: Option<PathBuf>,
    },
    /// Print store size, entry counts and the last server's counters.
    Stats {
        #[arg(long)]
        store: PathBuf,
        /// Emit one JSON report.
        #[arg(long)]
        json: bool,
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
        /// Fleet or standalone YAML policy.
        #[arg(long, conflicts_with = "max_size")]
        routes: Option<PathBuf>,
    },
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

pub(crate) async fn run(command: ProxyCommand) -> std::io::Result<i32> {
    match command {
        ProxyCommand::Serve {
            listen,
            store,
            upstream,
            routes,
        } => {
            let routes = Routes::load(routes.as_deref(), &store).map_err(std::io::Error::other)?;
            let proxy = Proxy::bind_with_routes(listen, store, upstream, routes).await?;
            eprintln!("soldr proxy listening at http://{}", proxy.local_addr()?);
            proxy.serve().await?;
            Ok(0)
        }
        ProxyCommand::Stats { store: dir, json } => {
            let report = store::stats(&dir);
            let counters = std::fs::read_to_string(dir.join("stats.json")).ok();
            let tree_counters = extract_cache::root(dir.join("trees"))
                .and_then(|root| std::fs::read_to_string(root.join("stats.json")).ok());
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
                        "tree_counters": parse(tree_counters),
                    })
                );
                return Ok(0);
            }
            println!("blobs: {}", report.blobs);
            println!("blob_bytes: {}", report.blob_bytes);
            println!("index_entries: {}", report.index_entries);
            println!("mutable_files: {}", report.mutable_files);
            if let Some(counters) = counters {
                println!("counters: {counters}");
            }
            if let Some(counters) = tree_counters {
                println!("tree_counters: {counters}");
            }
            Ok(0)
        }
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
            let removed =
                extract_cache::verify(&dir.join("trees")).map_err(std::io::Error::other)?;
            for key in removed {
                println!("removed corrupt extracted tree {key}");
            }
            Ok(0)
        }
        ProxyCommand::Gc {
            store: dir,
            max_size,
            routes,
        } => {
            let report = if let Some(max_size) = max_size {
                store::gc(&dir, max_size)?
            } else {
                let routes =
                    Routes::load(routes.as_deref(), &dir).map_err(std::io::Error::other)?;
                if routes.quotas.tiers.is_empty() {
                    return Err(std::io::Error::other(
                        "configure tier quotas or pass --max-size",
                    ));
                }
                quota::gc(&dir, &routes.quotas)?
            };
            if report.busy {
                eprintln!("soldr proxy WARN: GC deferred for tiers in use");
            }
            println!(
                "evicted {} entries ({} bytes); {} bytes kept",
                report.evicted.len(),
                report.freed_bytes,
                report.kept_bytes
            );
            Ok(0)
        }
    }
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
