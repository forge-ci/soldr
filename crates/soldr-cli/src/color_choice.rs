//! Canonical stderr/stdout ANSI color gate and paint helper (soldr#3437).
//!
//! ```text
//! color = NO_COLOR unset AND (GITHUB_ACTIONS is set OR stream is a terminal)
//! ```
//!
//! * **`NO_COLOR`** wins unconditionally (`var_os(..).is_some()`, including empty).
//! * **`GITHUB_ACTIONS`** enables color without a TTY (runner logs render ANSI)
//!   and is parsed through `core::foreign_flag` so `GITHUB_ACTIONS=false` stays off.
//! * **`TERM=dumb`** is deliberately not consulted.
//!
//! Callers check [`stderr_enabled`] (or [`enabled`] with their own stream's
//! terminality) and format text with [`paint`] and [`GREEN`]/[`YELLOW`]/[`DIM`]/[`RESET`].

use std::io::IsTerminal;

/// ANSI green: "this was a cache hit / a prebuilt / a success".
pub(crate) const GREEN: &str = "\x1b[32m";
/// ANSI yellow: "this built / this is a warning".
pub(crate) const YELLOW: &str = "\x1b[33m";
/// Dim: a passthrough or a not-cacheable tag is *not* a failure, so it must
/// not borrow yellow.
pub(crate) const DIM: &str = "\x1b[2m";
pub(crate) const RESET: &str = "\x1b[0m";

/// The ruling itself, pure: no environment, no stream — the caller supplies
/// its own stream's terminality, which is the only thing that stays
/// per-surface.
///
/// See the module doc for why each clause exists and what it replaced.
#[must_use]
pub(crate) fn enabled(no_color_set: bool, github_actions: bool, stream_is_terminal: bool) -> bool {
    !no_color_set && (github_actions || stream_is_terminal)
}

/// The canonical decision for a **stderr** surface.
///
/// Every current color surface writes to stderr, so this is the wrapper all
/// of them call. `NO_COLOR` is presence-checked (any value, per no-color.org);
/// `GITHUB_ACTIONS` goes through soldr#2740's foreign denylist rule.
#[must_use]
pub(crate) fn stderr_enabled() -> bool {
    enabled(
        crate::core::EnvKey::NoColor.get_os().is_some(),
        crate::core::foreign_flag("GITHUB_ACTIONS"),
        std::io::stderr().is_terminal(),
    )
}

/// Wrap `text` in `color` + [`RESET`] when `use_color`, else return it
/// unchanged. The one `paint` helper; every surface used to own a copy.
#[must_use]
pub(crate) fn paint(text: &str, color: &str, use_color: bool) -> String {
    if use_color {
        format!("{color}{text}{RESET}")
    } else {
        text.to_string()
    }
}

/// [`paint`] with the canonical stderr decision already applied — the
/// "should I even ask?" one-liner for a surface that paints straight to
/// stderr.
#[must_use]
pub(crate) fn paint_stderr(text: &str, color: &str) -> String {
    paint(text, color, stderr_enabled())
}

#[cfg(test)]
#[path = "color_choice_tests.rs"]
mod tests;
