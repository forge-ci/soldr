//! Characterization of the home rules as they stand (soldr#4842). A row here
//! changes only with a deliberate behaviour change (soldr#4843).

use super::*;

fn env(rustup_home: Option<&str>, cargo_home: Option<&str>) -> ToolchainEnv {
    ToolchainEnv {
        rustup_home: rustup_home.map(OsString::from),
        cargo_home: cargo_home.map(OsString::from),
        ..ToolchainEnv::default()
    }
}

#[test]
fn provisioning_rustup_home_by_environment() {
    let paths = SoldrPaths::with_root(PathBuf::from("/soldr-root"));
    let managed = PathBuf::from("/soldr-root/rustup");
    for (value, expected, origin) in [
        (None, managed.clone(), HomeOrigin::Managed),
        // Empty means unset here: the managed home, which need not exist.
        (Some(""), managed, HomeOrigin::Managed),
        (
            Some("/caller/rustup"),
            PathBuf::from("/caller/rustup"),
            HomeOrigin::Env,
        ),
        // Relative and nonexistent values are passed through as given.
        (
            Some("rel/rustup"),
            PathBuf::from("rel/rustup"),
            HomeOrigin::Env,
        ),
        (
            Some("/does/not/exist"),
            PathBuf::from("/does/not/exist"),
            HomeOrigin::Env,
        ),
    ] {
        let homes = ToolchainHomes::provision(&env(value, None), &paths);
        assert_eq!(
            homes.rustup_home,
            Resolved {
                value: expected,
                origin
            },
            "{value:?}"
        );
    }
}

#[test]
fn provisioning_cargo_home_by_environment() {
    let paths = SoldrPaths::with_root(PathBuf::from("/soldr-root"));
    for (value, expected, origin) in [
        (
            None,
            PathBuf::from("/soldr-root/cargo"),
            HomeOrigin::Managed,
        ),
        // soldr#4843: empty means unset, as for RUSTUP_HOME. It used to be
        // passed through as an empty path.
        (
            Some(""),
            PathBuf::from("/soldr-root/cargo"),
            HomeOrigin::Managed,
        ),
        (
            Some("/caller/cargo"),
            PathBuf::from("/caller/cargo"),
            HomeOrigin::Env,
        ),
        (
            Some("rel/cargo"),
            PathBuf::from("rel/cargo"),
            HomeOrigin::Env,
        ),
    ] {
        let homes = ToolchainHomes::provision(&env(None, value), &paths);
        assert_eq!(
            homes.cargo_home,
            Resolved {
                value: expected,
                origin
            },
            "{value:?}"
        );
    }
}

#[test]
fn store_lower_and_dist_server_come_from_paths_and_environment() {
    let paths = SoldrPaths::with_root(PathBuf::from("/soldr-root"));
    let unset = ToolchainHomes::provision(&ToolchainEnv::default(), &paths);
    assert_eq!(unset.store, paths.toolchain_store);
    assert_eq!(unset.lower, None);
    assert_eq!(unset.dist_server, None);

    let set = ToolchainEnv {
        lower: Some("/lower".into()),
        dist_server: Some("https://mirror.example".into()),
        rustup_toolchain: Some("nightly".into()),
        ..ToolchainEnv::default()
    };
    let homes = ToolchainHomes::provision(&set, &paths);
    assert_eq!(homes.lower, Some(PathBuf::from("/lower")));
    assert_eq!(homes.dist_server.as_deref(), Some("https://mirror.example"));
    assert_eq!(set.explicit_toolchain().as_deref(), Some("nightly"));

    let empty = ToolchainEnv {
        lower: Some("".into()),
        dist_server: Some("".into()),
        rustup_toolchain: Some("".into()),
        ..ToolchainEnv::default()
    };
    let homes = ToolchainHomes::provision(&empty, &paths);
    assert_eq!(homes.lower, None);
    assert_eq!(homes.dist_server, None);
    assert_eq!(empty.explicit_toolchain(), None);
    assert!(!empty.rustup_home_is_caller_selected());
}

#[test]
fn ambient_rustup_home_by_environment_and_directory() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let repo = temp.path().join("repo");
    let nested = repo.join("a/b");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir_all(repo.join(".rustup")).unwrap();
    let user = temp.path().join("user");
    let default = Resolved {
        value: user.join(".rustup"),
        origin: HomeOrigin::UserDefault,
    };
    let ambient = |value, start: &Path| {
        ToolchainHomes::ambient_rustup_home(&env(value, None), Some(start), Some(&user))
    };

    // Unset: the nearest ancestor `.rustup` wins over the user default.
    assert_eq!(
        ambient(None, &nested),
        Some(Resolved {
            value: repo.join(".rustup"),
            origin: HomeOrigin::RepoLocal
        })
    );
    // No directory to search from (a temp dir can sit under a real home that
    // has its own `.rustup`): the user default.
    assert_eq!(
        ToolchainHomes::ambient_rustup_home(&env(None, None), None, Some(&user)),
        Some(default.clone())
    );
    // Explicit: used as given, the `.rustup` search is skipped.
    assert_eq!(
        ambient(Some("/caller/rustup"), &nested),
        Some(Resolved {
            value: PathBuf::from("/caller/rustup"),
            origin: HomeOrigin::Env
        })
    );
    // Set but empty: the `.rustup` search is skipped and the user default is
    // used. Provisioning picks the managed home for the same environment.
    assert_eq!(ambient(Some(""), &nested), Some(default));
    assert_eq!(
        ToolchainHomes::ambient_rustup_home(&env(None, None), None, None),
        None
    );
}

