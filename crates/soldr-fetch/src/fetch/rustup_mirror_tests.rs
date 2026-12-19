use super::*;
use crate::fetch::manifest_lookup::AssetTransport;

fn sha(byte: char) -> String {
    std::iter::repeat_n(byte, 64).collect()
}

fn v2(path: &str, sha256: &str) -> ManifestEntry {
    ManifestEntry {
        owner: "zackees".into(),
        repo: "soldr-toolchain".into(),
        tag: "assets".into(),
        asset: path.rsplit('/').next().unwrap().into(),
        transport: AssetTransport::Direct {
            urls: vec![format!("https://example.test/part/{sha256}")],
        },
        sha256: sha256.into(),
        size_bytes: 1,
        min_client_version: Some(2),
        source_path: Some(path.into()),
    }
}

fn v1(path: &str, sha256: &str) -> ManifestEntry {
    ManifestEntry {
        transport: AssetTransport::Direct {
            urls: vec![format!(
                "https://media.githubusercontent.com/media/zackees/soldr-toolchain/assets/{path}"
            )],
        },
        min_client_version: None,
        source_path: None,
        ..v2(path, sha256)
    }
}

fn index(entries: Vec<ManifestEntry>) -> ManifestIndex {
    ManifestIndex {
        entries,
        ..ManifestIndex::empty()
    }
}

#[test]
fn dist_paths_map_onto_the_rust_dist_tree_and_nothing_else() {
    assert_eq!(
        dist_source_path("/dist/2026-11-13/channel-rust-nightly.toml.sha256").as_deref(),
        Some("rust-dist/2026-11-13/channel-rust-nightly.toml.sha256")
    );
    assert_eq!(
        dist_source_path("/dist/2026-11-13/rust-std-nightly-x86_64-pc-windows-msvc.tar.xz?x=1")
            .as_deref(),
        Some("rust-dist/2026-11-13/rust-std-nightly-x86_64-pc-windows-msvc.tar.xz")
    );
    for path in [
        "/rustup/dist/x86_64-unknown-linux-gnu/rustup-init",
        "/dist/",
        "/dist//x",
        "/dist/../x",
        "/dist/2026-11-13/./x",
        "dist/2026-11-13/x",
    ] {
        assert_eq!(dist_source_path(path), None, "{path}");
    }
}

#[test]
fn a_dist_file_is_found_by_its_v2_source_path_or_its_v1_assets_url() {
    let manifest = "rust-dist/2026-11-13/channel-rust-nightly.toml";
    let sidecar = "rust-dist/2026-11-13/channel-rust-nightly.toml.sha256";
    let index = index(vec![v2(manifest, &sha('a')), v1(sidecar, &sha('b'))]);
    assert_eq!(
        entry_for_source_path(&index, manifest).map(|e| e.sha256.clone()),
        Some(sha('a'))
    );
    assert_eq!(
        entry_for_source_path(&index, sidecar).map(|e| e.sha256.clone()),
        Some(sha('b'))
    );
    assert!(
        entry_for_source_path(&index, "rust-dist/2026-11-12/channel-rust-nightly.toml").is_none()
    );
}

#[test]
fn an_archive_is_found_by_the_manifest_xz_hash_only_inside_the_dist_tree() {
    let archive = "rust-dist/2026-11-13/rust-std-nightly-x86_64-pc-windows-msvc.tar.xz";
    let index = index(vec![
        v2("cargo-chef/v0.1.73/linux/cargo-chef.tar.gz", &sha('c')),
        v2(archive, &sha('d')),
    ]);
    assert_eq!(
        entry_for_sha256(&index, &sha('d').to_uppercase()).and_then(|e| e.source_path.clone()),
        Some(archive.to_string())
    );
    assert!(entry_for_sha256(&index, &sha('c')).is_none());
    assert!(entry_for_sha256(&index, &sha('e')).is_none());
}

#[test]
fn a_row_needing_a_newer_client_is_never_used() {
    let archive = "rust-dist/2026-11-13/rustc-nightly-x86_64-unknown-linux-gnu.tar.xz";
    let mut future = v2(archive, &sha('f'));
    future.min_client_version = Some(u32::MAX);
    let index = index(vec![future]);
    assert!(entry_for_sha256(&index, &sha('f')).is_none());
    assert!(entry_for_source_path(&index, archive).is_none());
}

#[test]
fn rustup_init_is_the_newest_mirrored_version_for_the_host() {
    let index = index(vec![
        v2(
            "rustup-init/1.29.4/x86_64-unknown-linux-gnu/rustup-init",
            &sha('1'),
        ),
        v2(
            "rustup-init/1.30.0/x86_64-unknown-linux-gnu/rustup-init",
            &sha('2'),
        ),
        v2(
            "rustup-init/1.9.0/x86_64-unknown-linux-gnu/rustup-init",
            &sha('3'),
        ),
        v2(
            "rustup-init/1.31.0/aarch64-apple-darwin/rustup-init",
            &sha('4'),
        ),
        v2(
            "rustup-init/1.29.4/x86_64-pc-windows-msvc/rustup-init.exe",
            &sha('5'),
        ),
        v2(
            "rustup-init/1.40.0/x86_64-unknown-linux-gnu/rustup-init.sig",
            &sha('6'),
        ),
    ]);
    let pick = |triple: &str| rustup_init_entry(&index, triple).map(|e| e.sha256.clone());
    assert_eq!(pick("x86_64-unknown-linux-gnu"), Some(sha('2')));
    assert_eq!(pick("x86_64-pc-windows-msvc"), Some(sha('5')));
    assert_eq!(pick("aarch64-unknown-linux-musl"), None);
}
