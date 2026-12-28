use crate::core::CommandEnvExt as _;
use std::collections::BTreeMap;
use std::path::Path;

use super::context::Context;
use super::gate::strip_cargo_status;
use super::key::{
    digest_components, env_component, is_exact_channel, normalize_args, parse_ls_files,
    parse_status, probe_command, Dirty,
};
use super::profiles::{self, match_invocation, Match};
use super::record::{Record, MAX_OUTPUT_BYTES, SCHEMA};
use super::store::{Seen, Store};
use super::Mode;

fn argv(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_string).collect()
}

#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
fn matched(text: &str) -> Option<String> {
    let profiles = profiles::builtin();
    match match_invocation(&profiles, &argv(text)) {
        Match::Check(profile) => Some(profile.name.clone()),
        _ => None,
    }
}

#[test]
fn builtin_adapters_claim_their_pure_invocations() {
    assert_eq!(
        matched("clippy --workspace -- -D warnings").as_deref(),
        Some("clippy")
    );
    assert_eq!(matched("+nightly clippy").as_deref(), Some("clippy"));
    assert_eq!(matched("fmt --all -- --check").as_deref(), Some("fmt"));
    assert_eq!(matched("dylint --all").as_deref(), Some("dylint"));
    assert_eq!(
        matched("test --doc --workspace").as_deref(),
        Some("doctest")
    );
    assert_eq!(matched("deny check bans licenses").as_deref(), Some("deny"));
    assert_eq!(matched("machete").as_deref(), Some("machete"));
}

#[test]
fn rewriting_or_networked_invocations_are_never_checks() {
    for text in [
        "clippy --fix",
        "fmt --all",
        "dylint --fix",
        "test --workspace",
        "deny check",
        "deny check bans advisories",
        "machete --fix",
        "audit",
        "build",
    ] {
        assert_eq!(matched(text), None, "{text}");
    }
}

