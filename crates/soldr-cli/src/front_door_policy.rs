//! Typed front-door execution policies replacing positional boolean flag soup
//! (soldr#5136).

/// Whether compiler/check caching is enabled for a front-door invocation.
///
/// Replaces contradictory `(cache: bool, no_cache: bool)` pairs so caching can
/// never be simultaneously enabled and disabled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum CacheMode {
    #[default]
    Enabled,
    Disabled,
}

impl CacheMode {
    #[must_use]
    pub const fn from_enabled(enabled: bool) -> Self {
        if enabled {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }

    #[must_use]
    pub const fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }

    #[must_use]
    pub const fn is_disabled(self) -> bool {
        matches!(self, Self::Disabled)
    }
}

/// Whether inherited `SOLDR_*` environment variables are trusted for this
/// front-door invocation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum InheritedEnvTrust {
    #[default]
    Untrusted,
    Trusted,
}

impl InheritedEnvTrust {
    #[must_use]
    pub const fn from_trusted(trusted: bool) -> Self {
        if trusted {
            Self::Trusted
        } else {
            Self::Untrusted
        }
    }

    #[must_use]
    pub const fn is_trusted(self) -> bool {
        matches!(self, Self::Trusted)
    }
}

/// Unified cache and inherited-environment policy threaded through front-door
/// commands (`cargo`, `build`, `lint`, `ci-test`, `dylint`, `wheel`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct FrontDoorPolicy {
    pub cache: CacheMode,
    pub inherited_env: InheritedEnvTrust,
}

impl FrontDoorPolicy {
    #[must_use]
    pub const fn new(cache: CacheMode, inherited_env: InheritedEnvTrust) -> Self {
        Self {
            cache,
            inherited_env,
        }
    }

    #[must_use]
    pub const fn from_flags(cache_enabled: bool, trust_inherited_soldr_env: bool) -> Self {
        Self {
            cache: CacheMode::from_enabled(cache_enabled),
            inherited_env: InheritedEnvTrust::from_trusted(trust_inherited_soldr_env),
        }
    }

    #[must_use]
    pub const fn with_cache(self, cache: CacheMode) -> Self {
        Self { cache, ..self }
    }

    #[must_use]
    pub const fn cache_enabled(self) -> bool {
        self.cache.is_enabled()
    }

    #[must_use]
    pub const fn trust_inherited_env(self) -> bool {
        self.inherited_env.is_trusted()
    }
}

/// Progress reporting verbosity for a parallel lint wave (replaces
/// `WaveMode::Standard(bool)`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ProgressVerbosity {
    #[default]
    Quiet,
    Verbose,
}

impl ProgressVerbosity {
    #[must_use]
    pub const fn is_verbose(self) -> bool {
        matches!(self, Self::Verbose)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_door_policy_preserves_cache_and_trust_invariants() {
        let enabled = FrontDoorPolicy::new(CacheMode::Enabled, InheritedEnvTrust::Untrusted);
        assert!(enabled.cache_enabled());
        assert!(!enabled.cache.is_disabled());
        assert!(!enabled.trust_inherited_env());

        let disabled = enabled.with_cache(CacheMode::Disabled);
        assert!(!disabled.cache_enabled());
        assert!(disabled.cache.is_disabled());
        assert!(!disabled.trust_inherited_env());

        let trusted = FrontDoorPolicy::from_flags(false, true);
        assert_eq!(trusted.cache, CacheMode::Disabled);
        assert_eq!(trusted.inherited_env, InheritedEnvTrust::Trusted);
    }
}
