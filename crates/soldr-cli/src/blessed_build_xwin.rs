fn clang_shim_names() -> Vec<String> {
    // Only `clang` + `clang++`. DO NOT add `clang-cl`: the shim invokes
    // it as its downstream, and PATH could then find the shim's own
    // clang-cl first and recurse (ci/docker-aarch64-windows-msvc-cross/).
    vec![
        crate::platform::executable::name::native("clang"),
        crate::platform::executable::name::native("clang++"),
    ]
}

fn install_clang_shim_with_ops(
    ops: &dyn crate::shim_materialize::LinkOps,
    paths: &SoldrPaths,
    shim_src: &std::path::Path,
) -> Result<std::path::PathBuf, crate::core::SoldrError> {
    paths.ensure_dirs()?;

    let shim_dir = paths.bin.join("clang-shim");
    std::fs::create_dir_all(&shim_dir)?;

    for name in clang_shim_names() {
        let dst = shim_dir.join(&name);
        crate::shim_materialize::materialize_multicall_shim_with_ops(ops, shim_src, &dst).map_err(
            |e| {
                crate::core::SoldrError::Other(format!(
                    "failed to install multicall clang shim at {}: {e}",
                    dst.display()
                ))
            },
        )?;
    }

    Ok(shim_dir)
}

/// Build the MSVC-style include-flag string that cargo-xwin would
/// have injected for a child cargo invocation. Format:
/// `"/imsvc <crt/include> /imsvc <sdk/include/ucrt> ..."` — each
/// `/imsvc` is followed by the path as a separate token. clang-cl
/// natively recognizes `/imsvc <path>` as an MSVC-style include
/// directive (equivalent to clang's `-isystem <path>`).
///
/// Paths that don't exist on disk are silently skipped — defends
/// against catalogue-shape drift (e.g. a future xwin-cache that
/// stops shipping the winrt include tree shouldn't make the whole
/// CFLAGS injection error out).
fn xwin_msvc_cflags(xwin: &crate::core::BundleLocation) -> String {
    let existing = xwin_include_dirs(xwin.as_path());
    let mut flags = existing
        .iter()
        // No space between `/imsvc` and the path. clang-cl accepts
        // the `/imsvc<path>` joined form; the two-token `/imsvc <path>`
        // form gets mangled because cc-rs receives CFLAGS, splits on
        // whitespace, then passes each token as a separate argv entry
        // — and clang-cl ends up seeing `/imsvc <path>` as two
        // unrelated args (the path arg is treated as a positional
        // source file). soldr#1070 root cause.
        .map(|p| format!("/imsvc{}", p.display()))
        .collect::<Vec<_>>()
        .join(" ");
    // soldr#3415: code outside the SDK includes headers in the casing it was
    // written in (`<BaseTsd.h>`), and the bundle stores one casing. A generated
    // case-insensitive clang overlay resolves any spelling; anything it does not
    // list falls through to the real file system. Best-effort: without it the
    // include trees still work for their stored and aliased casings.
    if let Some(overlay) = xwin_case_overlay(xwin, &existing) {
        flags.push_str(&format!(" -vfsoverlay {}", overlay.display()));
    }
    flags
}

/// The SDK include directories as clang arguments for bindgen's libclang.
/// Without them a `*-sys` crate that runs bindgen cannot find `stdio.h` and
/// falls back to bindings for another platform, whose layout checks then fail.
/// bindgen adds `--target` itself. It splits the value like a POSIX shell, so
/// each path is single-quoted.
fn xwin_bindgen_clang_args(xwin: &crate::core::BundleLocation) -> String {
    let existing = xwin_include_dirs(xwin.as_path());
    let mut args: Vec<String> = existing
        .iter()
        .map(|dir| format!("-isystem '{}'", dir.display()))
        .collect();
    if let Some(overlay) = xwin_case_overlay(xwin, &existing) {
        args.push(format!("-ivfsoverlay '{}'", overlay.display()));
    }
    args.join(" ")
}