#[test]
#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
fn impure_adapter_is_recognised_with_a_reason() {
    let profiles = profiles::builtin();
    match match_invocation(&profiles, &argv("audit")) {
        Match::NotPure(profile, reason) => {
            assert_eq!(profile.name, "audit");
            assert!(reason.contains("impure"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn workspace_rows_add_and_override_adapters() {
    let config = profiles::parse_workspace_config(
        r#"
[workspace]
members = []
[workspace.metadata.soldr.verdict]
exclude = ["docs/**"]
[workspace.metadata.soldr.verdict.tools.hack]
subcommand = "hack"
requires = ["check"]
identity = ["cargo hack --version"]
[workspace.metadata.soldr.verdict.tools.clippy]
inputs = ["lints.toml"]
"#,
    );
    assert_eq!(config.exclude, vec!["docs/**".to_string()]);
    let effective = profiles::effective(&config);
    let hack = effective
        .iter()
        .find(|p| p.name == "hack")
        .expect("hack row");
    assert_eq!(hack.requires, vec!["check".to_string()]);
    let clippy = effective
        .iter()
        .find(|p| p.name == "clippy")
        .expect("clippy row");
    assert_eq!(clippy.inputs, vec!["lints.toml".to_string()]);
    assert!(
        clippy.forbids.contains(&"--fix".to_string()),
        "unset fields keep the built-in"
    );
    assert_eq!(effective.iter().filter(|p| p.name == "clippy").count(), 1);
}

#[test]
fn normalization_drops_presentation_flags_only() {
    assert_eq!(
        normalize_args(&argv(
            "clippy --color always -j8 --jobs=4 -q --workspace --target-dir t -- -D warnings -v"
        )),
        argv("clippy --workspace -- -D warnings -v"),
    );
    assert_eq!(
        normalize_args(&argv("clippy --color=never --workspace")),
        normalize_args(&argv("clippy --workspace")),
    );
}

#[test]
fn nextest_thread_count_is_not_part_of_the_key() {
    // soldr#4637: the ci-test nextest stage argv, at two thread counts.
    let stage =
        "nextest run --no-fail-fast --workspace --lib --tests --target x86_64-unknown-linux-gnu";
    assert_eq!(
        normalize_args(&argv(&format!("{stage} --test-threads 4"))),
        normalize_args(&argv(&format!("{stage} --test-threads 8"))),
    );
    assert_eq!(
        normalize_args(&argv(&format!("{stage} --test-threads=4"))),
        normalize_args(&argv(stage)),
    );
    assert_ne!(
        normalize_args(&argv(&format!("{stage} --test-threads 4"))),
        normalize_args(&argv(&format!("{stage} --test-threads 4 --ignored"))),
        "a real selection flag still changes the key"
    );
}

#[test]
fn nextest_env_key_ignores_thread_count_but_not_other_nextest_vars() {
    let profiles = profiles::builtin();
    let nextest = profiles.iter().find(|p| p.name == "nextest").unwrap();
    let env = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    };
    assert_eq!(
        env_component(nextest, Some(&env(&[("NEXTEST_TEST_THREADS", "4")]))),
        env_component(nextest, Some(&env(&[("NEXTEST_TEST_THREADS", "8")]))),
    );
    assert_ne!(
        env_component(nextest, Some(&env(&[("NEXTEST_PROFILE", "ci")]))),
        env_component(nextest, Some(&env(&[("NEXTEST_PROFILE", "default")]))),
        "every other NEXTEST_* variable stays in the key"
    );
}

#[test]
fn cargo_identity_probe_carries_the_sanctioned_self_spawn_edge() {
    // soldr#4637: without the edge the re-entrancy guard rejected
    // `soldr cargo nextest --version`, so the nextest adapter never gated.
    let edge = std::ffi::OsStr::new(soldr_core::self_relocate::SELF_SPAWN_EDGE_ENV_VAR);
    let has_edge = |line: &str| {
        probe_command(line, Path::new("."))
            .unwrap()
            .get_envs()
            .any(|(key, value)| key == edge && value.is_some())
    };
    assert!(has_edge("cargo nextest --version"));
    assert!(
        !has_edge("git --version"),
        "only a soldr self-spawn gets it"
    );
}

#[test]
fn clippy_batch_identity_includes_every_explicit_target() {
    let first = argv("clippy --target aarch64-unknown-linux-gnu");
    let batch =
        argv("clippy --target aarch64-unknown-linux-gnu --target=x86_64-unknown-linux-musl");
    assert_eq!(normalize_args(&batch), batch);
    assert_ne!(normalize_args(&first), normalize_args(&batch));
}

#[test]
fn git_index_and_status_parse() {
    let index = b"100644 aaaa 0\tsrc/lib.rs\x00100644 bbbb 0\tCargo.toml\x00";
    let tracked = parse_ls_files(index);
    assert_eq!(tracked.get("src/lib.rs").map(String::as_str), Some("aaaa"));
    assert_eq!(tracked.len(), 2);
    let status = parse_status(b" M src/lib.rs\0?? new.rs\0 D gone.rs\0");
    assert_eq!(status.get("src/lib.rs"), Some(&Dirty::Modified));
    assert_eq!(status.get("new.rs"), Some(&Dirty::Untracked));
    assert_eq!(status.get("gone.rs"), Some(&Dirty::Deleted));
}

#[test]
fn only_exact_channels_count_as_pins() {
    for exact in [
        "1.89.0",
        "nightly-2026-05-28",
        "beta-2026-01-02",
        "1.89.0-x86_64-unknown-linux-gnu",
    ] {
        assert!(is_exact_channel(exact), "{exact}");
    }
    for floating in ["stable", "nightly", "beta", "1.89", ""] {
        assert!(!is_exact_channel(floating), "{floating}");
    }
}

#[test]
fn digest_is_deterministic_and_sensitive() {
    let mut components = BTreeMap::new();
    components.insert("files".to_string(), "abc".to_string());
    let first = digest_components("clippy", "ws", &components);
    assert_eq!(first.len(), 32);
    assert_eq!(first, digest_components("clippy", "ws", &components));
    assert_ne!(first, digest_components("fmt", "ws", &components));
    assert_ne!(first, digest_components("clippy", "crate:x", &components));
    components.insert("files".to_string(), "abd".to_string());
    assert_ne!(first, digest_components("clippy", "ws", &components));
}

#[test]
fn record_validation_rejects_mismatches() {
    let record = Record {
        v: SCHEMA,
        key: "k".into(),
        tool: "clippy".into(),
        argv: vec![],
        cwd: ".".into(),
        toolchain: "pin:1.89.0".into(),
        soldr: "0".into(),
        exit: 0,
        created: 0,
        output: None,
        output_captured: false,
        components: BTreeMap::new(),
    };
    let text = serde_json::to_string(&record).unwrap();
    assert!(Record::parse_for(&text, "k").is_some());
    assert!(Record::parse_for(&text, "other").is_none());
    let failed = serde_json::to_string(&Record {
        exit: 1,
        ..record.clone()
    })
    .unwrap();
    assert!(Record::parse_for(&failed, "k").is_none());
    let big = "x".repeat(MAX_OUTPUT_BYTES + 1);
    assert!(!record.clone().with_output(Some(&big)).output_captured);
    let kept = record.with_output(Some("warning: x\n"));
    assert!(kept.output_captured);
    assert_eq!(kept.output.as_deref(), Some("warning: x\n"));
}

#[test]
fn replay_output_drops_cargo_progress() {
    let raw = "    Checking foo v0.1.0\nwarning: unused\n    Finished `dev` profile\n";
    assert_eq!(strip_cargo_status(raw), "warning: unused\n");
}

#[test]
fn replay_output_drops_nested_dylint_build_telemetry() {
    let raw = concat!(
        "# t0=1795341572.335\n",
        "    1.20    Compiling proc-macro2 v1.0.106\n",
        "   20.44    19.17    Compiling rayon-core v1.13.0\n",
        "   23.96    22.71 soldr[cache] foldhash [MISS]\n",
        "soldr[cache] dep [HIT!]\n",
        "   24.04 soldr: cache 0 HIT, 30 MISS (0% hit rate, saved 0.0s)\n",
        "soldr: cargo diagnostic capture still running after 60s (no wall-clock deadline configured)\n",
        "warning: a real lint warning\n",
        "  --> src/lib.rs:4:5\n",
        "    |\n",
        "4   | value();\n",
        "    | ^^^^^^^\n",
        "   23.50 warning: a timestamped diagnostic from a nested command\n",
        "   24.07    23.10     Finished `dev` profile in 23.10s\n",
    );
    assert_eq!(
        strip_cargo_status(raw),
        concat!(
            "warning: a real lint warning\n",
            "  --> src/lib.rs:4:5\n",
            "    |\n",
            "4   | value();\n",
            "    | ^^^^^^^\n",
            "   23.50 warning: a timestamped diagnostic from a nested command\n",
        )
    );
}

#[test]
fn replay_output_preserves_colored_diagnostics_and_source_excerpts() {
    let diagnostic =
        "\u{1b}[33mwarning:\u{1b}[0m a lint warning\n    Checking();\n12 | Compiling\n";
    let raw = format!(
        "    0.12 \u{1b}[32mCompiling\u{1b}[0m dep v1.0.0\n\
         1.20 soldr[cache] dep \u{1b}[33m[MISS]\u{1b}[0m\n{diagnostic}"
    );
    assert_eq!(strip_cargo_status(&raw), diagnostic);
}

#[test]
fn modes_parse() {
    assert_eq!(Mode::parse(None), Mode::On);
    assert_eq!(Mode::parse(Some("off")), Mode::Off);
    assert_eq!(Mode::parse(Some("READ")), Mode::Read);
}

#[test]
fn store_round_trips_and_gc_keeps_newest() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = Store::at(dir.path());
    for i in 0..3 {
        let record = Record {
            v: SCHEMA,
            key: format!("k{i}"),
            tool: "clippy".into(),
            argv: vec![],
            cwd: ".".into(),
            toolchain: String::new(),
            soldr: String::new(),
            exit: 0,
            created: i,
            output: None,
            output_captured: false,
            components: BTreeMap::new(),
        };
        store.put(&record).unwrap();
        let file = store.records_dir().join(format!("k{i}.json"));
        let at = kernal_api::fs::FileTime::from_unix_time(1_000 + i as i64, 0);
        kernal_api::fs::set_file_mtime(&file, at).unwrap();
    }
    assert!(store.lookup("k1").is_some());
    assert!(store.spool_dir().join("k1.json").is_file());
    assert_eq!(store.gc_if_over_limit(3), 0);
    assert_eq!(store.gc_if_over_limit(2), 1);
    assert!(store.lookup("k0").is_none(), "oldest dropped");
    assert!(store.lookup("k2").is_some());
    assert_eq!(store.gc(2), 0);
    store
        .note_seen(&Seen {
            tool: "clippy".into(),
            args: argv("clippy"),
            cwd: ".".into(),
            key: "k2".into(),
            hit: false,
            env: None,
        })
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(store.seen_path())
            .unwrap()
            .lines()
            .count(),
        1
    );
}

fn git(dir: &Path, args: &[&str]) {
    let mut command = std::process::Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_key(crate::core::EnvKey::GitConfigNosystem, "1")
        .env_key(crate::core::EnvKey::GitAuthorName, "t")
        .env_key(crate::core::EnvKey::GitAuthorEmail, "t@t")
        .env_key(crate::core::EnvKey::GitCommitterName, "t")
        .env_key(crate::core::EnvKey::GitCommitterEmail, "t@t");
    let status = crate::core::command_output_with_timeout_duration(
        &mut command,
        "test git",
        std::time::Duration::from_secs(60),
    )
    .expect("git");
    assert!(status.status.success(), "git {args:?}");
}

fn fixture_repo() -> kernal_api::fs::TemporaryDirectory {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.89.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
    std::fs::create_dir_all(root.join("docs")).unwrap();
    std::fs::write(root.join("docs/notes.md"), "notes\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "init"]);
    dir
}

fn key_in(root: &Path, args: &str) -> Result<String, String> {
    crate::cli_runtime::drive_sync(Context::discover(root), crate::platform::wait::PROBE)
        .expect("discover runtime")
        .and_then(|ctx| ctx.derive(&argv(args), root))
        .map(|d| d.key)
}

#[test]
fn key_tracks_sources_and_ignores_the_unrelated() {
    let repo = fixture_repo();
    let root = repo.path();
    let clean = key_in(root, "clippy --workspace").expect("key");
    assert!(clean.starts_with("soldr-verdict-v1-clippy-ws-"), "{clean}");
    assert_eq!(
        clean,
        key_in(root, "clippy --workspace --color always").unwrap()
    );
    assert_ne!(
        clean,
        key_in(root, "clippy --workspace -- -D warnings").unwrap()
    );

    // An uncommitted edit is hashed by content and changes the key...
    std::fs::write(root.join("src/lib.rs"), "pub fn g() {}\n").unwrap();
    let edited = key_in(root, "clippy --workspace").unwrap();
    assert_ne!(clean, edited);
    // ...and committing the same content keeps the same verdict-relevant
    // bytes but moves them from content hash to blob id.
    std::fs::write(root.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
    assert_eq!(clean, key_in(root, "clippy --workspace").unwrap());

    // A file outside every package root and input glob does not matter
    // unless the repo root itself is a package (it is here).
    std::fs::write(root.join("docs/notes.md"), "changed\n").unwrap();
    assert_ne!(
        clean,
        key_in(root, "clippy --workspace").unwrap(),
        "root package: docs are inputs"
    );
}

#[test]
fn virtual_workspace_ignores_files_outside_packages() {
    let repo = fixture_repo();
    let root = repo.path();
    std::fs::create_dir_all(root.join("crates/fx")).unwrap();
    std::fs::rename(root.join("src"), root.join("crates/fx/src")).unwrap();
    std::fs::write(
        root.join("crates/fx/Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/fx\"]\n",
    )
    .unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "virtual"]);
    let before = key_in(root, "fmt --all -- --check").unwrap();
    std::fs::write(root.join("docs/notes.md"), "changed\n").unwrap();
    assert_eq!(before, key_in(root, "fmt --all -- --check").unwrap());
    std::fs::write(root.join("crates/fx/README.md"), "doc include\n").unwrap();
    assert_ne!(
        before,
        key_in(root, "fmt --all -- --check").unwrap(),
        "package files count"
    );
}

#[test]
fn unaccountable_inputs_disable_the_skip() {
    let repo = fixture_repo();
    let root = repo.path();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n[dependencies]\nother = { path = \"../other\" }\n",
    )
    .unwrap();
    let reason = key_in(root, "clippy").unwrap_err();
    assert!(reason.contains("outside the repo"), "{reason}");

    let plain = kernal_api::fs::TemporaryDirectory::new().unwrap();
    assert!(
        key_in(plain.path(), "clippy").is_err(),
        "not a git checkout"
    );
}

#[test]
fn workspace_ignored_by_git_never_skips() {
    // A crate under an ignored directory of the parent checkout (a scratch
    // crate in `target/`): none of its files are in the index or in `git
    // status`, so a key would cover none of its sources and replay one pass
    // forever, even after the source gains a compile error.
    let repo = fixture_repo();
    let root = repo.path();
    std::fs::write(root.join(".gitignore"), "/target/\n").unwrap();
    git(root, &["add", ".gitignore"]);
    git(root, &["commit", "-q", "-m", "ignore target"]);
    let scratch = root.join("target/scratch");
    std::fs::create_dir_all(scratch.join("src")).unwrap();
    std::fs::write(
        scratch.join("Cargo.toml"),
        "[package]\nname = \"scratch\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(scratch.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
    let reason = key_in(&scratch, "clippy").unwrap_err();
    assert!(reason.contains("ignored"), "{reason}");
    let reason = key_in(&scratch.join("src"), "test --doc").unwrap_err();
    assert!(reason.contains("ignored"), "{reason}");
}

#[test]
fn disabled_workspace_never_skips() {
    let repo = fixture_repo();
    let root = repo.path();
    let mut manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    manifest.push_str("[package.metadata.soldr.verdict]\nenabled = false\n");
    std::fs::write(root.join("Cargo.toml"), manifest).unwrap();
    let reason = key_in(root, "clippy").unwrap_err();
    assert!(reason.contains("disabled"), "{reason}");
}

#[test]
fn rekey_derives_with_the_recorded_env_not_its_own() {
    // soldr#3907: a check ran in a step that set RUSTFLAGS; the remote tier
    // predicts from an earlier step that did not. The recorded env must win.
    let repo = fixture_repo();
    let root = repo.path();
    let ctx = crate::cli_runtime::drive_sync(Context::discover(root), crate::platform::wait::PROBE)
        .expect("discover runtime")
        .unwrap();
    let args = argv("clippy --workspace");
    let step: BTreeMap<String, String> = [
        ("RUSTFLAGS", "-D warnings"),
        ("RUSTUP_TOOLCHAIN", "nightly-2026-05-28"),
        ("CARGO_TARGET_DIR", "/elsewhere"),
        ("HOME", "/home/x"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let ran = ctx.derive_with_env(&args, root, Some(&step)).unwrap();
    assert_eq!(
        ran.env.keys().map(String::as_str).collect::<Vec<_>>(),
        ["RUSTFLAGS", "RUSTUP_TOOLCHAIN"],
        "only selected, non-noise variables are recorded"
    );
    assert_eq!(ran.toolchain, "pin:nightly-2026-05-28");

    let bare = ctx
        .derive_with_env(&args, root, Some(&BTreeMap::new()))
        .unwrap();
    assert_ne!(ran.key, bare.key, "the env is part of the key");

    let line = serde_json::to_string(&Seen {
        tool: ran.tool.clone(),
        args: args.clone(),
        cwd: ran.cwd.clone(),
        key: ran.key.clone(),
        hit: false,
        env: Some(ran.env.clone()),
    })
    .unwrap();
    let seen: Seen = serde_json::from_str(&line).unwrap();
    let rekeyed = ctx
        .derive_with_env(&seen.args, root, seen.env.as_ref())
        .unwrap();
    assert_eq!(rekeyed.key, ran.key);

    // A line from an older soldr has no env and falls back to this process.
    let legacy: Seen = serde_json::from_str(
        r#"{"tool":"clippy","args":["clippy"],"cwd":".","key":"k","hit":false}"#,
    )
    .unwrap();
    assert_eq!(legacy.env, None);
}

mod per_crate {
    use std::collections::BTreeMap;

    use super::super::crates::{
        filter_narrowable_members, merkle, metadata_selector, narrow, owner, parse_metadata,
        selects_lib_only, selects_workspace, Member,
    };
    use super::super::key::{derive, derive_crates, KeyRequest, Snapshot};
    use super::super::profiles;
    use super::{argv, fixture_repo, git};

    fn member(name: &str, dir: &str, deps: &[&str]) -> Member {
        Member {
            name: name.into(),
            dir: dir.into(),
            deps: deps.iter().map(|d| (*d).to_string()).collect(),
            has_lib: true,
        }
    }

    fn bin_member(name: &str, dir: &str, deps: &[&str]) -> Member {
        Member {
            has_lib: false,
            ..member(name, dir, deps)
        }
    }

    /// The member list must come from the workspace the invocation names: a
    /// `--manifest-path` run of a second workspace (bosn's excluded widget
    /// crate) otherwise read the cwd workspace's members and was narrowed to
    /// `-p` packages its own workspace does not have.
    #[test]
    fn metadata_reads_the_invocations_manifest_path() {
        assert_eq!(
            metadata_selector(&argv("fmt --all --manifest-path w/Cargo.toml -- --check")),
            argv("--manifest-path w/Cargo.toml")
        );
        assert_eq!(
            metadata_selector(&argv("clippy --workspace --manifest-path=w/Cargo.toml")),
            argv("--manifest-path w/Cargo.toml")
        );
        assert!(metadata_selector(&argv("fmt --all -- --check")).is_empty());
        assert!(
            metadata_selector(&argv("fmt --all -- --manifest-path x")).is_empty(),
            "after -- is the tool's argv"
        );
    }

    #[test]
    fn workspace_selection_is_detected_and_narrowed() {
        assert!(selects_workspace(&argv("fmt --all -- --check")));
        assert!(selects_workspace(&argv("clippy --workspace")));
        assert!(!selects_workspace(&argv("fmt -p a -- --check")));
        assert!(!selects_workspace(&argv("clippy --workspace --exclude b")));
        assert!(
            !selects_workspace(&argv("fmt -- --check --all")),
            "after -- is the tool's argv"
        );
        assert_eq!(
            narrow(&argv("fmt --all -- --check"), &["a".into(), "c".into()]),
            argv("fmt -p a -p c -- --check"),
        );
    }

    #[test]
    fn files_belong_to_the_deepest_member() {
        let members = [member("root", "", &[]), member("a", "crates/a", &[])];
        assert_eq!(owner(&members, "crates/a/src/lib.rs").unwrap().name, "a");
        assert_eq!(owner(&members, "src/main.rs").unwrap().name, "root");
        assert_eq!(owner(&[member("a", "crates/a", &[])], "docs/x.md"), None);
        assert_eq!(
            owner(&[member("a", "crates/a", &[])], "crates/ab/x.rs"),
            None
        );
    }

    #[test]
    fn merkle_keys_move_with_dependencies_only() {
        let members = [
            member("app", "app", &["lib"]),
            member("lib", "lib", &[]),
            member("other", "other", &[]),
        ];
        let seal =
            |name: &str, own: &str, deps: &[String]| format!("{name}:{own}:{}", deps.join("+"));
        let mut own: BTreeMap<String, String> = [("app", "1"), ("lib", "1"), ("other", "1")]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .into();
        let before = merkle(&members, &own, seal).unwrap();
        own.insert("lib".into(), "2".into());
        let after = merkle(&members, &own, seal).unwrap();
        assert_ne!(before["lib"], after["lib"]);
        assert_ne!(before["app"], after["app"], "dependent re-keys");
        assert_eq!(
            before["other"], after["other"],
            "unrelated member keeps its key"
        );
        let cyclic = [member("a", "a", &["b"]), member("b", "b", &["a"])];
        assert!(merkle(&cyclic, &BTreeMap::new(), seal).is_err());
    }

    #[test]
    fn metadata_parses_members_and_path_edges() {
        let repo = fixture_repo();
        let root = repo.path().canonicalize().unwrap();
        let json = format!(
            r#"{{"workspace_members":["app-id","lib-id"],"packages":[
              {{"id":"app-id","name":"app","manifest_path":"{r}/app/Cargo.toml",
                "dependencies":[{{"name":"lib","path":"{r}/lib"}},{{"name":"serde"}}]}},
              {{"id":"lib-id","name":"lib","manifest_path":"{r}/lib/Cargo.toml","dependencies":[]}},
              {{"id":"ext","name":"serde","manifest_path":"/elsewhere/Cargo.toml","dependencies":[]}}]}}"#,
            r = root.display()
        );
        let members = parse_metadata(&json, &root).unwrap();
        assert_eq!(
            members,
            vec![member("app", "app", &["lib"]), member("lib", "lib", &[])]
        );
    }

    #[test]
    fn crate_keys_isolate_edits_to_the_edited_member_and_its_dependents() {
        let repo = fixture_repo();
        let root = repo.path();
        for (name, deps) in [
            ("app", "lib = { path = \"../lib\" }\n"),
            ("lib", ""),
            ("other", ""),
        ] {
            std::fs::create_dir_all(root.join(name).join("src")).unwrap();
            std::fs::write(
                root.join(name).join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n[dependencies]\n{deps}"
                ),
            )
            .unwrap();
            std::fs::write(root.join(name).join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        }
        std::fs::remove_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"app\", \"lib\", \"other\"]\n",
        )
        .unwrap();
        git(root, &["add", "-A"]);
        git(root, &["commit", "-q", "-m", "ws"]);
        let members = vec![
            member("app", "app", &["lib"]),
            member("lib", "lib", &[]),
            member("other", "other", &[]),
        ];
        let profile = profiles::builtin()
            .into_iter()
            .find(|p| p.name == "fmt")
            .unwrap();
        let config = profiles::WorkspaceConfig::default();
        let keys = |args: &str| {
            let args = argv(args);
            derive_crates(
                &KeyRequest {
                    profile: &profile,
                    config: &config,
                    args: &args,
                    cwd: root,
                    env: None,
                },
                &crate::cli_runtime::drive_sync(
                    Snapshot::discover(root),
                    crate::platform::wait::PROBE,
                )
                .expect("discover runtime")
                .unwrap(),
                &members,
            )
            .unwrap()
        };
        let before = keys("fmt --all -- --check");
        assert_eq!(
            before,
            keys("fmt -- --check"),
            "selection flags do not enter crate keys"
        );
        std::fs::write(root.join("lib/src/lib.rs"), "pub fn g() {}\n").unwrap();
        let after = keys("fmt --all -- --check");
        assert_ne!(before["lib"], after["lib"]);
        assert_ne!(before["app"], after["app"]);
        assert_eq!(before["other"], after["other"]);
        assert!(
            after["other"].starts_with("soldr-verdict-v1-fmt-c-other-"),
            "{}",
            after["other"]
        );
    }

    #[test]
    fn only_fmt_and_nextest_unit_narrow_by_default() {
        let narrowing: Vec<String> = profiles::builtin()
            .into_iter()
            .filter(|p| p.per_package)
            .map(|p| p.name)
            .collect();
        assert_eq!(
            narrowing,
            vec!["fmt".to_string(), "nextest-unit".to_string()]
        );
    }

    #[test]
    fn filter_narrowable_members_excludes_bin_only_crates_for_lib_runs() {
        let repo = fixture_repo();
        let root = repo.path().canonicalize().unwrap();
        let json = format!(
            r#"{{"workspace_members":["core-id","wrap-id"],"packages":[
              {{"id":"core-id","name":"soldr-core","manifest_path":"{r}/crates/soldr-core/Cargo.toml",
                "dependencies":[],"targets":[{{"kind":["lib"]}}]}},
              {{"id":"wrap-id","name":"soldr-nextest-wrapper","manifest_path":"{r}/crates/soldr-nextest-wrapper/Cargo.toml",
                "dependencies":[{{"name":"soldr-core","path":"{r}/crates/soldr-core"}}],
                "targets":[{{"kind":["bin"]}},{{"kind":["test"]}}]}}]}}"#,
            r = root.display()
        );
        let parsed = parse_metadata(&json, &root).unwrap();
        assert_eq!(
            parsed,
            vec![
                member("soldr-core", "crates/soldr-core", &[]),
                bin_member(
                    "soldr-nextest-wrapper",
                    "crates/soldr-nextest-wrapper",
                    &["soldr-core"]
                ),
            ]
        );
        assert!(selects_lib_only(&argv("nextest run --workspace --lib")));
        assert!(!selects_lib_only(&argv(
            "nextest run --workspace --lib --tests"
        )));
        assert!(!selects_lib_only(&argv("fmt --all -- --check")));

        let lib_only =
            filter_narrowable_members(parsed.clone(), &argv("nextest run --workspace --lib"));
        assert_eq!(
            lib_only,
            vec![member("soldr-core", "crates/soldr-core", &[])]
        );

        let fmt_all = filter_narrowable_members(parsed.clone(), &argv("fmt --all -- --check"));
        assert_eq!(fmt_all, parsed);
    }

    fn write_file(root: &std::path::Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
    }

    struct NextestFixture {
        repo: kernal_api::fs::TemporaryDirectory,
        lib_members: Vec<Member>,
        unit_profile: profiles::Profile,
        full_profile: profiles::Profile,
        config: profiles::WorkspaceConfig,
        unit_args: Vec<String>,
        full_args: Vec<String>,
    }

    impl NextestFixture {
        fn seed_workspace_files(root: &std::path::Path) {
            std::fs::remove_dir_all(root.join("src")).unwrap();
            let crates_spec: &[(&str, &str, bool)] = &[
                ("soldr-platform", "", true),
                ("soldr-core", "soldr-platform = { path = \"../soldr-platform\" }\n", true),
                ("soldr-cache", "soldr-core = { path = \"../soldr-core\" }\n", true),
                ("soldr-daemon", "soldr-cache = { path = \"../soldr-cache\" }\nsoldr-core = { path = \"../soldr-core\" }\n", true),
                ("soldr-cli", "soldr-daemon = { path = \"../soldr-daemon\" }\nsoldr-core = { path = \"../soldr-core\" }\n", true),
                ("soldr-agent", "soldr-platform = { path = \"../soldr-platform\" }\n", true),
                ("soldr-nextest-wrapper", "soldr-core = { path = \"../soldr-core\" }\n", false),
            ];
            for (name, deps, is_lib) in crates_spec {
                write_file(
                    root,
                    &format!("crates/{name}/Cargo.toml"),
                    &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\n{deps}"),
                );
                let (src, body) = if *is_lib {
                    ("src/lib.rs", "pub fn f() {}\n")
                } else {
                    ("src/main.rs", "fn main() {}\n")
                };
                write_file(root, &format!("crates/{name}/{src}"), body);
            }
            write_file(
                root,
                "Cargo.toml",
                "[workspace]\nmembers = [\n  \"crates/soldr-platform\",\n  \"crates/soldr-core\",\n  \"crates/soldr-cache\",\n  \"crates/soldr-daemon\",\n  \"crates/soldr-cli\",\n  \"crates/soldr-agent\",\n  \"crates/soldr-nextest-wrapper\",\n]\n",
            );
            for (rel, contents) in [
                ("README.md", "# soldr\n"),
                ("CLAUDE.md", "MSRV 1.100\n"),
                ("docs/ARCHITECTURE.md", "# arch\n"),
                ("docs/env.json", "{}\n"),
                ("tests/test_foo.py", "def test_ok(): pass\n"),
                (".config/nextest.toml", "[profile.default]\n"),
                ("ci/canonical-targets.json", "[]\n"),
                ("ci/fixtures/soldr-cc-cmake/hello.c", "int main(){}\n"),
                ("contracts/soldr-host-contract.v1.json", "{}\n"),
                ("src/soldr/_env.py", "X = 1\n"),
            ] {
                write_file(root, rel, contents);
            }
            git(root, &["add", "-A"]);
            git(root, &["commit", "-q", "-m", "multi-crate workspace"]);
        }

        fn new() -> Self {
            let repo = fixture_repo();
            Self::seed_workspace_files(repo.path());

            let unit_args = argv("nextest run --workspace --lib");
            let full_args = argv("nextest run --workspace --lib --tests");
            let all_members = vec![
                member("soldr-platform", "crates/soldr-platform", &[]),
                member("soldr-core", "crates/soldr-core", &["soldr-platform"]),
                member("soldr-cache", "crates/soldr-cache", &["soldr-core"]),
                member(
                    "soldr-daemon",
                    "crates/soldr-daemon",
                    &["soldr-cache", "soldr-core"],
                ),
                member(
                    "soldr-cli",
                    "crates/soldr-cli",
                    &["soldr-core", "soldr-daemon"],
                ),
                member("soldr-agent", "crates/soldr-agent", &["soldr-platform"]),
                bin_member(
                    "soldr-nextest-wrapper",
                    "crates/soldr-nextest-wrapper",
                    &["soldr-core"],
                ),
            ];
            let lib_members = filter_narrowable_members(all_members, &unit_args);
            assert!(
                !lib_members
                    .iter()
                    .any(|m| m.name == "soldr-nextest-wrapper"),
                "bin-only wrapper must not be a narrowable --lib member"
            );
            let mut unit_profile = profiles::builtin()
                .into_iter()
                .find(|p| p.name == "nextest-unit")
                .expect("nextest-unit profile");
            unit_profile.identity.clear();
            let mut full_profile = profiles::builtin()
                .into_iter()
                .find(|p| p.name == "nextest")
                .expect("nextest profile");
            full_profile.identity.clear();
            Self {
                repo,
                lib_members,
                unit_profile,
                full_profile,
                config: profiles::WorkspaceConfig::default(),
                unit_args,
                full_args,
            }
        }

        fn write(&self, rel: &str, contents: &str) {
            write_file(self.repo.path(), rel, contents);
        }

        fn snapshot(&self) -> Snapshot {
            crate::cli_runtime::drive_sync(
                Snapshot::discover(self.repo.path()),
                crate::platform::wait::PROBE,
            )
            .expect("discover runtime")
            .unwrap()
        }

        fn unit_crates(&self) -> BTreeMap<String, String> {
            derive_crates(
                &KeyRequest {
                    profile: &self.unit_profile,
                    config: &self.config,
                    args: &self.unit_args,
                    cwd: self.repo.path(),
                    env: None,
                },
                &self.snapshot(),
                &self.lib_members,
            )
            .unwrap()
        }

        fn unit_ws(&self) -> String {
            derive(
                &KeyRequest {
                    profile: &self.unit_profile,
                    config: &self.config,
                    args: &self.unit_args,
                    cwd: self.repo.path(),
                    env: None,
                },
                &self.snapshot(),
            )
            .unwrap()
            .key
        }

        fn full_ws(&self) -> String {
            derive(
                &KeyRequest {
                    profile: &self.full_profile,
                    config: &self.config,
                    args: &self.full_args,
                    cwd: self.repo.path(),
                    env: None,
                },
                &self.snapshot(),
            )
            .unwrap()
            .key
        }
    }

    /// soldr#5687: editing a leaf crate only invalidates that crate, while
    /// editing `soldr-core` invalidates `soldr-core` and every transitive
    /// dependent while keeping independent crates cached.
    #[test]
    fn nextest_unit_narrows_leaf_and_core_edits_via_merkle_graph() {
        let fx = NextestFixture::new();
        let base_crates = fx.unit_crates();

        // Leaf edit: only `soldr-cli` misses; upstream and sibling crates hit.
        fx.write("crates/soldr-cli/src/lib.rs", "pub fn f() { let _ = 1; }\n");
        let after_cli = fx.unit_crates();
        assert_ne!(after_cli["soldr-cli"], base_crates["soldr-cli"]);
        for untouched in [
            "soldr-platform",
            "soldr-core",
            "soldr-cache",
            "soldr-daemon",
            "soldr-agent",
        ] {
            assert_eq!(
                after_cli[untouched], base_crates[untouched],
                "editing leaf soldr-cli must not invalidate upstream/sibling {untouched}"
            );
        }
        fx.write("crates/soldr-cli/src/lib.rs", "pub fn f() {}\n");

        // Core edit: `soldr-core` + all transitive dependents miss; independent crates hit.
        fx.write(
            "crates/soldr-core/src/lib.rs",
            "pub fn f() { let _ = 2; }\n",
        );
        let after_core = fx.unit_crates();
        for affected in ["soldr-core", "soldr-cache", "soldr-daemon", "soldr-cli"] {
            assert_ne!(
                after_core[affected], base_crates[affected],
                "editing soldr-core must invalidate {affected}"
            );
        }
        for independent in ["soldr-platform", "soldr-agent"] {
            assert_eq!(
                after_core[independent], base_crates[independent],
                "editing soldr-core must not invalidate independent {independent}"
            );
        }
    }

    /// soldr#5687: tight input globs ignore unrelated docs/Python tests for
    /// unit verdicts while invalidating on real test/runner/embedded inputs and
    /// keeping `guards`/`integration` (`nextest`) conservatively sound.
    #[test]
    fn nextest_tight_input_globs_ignore_unrelated_files_and_invalidate_real_inputs() {
        let fx = NextestFixture::new();
        let base_crates = fx.unit_crates();
        let base_unit_ws = fx.unit_ws();
        let base_full_ws = fx.full_ws();

        // 1. Unrelated README / Python tests do not bust Rust verdicts.
        fx.write("README.md", "# updated readme\n");
        fx.write("tests/test_foo.py", "def test_ok(): assert True\n");
        assert_eq!(fx.unit_ws(), base_unit_ws, "README/py keeps unit ws key");
        assert_eq!(fx.unit_crates(), base_crates, "README/py keeps crate keys");
        assert_eq!(
            fx.full_ws(),
            base_full_ws,
            "README/py keeps full nextest key"
        );

        // 2. Guard/integration-only repo files keep `--lib` unit verdicts intact
        //    but invalidate full `nextest` so `guards` & `integration` stay sound.
        for (rel, orig, modified) in [
            ("docs/ARCHITECTURE.md", "# arch\n", "# updated arch\n"),
            ("CLAUDE.md", "MSRV 1.100\n", "MSRV 1.101\n"),
            (
                "ci/fixtures/soldr-cc-cmake/hello.c",
                "int main(){}\n",
                "int main(){return 0;}\n",
            ),
        ] {
            fx.write(rel, modified);
            assert_eq!(fx.unit_ws(), base_unit_ws, "{rel} does not bust unit ws");
            assert_ne!(fx.full_ws(), base_full_ws, "{rel} invalidates full nextest");
            fx.write(rel, orig);
        }

        // 3. Shared runner/config/contract/embedded/wrapper inputs invalidate ALL.
        for (rel, orig, modified) in [
            (
                ".config/nextest.toml",
                "[profile.default]\n",
                "[profile.ci]\n",
            ),
            ("docs/env.json", "{}\n", "{\"k\":1}\n"),
            ("ci/canonical-targets.json", "[]\n", "[\"x\"]\n"),
            (
                "contracts/soldr-host-contract.v1.json",
                "{}\n",
                "{\"v\":2}\n",
            ),
            ("src/soldr/_env.py", "X = 1\n", "X = 2\n"),
            (
                "crates/soldr-nextest-wrapper/src/main.rs",
                "fn main() {}\n",
                "fn main() { let _ = 1; }\n",
            ),
        ] {
            fx.write(rel, modified);
            let invalidated = fx.unit_crates();
            for (name, before) in &base_crates {
                assert_ne!(
                    &invalidated[name], before,
                    "editing shared input {rel} must invalidate unit crate {name}"
                );
            }
            assert_ne!(fx.full_ws(), base_full_ws, "{rel} invalidates full nextest");
            fx.write(rel, orig);
        }
    }
}

