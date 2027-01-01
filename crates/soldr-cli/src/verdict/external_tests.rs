//! Keys cover compile inputs outside the package roots.

use super::tests::{fixture_repo, git_commit_all, key_in, write_file};

/// A compile can read files outside every package root: `include_str!`
/// targets and `build.rs` inputs (a shared `proto/` directory). An edit to
/// one must not replay the old verdict.
#[test]
fn compile_inputs_outside_package_roots_change_the_key() {
    let repo = fixture_repo();
    let root = repo.path();
    for (rel, content) in [
        ("Cargo.toml", "[workspace]\nmembers = [\"crates/fx\"]\n"),
        (
            "crates/fx/Cargo.toml",
            "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "crates/fx/build.rs",
            "fn main() {\n    println!(\"cargo:rerun-if-changed=../../proto\");\n}\n",
        ),
        (
            "crates/fx/src/lib.rs",
            concat!(
                "pub const A: &str = include_str!(\"../../../.cfg/a.json\");\n",
                "pub const B: &str = include_str!(\n",
                "    concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../../.cfg/b.json\")\n",
                ");\n",
            ),
        ),
        (".cfg/a.json", "{}\n"),
        (".cfg/b.json", "{}\n"),
        ("proto/v1.proto", "syntax = \"proto3\";\n"),
    ] {
        write_file(root, rel, content);
    }
    git_commit_all(root, "external inputs");

    let mut previous = key_in(root, "clippy --workspace").unwrap();
    write_file(root, "docs/notes.md", "unreferenced\n");
    assert_eq!(previous, key_in(root, "clippy --workspace").unwrap());
    for rel in [".cfg/a.json", ".cfg/b.json", "proto/v1.proto"] {
        write_file(root, rel, "changed\n");
        let next = key_in(root, "clippy --workspace").unwrap();
        assert_ne!(previous, next, "`{rel}` is a compile input");
        previous = next;
    }
}
