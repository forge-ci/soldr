//! forge-ci/soldr#4316: per-route cache policy for `soldr proxy`.
//!
//! A fleet or standalone YAML policy can replace the legacy TOML file.
//! The legacy format is a list of `[[route]]` tables:
//!
//! ```toml
//! [[route]]
//! prefix = "static.rust-lang.org/dist/channel-"   # "<host>/<path prefix>"
//! mode = "mutable"                                # revalidated with ETag/TTL
//! ttl_secs = 600
//!
//! [[route]]
//! prefix = "static.rust-lang.org/dist/"
//! mode = "immutable"                              # URL -> digest index applies
//! verifier = "sha256-sidecar"                     # or "digest-in-path" / "index-digest" / "none"
//!
//! [[route]]
//! prefix = "pypi.org/simple/"
//! mode = "mutable"
//! index = "pypi-simple"      # parse `#sha256=` links; see `ecosystems`
//! negative_ttl_secs = 60     # cache 404/410 this long (0 = never)
//! max_stale_secs = 86400     # serve the last body this long past the TTL
//!                            # while the upstream is unreachable
//! ```
//!
//! `contains = "<s>"` additionally requires `<s>` in the path (npm tarballs
//! live under `/<pkg>/-/`). The first matching route wins. A URL matching no route is streamed and
//! never stored unless the client names its sha256.

use std::path::Path;

use serde::Deserialize;

use super::policy::{self, Quotas};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Content behind the URL never changes; a verified digest is indexed.
    Immutable,
    /// An index or manifest; cached by URL and revalidated after `ttl_secs`.
    Mutable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verifier {
    /// No digest source; only a client-sent digest makes the object storable.
    #[default]
    None,
    /// `<url>.sha256` holds the hex digest (first token).
    Sha256Sidecar,
    /// The path carries the digest as a 64-hex segment (`sha256:`/`sha256-`
    /// prefixes allowed).
    DigestInPath,
    /// The digest an index served through this proxy recorded for the URL
    /// (crates `cksum`, PyPI `#sha256=`, npm `integrity`, GitHub `digest`).
    IndexDigest,
}

/// The index format of a mutable route, parsed for digests and rewritten
/// on named endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IndexKind {
    PypiSimple,
    NpmPackument,
    CratesIndex,
    GithubRelease,
    AptPackages,
    SoldrSha256Sums,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub prefix: String,
    #[serde(default)]
    pub tier: Option<String>,
    pub mode: Mode,
    #[serde(default)]
    pub verifier: Verifier,
    #[serde(default = "default_ttl")]
    pub ttl_secs: u64,
    #[serde(default)]
    pub contains: Option<String>,
    #[serde(default)]
    pub index: Option<IndexKind>,
    #[serde(default = "default_negative_ttl")]
    pub negative_ttl_secs: u64,
    #[serde(default = "default_max_stale")]
    pub max_stale_secs: u64,
}

impl Default for Route {
    fn default() -> Self {
        Self {
            prefix: String::new(),
            tier: None,
            mode: Mode::Immutable,
            verifier: Verifier::None,
            ttl_secs: default_ttl(),
            contains: None,
            index: None,
            negative_ttl_secs: default_negative_ttl(),
            max_stale_secs: default_max_stale(),
        }
    }
}

fn default_ttl() -> u64 {
    300
}

fn default_negative_ttl() -> u64 {
    60
}

