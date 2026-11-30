//! Digests published alongside Soldr releases and in apt repositories.

use std::io::Read;

use kernal_api::archive::streaming;

use super::ecosystems::Expect;
use super::{store, MAX_MUTABLE_BYTES};

pub(super) const APT_ARCHIVES: &[(&str, &str)] = &[
    ("archive.ubuntu.com", "/ubuntu"),
    ("security.ubuntu.com", "/ubuntu"),
    ("ports.ubuntu.com", "/ubuntu-ports"),
    ("deb.debian.org", "/debian"),
    ("deb.debian.org", "/debian-security"),
];

pub(super) const SOLDR_RELEASE: &str = "/forge-ci/soldr/releases/download/";

pub(super) fn soldr_release_tag<'a>(host: &str, path: &'a str) -> Option<&'a str> {
    if host != "github.com" {
        return None;
    }
    let path = path.split('?').next()?;
    let (tag, file) = path.strip_prefix(SOLDR_RELEASE)?.split_once('/')?;
    (tag.starts_with('v') && release_name(tag) && release_name(file)).then_some(tag)
}

fn release_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte))
}

pub(super) fn soldr_sums_path(tag: &str) -> String {
    format!("{SOLDR_RELEASE}{tag}/soldr-{tag}-SHA256SUMS.txt")
}

pub(super) fn expect_key(host: &str, path: &str) -> String {
    let namespace = if soldr_release_tag(host, path).is_some() {
        "sums:"
    } else if APT_ARCHIVES.iter().any(|&(archive_host, root)| {
        host == archive_host
            && path
                .strip_prefix(root)
                .is_some_and(|rest| rest.starts_with("/pool/"))
    }) {
        "apt:"
    } else {
        ""
    };
    format!("{namespace}{host}{path}")
}

pub(super) fn soldr_sums(host: &str, path: &str, body: &[u8]) -> Vec<(String, Expect)> {
    let Some(tag) = soldr_release_tag(host, path) else {
        return Vec::new();
    };
    if path != soldr_sums_path(tag) {
        return Vec::new();
    }
    String::from_utf8_lossy(body)
        .lines()
        .filter_map(|line| {
            let (digest, file) = line.split_once(' ')?;
            let file = file.trim_start();
            let file = file.strip_prefix('*').unwrap_or(file);
            if !release_name(file) || !file.starts_with("soldr-") {
                return None;
            }
            let expect = Expect::decode(&format!("sha256 {digest}"))?;
            Some((format!("sums:{host}{SOLDR_RELEASE}{tag}/{file}"), expect))
        })
        .collect()
}

pub(super) fn apt_packages(host: &str, path: &str, body: &[u8]) -> Vec<(String, Expect)> {
    let Some((root, dist_path)) = APT_ARCHIVES.iter().find_map(|&(archive_host, root)| {
        let rest = path.strip_prefix(root)?.strip_prefix("/dists/")?;
        (host == archive_host).then_some((root, rest))
    }) else {
        return Vec::new();
    };
    let Some(index) = package_index_body(dist_path, body) else {
        return Vec::new();
    };
    let Ok(text) = std::str::from_utf8(&index) else {
        return Vec::new();
    };

    // Empty lines separate deb822 records. Read the two fields from the same
    // record, regardless of order. Filenames are relative to the archive root.
    let normalized = text.replace("\r\n", "\n");
    normalized
        .split("\n\n")
        .filter_map(|record| apt_expectation(host, root, record))
        .collect()
}

fn package_index_body(path: &str, body: &[u8]) -> Option<Vec<u8>> {
    let (_, index) = path.split_once("/binary-")?.1.split_once('/')?;
    match index {
        "Packages" => Some(body.to_vec()),
        "Packages.gz" => decode_index(streaming::gzip_decoder(body)),
        "Packages.xz" => decode_index(streaming::xz_decoder(body)),
        _ => {
            let hash = index.strip_prefix("by-hash/SHA256/")?;
            if !hash.eq_ignore_ascii_case(&store::sha256_hex(body)) {
                return None;
            }
            match body {
                [0x1f, 0x8b, ..] => decode_index(streaming::gzip_decoder(body)),
                [0xfd, b'7', b'z', b'X', b'Z', 0, ..] => decode_index(streaming::xz_decoder(body)),
                _ => Some(body.to_vec()),
            }
        }
    }
}

fn decode_index(reader: impl Read) -> Option<Vec<u8>> {
    let mut decoded = Vec::new();
    reader
        .take((MAX_MUTABLE_BYTES + 1) as u64)
        .read_to_end(&mut decoded)
        .ok()?;
    (decoded.len() <= MAX_MUTABLE_BYTES).then_some(decoded)
}

fn apt_expectation(host: &str, root: &str, record: &str) -> Option<(String, Expect)> {
    let file = field(record, "Filename:")?;
    if !file.starts_with("pool/") || !file.ends_with(".deb") || !file.split('/').all(pool_segment) {
        return None;
    }
    let digest = field(record, "SHA256:")?;
    let expect = Expect::decode(&format!("sha256 {digest}"))?;
    Some((format!("apt:{host}{root}/{file}"), expect))
}

fn field<'a>(record: &'a str, name: &str) -> Option<&'a str> {
    record
        .lines()
        .find_map(|line| line.strip_prefix(name))
        .map(str::trim)
}

fn pool_segment(segment: &str) -> bool {
    !matches!(segment, "" | "." | "..")
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._+~-".contains(&byte))
}
