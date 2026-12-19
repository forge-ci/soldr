//! The soldr-toolchain catalogue as rustup's first origin (soldr#5176).
//!
//! soldr-toolchain mirrors the exact dist files of the toolchains Soldr's
//! users pin: the dated channel manifest with its `.sha256` and `.asc`, the
//! component archives rustup installs for the mirrored hosts and targets,
//! and `rustup-init`. Rows sit at `rust-dist/<date>/<upstream file name>`
//! and `rustup-init/<version>/<triple>/rustup-init[.exe]`, and an archive's
//! catalogue sha256 is the channel manifest's `xz_hash` for it.
//!
//! Every consumer follows one rule: catalogue bytes first, the upstream dist
//! server only on a catalogue miss, and a miss is logged.
//!
//! - The rustup pre-seed (soldr#4853) looks archives up by sha256
//!   ([`Catalogue::archive`]) and the channel manifest by path
//!   ([`Catalogue::dist_file`]).
//! - `rustup-init` comes from [`Catalogue::rustup_init`].
//! - Every rustup command Soldr runs that may download (toolchain install,
//!   `target add`, `component add`) gets `RUSTUP_DIST_SERVER` pointed at a
//!   loopback server ([`shared_mirror`]). It answers a mirrored path with
//!   catalogue bytes and redirects any other request to the upstream dist
//!   server, which is the caller's `RUSTUP_DIST_SERVER` or the public one.
//!   rustup fetches the channel manifest itself, so this is the only way a
//!   warm-catalogue install makes no request to the dist server.
//!
//! rustup stays the installer and the verifier: it checks the manifest
//! against its `.sha256` and every archive against the manifest. Catalogue
//! bytes are also checked against the catalogue's own sha256 pin before
//! they are served.

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};

use kernal_api::rt::tokio::io::{AsyncReadExt, AsyncWriteExt};
use kernal_api::rt::tokio::net::{TcpListener, TcpStream};

use super::manifest_lookup::{
    self, materialize_catalogue_entry, supports_min_client_version, ManifestEntry, ManifestIndex,
};
use super::stream_download::DownloadedAsset;
use crate::core::{SoldrError, SoldrPaths};
use crate::platform::sync::Mutex;

/// Catalogue prefix of the mirrored `static.rust-lang.org/dist/` tree.
pub const DIST_SOURCE_PREFIX: &str = "rust-dist/";

/// Catalogue prefix of the mirrored `rustup-init` binaries.
pub const RUSTUP_INIT_SOURCE_PREFIX: &str = "rustup-init/";

/// Largest request head the loopback server reads.
const MAX_REQUEST_HEAD: usize = 16 * 1024;

/// The catalogue path for a dist-server request path: `/dist/<rest>` is
/// `rust-dist/<rest>`. Query and fragment are ignored. `None` for any other
/// path, or one with an empty, `.` or `..` segment.
pub fn dist_source_path(request_path: &str) -> Option<String> {
    let path = request_path.split(['?', '#']).next()?;
    let rest = path.strip_prefix("/dist/")?;
    let clean = !rest.is_empty()
        && rest
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..");
    clean.then(|| format!("{DIST_SOURCE_PREFIX}{rest}"))
}

/// The assets-branch path of a catalogue row: its v2 `source_path`, or for
/// a v1 row the part of its URL after `/assets/`.
fn catalogue_path(entry: &ManifestEntry) -> Option<&str> {
    entry.source_path.as_deref().or_else(|| {
        let url = entry.direct_url()?;
        let url = url.split(['?', '#']).next()?;
        url.split_once("/assets/").map(|(_, path)| path)
    })
}

fn usable(entry: &&ManifestEntry) -> bool {
    supports_min_client_version(entry.min_client_version)
}

/// The row stored at `path` (`rust-dist/2026-11-13/channel-rust-nightly.toml`).
pub fn entry_for_source_path<'a>(
    index: &'a ManifestIndex,
    path: &str,
) -> Option<&'a ManifestEntry> {
    index
        .entries
        .iter()
        .filter(usable)
        .find(|entry| catalogue_path(entry) == Some(path))
}

