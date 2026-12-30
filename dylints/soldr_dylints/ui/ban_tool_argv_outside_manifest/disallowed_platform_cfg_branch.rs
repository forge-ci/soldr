//! Compile-fail fixture: platform-gated `#[cfg(...)]` branches inside client
//! or platform-ops modules must not assemble raw argv outside `manifest.rs`.

use std::process::Command;

#[cfg(any(unix, windows))]
fn platform_probe() {
    let mut cmd = Command::new("ps");
    cmd.arg("-o").args(["rss=", "-p", "1"]);
}

fn main() {
    #[cfg(any(unix, windows))]
    platform_probe();
}
