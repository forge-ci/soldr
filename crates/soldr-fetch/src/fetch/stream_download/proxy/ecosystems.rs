//! forge-ci/soldr#4316: package-ecosystem support for `soldr proxy`.
//!
//! **Named endpoints.** Tools that know nothing about soldr point at the
//! proxy through the same paths as gh-runner's `modules/fallback-cache.nix`
//! (nginx), so forge-node injects the same variables:
//!
//! | Path              | Origin                     | Client setting |
//! |-------------------|----------------------------|----------------|
//! | `/pypi/simple/`   | `pypi.org/simple/`         | `PIP_INDEX_URL`, `UV_DEFAULT_INDEX` |
//! | `/pypi-files/`    | `files.pythonhosted.org/`  | (index links are rewritten to it) |
//! | `/npm/`           | `registry.npmjs.org/`      | `npm_config_registry` |
//! | `/goproxy/`       | `proxy.golang.org/`        | `GOPROXY` |
//! | `/rustup/`        | `static.rust-lang.org/`    | `RUSTUP_DIST_SERVER` |
//! | `/crates/index/`  | `index.crates.io/`         | `sparse+http://<proxy>/crates/index/` |
//! | `/crates/dl/`     | `static.crates.io/crates/` | (`config.json` `dl` is rewritten to it) |
//! | `/gh/api/`        | `api.github.com/`          | release metadata |
//! | `/gh/`            | `github.com/`              | release assets |
//!
//! Index bodies served on a named endpoint have their origin URLs rewritten
//! to the proxy, as nginx's `sub_filter` does. The stored body is the
//! upstream's; rewriting happens per response (it depends on `Host`).
//!
//! **Index verifiers.** When a mutable index route fetches a body, the
//! digests it lists are recorded per artifact (`store::expect_record`):
//! crates index `cksum` (sha256), PyPI `#sha256=` link fragments and JSON
//! `hashes.sha256`, npm `dist.integrity` (sha512), GitHub release assets'
//! `digest` (sha256). An `index-digest` route then verifies the artifact
//! against that record before storing it. On a miss the proxy fetches the
//! artifact's index itself where the index location follows from the URL
//! (crates, npm, GitHub); a PyPI file whose index was never seen streams.
//!
//! Go artifacts are verified against a trusted, operator-provisioned
//! `go.sum`. Requests without a pin stream through to the Go client.

use sha2::Digest;

use super::routes::IndexKind;

use super::archive_indexes;

/// Origins served besides the download mirror's hosts.
pub const ECOSYSTEM_HOSTS: &[&str] = &[
    "pypi.org",
    "files.pythonhosted.org",
    "registry.npmjs.org",
    "proxy.golang.org",
    "index.crates.io",
    "static.crates.io",
    "api.github.com",
    "archive.ubuntu.com",
    "security.ubuntu.com",
    "ports.ubuntu.com",
    "deb.debian.org",
];

const NAMED: &[(&str, &str, &str)] = &[
    ("/pypi/simple/", "pypi.org", "/simple/"),
    ("/pypi-files/", "files.pythonhosted.org", "/"),
    ("/npm/", "registry.npmjs.org", "/"),
    ("/go/", "proxy.golang.org", "/"),
    ("/goproxy/", "proxy.golang.org", "/"),
    ("/rustup/", "static.rust-lang.org", "/"),
    ("/crates/index/", "index.crates.io", "/"),
    ("/crates/dl/", "static.crates.io", "/crates/"),
    ("/gh/api/", "api.github.com", "/"),
    ("/gh/", "github.com", "/"),
    ("/apt/ubuntu/", "archive.ubuntu.com", "/ubuntu/"),
    ("/apt/ubuntu-security/", "security.ubuntu.com", "/ubuntu/"),
    ("/apt/ubuntu-ports/", "ports.ubuntu.com", "/ubuntu-ports/"),
    ("/apt/debian/", "deb.debian.org", "/debian/"),
    (
        "/apt/debian-security/",
        "deb.debian.org",
        "/debian-security/",
    ),
];