#[test]
fn nextest_adapter_accounts_for_runner_settings_and_workspace_scripts() {
    let repo = fixture_repo();
    let root = repo.path();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = ['member']\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("member/src")).unwrap();
    std::fs::write(
        root.join("member/Cargo.toml"),
        "[package]\nname = 'member'\nversion = '0.1.0'\nedition = '2021'\n",
    )
    .unwrap();
    std::fs::write(root.join("member/src/lib.rs"), "pub fn value() {}\n").unwrap();
    std::fs::create_dir_all(root.join(".github/scripts")).unwrap();
    let wrapper = root.join(".github/scripts/nextest_wrapper.sh");
    std::fs::write(&wrapper, "original wrapper\n").unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "virtual workspace"]);
    let derive = |env: &std::collections::BTreeMap<String, String>| {
        let mut context =
            crate::cli_runtime::drive_sync(Context::discover(root), crate::platform::wait::PROBE)
                .expect("discover runtime")
                .unwrap();
        // Keep this input-hashing test independent of installed plugin binaries.
        context
            .profiles
            .iter_mut()
            .find(|p| p.name == "nextest")
            .unwrap()
            .identity
            .clear();
        context
            .derive_with_env(&argv("nextest run --workspace"), root, Some(env))
            .unwrap()
            .key
    };
    let env = std::collections::BTreeMap::from([("NEXTEST_PROFILE".into(), "default".into())]);
    let baseline = derive(&env);
    let mut changed_env = env.clone();
    changed_env.insert("NEXTEST_PROFILE".into(), "ci".into());
    assert_ne!(baseline, derive(&changed_env));
    std::fs::write(&wrapper, "changed wrapper\n").unwrap();
    assert_ne!(baseline, derive(&env));
    assert_eq!(
        matched("nextest run --workspace").as_deref(),
        Some("nextest")
    );
    assert_eq!(matched("nextest list --workspace"), None);
}

