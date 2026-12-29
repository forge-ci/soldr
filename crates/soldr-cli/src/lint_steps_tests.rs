use super::*;

#[test]
fn missing_extra_tool_fails_naming_the_tool() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let error = plan_extras(
        &[vec![
            "definitely-not-a-real-tool-3958".into(),
            "check".into(),
        ]],
        tmp.path(),
    )
    .expect_err("missing tool");
    let message = error.to_string();
    assert!(
        message.contains("definitely-not-a-real-tool-3958"),
        "{message}"
    );
    assert!(message.contains("not found"), "{message}");
}

#[test]
fn extra_with_a_path_resolves_against_the_workspace_root() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    std::fs::create_dir_all(tmp.path().join("ci")).expect("dir");
    std::fs::write(tmp.path().join("ci/guard.sh"), "").expect("script");
    let planned =
        plan_extras(&[vec!["ci/guard.sh".into(), "--strict".into()]], tmp.path()).expect("plan");
    let PlannedStep::Extra(extra) = &planned[0] else {
        panic!("expected an extra step");
    };
    assert_eq!(extra.program, tmp.path().join("ci/guard.sh"));
    assert_eq!(extra.args, vec!["--strict".to_string()]);
    assert_eq!(extra.cwd, tmp.path());
    assert_eq!(planned[0].label(), "ci/guard.sh --strict");
}

// soldr#4016: every runner executes a cargo step as a `soldr cargo`
// child, so cross Clippy and cross Dylint get the same per-target C
// toolchain prep the `soldr cargo` dispatch applies, scoped to that child.
#[test]
fn cargo_steps_run_through_the_soldr_cargo_dispatch() {
    let args = vec![
        "clippy".to_string(),
        "--target".into(),
        "x86_64-pc-windows-msvc".into(),
    ];
    let command = cargo_step_command(
        Path::new("/bin/soldr"),
        &args,
        crate::front_door_policy::FrontDoorPolicy::default(),
    );
    let argv: Vec<String> = command
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(command.get_program(), "/bin/soldr");
    assert_eq!(
        argv,
        ["cargo", "clippy", "--target", "x86_64-pc-windows-msvc"]
    );
}

#[test]
fn clippy_step_scrubs_dylint_scope_env_while_dylint_step_preserves_override() {
    let clippy = cargo_step_command(
        Path::new("/bin/soldr"),
        &["clippy".to_string(), "--workspace".into()],
        crate::front_door_policy::FrontDoorPolicy::default(),
    );
    let clippy_envs: std::collections::HashMap<_, _> = clippy.get_envs().collect();
    for key in [
        crate::dylint_toolchain::TOOLCHAIN_ENV_VAR,
        crate::dylint_toolchain::PREPARED_IDENTITY_ENV_VAR,
        crate::dylint_toolchain::CACHE_IDENTITY_ENV_VAR,
    ] {
        assert_eq!(
            clippy_envs.get(std::ffi::OsStr::new(key)),
            Some(&None),
            "clippy step must remove {key}"
        );
    }

    let dylint = cargo_step_command(
        Path::new("/bin/soldr"),
        &["dylint".to_string(), "--all".into()],
        crate::front_door_policy::FrontDoorPolicy::default(),
    );
    let dylint_envs: std::collections::HashMap<_, _> = dylint.get_envs().collect();
    assert!(
        !dylint_envs.contains_key(std::ffi::OsStr::new(
            crate::dylint_toolchain::TOOLCHAIN_ENV_VAR
        )),
        "dylint step must preserve caller SOLDR_DYLINT_TOOLCHAIN"
    );
}

#[test]
fn extra_command_scrubs_soldr_porcelain() {
    let extra = ExtraCommand {
        label: "custom check".into(),
        program: PathBuf::from("/bin/true"),
        args: Vec::new(),
        cwd: PathBuf::from("."),
    };
    let cmd = extra_command(&extra).expect("extra_command");
    let envs: std::collections::HashMap<_, _> = cmd.get_envs().collect();
    assert_eq!(
        envs.get(std::ffi::OsStr::new(
            crate::core::EnvKey::SoldrPorcelain.name()
        )),
        Some(&None),
        "extra_command must scrub SOLDR_PORCELAIN"
    );
}

#[test]
fn managed_lint_cargo_steps_silence_canonical_while_inherit_preserves_enforcement() {
    let managed = cargo_step_command(
        Path::new("/bin/soldr"),
        &[
            "clippy".to_string(),
            "-p".into(),
            "soldr-platform".into(),
            "--lib".into(),
        ],
        crate::front_door_policy::FrontDoorPolicy::default(),
    );
    let managed_envs: std::collections::HashMap<_, _> = managed.get_envs().collect();
    assert_eq!(
        managed_envs.get(std::ffi::OsStr::new(
            crate::core::EnvKey::SoldrCanonical.name()
        )),
        Some(&Some(std::ffi::OsStr::new("off"))),
        "managed lint steps must set SOLDR_CANONICAL=off"
    );

    let inherited = cargo_step_command_with_canonical(
        Path::new("/bin/soldr"),
        &[
            "clippy".to_string(),
            "-p".into(),
            "soldr-platform".into(),
            "--lib".into(),
        ],
        crate::front_door_policy::FrontDoorPolicy::default(),
        CanonicalEnforcement::Inherit,
    );
    let inherited_envs: std::collections::HashMap<_, _> = inherited.get_envs().collect();
    assert!(
        !inherited_envs.contains_key(std::ffi::OsStr::new(
            crate::core::EnvKey::SoldrCanonical.name()
        )),
        "inherited user cargo splits must not override SOLDR_CANONICAL"
    );
}
