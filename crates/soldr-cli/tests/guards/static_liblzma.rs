//! Regression guard: `xz2` must always statically link liblzma.
//!
//! Without the `static` feature, `lzma-sys`'s build.rs dynamically links
//! whatever liblzma pkg-config finds on the build host. On a host with a
//! system liblzma, `pip install .` produces a binary with a `liblzma`
//! `NEEDED` entry; maturin's auditwheel repair then vendors a copy into
//! `soldr.libs/` and rewrites the RPATH to `$ORIGIN/../soldr.libs`. soldr
//! later materializes copies of its own binary as relocated shim images
//! under `~/.soldr*/shims/images/<hash>/...`, where that relative RPATH
//! does not resolve, so every wrapped compile fails with "error while
//! loading shared libraries: liblzma...". Released PyPI artifacts never
//! exhibited this because their build hosts had no system liblzma for
//! pkg-config to find — a difference of build-host luck, not of code.
//! Statically linking liblzma removes the host dependency entirely.

use crate::common;

#[test]
fn xz2_statically_links_lzma() {
    let path = common::workspace_root().join("_vender/kernal-api/Cargo.toml");
    let manifest = std::fs::read_to_string(path).expect("read vendored kernal-api Cargo.toml");
    let manifest: toml::Value = toml::from_str(&manifest).expect("parse kernal-api Cargo.toml");
    let features = manifest["dependencies"]["xz2"]["features"]
        .as_array()
        .expect("kernal-api must declare features for its xz2 dependency");

    assert!(
        features
            .iter()
            .any(|feature| feature.as_str() == Some("static")),
        "kernal-api must enable xz2's static feature so relocated Soldr executables can run"
    );
}

/// The manifest check above proves the feature is declared; this proves it
/// worked on the binary this very build produced (soldr#3403). A source build
/// on a host with a system liblzma is exactly where a dynamic link would slip
/// in, and the resulting `NEEDED` entry is what auditwheel turns into a
/// position-dependent `soldr.libs/` copy.
///
/// Non-ELF hosts answer `None` (Mach-O and PE carry no `DT_NEEDED`), so this
/// binds only where the ELF failure mode exists, without a platform cfg.
#[test]
fn the_built_soldr_binary_does_not_need_a_shared_liblzma() {
    let soldr = common::soldr_bin();
    let Some(needed) = soldr_cli::self_relocate::exe_needed_libraries(&soldr) else {
        return;
    };
    let lzma: Vec<&String> = needed.iter().filter(|name| name.contains("lzma")).collect();
    assert!(
        lzma.is_empty(),
        "{} links liblzma dynamically ({lzma:?}); `xz2` must use the `static` feature so a \
         source build matches the published wheel and needs no bundled soldr.libs. All NEEDED: \
         {needed:?}",
        soldr.display()
    );
}