/// A mirrored dist file whose sha256 is `sha256`: the manifest's `xz_hash`
/// of an archive.
pub fn entry_for_sha256<'a>(index: &'a ManifestIndex, sha256: &str) -> Option<&'a ManifestEntry> {
    index.entries.iter().filter(usable).find(|entry| {
        entry.sha256.eq_ignore_ascii_case(sha256)
            && catalogue_path(entry).is_some_and(|path| path.starts_with(DIST_SOURCE_PREFIX))
    })
}

fn version_key(version: &str) -> Option<Vec<u64>> {
    version.split('.').map(|part| part.parse().ok()).collect()
}

/// The newest mirrored `rustup-init` for `triple`.
pub fn rustup_init_entry<'a>(index: &'a ManifestIndex, triple: &str) -> Option<&'a ManifestEntry> {
    index
        .entries
        .iter()
        .filter(usable)
        .filter_map(|entry| {
            let rest = catalogue_path(entry)?.strip_prefix(RUSTUP_INIT_SOURCE_PREFIX)?;
            let mut segments = rest.split('/');
            let version = version_key(segments.next()?)?;
            let host = segments.next()?;
            let file = segments.next()?;
            let named = file == "rustup-init" || file == "rustup-init.exe";
            (host == triple && named && segments.next().is_none()).then_some((version, entry))
        })
        .max_by(|(left, _), (right, _)| left.cmp(right))
        .map(|(_, entry)| entry)
}

/// What a catalogue lookup found.
pub(crate) enum Lookup {
    /// Verified catalogue bytes.
    Hit(DownloadedAsset),
    /// The catalogue has no such row (or is disabled or unusable).
    Miss,
    /// The catalogue has the row, but its bytes could not be fetched.
    Failed(SoldrError),
}

/// The soldr-toolchain catalogue as an origin. `None` from [`Self::from_env`]
/// when `SOLDR_MANIFEST_DISABLE` turns the catalogue off.
#[derive(Clone)]
pub struct Catalogue {
    paths: SoldrPaths,
}

impl Catalogue {
    pub fn from_env() -> Option<Self> {
        if manifest_lookup::catalogue_disabled() {
            return None;
        }
        Some(Self {
            paths: SoldrPaths::new().ok()?,
        })
    }

    /// For tests: the catalogue under an explicit Soldr home.
    pub fn with_paths(paths: SoldrPaths) -> Self {
        Self { paths }
    }

    async fn lookup(&self, find: impl FnOnce(&ManifestIndex) -> Option<ManifestEntry>) -> Lookup {
        let index = manifest_lookup::get_or_fetch().await;
        if index.fail_closed {
            return Lookup::Miss;
        }
        let Some(entry) = find(&index) else {
            return Lookup::Miss;
        };
        match materialize_catalogue_entry(&self.paths, &entry).await {
            Ok(asset) => Lookup::Hit(asset),
            Err(error) => Lookup::Failed(error),
        }
    }

    /// The archive whose sha256 is `sha256`.
    pub(crate) async fn archive(&self, sha256: &str) -> Lookup {
        self.lookup(|index| entry_for_sha256(index, sha256).cloned())
            .await
    }

    /// The dist file at catalogue path `source_path`.
    pub(crate) async fn dist_file(&self, source_path: &str) -> Lookup {
        self.lookup(|index| entry_for_source_path(index, source_path).cloned())
            .await
    }

    /// The newest `rustup-init` for `triple`.
    pub(crate) async fn rustup_init(&self, triple: &str) -> Lookup {
        self.lookup(|index| rustup_init_entry(index, triple).cloned())
            .await
    }
}

/// Loopback mirrors already running in this process, by upstream.
static MIRRORS: OnceLock<Mutex<Vec<(String, String)>>> = OnceLock::new();

/// The URL of this process's loopback dist server in front of `upstream`
/// (a dist server root such as `https://static.rust-lang.org`), started on
/// first use. It lives as long as the process, which outlives every rustup
/// command Soldr runs.
pub fn shared_mirror(catalogue: &Catalogue, upstream: &str) -> Result<String, SoldrError> {
    let upstream = upstream.trim_end_matches('/').to_string();
    let mirrors = MIRRORS.get_or_init(|| Mutex::new(Vec::new()));
    let mut running = mirrors.lock();
    if let Some((_, url)) = running.iter().find(|(known, _)| *known == upstream) {
        return Ok(url.clone());
    }
    let url = start(catalogue.clone(), upstream.clone())?;
    running.push((upstream, url.clone()));
    Ok(url)
}