/// `(<host>, <path>)` for a named-endpoint request target.
pub fn resolve_named(target: &str) -> Option<(&'static str, String)> {
    NAMED.iter().find_map(|(prefix, host, base)| {
        target
            .strip_prefix(prefix)
            .map(|rest| (*host, format!("{base}{rest}")))
    })
}

/// An artifact digest an index vouches for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expect {
    Sha256(String),
    /// Standard base64 of the sha512 (npm `integrity`).
    Sha512(String),
    GoH1 {
        digest: String,
        module_file: bool,
    },
}

impl Expect {
    pub fn encode(&self) -> String {
        match self {
            Self::Sha256(hex) => format!("sha256 {hex}"),
            Self::Sha512(b64) => format!("sha512 {b64}"),
            Self::GoH1 {
                digest,
                module_file,
            } => format!("h1 {module_file} {digest}"),
        }
    }

    pub fn decode(text: &str) -> Option<Self> {
        match text.split_once(' ')? {
            ("sha256", hex) if is_hex64(hex) => Some(Self::Sha256(hex.to_ascii_lowercase())),
            ("sha512", b64) if !b64.is_empty() => Some(Self::Sha512(b64.to_owned())),
            _ => None,
        }
    }
}

fn is_hex64(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Running sha512, for npm integrity checks.
#[derive(Default)]
pub struct Sha512(sha2::Sha512);

impl Sha512 {
    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    pub fn finalize_base64(self) -> String {
        kernal_api::encoding::base64_encode(&self.0.finalize())
    }
}

/// `<host><path>` of an absolute `https://` URL, without query or fragment.
pub fn artifact_key(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    Some(rest[..end].to_owned())
}

/// Digests from indexes whose entries are relative to the origin index URL.
#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
pub(super) fn parse_index_at(
    kind: IndexKind,
    host: &str,
    path: &str,
    body: &[u8],
) -> Vec<(String, Expect)> {
    let path = path.split('?').next().unwrap_or_default();
    match kind {
        IndexKind::SoldrSha256Sums => archive_indexes::soldr_sums(host, path, body),
        IndexKind::AptPackages => archive_indexes::apt_packages(host, path, body),
        _ => parse_index(kind, body),
    }
}

/// Every `(artifact key, digest)` an index body lists.
pub fn parse_index(kind: IndexKind, body: &[u8]) -> Vec<(String, Expect)> {
    let text = String::from_utf8_lossy(body);
    match kind {
        IndexKind::PypiSimple => pypi(&text),
        IndexKind::NpmPackument => npm(&text),
        IndexKind::CratesIndex => crates(&text),
        IndexKind::GithubRelease => github(&text),
        IndexKind::AptPackages | IndexKind::SoldrSha256Sums => Vec::new(),
    }
}

fn pypi(text: &str) -> Vec<(String, Expect)> {
    let mut out = Vec::new();
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(text) {
        for file in json["files"].as_array().into_iter().flatten() {
            let (Some(url), Some(hex)) = (file["url"].as_str(), file["hashes"]["sha256"].as_str())
            else {
                continue;
            };
            if let Some(key) = artifact_key(url).filter(|_| is_hex64(hex)) {
                out.push((key, Expect::Sha256(hex.to_ascii_lowercase())));
            }
        }
        return out;
    }
    for chunk in text.split("href=\"").skip(1) {
        let Some(href) = chunk.split('"').next() else {
            continue;
        };
        let Some((url, fragment)) = href.split_once("#sha256=") else {
            continue;
        };
        let hex = fragment.split('&').next().unwrap_or_default();
        if let Some(key) = artifact_key(url).filter(|_| is_hex64(hex)) {
            out.push((key, Expect::Sha256(hex.to_ascii_lowercase())));
        }
    }
    out
}

fn npm(text: &str) -> Vec<(String, Expect)> {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let Some(versions) = json["versions"].as_object() else {
        return Vec::new();
    };
    versions
        .values()
        .filter_map(|version| {
            let dist = &version["dist"];
            let key = artifact_key(dist["tarball"].as_str()?)?;
            let b64 = dist["integrity"]
                .as_str()?
                .split_whitespace()
                .find_map(|entry| entry.strip_prefix("sha512-"))?;
            Some((key, Expect::Sha512(b64.to_owned())))
        })
        .collect()
}

fn crates(text: &str) -> Vec<(String, Expect)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let (Some(name), Some(vers), Some(hex)) = (
            entry["name"].as_str(),
            entry["vers"].as_str(),
            entry["cksum"].as_str(),
        ) else {
            continue;
        };
        if !is_hex64(hex) {
            continue;
        }
        let digest = Expect::Sha256(hex.to_ascii_lowercase());
        out.push((
            format!("static.crates.io/crates/{name}/{name}-{vers}.crate"),
            digest.clone(),
        ));
        out.push((
            format!("static.crates.io/crates/{name}/{vers}/download"),
            digest,
        ));
    }
    out
}