fn default_max_stale() -> u64 {
    86_400
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Routes {
    #[serde(default, rename = "route")]
    pub routes: Vec<Route>,
    #[serde(skip)]
    pub quotas: Quotas,
}

impl Routes {
    /// Defaults covering rustup's dist layout.
    pub fn builtin() -> Self {
        let route = |prefix: &str, mode, verifier, ttl_secs| Route {
            prefix: prefix.to_owned(),
            mode,
            verifier,
            ttl_secs,
            ..Route::default()
        };
        let index = |prefix: &str, kind| Route {
            prefix: prefix.to_owned(),
            mode: Mode::Mutable,
            ttl_secs: 300,
            index: Some(kind),
            ..Route::default()
        };
        let digest = |prefix: &str, contains: Option<&str>| Route {
            prefix: prefix.to_owned(),
            verifier: Verifier::IndexDigest,
            contains: contains.map(str::to_owned),
            ..Route::default()
        };
        let mut builtins = Self {
            routes: vec![
                index("pypi.org/simple/", IndexKind::PypiSimple),
                digest("files.pythonhosted.org/", None),
                digest("registry.npmjs.org/", Some("/-/")),
                index("registry.npmjs.org/", IndexKind::NpmPackument),
                index("index.crates.io/", IndexKind::CratesIndex),
                digest("static.crates.io/crates/", None),
                Route {
                    contains: Some("/releases".to_owned()),
                    ..index("api.github.com/repos/", IndexKind::GithubRelease)
                },
                Route {
                    contains: Some("-SHA256SUMS.txt".to_owned()),
                    ..index(
                        "github.com/forge-ci/soldr/releases/download/",
                        IndexKind::SoldrSha256Sums,
                    )
                },
                digest("github.com/", Some("/releases/download/")),
                // Go: the sumdb `h1:` hash covers the extracted module tree,
                // not the `.zip` bytes, so nothing here can verify a module
                // before it is shared. Stream-only; `go` checks GOSUMDB.
                route("proxy.golang.org/", Mode::Immutable, Verifier::None, 0),
                route(
                    "static.rust-lang.org/dist/channel-",
                    Mode::Mutable,
                    Verifier::None,
                    600,
                ),
                route(
                    "static.rust-lang.org/rustup/release-",
                    Mode::Mutable,
                    Verifier::None,
                    600,
                ),
                // `rustup/dist/<triple>/rustup-init` is the latest release.
                route(
                    "static.rust-lang.org/rustup/dist/",
                    Mode::Mutable,
                    Verifier::None,
                    600,
                ),
                route(
                    "static.rust-lang.org/rustup/archive/",
                    Mode::Immutable,
                    Verifier::Sha256Sidecar,
                    0,
                ),
                route(
                    "static.rust-lang.org/dist/",
                    Mode::Immutable,
                    Verifier::Sha256Sidecar,
                    0,
                ),
            ],
            quotas: Quotas::default(),
        };
        for &(host, root) in super::archive_indexes::APT_ARCHIVES {
            builtins.routes.push(index(
                &format!("{host}{root}/dists/"),
                IndexKind::AptPackages,
            ));
            builtins
                .routes
                .push(digest(&format!("{host}{root}/pool/"), None));
        }
        builtins
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let routes: Self =
            toml::from_str(text).map_err(|error| format!("invalid proxy routes: {error}"))?;
        if routes.routes.iter().any(|route| route.tier.is_some()) {
            return Err("route tiers require a versioned YAML proxy policy".to_owned());
        }
        Ok(routes)
    }

    /// Explicit path, then local YAML policy, legacy TOML, or built-ins.
    pub fn load(explicit: Option<&Path>, store: &Path) -> Result<Self, String> {
        let policy_file = store.join("policy.yaml");
        let default_file = store.join("routes.toml");
        let path = match explicit {
            Some(path) => path,
            None if policy_file.is_file() => &policy_file,
            None if default_file.is_file() => &default_file,
            None => return Ok(Self::builtin()),
        };
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("read {}: {error}", path.display()))?;
        let routes = match path.extension().and_then(|ext| ext.to_str()) {
            Some("yaml" | "yml") => policy::parse(&text),
            _ => Self::parse(&text),
        };
        routes.map_err(|error| format!("{}: {error}", path.display()))
    }

    /// The first route whose prefix matches `<host><path>` (path starts `/`).
    pub fn matching(&self, host: &str, path: &str) -> Option<&Route> {
        let key = format!("{host}{path}");
        self.routes.iter().find(|route| {
            key.starts_with(&route.prefix)
                && route
                    .contains
                    .as_deref()
                    .is_none_or(|needle| path.contains(needle))
        })
    }
}

/// A 64-hex digest segment in `path`, lowercased.
pub fn digest_in_path(path: &str) -> Option<String> {
    let path = path.split('?').next().unwrap_or_default();
    path.split(['/', ':', '-', '.', '='])
        .find(|token| token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
}

/// The digest in a `.sha256` sidecar body (`<hex>  <name>` or bare `<hex>`).
pub fn parse_sidecar(body: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(body).ok()?;
    let token = text.split_whitespace().next()?;
    (token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| token.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn first_matching_prefix_wins() {
        let routes = Routes::builtin();
        let channel = routes
            .matching("static.rust-lang.org", "/dist/channel-rust-stable.toml")
            .unwrap();
        assert_eq!(channel.mode, Mode::Mutable);
        let component = routes
            .matching("static.rust-lang.org", "/dist/2026-11-01/rustc.tar.xz")
            .unwrap();
        assert_eq!(component.verifier, Verifier::Sha256Sidecar);
        assert!(routes.matching("github.com", "/x").is_none());
    }

    #[test]
    fn parses_route_file() {
        let routes = Routes::parse(
            "[[route]]\nprefix = \"github.com/a/\"\nmode = \"immutable\"\nverifier = \"digest-in-path\"\n",
        )
        .unwrap();
        assert_eq!(routes.routes[0].verifier, Verifier::DigestInPath);
        assert_eq!(routes.routes[0].ttl_secs, 300);
        assert!(Routes::parse("[[route]]\nprefix = 1\n").is_err());
    }

    #[test]
    fn extracts_digests() {
        assert_eq!(
            digest_in_path(&format!("/v2/blobs/sha256:{HEX}")),
            Some(HEX.into())
        );
        assert_eq!(digest_in_path(&format!("/a/{HEX}/b.tar")), Some(HEX.into()));
        assert_eq!(digest_in_path("/a/b"), None);
        assert_eq!(
            parse_sidecar(format!("{HEX}  rustc.tar.xz\n").as_bytes()),
            Some(HEX.into())
        );
        assert_eq!(parse_sidecar(b"nope"), None);
    }
}
