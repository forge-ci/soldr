//! The broker keeps the soft open-file limit of whatever first started it and
//! its daemons inherit it. One started at 4096 left a daemon that ran out of
//! descriptors under load and lost its listeners.

use crate::common;
use soldr_cli::core::CommandEnvExt as _;
use soldr_platform::process::open_files::{
    open_file_limits, process_open_file_soft_limit, set_open_file_soft_limit,
};
use std::process::Stdio;

const LOW: u64 = 1024;

#[test]
fn broker_and_daemon_raise_an_inherited_low_open_file_limit() {
    let Ok((soft, hard)) = open_file_limits() else {
        return;
    };
    if hard <= LOW || process_open_file_soft_limit(std::process::id()).is_none() {
        return;
    }
    let cache = common::unique_temp_dir("low-open-file-limit-cache");
    let home = common::unique_temp_dir("low-open-file-limit-home");
    let _guard = common::BrokerHomeGuard::new(&cache, &home);
    let run = |args: &[&str]| {
        let output = common::isolated_soldr_command()
            .args(args)
            .env_key(soldr_cli::core::EnvKey::Home, &home)
            .env_key(soldr_cli::core::EnvKey::Userprofile, &home)
            .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &cache)
            .current_dir(&home)
            .stdin(Stdio::null())
            .output()
            .unwrap_or_else(|error| panic!("run soldr {args:?}: {error}"));
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "soldr {args:?} failed:\n{text}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        text
    };

    // nextest runs each test in its own process; children inherit this.
    set_open_file_soft_limit(LOW).expect("lower the soft limit");
    run(&["daemon", "start"]);
    set_open_file_soft_limit(soft).expect("restore the soft limit");

    for (who, args, key) in [
        ("daemon", ["daemon", "status", "--json"], "pid"),
        ("broker", ["broker", "status", "--json"], "broker_pid"),
    ] {
        let output = run(&args);
        let json: serde_json::Value = serde_json::from_str(&output)
            .unwrap_or_else(|error| panic!("{who} status is not JSON ({error}):\n{output}"));
        let pid = json[key]
            .as_u64()
            .unwrap_or_else(|| panic!("no {key} in {who} status:\n{output}"));
        let limit = process_open_file_soft_limit(pid as u32).expect("read the limit");
        assert!(
            limit > LOW,
            "{who} pid {pid} kept the inherited limit {limit}"
        );
    }
}
