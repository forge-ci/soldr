//! Windows binary metadata for `soldr`:
//!
//! 1. Embeds an application manifest declaring `<longPathAware>true</longPathAware>`
//!    on MSVC Windows targets (soldr#5401) as a pure-Rust Win32 `.res` resource
//!    so `link.exe`, `lld-link`, and `rust-lld` all link it identically across
//!    Windows, Linux, and macOS hosts without requiring `mt.exe` or `rc.exe`.
//! 2. Delay-loads the desktop UI's Windows DLLs (soldr#5308) so reduced Windows
//!    images without graphics/UI DLLs still run every non-UI command.

#[expect(
    dead_code,
    reason = "shared bootstrap env registry; build scripts read only a subset of keys"
)]
#[path = "../soldr-platform/src/bootstrap_env.rs"]
mod bootstrap_env;
use bootstrap_env::EnvKey;
use std::path::PathBuf;

/// The UI stack's imports beyond what every other command already needs.
const UI_DLLS: [&str; 7] = [
    "dwmapi.dll",
    "dxgi.dll",
    "gdi32.dll",
    "imm32.dll",
    "opengl32.dll",
    "setupapi.dll",
    "uxtheme.dll",
];

/// Win32 application manifest opting `soldr.exe` into extended paths (>260
/// chars) when Windows `LongPathsEnabled` policy is active (soldr#5401).
const LONG_PATH_MANIFEST_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </windowsSettings>
  </application>
</assembly>
"#;

/// Encode a single `RT_MANIFEST` (type 24, resource ID 1, language 0x0409)
/// entry into a standard 32-bit Win32 `.res` file accepted directly by
/// `link.exe`, `lld-link`, and `rust-lld` for both x64 and ARM64 MSVC targets.
fn build_manifest_res(manifest_xml: &[u8]) -> Vec<u8> {
    fn push_res_header(
        out: &mut Vec<u8>,
        data_size: u32,
        type_id: u16,
        name_id: u16,
        memory_flags: u16,
        language_id: u16,
    ) {
        out.extend_from_slice(&data_size.to_le_bytes());
        out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
        out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // ordinal marker for TYPE
        out.extend_from_slice(&type_id.to_le_bytes());
        out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // ordinal marker for NAME
        out.extend_from_slice(&name_id.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
        out.extend_from_slice(&memory_flags.to_le_bytes());
        out.extend_from_slice(&language_id.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // Version
        out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    }

    let data_size = u32::try_from(manifest_xml.len()).expect("manifest fits in u32");
    let pad = (4 - (manifest_xml.len() % 4)) % 4;
    let mut out = Vec::with_capacity(64 + manifest_xml.len() + pad);
    // 32-byte null resource header required to mark a 32-bit .res stream.
    push_res_header(&mut out, 0, 0, 0, 0, 0);
    // RT_MANIFEST = 24, CREATEPROCESS_MANIFEST_RESOURCE_ID = 1,
    // MOVEABLE | PURE (0x0030), en-US (0x0409).
    push_res_header(&mut out, data_size, 24, 1, 0x0030, 0x0409);
    out.extend_from_slice(manifest_xml);
    out.resize(out.len() + pad, 0);
    out
}

fn emit_windows_long_path_manifest() {
    let out_dir = PathBuf::from(EnvKey::OutDir.var().expect("OUT_DIR"));
    let res_path = out_dir.join("soldr-longpath.res");
    let res_bytes = build_manifest_res(LONG_PATH_MANIFEST_XML.as_bytes());
    std::fs::write(&res_path, &res_bytes)
        .unwrap_or_else(|e| panic!("write {}: {e}", res_path.display()));
    println!("cargo:rustc-link-arg-bins={}", res_path.display());
    println!("cargo:rustc-link-arg-bins=/MANIFEST:NO");
}

fn emit_linux_gnu_build_id() {
    // Emit a deterministic `.note.gnu.build-id` on every Linux build
    // (soldr#5685) so `soldr_platform::executable::image::current_build_id()`
    // identifies the running image from its mapped `PT_NOTE` segment in <1 ms
    // instead of hashing the 200-360 MiB executable on every isolated test
    // broker bringup. Bare `-Wl,--build-id` (SHA-1) works across GNU ld.bfd,
    // lld/rust-lld, mold, reld, and musl-gcc with zero warnings (unlike
    // `--build-id=fast`, which GNU ld.bfd ignores with a warning and omits the
    // note) and matches `auto-release.yml` without invalidating upstream crate
    // zccache fingerprints via `.cargo/config.toml`.
    println!("cargo:rustc-link-arg=-Wl,--build-id");
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target = EnvKey::Target.var().unwrap_or_default();
    let is_msvc = target.ends_with("-windows-msvc");
    if is_msvc {
        emit_windows_long_path_manifest();
    }
    if target.contains("-linux-") {
        emit_linux_gnu_build_id();
    }
    let delayed: &[&str] = if is_msvc && cfg!(feature = "ui") {
        &UI_DLLS
    } else {
        &[]
    };
    println!("cargo:rustc-env=UI_DELAYED_DLLS={}", delayed.join(","));
    if delayed.is_empty() {
        return;
    }
    // `delayimp.lib` holds the helper that loads a DLL at its first call.
    println!("cargo:rustc-link-arg-bins=delayimp.lib");
    for dll in delayed {
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{dll}");
    }
}
