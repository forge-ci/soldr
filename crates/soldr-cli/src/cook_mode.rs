//! Typed execution modes for `soldr cook` replacing mutually-exclusive boolean
//! flags (`prepare_only`, `cook_only`, `from_sibling`, soldr#5136).

use std::path::{Path, PathBuf};

/// Closed set of mutually exclusive `soldr cook` execution modes.
///
/// Makes `--prepare-only` + `--cook-only` and `--cook-only` without a recipe
/// path unrepresentable after argument parsing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum CookMode {
    /// Normal end-to-end cook (prepare recipe + cook dependencies).
    #[default]
    Full,
    /// Only run `cargo chef prepare` and exit.
    PrepareOnly,
    /// Only run `cargo chef cook` against an existing explicit recipe file.
    CookOnly { recipe_path: PathBuf },
    /// Seed registry/git units directly from a sibling worktree or `target/`.
    FromSibling { sibling: PathBuf },
}

impl CookMode {
    #[must_use]
    pub(crate) const fn is_full(&self) -> bool {
        matches!(self, Self::Full)
    }

    #[must_use]
    pub(crate) const fn is_prepare_only(&self) -> bool {
        matches!(self, Self::PrepareOnly)
    }

    #[must_use]
    pub(crate) const fn is_cook_only(&self) -> bool {
        matches!(self, Self::CookOnly { .. })
    }

    #[must_use]
    pub(crate) fn sibling_path(&self) -> Option<&Path> {
        match self {
            Self::FromSibling { sibling } => Some(sibling.as_path()),
            Self::Full | Self::PrepareOnly | Self::CookOnly { .. } => None,
        }
    }

    #[must_use]
    pub(crate) fn cook_only_recipe_path(&self) -> Option<&Path> {
        match self {
            Self::CookOnly { recipe_path } => Some(recipe_path.as_path()),
            Self::Full | Self::PrepareOnly | Self::FromSibling { .. } => None,
        }
    }
}

/// How the temporary `cargo chef` recipe file is placed and retained.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum RecipeDisposition {
    /// Place in an ephemeral temporary directory deleted on exit.
    #[default]
    Ephemeral,
    /// Retain at `<manifest_dir>/recipe.json` (`--keep-recipe`).
    KeepAtManifestDir,
    /// Write/read at an explicit user-supplied `--recipe-path`.
    Explicit(PathBuf),
}

impl RecipeDisposition {
    #[must_use]
    pub(crate) fn explicit_path(&self) -> Option<&Path> {
        match self {
            Self::Explicit(path) => Some(path.as_path()),
            Self::Ephemeral | Self::KeepAtManifestDir => None,
        }
    }

    #[must_use]
    pub(crate) const fn keeps_recipe(&self) -> bool {
        matches!(self, Self::KeepAtManifestDir)
    }

    #[must_use]
    pub(crate) const fn is_ephemeral(&self) -> bool {
        matches!(self, Self::Ephemeral)
    }
}

/// Resolve and validate the mutually-exclusive [`CookMode`] from raw CLI flags.
pub(crate) fn resolve_cook_mode(
    prepare_only: bool,
    cook_only: bool,
    recipe_path: &Option<PathBuf>,
    from_sibling: Option<PathBuf>,
) -> Result<CookMode, crate::core::SoldrError> {
    if prepare_only && cook_only {
        return Err(crate::core::SoldrError::Other(
            "soldr cook: --prepare-only and --cook-only are mutually exclusive".into(),
        ));
    }
    if cook_only && recipe_path.is_none() {
        return Err(crate::core::SoldrError::Other(
            "soldr cook: --cook-only requires --recipe-path so cargo-chef can read the recipe"
                .into(),
        ));
    }
    Ok(if let Some(sibling) = from_sibling {
        CookMode::FromSibling { sibling }
    } else if prepare_only {
        CookMode::PrepareOnly
    } else if let (true, Some(path)) = (cook_only, recipe_path.clone()) {
        CookMode::CookOnly { recipe_path: path }
    } else {
        CookMode::Full
    })
}
