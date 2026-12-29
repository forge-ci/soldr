//! Linker key material for rustc products whose bytes the linker shapes.
//!
//! The rustc context key drops `-C linker` and `-C link-arg(s)` because they
//! do not change an rlib/rmeta. The linked products zccache admits do depend
//! on them, so their keys fold the linker identity and every link argument
//! back in:
//!
//! - the Dylint lint cdylib (soldr#2349), whose linker is always explicit;
//! - an admitted rustc `--test` harness (zccache#1550), where a changed link
//!   argument or linker must never be served a previously linked executable;
//! - an ordinary cargo `--crate-type bin` / `--crate-type staticlib` unit,
//!   and a bare invocation that takes rustc's `bin` default because it passed
//!   no `--crate-type` at all (zccache#1900). Those crate types are cacheable
//!   *and* linker-produced, so switching either flag previously served the
//!   previously linked artifact.
//!
//! Proc macros also link a shared library. Metadata-only invocations and rlibs
//! retain their linker-independent keys.

use std::path::Path;

use crate::compiler::{
    classify_rustc_link_output_plan, is_unix_sole_cdylib, RustcCacheableShape, RustcHost,
    RustcLinkedProduct,
};
use crate::depgraph::RustcParsedArgs;
use crate::hash::ContentHash;

/// A linked product whose key carries linker inputs.
///
/// Unified with `zccache_compiler::RustcLinkedProduct` (`A4-03`) so admission
/// and linker-key folding share one closed enum and can never drift.
pub(super) type LinkedProduct = RustcLinkedProduct;

fn is_dylint_linker_path(args: &RustcParsedArgs) -> bool {
    args.linker
        .as_ref()
        .and_then(|linker| linker.file_stem())
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("dylint-link"))
}

/// Which linked product `args` builds, if its key needs linker inputs.
pub(super) fn linked_product(args: &RustcParsedArgs) -> Option<LinkedProduct> {
    let is_dylint_cdylib = super::is_dylint_cdylib_args(args);
    let is_test_harness = args.unknown_flags.iter().any(|flag| flag == "--test");
    let is_unix_cdylib = is_unix_sole_cdylib(
        &args.crate_types,
        is_dylint_linker_path(args),
        args.target.as_deref(),
        RustcHost::current(),
    );
    let plan = classify_rustc_link_output_plan(
        &args.crate_types,
        &args.emit_types,
        is_test_harness,
        is_dylint_cdylib,
        is_unix_cdylib,
    );
    match plan.shape {
        RustcCacheableShape::Linked(product) => {
            debug_assert!(plan.requires_link_key);
            Some(product)
        }
        RustcCacheableShape::MetadataOnly | RustcCacheableShape::ArchiveOnly => None,
    }
}

/// Normalize `key_root` and Cargo `OUT_DIR` prefixes on file operands in a
/// rustc `link-arg=` / `link-args=` flag (`T1-5`).
pub(super) fn normalize_linker_arg_for_key(arg: &str, key_root: Option<&Path>) -> String {
    crate::depgraph::context::normalize_rustc_linker_codegen_flag(arg, key_root).into_owned()
}