#[test]
fn nextest_external_inputs_and_nonworkspace_runs_stay_ungated() {
    for invocation in [
        "nextest run -p member",
        "nextest run -p member --lib",
        "nextest run --workspace --archive-file /outside/tests.tar.zst",
        "nextest run --workspace --lib --archive-file /outside/tests.tar.zst",
        "nextest run --workspace --config-file /outside/nextest.toml",
        "nextest run --workspace --tool-config-file tool:/outside/tool.toml",
    ] {
        assert_eq!(matched(invocation), None, "{invocation}");
    }
}

#[test]
fn nextest_unit_claims_pure_lib_runs_and_leaves_tests_guards_and_compile_to_nextest() {
    for unit_invocation in [
        "nextest run --workspace --lib",
        "nextest run --all --lib",
        "nextest run --no-fail-fast --workspace --lib --target x86_64-unknown-linux-gnu",
        "nextest run --workspace --lib -E 'not test(slow)'",
    ] {
        assert_eq!(
            matched(unit_invocation).as_deref(),
            Some("nextest-unit"),
            "{unit_invocation}"
        );
    }
    for full_invocation in [
        "nextest run --workspace",
        "nextest run --all",
        "nextest run --workspace --lib --tests",
        "nextest run --workspace --test guards",
        "nextest run --workspace --test integration",
        "nextest run --workspace --lib --all-targets",
        "nextest run --workspace --lib --bins",
        "nextest run --no-run --workspace --lib",
        "nextest run --workspace --lib --no-tests=fail",
    ] {
        assert_eq!(
            matched(full_invocation).as_deref(),
            Some("nextest"),
            "{full_invocation}"
        );
    }
}