/// A `.rustup` at or above the user's home is the standard home, never a
/// repository's: the ambient walk stops below the home (soldr#4855), the same
/// rule the install search uses. Before this, a checkout or temp dir under
/// `$HOME` resolved the caller's real `~/.rustup` as "repo-local".
#[test]
fn ambient_rustup_home_walk_stops_below_the_user_home() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let user = temp.path().join("user");
    let project = user.join("dev/project/src");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(user.join(".rustup")).unwrap();
    // A `.rustup` above the home is ignored too.
    std::fs::create_dir_all(temp.path().join(".rustup")).unwrap();

    let resolved =
        ToolchainHomes::ambient_rustup_home(&env(None, None), Some(&project), Some(&user));
    assert_eq!(
        resolved,
        Some(Resolved {
            value: user.join(".rustup"),
            origin: HomeOrigin::UserDefault,
        })
    );
}

/// soldr#4855: where to look for an installed toolchain, and where to
/// install one that is nowhere.
#[test]
fn rustup_home_search_by_environment() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(repo.join(".rustup")).unwrap();
    let user = temp.path().join("user");
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let managed = Resolved {
        value: temp.path().join("soldr/rustup"),
        origin: HomeOrigin::Managed,
    };
    let standard = Resolved {
        value: user.join(".rustup"),
        origin: HomeOrigin::UserDefault,
    };
    let local = Resolved {
        value: repo.join(".rustup"),
        origin: HomeOrigin::RepoLocal,
    };

    // Unset, no repo-local home: managed first, then the standard home; a
    // missing toolchain is installed into the managed home.
    let search = RustupHomeSearch::resolve(&env(None, None), &paths, None, Some(&user));
    assert_eq!(search.candidates, vec![managed.clone(), standard.clone()]);
    assert_eq!(search.install, managed);

    // A repo-local `.rustup` is searched first and is where installs go.
    let search = RustupHomeSearch::resolve(&env(None, None), &paths, Some(&repo), Some(&user));
    assert_eq!(
        search.candidates,
        vec![local.clone(), managed.clone(), standard]
    );
    assert_eq!(search.install, local);

    // A `.rustup` at or above the user's home is not a repository's: from a
    // directory inside the home, `~/.rustup` is only the standard home.
    std::fs::create_dir_all(user.join(".rustup")).unwrap();
    let inside = user.join("project");
    std::fs::create_dir_all(&inside).unwrap();
    let search = RustupHomeSearch::resolve(&env(None, None), &paths, Some(&inside), Some(&user));
    assert_eq!(search.install, managed);
    assert_eq!(search.candidates.len(), 2);

    // An explicit home is the only place soldr looks or installs, and a
    // relative one is resolved against the working directory once.
    let explicit = RustupHomeSearch::resolve(
        &env(Some("/caller/rustup"), None),
        &paths,
        Some(&repo),
        Some(&user),
    );
    let caller = Resolved {
        value: PathBuf::from("/caller/rustup"),
        origin: HomeOrigin::Env,
    };
    assert_eq!(explicit.candidates, vec![caller.clone()]);
    assert_eq!(explicit.install, caller);
    let relative =
        RustupHomeSearch::resolve(&env(Some("rel"), None), &paths, Some(&repo), Some(&user));
    assert_eq!(relative.install.value, repo.join("rel"));

    // Empty means unset.
    let empty = RustupHomeSearch::resolve(&env(Some(""), None), &paths, None, Some(&user));
    assert_eq!(empty.install, managed);
    assert_eq!(empty.candidates.len(), 2);
}

/// soldr#4843: a home that is a file is fatal; a missing home is fine;
/// empty and conflicting variables warn.
#[test]
fn home_problems_by_configuration() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let inspect = |env: &ToolchainEnv| {
        let search = RustupHomeSearch::resolve(env, &paths, None, None);
        let cargo = ToolchainHomes::provision(env, &paths).cargo_home.value;
        HomeProblems::inspect(env, &search, &cargo)
    };

    // Nothing set, nothing exists yet: no problems.
    assert_eq!(inspect(&ToolchainEnv::default()), HomeProblems::default());

    let file = temp.path().join("a-file");
    std::fs::write(&file, b"x").unwrap();
    let as_file = inspect(&env(file.to_str(), None));
    assert_eq!(as_file.errors.len(), 1, "{as_file:?}");
    assert!(as_file.errors[0].contains("not a directory"));

    let missing = temp.path().join("not-yet");
    assert_eq!(
        inspect(&env(missing.to_str(), None)).errors,
        Vec::<String>::new()
    );

    let empty = inspect(&env(Some(""), Some("")));
    assert_eq!(empty.warnings.len(), 2, "{empty:?}");

    let conflict = inspect(&ToolchainEnv {
        rustup_home: Some("/caller/rustup".into()),
        lower: Some("/lower".into()),
        ..ToolchainEnv::default()
    });
    assert!(conflict
        .warnings
        .iter()
        .any(|warning| warning.contains("only")));
}
