//! Warm-cook marker (`soldr#621`, `soldr#3117`, `soldr#5135`).
//!
//! Uses [`crate::core::RustcVersionLine`] so an unavailable `rustc -V` can
//! never fall back to `""` and produce false `"" == ""` warm-cook hits.

use std::path::{Path, PathBuf};

use crate::cook::{build_exact_cook_args, CookArgs, CookContext};
use crate::core::{probe_toolchain_binary, RustcVersionLine, Sha256Hex, SoldrError};

/// #621 warm-cook marker. Captures the inputs that determine whether
/// the next Phase-2 cook would do net work.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct CookMarker {
    /// Schema version. Bump on incompatible format changes so an old
    /// marker doesn't accidentally satisfy a new check.
    pub(super) version: u32,
    /// SHA-256 hex of the post-`sanitize_cargo_chef_recipe` recipe.json.
    pub(super) recipe_sha256: Sha256Hex,
    /// SHA-256 of the exact Cargo selection (workspace/packages/features and
    /// other passthrough flags).
    pub(super) selection_sha256: Sha256Hex,
    /// Validated non-empty `rustc -V` first line (soldr#5135: never `""`).
    pub(super) rustc_version: RustcVersionLine,
    /// `soldr --version` (CARGO_PKG_VERSION).
    pub(super) soldr_version: String,
}

pub(super) const COOK_MARKER_VERSION: u32 = 3;

/// Warm-cook marker filename under `target/<triple>/` (soldr#621, soldr#3117).
pub(crate) const COOK_MARKER_FILE_NAME: &str = ".soldr-cook-marker.json";

/// Two absent markers (`None` == `None`) never count as a warm cook hit.
pub(super) fn warm_cook_marker_matches(
    existing: Option<&CookMarker>,
    expected: Option<&CookMarker>,
) -> bool {
    matches!((existing, expected), (Some(a), Some(b)) if a == b)
}

pub(super) fn read_cook_marker(path: &Path) -> Option<CookMarker> {
    let bytes = std::fs::read(path).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let version = value.get("version")?.as_u64()? as u32;
    if version != COOK_MARKER_VERSION {
        return None;
    }
    let recipe_sha256 = Sha256Hex::parse(value.get("recipe_sha256")?.as_str()?).ok()?;
    let selection_sha256 = Sha256Hex::parse(value.get("selection_sha256")?.as_str()?).ok()?;
    let rustc_version = RustcVersionLine::parse(value.get("rustc_version")?.as_str()?).ok()?;
    Some(CookMarker {
        version,
        recipe_sha256,
        selection_sha256,
        rustc_version,
        soldr_version: value.get("soldr_version")?.as_str()?.to_string(),
    })
}

/// Write the marker as JSON. Creates the parent dir if needed.
pub(super) fn write_cook_marker(path: &Path, marker: &CookMarker) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::json!({
        "version": marker.version,
        "recipe_sha256": marker.recipe_sha256.to_hex(),
        "selection_sha256": marker.selection_sha256.to_hex(),
        "rustc_version": marker.rustc_version.as_str(),
        "soldr_version": &marker.soldr_version,
    });
    std::fs::write(path, body.to_string())
}

/// Compute the expected warm-cook marker for the current invocation.
/// Returns `None` if the recipe or `rustc -V` cannot be resolved (soldr#5135:
/// refuses empty fallback so `"" == ""` warm-cook false hits are impossible).
pub(super) fn compute_cook_marker(ctx: &CookContext, parsed: &CookArgs) -> Option<CookMarker> {
    compute_cook_marker_with_rustc(ctx, parsed, rustc_version_line(&ctx.manifest_dir))
}

pub(super) fn compute_cook_marker_with_rustc(
    ctx: &CookContext,
    parsed: &CookArgs,
    rustc_version: Result<RustcVersionLine, SoldrError>,
) -> Option<CookMarker> {
    use kernal_api::hash::Sha256Hasher;
    let recipe_bytes = std::fs::read(&ctx.recipe_path).ok()?;
    let mut h = Sha256Hasher::new();
    h.update(&recipe_bytes);
    let recipe_sha256 = Sha256Hex::from_bytes(*h.finalize().as_bytes());
    let selection_sha256 = cook_selection_sha256(parsed);
    let rustc_version = match rustc_version {
        Ok(version) => version,
        Err(error) => {
            eprintln!("soldr cook: warning: warm-cook marker skipped (no rustc version): {error}");
            return None;
        }
    };
    Some(CookMarker {
        version: COOK_MARKER_VERSION,
        recipe_sha256,
        selection_sha256,
        rustc_version,
        soldr_version: env!("CARGO_PKG_VERSION").to_string(),
    })
}

pub(super) fn cook_selection_sha256(args: &CookArgs) -> Sha256Hex {
    use kernal_api::hash::Sha256Hasher;
    let mut h = Sha256Hasher::new();
    for arg in build_exact_cook_args(args) {
        h.update(arg.as_bytes());
        h.update([0]);
    }
    Sha256Hex::from_bytes(*h.finalize().as_bytes())
}

/// `rustc -V` for the toolchain `manifest_dir` resolves to, validated as non-empty.
pub(super) fn rustc_version_line(manifest_dir: &Path) -> Result<RustcVersionLine, SoldrError> {
    let rustc = probe_toolchain_binary("rustc", Some(manifest_dir))
        .unwrap_or_else(|| PathBuf::from("rustc"));
    crate::core::tool_output::rustc_version_line_validated(&rustc)
}

pub(super) fn rustc_version_string(manifest_dir: &Path) -> Result<String, SoldrError> {
    rustc_version_line(manifest_dir).map(RustcVersionLine::into_inner)
}
