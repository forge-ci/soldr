use super::Proxy;

// Run explicitly with nextest --run-ignored ignored-only. The driver needs
// Python 3, Node 20+, nginx, tar, and access to the pinned action bundles.
#[test]
#[ignore = "requires the pinned upstream action bundles and nginx"]
fn actions_cache_v4_process_compatibility() {
    let cwd = std::env::current_dir().unwrap();
    let fixture = cwd
        .ancestors()
        .map(|dir| dir.join("crates/soldr-fetch/tests/fixtures/actions_cache_v4.py"))
        .find(|path| path.is_file())
        .expect("run the compatibility test from the Soldr checkout");
    let status = std::process::Command::new("python3")
        .arg(fixture)
        .arg(std::env::current_exe().unwrap())
        .arg(module_path!())
        .status()
        .unwrap();
    assert!(status.success());
}

// Re-enter the test binary in a child process so the fixture can kill the
// actual proxy while allowing the independent gateway and origin to finish.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
#[ignore = "child entry point for actions_cache_v4_process_compatibility"]
async fn actions_cache_v4_proxy_child() {
    let Some(store) = soldr_core::core::EnvKey::SoldrTestActionsStore.get_os() else {
        return;
    };
    let proxy = Proxy::bind(
        "127.0.0.1:0".parse().unwrap(),
        store.into(),
        Some(
            soldr_core::core::EnvKey::SoldrTestActionsOrigin
                .var()
                .unwrap(),
        ),
    )
    .await
    .unwrap();
    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "proxy={}", proxy.local_addr().unwrap()).unwrap();
    stdout.flush().unwrap();
    drop(stdout);
    proxy.serve().await.unwrap();
}