#[test]
fn workspace_override_preserves_nextest_unit_precedence() {
    let config = profiles::parse_workspace_config(
        r#"
[workspace]
members = []
[workspace.metadata.soldr.verdict.tools.nextest-unit]
inputs = [".config/nextest.toml"]
"#,
    );
    let effective = profiles::effective(&config);
    match match_invocation(&effective, &argv("nextest run --workspace --lib")) {
        Match::Check(profile) => assert_eq!(profile.name, "nextest-unit"),
        Match::NotPure(profile, reason) => {
            panic!(
                "expected nextest-unit check, got NotPure({}, {reason})",
                profile.name
            )
        }
        Match::Unknown => panic!("expected nextest-unit check, got Unknown"),
    }
}

/// soldr#4952: table-driven invariance suite proving scheduling/presentation/
/// machine-root perturbations do NOT change the verdict key while semantic
/// perturbations DO change it, and misses explain the differing components.
#[test]
fn key_policy_invariance_table_and_miss_diff() {
    use super::policy::{select_env, KeyClass, PathRoots};

    let nextest = profiles::builtin()
        .into_iter()
        .find(|p| p.name == "nextest")
        .unwrap();

    // 1. Path normalization across two different checkouts and soldr roots:
    let roots_a = PathRoots {
        repo_root: Some(std::path::PathBuf::from("/work/slot-a")),
        soldr_root: Some(std::path::PathBuf::from("/home/alice/.soldr")),
        cargo_home: Some(std::path::PathBuf::from("/home/alice/.cargo")),
        rustup_home: Some(std::path::PathBuf::from("/home/alice/.rustup")),
    };
    let roots_b = PathRoots {
        repo_root: Some(std::path::PathBuf::from("/ci/checkout-b")),
        soldr_root: Some(std::path::PathBuf::from("/opt/soldr-root")),
        cargo_home: Some(std::path::PathBuf::from("/opt/cargo")),
        rustup_home: Some(std::path::PathBuf::from("/opt/rustup")),
    };
    let env_a = vec![
        (
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER".into(),
            "/home/alice/.soldr/bin/runner".into(),
        ),
        (
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER".into(),
            "/work/slot-a/tools/ld".into(),
        ),
        ("NEXTEST_TEST_THREADS".into(), "4".into()),
        ("CARGO_BUILD_JOBS".into(), "4".into()),
        ("CARGO_TARGET_DIR".into(), "/work/slot-a/target".into()),
        ("NEXTEST_PROFILE".into(), "ci".into()),
        ("RUSTFLAGS".into(), "-D warnings".into()),
    ];
    let env_b = vec![
        (
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER".into(),
            "/opt/soldr-root/bin/runner".into(),
        ),
        (
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER".into(),
            "/ci/checkout-b/tools/ld".into(),
        ),
        ("NEXTEST_TEST_THREADS".into(), "32".into()),
        ("CARGO_BUILD_JOBS".into(), "16".into()),
        (
            "CARGO_TARGET_DIR".into(),
            "/ci/checkout-b/target-alt".into(),
        ),
        ("NEXTEST_PROFILE".into(), "ci".into()),
        ("RUSTFLAGS".into(), "-D warnings".into()),
    ];
    let sel_a = select_env(&nextest, env_a, &roots_a);
    let sel_b = select_env(&nextest, env_b, &roots_b);
    assert_eq!(sel_a.values, sel_b.values);
    assert!(sel_a.unclassified.is_empty());
    assert_eq!(
        sel_a.values["CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER"],
        "<soldr>/bin/runner"
    );
    assert_eq!(
        sel_a.values["CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER"],
        "<repo>/tools/ld"
    );

    // 2. Unknown swept-prefix variable stays keyed (path-normalized) AND
    //    is flagged in `unclassified`.
    let sel_unknown = select_env(
        &nextest,
        vec![("NEXTEST_FUTURE_FLAG".into(), "/work/slot-a/foo".into())],
        &roots_a,
    );
    assert_eq!(sel_unknown.unclassified, vec!["NEXTEST_FUTURE_FLAG"]);
    assert_eq!(sel_unknown.values["NEXTEST_FUTURE_FLAG"], "<repo>/foo");
    assert_eq!(
        super::policy::classify_env("NEXTEST_FUTURE_FLAG", &nextest),
        Some(KeyClass::Unknown)
    );

    // 3. Argv invariance table: scheduling/presentation flags must not change
    //    normalized argv; semantic flags must.
    let base_args = super::key::normalize_args(&argv("nextest run --workspace"));
    for invariant in [
        "nextest run --workspace --test-threads 4",
        "nextest run --workspace --test-threads=16 -j8",
        "nextest run --workspace --jobs 2 --target-dir /tmp/alt --color always -vv --timings",
    ] {
        assert_eq!(
            super::key::normalize_args(&argv(invariant)),
            base_args,
            "must be invariant: {invariant}"
        );
    }
    for semantic in [
        "nextest run --workspace --features extra",
        "nextest run --workspace --profile release",
        "nextest run --workspace --run-ignored all",
    ] {
        assert_ne!(
            super::key::normalize_args(&argv(semantic)),
            base_args,
            "must change key: {semantic}"
        );
    }
}