fn start(catalogue: Catalogue, upstream: String) -> Result<String, SoldrError> {
    let listener = std::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
    listener.set_nonblocking(true)?;
    let url = format!("http://{}", listener.local_addr()?);
    let context = Arc::new(Context {
        catalogue,
        upstream,
    });
    std::thread::Builder::new()
        .name("soldr-rustup-mirror".into())
        .spawn(move || serve(listener, context))
        .map_err(SoldrError::Io)?;
    Ok(url)
}

struct Context {
    catalogue: Catalogue,
    upstream: String,
}

fn serve(listener: std::net::TcpListener, context: Arc<Context>) {
    let runtime = match kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("soldr: the rustup catalogue mirror could not start: {error}");
            return;
        }
    };
    // The mirror serves every rustup command of this soldr command, so it is
    // bounded like the command itself.
    let served = crate::platform::wait::block_on_for(
        &runtime,
        async move {
            let listener = match TcpListener::from_std(listener) {
                Ok(listener) => listener,
                Err(error) => {
                    eprintln!("soldr: the rustup catalogue mirror could not listen: {error}");
                    return;
                }
            };
            while let Ok((socket, _)) = listener.accept().await {
                let context = Arc::clone(&context);
                kernal_api::rt::tokio::spawn(async move {
                    let _ = answer(socket, &context).await;
                });
            }
        },
        crate::platform::wait::WHOLE_COMMAND,
    );
    if let Err(error) = served {
        eprintln!("soldr: the rustup catalogue mirror stopped: {error}");
    }
}

/// `(method, target)` from an HTTP/1.x request head.
async fn read_request_line(socket: &mut TcpStream) -> io::Result<(String, String)> {
    let mut head = Vec::new();
    let mut chunk = [0u8; 2048];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = socket.read(&mut chunk).await?;
        if read == 0 || head.len() + read > MAX_REQUEST_HEAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "incomplete request head",
            ));
        }
        head.extend_from_slice(&chunk[..read]);
    }
    let text = String::from_utf8_lossy(&head);
    let mut words = text.lines().next().unwrap_or_default().split_whitespace();
    match (words.next(), words.next()) {
        (Some(method), Some(target)) => Ok((method.to_string(), target.to_string())),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "malformed request line",
        )),
    }
}

async fn answer(mut socket: TcpStream, context: &Context) -> io::Result<()> {
    let (method, target) = read_request_line(&mut socket).await?;
    if method != "GET" && method != "HEAD" {
        let header =
            "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        return socket.write_all(header.as_bytes()).await;
    }
    let path = target.split(['?', '#']).next().unwrap_or("/");
    let name = path.rsplit('/').next().unwrap_or(path);
    let reason = match dist_source_path(path) {
        Some(source) => match context.catalogue.dist_file(&source).await {
            Lookup::Hit(asset) => return send_file(socket, method == "HEAD", &asset).await,
            Lookup::Miss => "it is not in the soldr-toolchain catalogue".to_string(),
            Lookup::Failed(error) => format!("the catalogue copy could not be fetched: {error}"),
        },
        None => "it is not a dist file".to_string(),
    };
    let location = format!("{}{target}", context.upstream);
    eprintln!(
        "soldr: rustup origin miss for {name}: {reason}; rustup downloads it from {}",
        super::stream_download::safe_asset_url(&location)
    );
    let header = format!(
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    socket.write_all(header.as_bytes()).await
}

async fn send_file(
    mut socket: TcpStream,
    head_only: bool,
    asset: &DownloadedAsset,
) -> io::Result<()> {
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        asset.bytes
    );
    socket.write_all(header.as_bytes()).await?;
    if !head_only {
        let mut file = kernal_api::rt::tokio::fs::File::open(asset.path()).await?;
        kernal_api::rt::tokio::io::copy(&mut file, &mut socket).await?;
    }
    socket.flush().await
}

#[cfg(test)]
#[path = "rustup_mirror_tests.rs"]
mod tests;