/// Whether the caller already passes bindgen arguments for `target`. A
/// target-scoped value from soldr would hide the caller's unscoped one.
fn caller_sets_bindgen_args(target: crate::core::TargetTriple) -> bool {
    let family = crate::core::EnvFamily::BindgenExtraClangArgs;
    EnvKey::BindgenExtraClangArgs.get_os().is_some()
        || family.target(target.as_str()).get_os().is_some()
        || family.target_underscored(target.as_str()).get_os().is_some()
}

/// Keep the Cargo/cc-rs route's intrinsic headers in the same order as the
/// standalone driver. The composed resource tree includes the matching builtins.
fn xwin_msvc_resource_cflags(
    xwin: &crate::core::BundleLocation,
    resource: &std::path::Path,
) -> String {
    format!(
        "/clang:-resource-dir={} /imsvc{} {}",
        resource.display(),
        resource.join("include").display(),
        xwin_msvc_cflags(xwin)
    )
}

/// The xwin bundle's C/C++ include directories that exist on disk, in search
/// order. Shared by the cargo path above and `soldr cc` (soldr#3806) so the
/// two cannot disagree about which SDK headers a target sees.
pub(crate) fn xwin_include_dirs(cache_dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    [
        cache_dir.join("crt").join("include"),
        cache_dir.join("sdk").join("include").join("ucrt"),
        cache_dir.join("sdk").join("include").join("um"),
        cache_dir.join("sdk").join("include").join("shared"),
        cache_dir.join("sdk").join("include").join("winrt"),
        cache_dir.join("sdk").join("include").join("cppwinrt"),
    ]
    .into_iter()
    .filter(|p| p.is_dir())
    .collect()
}

/// soldr#3415: the case-insensitive overlay for `include_dirs` (headers or
/// libraries), or `None` when it is not needed or could not be written
/// (best-effort).
pub(crate) fn xwin_case_overlay(
    xwin: &crate::core::BundleLocation,
    include_dirs: &[std::path::PathBuf],
) -> Option<std::path::PathBuf> {
    match crate::fetch::xwin_case_overlay::ensure_case_overlay(xwin, include_dirs) {
        Ok(overlay) => overlay,
        Err(error) => {
            eprintln!(
                "soldr: could not write the SDK case-insensitive overlay ({error}); \
                 mixed-case #include and library spellings may not resolve"
            );
            None
        }
    }
}

/// The xwin bundle's per-arch library directories for an MSVC target that
/// exist on disk (`crt/lib/<arch>`, `sdk/lib/{um,ucrt}/<arch>`). Empty for a
/// non-MSVC or unsupported-arch triple. Shared with `soldr cc` / `soldr link`.
pub(crate) fn xwin_lib_dirs(
    cache_dir: &std::path::Path,
    target: crate::core::TargetTriple,
) -> Vec<std::path::PathBuf> {
    if !target.is_windows_msvc() {
        return Vec::new();
    }
    let arch_dirs: &[&str] = if target.is_aarch64() {
        &["arm64", "aarch64"]
    } else if target.is_x86_64() {
        &["x64", "x86_64"]
    } else {
        return Vec::new();
    };
    arch_dirs
        .iter()
        .flat_map(|arch| {
            [
                cache_dir.join("crt").join("lib").join(arch),
                cache_dir.join("sdk").join("lib").join("um").join(arch),
                cache_dir.join("sdk").join("lib").join("ucrt").join(arch),
            ]
        })
        .filter(|p| p.is_dir())
        .collect()
}