#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
fn github(text: &str) -> Vec<(String, Expect)> {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let releases = match json {
        serde_json::Value::Array(items) => items,
        other => vec![other],
    };
    releases
        .iter()
        .flat_map(|release| release["assets"].as_array().cloned().unwrap_or_default())
        .filter_map(|asset| {
            let key = artifact_key(asset["browser_download_url"].as_str()?)?;
            let hex = asset["digest"].as_str()?.strip_prefix("sha256:")?;
            is_hex64(hex).then(|| (key, Expect::Sha256(hex.to_ascii_lowercase())))
        })
        .collect()
}

/// Where the index listing an artifact lives, when the URL says so.
pub fn index_for(host: &str, path: &str) -> Option<(&'static str, String, IndexKind)> {
    let path = path.split('?').next().unwrap_or_default();
    if let Some(tag) = archive_indexes::soldr_release_tag(host, path) {
        let sums = archive_indexes::soldr_sums_path(tag);
        return (path != sums).then_some(("github.com", sums, IndexKind::SoldrSha256Sums));
    }
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match host {
        "static.crates.io" => {
            let name = segments.get(1).filter(|_| segments[0] == "crates")?;
            Some((
                "index.crates.io",
                crates_index_path(name),
                IndexKind::CratesIndex,
            ))
        }
        "registry.npmjs.org" => {
            let dash = segments.iter().position(|segment| *segment == "-")?;
            (dash > 0).then(|| {
                let package = segments[..dash].join("/");
                (
                    "registry.npmjs.org",
                    format!("/{package}"),
                    IndexKind::NpmPackument,
                )
            })
        }
        "github.com" => match segments.as_slice() {
            [owner, repo, "releases", "download", tag, _file] => Some((
                "api.github.com",
                format!("/repos/{owner}/{repo}/releases/tags/{tag}"),
                IndexKind::GithubRelease,
            )),
            _ => None,
        },
        _ => None,
    }
}

/// The sparse-index path of crate `name`.
pub fn crates_index_path(name: &str) -> String {
    let name = name.to_ascii_lowercase();
    match name.len() {
        1 => format!("/1/{name}"),
        2 => format!("/2/{name}"),
        3 => format!("/3/{}/{name}", &name[..1]),
        _ => format!("/{}/{}/{name}", &name[..2], &name[2..4]),
    }
}

