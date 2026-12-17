use super::*;

const HOST: &str = "x86_64-unknown-linux-gnu";

const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HASH_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const HASH_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const HASH_D: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const HASH_E: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
const HASH_F: &str = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
const HASH_1: &str = "1111111111111111111111111111111111111111111111111111111111111111";

/// A cut-down channel manifest in the real format: packages, per-target
/// archives, the `rust` package's component and extension lists, profiles
/// and renames.
const MANIFEST: &str = r#"
manifest-version = "2"
date = "2026-08-15"

[pkg.rustc.target.x86_64-unknown-linux-gnu]
available = true
url = "https://static.rust-lang.org/dist/2026-08-15/rustc-nightly-x86_64-unknown-linux-gnu.tar.gz"
hash = "00"
xz_url = "https://static.rust-lang.org/dist/2026-08-15/rustc-nightly-x86_64-unknown-linux-gnu.tar.xz"
xz_hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"

[pkg.cargo.target.x86_64-unknown-linux-gnu]
available = true
xz_url = "https://static.rust-lang.org/dist/2026-08-15/cargo-nightly-x86_64-unknown-linux-gnu.tar.xz"
xz_hash = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"

[pkg.rust-std.target.x86_64-unknown-linux-gnu]
available = true
xz_url = "https://static.rust-lang.org/dist/2026-08-15/rust-std-nightly-x86_64-unknown-linux-gnu.tar.xz"
xz_hash = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"

[pkg.rust-std.target.wasm32-unknown-unknown]
available = true
xz_url = "https://static.rust-lang.org/dist/2026-08-15/rust-std-nightly-wasm32-unknown-unknown.tar.xz"
xz_hash = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"

[pkg.rust-std.target.riscv64gc-unknown-none-elf]
available = false

[pkg.clippy-preview.target.x86_64-unknown-linux-gnu]
available = true
xz_url = "https://static.rust-lang.org/dist/2026-08-15/clippy-nightly-x86_64-unknown-linux-gnu.tar.xz"
xz_hash = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"

[pkg.rust-src.target."*"]
available = true
xz_url = "https://static.rust-lang.org/dist/2026-08-15/rust-src-nightly.tar.xz"
xz_hash = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"

[pkg.rust-docs.target.x86_64-unknown-linux-gnu]
available = true
xz_url = "https://static.rust-lang.org/dist/2026-08-15/rust-docs-nightly-x86_64-unknown-linux-gnu.tar.xz"
xz_hash = "1111111111111111111111111111111111111111111111111111111111111111"

[pkg.rust.target.x86_64-unknown-linux-gnu]
available = true
components = [
  { pkg = "rustc", target = "x86_64-unknown-linux-gnu" },
  { pkg = "cargo", target = "x86_64-unknown-linux-gnu" },
  { pkg = "rust-std", target = "x86_64-unknown-linux-gnu" },
  { pkg = "rust-docs", target = "x86_64-unknown-linux-gnu" },
  { pkg = "clippy-preview", target = "x86_64-unknown-linux-gnu" },
]
extensions = [
  { pkg = "rust-std", target = "wasm32-unknown-unknown" },
  { pkg = "rust-std", target = "riscv64gc-unknown-none-elf" },
  { pkg = "rust-src", target = "*" },
]

[profiles]
minimal = ["rustc", "cargo", "rust-std", "rust-mingw"]
default = ["rustc", "cargo", "rust-std", "rust-mingw", "rust-docs", "clippy"]

[renames.clippy]
to = "clippy-preview"
"#;

fn request(components: &[&str], targets: &[&str]) -> PlanRequest {
    PlanRequest {
        channel: "nightly-2026-08-15".to_string(),
        host: TargetSpec::parse(HOST).unwrap(),
        profile: None,
        components: components.iter().map(ToString::to_string).collect(),
        targets: targets
            .iter()
            .map(|target| TargetSpec::parse(target).unwrap())
            .collect(),
    }
}

fn names(plan: &RustupPlan) -> Vec<(String, String)> {
    plan.archives
        .iter()
        .map(|archive| (archive.package.clone(), archive.target.clone()))
        .collect()
}

/// The pinned shape: minimal profile, a renamed component, a `*` component
/// and an extra target. The whole plan is compared as JSON.
#[test]
fn the_plan_for_a_pinned_set_matches_the_golden_json() {
    let plan = plan_from_manifest(
        MANIFEST,
        &request(&["clippy", "rust-src"], &["wasm32-unknown-unknown"]),
        None,
    )
    .unwrap();
    let base = "https://static.rust-lang.org/dist/2026-08-15";
    let archive = |package: &str, target: &str, file: &str, sha256: &str| {
        serde_json::json!({
            "package": package, "target": target,
            "url": format!("{base}/{file}"), "sha256": sha256,
        })
    };
    let golden = serde_json::json!({
        "schema_version": 1,
        "channel": "nightly-2026-08-15",
        "manifest_date": "2026-08-15",
        "host": HOST,
        "profile": "minimal",
        "archives": [
            archive("rustc", HOST, "rustc-nightly-x86_64-unknown-linux-gnu.tar.xz", HASH_A),
            archive("cargo", HOST, "cargo-nightly-x86_64-unknown-linux-gnu.tar.xz", HASH_B),
            archive("rust-std", HOST, "rust-std-nightly-x86_64-unknown-linux-gnu.tar.xz", HASH_C),
            archive("clippy-preview", HOST, "clippy-nightly-x86_64-unknown-linux-gnu.tar.xz", HASH_E),
            archive("rust-src", "*", "rust-src-nightly.tar.xz", HASH_F),
            archive("rust-std", "wasm32-unknown-unknown", "rust-std-nightly-wasm32-unknown-unknown.tar.xz", HASH_D),
        ],
    });
    assert_eq!(serde_json::to_value(&plan).unwrap(), golden);
}