#[test]
fn key_policy_miss_diff_reports_changed_component() {
    // Miss component diff names the exact changed component.
    let prior = std::collections::BTreeMap::from([
        ("toolchain".into(), "pin:1.100.1".into()),
        ("env:NEXTEST_PROFILE".into(), "default".into()),
    ]);
    let current = std::collections::BTreeMap::from([
        ("toolchain".into(), "pin:1.100.1".into()),
        ("env:NEXTEST_PROFILE".into(), "ci".into()),
    ]);
    assert_eq!(
        super::policy::diff_components(&prior, &current),
        vec!["env:NEXTEST_PROFILE changed"]
    );
}

/// forge-ci/soldr#5132: `subcommand_of` must skip values of `-j`/`--jobs`,
/// `--manifest-path`, `--message-format`, and `--target-dir`.
#[test]
fn issue_5132_subcommand_of_skips_global_flag_values() {
    assert_eq!(
        profiles::subcommand_of(&argv("--manifest-path Cargo.toml clippy")),
        Some("clippy")
    );
    assert_eq!(
        profiles::subcommand_of(&argv("-j 4 clippy")),
        Some("clippy")
    );
    assert_eq!(
        profiles::subcommand_of(&argv("--target-dir /tmp/t clippy")),
        Some("clippy")
    );
}

