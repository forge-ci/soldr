//! Delay-loads the desktop UI's Windows DLLs (soldr#5308).
//!
//! The UI is part of the one `soldr` executable. A DLL in its load-time import
//! table that a reduced Windows image lacks stops every command before `main`,
//! so these are resolved on first use, which only `soldr ui` reaches. That
//! command reads the same list to name what is missing (`ui_cmd.rs`).

#[allow(dead_code)] // Shared registry, only build inputs are used here.
#[path = "../soldr-platform/src/bootstrap_env.rs"]
mod bootstrap_env;
use bootstrap_env::EnvKey;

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

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let is_msvc = EnvKey::Target
        .var()
        .is_ok_and(|triple| triple.ends_with("-windows-msvc"));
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