/// Fold the linker identity (`None`: the target's default linker) and every
/// `-C link-arg(s)` into the key's ordered codegen flags.
///
/// Cargo `OUT_DIR` file operands are normalized here immediately (`T1-5`),
/// and `zccache-depgraph` additionally normalizes `key_root` prefixes when
/// computing `context_key_with_root`.
pub(super) fn add_link_key_material(
    args: &mut RustcParsedArgs,
    product: LinkedProduct,
    linker_hash: Option<ContentHash>,
) {
    let identity = match (product, linker_hash) {
        (LinkedProduct::DylintCdylib, hash) => format!(
            "dylint-linker-hash={}",
            hash.unwrap_or(super::COMPILER_HASH_UNAVAILABLE)
        ),
        (LinkedProduct::TestHarness, Some(hash)) => format!("test-harness-linker-hash={hash}"),
        (LinkedProduct::TestHarness, None) => "test-harness-linker=default".to_string(),
        // Distinct from Dylint cdylib and bin lanes so a Unix sole-`cdylib`
        // (`T2-3`) always hashes `-C linker=` and `-C link-arg(s)=` (`A4-03`).
        (LinkedProduct::UnixCdylib, Some(hash)) => format!("unix-cdylib-linker-hash={hash}"),
        (LinkedProduct::UnixCdylib, None) => "unix-cdylib-linker=default".to_string(),
        // Distinct from the harness markers above so a `bin` unit and a
        // `--test` unit compiled from the same sources with the same linker
        // never share one key material shape.
        (LinkedProduct::CargoLinkedBinary, hash) => format!(
            "cargo-linked-binary-linker-hash={}",
            hash.unwrap_or(super::COMPILER_HASH_UNAVAILABLE)
        ),
    };
    args.codegen_flags.push(identity);
    if let Some(linker) = &args.linker {
        // Identical binaries can select a different linker mode by argv[0].
        let name = linker.file_name().unwrap_or(linker.as_os_str());
        args.codegen_flags
            .push(format!("rustc-linker-name={}", name.to_string_lossy()));
    }
    args.codegen_flags.extend(
        args.linker_args
            .iter()
            .map(|arg| normalize_linker_arg_for_key(arg, None)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn parse(args: &[&str]) -> RustcParsedArgs {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        crate::depgraph::parse_rustc_args(&args, Path::new("/w"))
    }

    #[test]
    fn only_linked_products_carry_linker_inputs() {
        assert_eq!(
            linked_product(&parse(&["--test", "src/lib.rs"])),
            Some(LinkedProduct::TestHarness)
        );
        assert_eq!(
            linked_product(&parse(&["--crate-type", "lib", "src/lib.rs"])),
            None
        );
    }

    #[test]
    fn cargo_linked_binaries_carry_linker_inputs_but_rlibs_do_not() {
        // zccache#1900: `bin`/`staticlib` units are cacheable *and* linker
        // produced, so their key must fold `-C linker=` / `-C link-arg=`.
        assert_eq!(
            linked_product(&parse(&["--crate-type", "bin", "src/main.rs"])),
            Some(LinkedProduct::CargoLinkedBinary)
        );
        assert_eq!(
            linked_product(&parse(&["--crate-type", "staticlib", "src/lib.rs"])),
            Some(LinkedProduct::CargoLinkedBinary)
        );
        // An rlib must NOT start carrying linker inputs: over-keying it costs
        // cache hits for no correctness gain.
        assert_eq!(
            linked_product(&parse(&["--crate-type", "lib", "src/lib.rs"])),
            None
        );
        assert_eq!(
            linked_product(&parse(&["--crate-type", "rlib", "src/lib.rs"])),
            None
        );
        // `--test` overrides the crate type and keeps its own lane.
        assert_eq!(
            linked_product(&parse(&["--test", "--crate-type", "bin", "src/main.rs"])),
            Some(LinkedProduct::TestHarness)
        );
    }

    #[test]
    fn an_invocation_with_no_crate_type_takes_rustcs_bin_default() {
        // zccache#1900's repro passes no `--crate-type`, and the admission
        // side defaults that shape to a cacheable `bin`. It links, so it must
        // carry linker inputs too — otherwise the reported collision survives
        // for the most common `bin` invocation there is.
        assert_eq!(
            linked_product(&parse(&["src/main.rs"])),
            Some(LinkedProduct::CargoLinkedBinary)
        );
        assert_eq!(
            linked_product(&parse(&["-C", "link-arg=-Wl,-O1", "src/main.rs"])),
            Some(LinkedProduct::CargoLinkedBinary)
        );
    }

    #[test]
    fn a_cargo_linked_binary_key_differs_by_link_argument_and_linker() {
        let keyed = |args: &[&str], hash: Option<ContentHash>| {
            let mut parsed = parse(args);
            add_link_key_material(&mut parsed, LinkedProduct::CargoLinkedBinary, hash);
            parsed.codegen_flags
        };
        let base = keyed(&["--crate-type", "bin", "src/main.rs"], None);
        let link_arg = keyed(
            &[
                "--crate-type",
                "bin",
                "-C",
                "link-arg=-Wl,-O1",
                "src/main.rs",
            ],
            None,
        );
        let explicit = keyed(
            &["--crate-type", "bin", "src/main.rs"],
            Some(ContentHash::from_bytes([7; 32])),
        );
        assert_ne!(base, link_arg);
        assert_ne!(base, explicit);
        assert_ne!(link_arg, explicit);
    }

    #[test]
    fn cargo_linked_binary_material_is_distinct_from_the_harness() {
        let mut binary = parse(&["--crate-type", "bin", "src/main.rs"]);
        add_link_key_material(&mut binary, LinkedProduct::CargoLinkedBinary, None);
        let mut harness = parse(&["--test", "src/lib.rs"]);
        add_link_key_material(&mut harness, LinkedProduct::TestHarness, None);
        assert_ne!(binary.codegen_flags, harness.codegen_flags);
    }

    #[test]
    fn a_harness_key_differs_by_link_argument_and_linker() {
        let keyed = |args: &[&str], hash: Option<ContentHash>| {
            let mut parsed = parse(args);
            add_link_key_material(&mut parsed, LinkedProduct::TestHarness, hash);
            parsed.codegen_flags
        };
        let base = keyed(&["--test", "src/lib.rs"], None);
        let link_arg = keyed(&["--test", "-C", "link-arg=-Wl,-O1", "src/lib.rs"], None);
        let explicit = keyed(
            &["--test", "src/lib.rs"],
            Some(ContentHash::from_bytes([7; 32])),
        );
        assert_ne!(base, link_arg);
        assert_ne!(base, explicit);
        assert_ne!(link_arg, explicit);
    }

    #[test]
    fn linker_args_normalize_out_dir_and_key_root_file_operands() {
        let mut parsed_a = parse(&[
            "--crate-type",
            "bin",
            "-C",
            "link-arg=/wt-a/target/debug/build/demo/0123456789abcdef/out/extra.o",
            "-C",
            "link-arg=-Wl,--version-script=/wt-a/scripts/ver.map",
            "src/main.rs",
        ]);
        let mut parsed_b = parse(&[
            "--crate-type",
            "bin",
            "-C",
            "link-arg=/wt-b/target/lint-targets/clippy/debug/build/demo/0123456789abcdef/out/extra.o",
            "-C",
            "link-arg=-Wl,--version-script=/wt-b/scripts/ver.map",
            "src/main.rs",
        ]);
        add_link_key_material(&mut parsed_a, LinkedProduct::CargoLinkedBinary, None);
        add_link_key_material(&mut parsed_b, LinkedProduct::CargoLinkedBinary, None);

        // Cargo OUT_DIR operands are normalized right in add_link_key_material.
        assert_eq!(parsed_a.codegen_flags[1], parsed_b.codegen_flags[1]);
        assert!(
            parsed_a.codegen_flags[1].contains("\0out-dir/build/demo/0123456789abcdef/out/extra.o"),
            "got {}",
            parsed_a.codegen_flags[1]
        );

        // key_root operands normalize identically across checkouts.
        assert_eq!(
            normalize_linker_arg_for_key(&parsed_a.codegen_flags[2], Some(Path::new("/wt-a"))),
            normalize_linker_arg_for_key(&parsed_b.codegen_flags[2], Some(Path::new("/wt-b"))),
        );
    }
}