#[test]
fn profiles_drop_what_the_host_does_not_ship_and_do_not_duplicate() {
    // `rust-mingw` is in both profiles but not a component on Linux.
    let minimal = plan_from_manifest(MANIFEST, &request(&[], &[]), None).unwrap();
    assert_eq!(names(&minimal).len(), 3);

    let mut with_default = request(&["clippy"], &[]);
    with_default.profile = Some("default".to_string());
    let plan = plan_from_manifest(MANIFEST, &with_default, None).unwrap();
    // clippy comes from the profile; asking for it again adds nothing.
    let clippy = names(&plan)
        .iter()
        .filter(|(package, _)| package == "clippy-preview")
        .count();
    assert_eq!(clippy, 1);
    assert_eq!(names(&plan).len(), 5);
}

#[test]
fn a_dist_server_replaces_the_public_prefix_as_rustup_does() {
    let plan = plan_from_manifest(
        MANIFEST,
        &request(&[], &[]),
        Some("https://mirror.example/rust/"),
    )
    .unwrap();
    assert!(plan.archives.iter().all(|archive| archive
        .url
        .starts_with("https://mirror.example/rust/dist/2026-08-15/")));
    // An empty override means the public server.
    let public = plan_from_manifest(MANIFEST, &request(&[], &[]), Some("")).unwrap();
    assert!(public.archives[0].url.starts_with(PUBLIC_DIST_SERVER));
}

#[test]
fn what_the_manifest_does_not_offer_is_an_error_that_names_it() {
    let error = |request: PlanRequest| {
        plan_from_manifest(MANIFEST, &request, None)
            .unwrap_err()
            .to_string()
    };
    assert!(error(request(&["miri"], &[])).contains("component `miri`"));
    assert!(error(request(&[], &["aarch64-apple-darwin"])).contains("aarch64-apple-darwin"));
    // Listed as an extension but `available = false`.
    assert!(error(request(&[], &["riscv64gc-unknown-none-elf"])).contains("not available"));
    let mut other_host = request(&[], &[]);
    other_host.host = TargetSpec::parse("aarch64-pc-windows-msvc").unwrap();
    assert!(error(other_host).contains("aarch64-pc-windows-msvc"));
    let mut profile = request(&[], &[]);
    profile.profile = Some("tiny".to_string());
    assert!(error(profile).contains("no profile `tiny`"));
    assert!(plan_from_manifest("not = [toml", &request(&[], &[]), None).is_err());

    // Malformed / path-traversal xz_hash is rejected at parse time (soldr#5135).
    let bad_hash_manifest = MANIFEST.replace(HASH_A, "../escape");
    let bad_err = plan_from_manifest(&bad_hash_manifest, &request(&[], &[]), None)
        .unwrap_err()
        .to_string();
    assert!(bad_err.contains("invalid xz_hash"), "{bad_err}");
    let _ = HASH_1;
}

#[test]
fn manifest_urls_by_channel_shape() {
    let url = |channel: &str| manifest_url(channel, None).unwrap();
    assert_eq!(
        url("nightly-2026-08-15"),
        "https://static.rust-lang.org/dist/2026-08-15/channel-rust-nightly.toml"
    );
    assert_eq!(
        url("stable"),
        "https://static.rust-lang.org/dist/channel-rust-stable.toml"
    );
    assert_eq!(
        url("1.85.0"),
        "https://static.rust-lang.org/dist/channel-rust-1.85.0.toml"
    );
    assert_eq!(
        manifest_url("beta-2026-08-01", Some("https://mirror.example/")).unwrap(),
        "https://mirror.example/dist/2026-08-01/channel-rust-beta.toml"
    );
    for bad in [
        "nightly-2026-08-15-x86_64-unknown-linux-gnu",
        "nightly-08-15",
        "wat",
        "",
    ] {
        assert!(manifest_url(bad, None).is_err(), "{bad}");
    }
}

#[test]
fn a_sidecar_digest_is_its_first_token_when_it_is_a_sha256() {
    let digest = "a".repeat(64);
    assert_eq!(
        sidecar_digest(&format!("{digest}  channel-rust-nightly.toml\n")),
        Some(digest.as_str())
    );
    assert_eq!(sidecar_digest("<html>not found</html>"), None);
    assert_eq!(sidecar_digest(""), None);
}