/// Build the rustc lld-link + CRT flags and `-C link-arg=/LIBPATH:<path>`
/// chain for the xwin-cache.
///
/// By default this selects the UCRT/VCRuntime **import** libraries: the same
/// bundle also ships static `libucrt.lib`, which cannot satisfy
/// `__declspec(dllimport)` references emitted by clang-cl's default `/MD`
/// mode.
///
/// When `linkage` is [`CrtLinkage::Static`] the choice is mirrored — the
/// static archives are selected and the import libraries excluded. soldr#2794:
/// the dynamic set used to be unconditional, so a caller passing
/// `-C target-feature=+crt-static` got rustc's `/defaultlib:libcmt` *and*
/// soldr's import libraries on one link line, and lld-link failed on duplicate
/// symbols. The linkage is a policy that belongs to the caller; only the
/// linker flavor and the library search paths are soldr's plumbing.
///
/// The xwin tarball lays libs out per-arch as `crt/lib/<arch>/` and
/// `sdk/lib/{um,ucrt}/<arch>/` where `<arch>` is the MS arch name
/// (`x64`, `arm64`) — matching xwin's `--preserve-ms-arch-notation`
/// flag in the upstream recipe.
fn xwin_msvc_link_args_for(
    xwin: &crate::core::BundleLocation,
    target: crate::core::TargetTriple,
    linkage: CrtLinkage,
) -> Result<String, crate::core::SoldrError> {
    if !(target.is_windows_msvc() && (target.is_aarch64() || target.is_x86_64())) {
        return Ok(String::new());
    }
    let lib_dirs = xwin_lib_dirs(xwin.as_path(), target);
    // soldr#4886: best-effort like the include overlay; a read-only SDK must
    // never fail env preparation (a `cargo check` never even links).
    let overlay = xwin_case_overlay(xwin, &lib_dirs);
    // Exclude the CRT we are not using and name the one we are, for both the
    // UCRT and the VCRuntime. Naming without excluding is not enough: the
    // unwanted archive still arrives via another object's default-lib
    // directive, which is how the duplicate-symbol failure in soldr#2794
    // reached the linker in the first place.
    //
    // The dynamic arm is byte-for-byte what soldr shipped before soldr#2794.
    // Widening it (say, adding a symmetric `/NODEFAULTLIB:libvcruntime.lib`)
    // would be harmless in principle and is still a change to every existing
    // consumer's link line, which the issue explicitly rules out.
    let crt_args: &[&str] = match linkage {
        CrtLinkage::Dynamic => &[
            "link-arg=/NODEFAULTLIB:libucrt.lib",
            "link-arg=/DEFAULTLIB:ucrt.lib",
            "link-arg=/DEFAULTLIB:vcruntime.lib",
        ],
        CrtLinkage::Static => &[
            "link-arg=/NODEFAULTLIB:ucrt.lib",
            "link-arg=/NODEFAULTLIB:vcruntime.lib",
            "link-arg=/DEFAULTLIB:libucrt.lib",
            "link-arg=/DEFAULTLIB:libvcruntime.lib",
        ],
    };
    let mut args = vec!["-C".to_string(), "linker-flavor=lld-link".to_string()];
    if let Some(overlay) = overlay {
        args.extend(["-C".into(), format!("link-arg=/vfsoverlay:{}", overlay.display())]);
    }
    args.extend(
        crt_args
            .iter()
            .flat_map(|arg| ["-C".to_string(), (*arg).to_string()]),
    );
    args.extend(
        lib_dirs
            .iter()
            .flat_map(|p| {
                vec![
                    "-C".to_string(),
                    format!("link-arg=/LIBPATH:{}", p.display()),
                ]
            }),
    );
    Ok(args.join(" "))
}

#[cfg(test)]
fn xwin_msvc_link_args(
    xwin: &crate::core::BundleLocation,
    target_triple: &str,
    linkage: CrtLinkage,
) -> Result<String, crate::core::SoldrError> {
    let Ok(parsed) = crate::core::TargetTriple::from_triple(target_triple) else {
        return Ok(String::new());
    };
    xwin_msvc_link_args_for(xwin, parsed, linkage)
}