/// soldr#5393: per-stage replay markers match only the recorded stage and tool.
#[test]
fn ci_test_replay_marker_matches_only_expected_stage_and_tool() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let report = dir.path().join("compiler-events.jsonl");

    assert!(!super::gate::stage_replayed_verdict(
        &report,
        "dylint-workspace",
        "dylint"
    ));

    let marker = super::gate::ci_test_replay_marker_path(&report, "dylint-workspace");
    std::fs::write(&marker, "dylint\nabcdef0123456789\n").expect("write marker");

    assert!(super::gate::stage_replayed_verdict(
        &report,
        "dylint-workspace",
        "dylint"
    ));
    assert!(!super::gate::stage_replayed_verdict(
        &report,
        "dylint-workspace",
        "check"
    ));
    assert!(!super::gate::stage_replayed_verdict(
        &report, "clippy", "dylint"
    ));
}

/// soldr#5669 (VR-01): `run_probe` must surface exit status and truncated
/// stderr when an identity probe fails instead of discarding diagnostics.
#[test]
fn run_probe_failure_includes_exit_status_and_stderr() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let err = super::key::run_probe("git --not-a-real-verdict-probe-flag", dir.path())
        .expect_err("invalid git flag must fail probe");
    assert!(
        err.contains("identity probe `git --not-a-real-verdict-probe-flag` failed ("),
        "missing probe header and status: {err}"
    );
    assert!(
        err.contains("unknown option") || err.contains("usage:"),
        "expected git stderr in probe failure: {err}"
    );

    // Empty-stderr failure still surfaces exit status without trailing colon.
    let quiet_err = super::key::run_probe(
        "git rev-parse --verify --quiet 0000000000000000000000000000000000000000",
        dir.path(),
    )
    .expect_err("rev-parse outside git repo must fail");
    assert!(
        quiet_err.contains("failed ("),
        "expected exit status in quiet failure: {quiet_err}"
    );
}

