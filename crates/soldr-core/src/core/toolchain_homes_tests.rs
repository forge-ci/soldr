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
        // Unlike RUSTUP_HOME, an empty CARGO_HOME is passed through.
        (Some(""), PathBuf::new(), HomeOrigin::Env),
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