/// Point origin URLs in an index body served on a named endpoint at the
/// proxy reached as `http://<proxy_host>`.
pub fn rewrite(kind: IndexKind, body: &[u8], proxy_host: &str) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(body) else {
        return body.to_vec();
    };
    let base = format!("http://{proxy_host}");
    let (from, to) = match kind {
        IndexKind::PypiSimple => (
            "https://files.pythonhosted.org/".to_owned(),
            format!("{base}/pypi-files/"),
        ),
        IndexKind::NpmPackument => (
            "https://registry.npmjs.org/".to_owned(),
            format!("{base}/npm/"),
        ),
        IndexKind::CratesIndex => (
            "https://static.crates.io/crates\"".to_owned(),
            format!("{base}/crates/dl/{{crate}}/{{crate}}-{{version}}.crate\""),
        ),
        IndexKind::GithubRelease => ("https://github.com/".to_owned(), format!("{base}/gh/")),
        IndexKind::AptPackages | IndexKind::SoldrSha256Sums => return body.to_vec(),
    };
    text.replace(&from, &to).into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn resolves_named_endpoints() {
        assert_eq!(
            resolve_named("/pypi/simple/requests/"),
            Some(("pypi.org", "/simple/requests/".to_owned()))
        );
        assert_eq!(
            resolve_named("/crates/dl/serde/serde-1.0.0.crate"),
            Some((
                "static.crates.io",
                "/crates/serde/serde-1.0.0.crate".to_owned()
            ))
        );
        assert_eq!(
            resolve_named("/gh/api/repos/a/b/releases/latest")
                .unwrap()
                .0,
            "api.github.com"
        );
        assert_eq!(resolve_named("/github.com/x"), None);
    }

    #[test]
    fn parses_each_index_format() {
        let html =
            format!("<a href=\"https://files.pythonhosted.org/p/a-1.whl#sha256={HEX}\">a</a>");
        assert_eq!(
            parse_index(IndexKind::PypiSimple, html.as_bytes()),
            vec![(
                "files.pythonhosted.org/p/a-1.whl".to_owned(),
                Expect::Sha256(HEX.into())
            )]
        );
        let npm = r#"{"versions":{"1.0.0":{"dist":{"tarball":"https://registry.npmjs.org/a/-/a-1.0.0.tgz","integrity":"sha512-QUJD"}}}}"#;
        assert_eq!(
            parse_index(IndexKind::NpmPackument, npm.as_bytes()),
            vec![(
                "registry.npmjs.org/a/-/a-1.0.0.tgz".to_owned(),
                Expect::Sha512("QUJD".into())
            )]
        );
        let line = format!("{{\"name\":\"ab\",\"vers\":\"1.0.0\",\"cksum\":\"{HEX}\"}}\n");
        assert_eq!(
            parse_index(IndexKind::CratesIndex, line.as_bytes()).len(),
            2
        );
        let gh = format!(
            "{{\"assets\":[{{\"browser_download_url\":\"https://github.com/o/r/releases/download/v1/f\",\"digest\":\"sha256:{HEX}\"}}]}}"
        );
        assert_eq!(
            parse_index(IndexKind::GithubRelease, gh.as_bytes())[0].0,
            "github.com/o/r/releases/download/v1/f"
        );
    }

    #[test]
    fn locates_indexes_and_rewrites() {
        assert_eq!(crates_index_path("serde"), "/se/rd/serde");
        assert_eq!(crates_index_path("syn"), "/3/s/syn");
        assert_eq!(
            index_for("registry.npmjs.org", "/@s/p/-/p-1.tgz")
                .unwrap()
                .1,
            "/@s/p"
        );
        assert_eq!(
            index_for("github.com", "/o/r/releases/download/v1/f")
                .unwrap()
                .1,
            "/repos/o/r/releases/tags/v1"
        );
        assert!(index_for("files.pythonhosted.org", "/p/a.whl").is_none());
        let body = rewrite(
            IndexKind::NpmPackument,
            b"\"https://registry.npmjs.org/a/-/a.tgz\"",
            "p:1",
        );
        assert_eq!(body, b"\"http://p:1/npm/a/-/a.tgz\"");
        assert_eq!(
            Expect::decode(&Expect::Sha512("x".into()).encode()),
            Some(Expect::Sha512("x".into()))
        );
    }
}
