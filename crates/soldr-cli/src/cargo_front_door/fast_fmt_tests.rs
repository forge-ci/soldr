use super::*;

fn vecs(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn parse_fast_fmt_request_accepts_check_only_and_rejects_mutating_or_exotic() {
    assert_eq!(
        parse_fast_fmt_request(&vecs(&["fmt", "--all", "--", "--check"])),
        Some(FastFmtRequest {
            all: true,
            packages: Vec::new(),
            edition_override: None,
            color_arg: None,
        })
    );
    assert_eq!(
        parse_fast_fmt_request(&vecs(&[
            "fmt",
            "-p",
            "soldr-cli",
            "--package=soldr-core",
            "--",
            "--check",
            "--edition",
            "2021",
        ])),
        Some(FastFmtRequest {
            all: false,
            packages: vecs(&["soldr-cli", "soldr-core"]),
            edition_override: Some("2021".into()),
            color_arg: None,
        })
    );
    // Mutating fmt, `-l`, `--config`, or `--manifest-path` must fall back.
    assert_eq!(parse_fast_fmt_request(&vecs(&["fmt", "--all"])), None);
    assert_eq!(
        parse_fast_fmt_request(&vecs(&["fmt", "--all", "--", "-l"])),
        None
    );
    assert_eq!(
        parse_fast_fmt_request(&vecs(&[
            "fmt",
            "--all",
            "--",
            "--check",
            "--config",
            "max_width=80"
        ])),
        None
    );
    assert_eq!(
        parse_fast_fmt_request(&vecs(&[
            "--manifest-path",
            "Cargo.toml",
            "fmt",
            "--all",
            "--",
            "--check"
        ])),
        None
    );
}

#[test]
fn collect_crate_modules_discovers_tree_handles_path_and_skips_rustfmt_skip() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let src = dir.path().join("src");
    std::fs::create_dir_all(src.join("nested")).unwrap();
    std::fs::create_dir_all(src.join("inline_dir")).unwrap();
    std::fs::write(
        src.join("lib.rs"),
        r##"
// mod commented_out;
/* mod block_commented; */
const S: &str = "mod in_string;";
const R: &str = r#"mod in_raw_string;"#;
macro_rules! mk { () => { mod in_macro; }; }
pub mod child;
mod nested;
#[path = "custom_tests.rs"]
mod tests;
#[rustfmt::skip]
mod skipped_mod;
mod inline_dir {
    pub(crate) mod leaf;
}
"##,
    )
    .unwrap();
    std::fs::write(src.join("child.rs"), "pub fn child() {}\n").unwrap();
    std::fs::write(src.join("nested/mod.rs"), "pub fn nested() {}\n").unwrap();
    std::fs::write(src.join("custom_tests.rs"), "fn t() {}\n").unwrap();
    std::fs::write(src.join("skipped_mod.rs"), "fn    bad(  ) {}\n").unwrap();
    std::fs::write(src.join("inline_dir/leaf.rs"), "pub fn leaf() {}\n").unwrap();

    let mut visited = BTreeSet::new();
    collect_crate_modules(&src.join("lib.rs"), true, &mut visited)
        .expect("module discovery must succeed");
    let names: BTreeSet<String> = visited
        .iter()
        .map(|p| {
            p.strip_prefix(std::fs::canonicalize(&src).unwrap())
                .unwrap()
        })
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect();
    assert_eq!(
        names,
        BTreeSet::from([
            "lib.rs".into(),
            "child.rs".into(),
            "nested/mod.rs".into(),
            "custom_tests.rs".into(),
            "inline_dir/leaf.rs".into(),
        ])
    );
}

#[test]
fn collect_crate_modules_bails_on_cfg_attr_path_or_missing_module() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let src = dir.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("lib.rs"),
        "#[cfg_attr(unix, path = \"u.rs\")]\nmod u;\n",
    )
    .unwrap();
    let mut visited = BTreeSet::new();
    assert!(collect_crate_modules(&src.join("lib.rs"), true, &mut visited).is_none());

    std::fs::write(src.join("lib.rs"), "mod does_not_exist;\n").unwrap();
    visited.clear();
    assert!(collect_crate_modules(&src.join("lib.rs"), true, &mut visited).is_none());
}