/// soldr#5669 (VR-01): `Store::note_seen` rotates `seen.jsonl` atomically via
/// temp-file swap rather than unlocked `remove_file`, so concurrent writers
/// never fail with `NotFound` or leave a missing file.
#[test]
fn store_note_seen_rotates_atomically_under_concurrency() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let store = Store::at(dir.path());
    let oversized = vec![b'x'; (super::store::MAX_SEEN_BYTES as usize) + 64];
    std::fs::write(store.seen_path(), &oversized).expect("seed oversized seen.jsonl");

    let make_seen = |idx: usize| Seen {
        tool: "clippy".into(),
        args: vec![format!("--idx={idx}")],
        cwd: ".".into(),
        key: format!("k-{idx}"),
        hit: false,
        env: None,
    };

    // Single-threaded rotation replaces oversized file with just the new entry.
    store.note_seen(&make_seen(0)).expect("single rotation");
    let after_single = std::fs::read_to_string(store.seen_path()).expect("read seen.jsonl");
    let lines: Vec<&str> = after_single.lines().collect();
    assert_eq!(lines.len(), 1);
    let parsed: Seen = serde_json::from_str(lines[0]).expect("valid Seen JSON");
    assert_eq!(parsed.key, "k-0");

    // Re-seed oversized file and hammer rotation from 8 concurrent threads.
    std::fs::write(store.seen_path(), &oversized).expect("re-seed oversized seen.jsonl");
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for idx in 1..=8 {
            let s = store.clone();
            let entry = make_seen(idx);
            handles.push(scope.spawn(move || s.note_seen(&entry)));
        }
        for handle in handles {
            handle
                .join()
                .expect("worker thread panicked")
                .expect("concurrent note_seen rotation must not fail");
        }
    });

    assert!(store.seen_path().is_file());
    let final_text = std::fs::read_to_string(store.seen_path()).expect("read final seen.jsonl");
    assert!(!final_text.is_empty());
    assert!(
        (final_text.len() as u64) < super::store::MAX_SEEN_BYTES,
        "rotated seen.jsonl must be smaller than MAX_SEEN_BYTES"
    );
    for line in final_text.lines() {
        let entry: Seen =
            serde_json::from_str(line).expect("every rotated line must be valid JSON");
        assert_eq!(entry.tool, "clippy");
    }
}
