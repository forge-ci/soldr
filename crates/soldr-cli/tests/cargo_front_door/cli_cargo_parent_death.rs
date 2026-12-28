//! Native cargo lifetime contracts: a separate cargo process group must not
//! survive a killed Soldr parent (Linux), and catchable signals must reach cargo.

use crate::common::*;
use soldr_cli::core::CommandEnvExt as _;
use soldr_platform::process::{inspect, test_child};
use std::time::{Duration, Instant};
use test_child::TestSignal;

struct Cleanup(Vec<u32>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for &pid in &self.0 {
            test_child::signal_group(pid, TestSignal::Kill);
            test_child::signal_process(pid, TestSignal::Kill);
        }
    }
}

/// The fake Cargo's shell body: record its pid, announce readiness, then
/// either exec `sleep` (for SIGKILL) or trap the catchable signal. A
/// non-ignoring run also starts a descendant that ignores TERM/INT.
fn fake_cargo_body(signal: TestSignal, ignore: bool) -> String {
    // `wait` returns as soon as a trapped signal arrives, so the handler runs
    // immediately instead of after a foreground `sleep` finishes.
    let script = if signal == TestSignal::Kill {
        // exec keeps the recorded pid and the kernel parent-death setting.
        "echo $$ > \"$CARGO_LIFETIME_PID\"; echo lifetime-ready; exec sleep 60".to_string()
    } else {
        let action = if ignore { ":" } else { "exit 0" };
        // Append (`>>`, O_APPEND) rather than truncating (`>`): records every
        // forwarded signal without risking an O_TRUNC window if a second signal
        // arrives before SIGKILL, and lets the test assert single-delivery
        // escalation (soldr#5007).
        format!("trap 'echo TERM >> \"$CARGO_LIFETIME_FORWARDED\"; {action}' TERM; trap 'echo INT >> \"$CARGO_LIFETIME_FORWARDED\"; {action}' INT; echo $$ > \"$CARGO_LIFETIME_PID\"; echo lifetime-ready; while :; do sleep 60 & wait $!; done")
    };
    if signal != TestSignal::Kill && !ignore {
        format!("sh -c 'trap \"\" TERM INT; echo $$ > \"$CARGO_LIFETIME_DESCENDANT\"; echo descendant-ready; exec sleep 60' &\n{script}")
    } else {
        script
    }
}

fn run_signal_case(signal: TestSignal, debug: bool, ignore: bool) {
    let root = unique_temp_dir("cargo-parent-death");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let pid_file = root.join("cargo.pid");
    let descendant_file = root.join("descendant.pid");
    let forwarded = root.join("forwarded");
    let (cargo, rustc, _) = install_fake_toolchain(&root.join("tools.log"));
    let script = fake_cargo_body(signal, ignore);
    write_fake_script(&cargo, &format!("#!/bin/sh\ncase \"$1\" in --version) echo 'cargo 1.0.0-test'; exit 0;; metadata) echo '{{}}'; exit 0;; esac\n{script}\n"));
    let mut command = isolated_soldr_command();
    command
        .args(["--no-cache", "cargo", "build"])
        .current_dir(&workspace)
        // ci-test keeps its stages in one group. This fixture exercises Cargo
        // in a separate group owned by the nested Soldr process.
        .env_remove_key(soldr_cli::core::EnvKey::SoldrInternalInheritProcessGroup)
        // The uncached Cargo child does not use a broker. Keep broker image
        // staging out of the fake child's readiness deadline.
        .env_key(soldr_cli::core::EnvKey::SoldrBrokerAutospawn, "0")
        .env_key(soldr_cli::core::EnvKey::SoldrTestCargoBin, &cargo)
        .env_key(soldr_cli::core::EnvKey::SoldrTestRustcBin, &rustc)
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, root.join("cache"))
        .env_key(soldr_cli::core::EnvKey::CargoTargetDir, root.join("target"))
        .env_key(soldr_cli::core::EnvKey::CargoLifetimePid, &pid_file)
        .env_key(
            soldr_cli::core::EnvKey::CargoLifetimeDescendant,
            &descendant_file,
        )
        .env_key(soldr_cli::core::EnvKey::CargoLifetimeForwarded, &forwarded)
        .env_key(
            soldr_cli::core::EnvKey::SoldrDebugTrace,
            if debug { "1" } else { "0" },
        );
    let mut child = crate::common::tracked_child::spawn_tracked(&mut command).expect("spawn soldr");
    let mut cleanup = Cleanup(vec![child.pid()]);
    assert!(
        child.wait_for_stdout("lifetime-ready", Instant::now() + Duration::from_secs(60)),
        "fake cargo did not start: {}",
        child.wait_bounded(Duration::from_secs(1)).stderr_lossy()
    );
    let cargo_pid = std::fs::read_to_string(&pid_file)
        .expect("cargo pid")
        .trim()
        .parse()
        .expect("numeric pid");
    cleanup.0.push(cargo_pid);
    if signal != TestSignal::Kill && !ignore {
        assert!(child.wait_for_stdout("descendant-ready", Instant::now() + Duration::from_secs(15)));
        cleanup.0.push(
            std::fs::read_to_string(descendant_file)
                .expect("descendant pid")
                .trim()
                .parse()
                .expect("numeric descendant pid"),
        );
    }
    test_child::signal_process(child.pid(), signal);
    let output = child.wait_bounded(Duration::from_secs(15));
    assert!(
        !output.timed_out,
        "Soldr did not exit: {}",
        output.stderr_lossy()
    );
    assert!(
        !output.status.expect("exit status").success(),
        "interruption must fail"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let survivor = cleanup.0[1..]
            .iter()
            .copied()
            .find(|pid| inspect::is_alive(*pid));
        let Some(pid) = survivor else {
            break;
        };
        assert!(
            Instant::now() < deadline,
            "PID {pid} survived {signal:?} (cargo PID {cargo_pid})"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(output.pipes_closed, "cargo retained its inherited pipes");
    cleanup.0.clear();
    if signal != TestSignal::Kill {
        let expected = if signal == TestSignal::Interrupt {
            "INT"
        } else {
            "TERM"
        };
        let raw = std::fs::read_to_string(forwarded).expect("forwarded signal");
        let delivered: Vec<&str> = raw.lines().collect();
        assert_eq!(
            delivered,
            vec![expected],
            "expected exactly one forwarded {expected} before escalation (debug={debug}, ignore={ignore}), got {raw:?}"
        );
    }
}

#[test]
fn sigkill_of_soldr_kills_cargo_in_its_separate_group() {
    if soldr_platform::host::facts::os() != soldr_platform::host::facts::HostOs::Linux {
        eprintln!("skip: parent-death signals require Linux");
        return;
    }
    std::thread::scope(|scope| {
        let handles = [false, true]
            .into_iter()
            .map(|debug| scope.spawn(move || run_signal_case(TestSignal::Kill, debug, false)))
            .collect::<Vec<_>>();
        for handle in handles {
            handle.join().expect("sigkill signal case panicked");
        }
    });
}

#[test]
fn cargo_receives_termination_and_interrupt_and_ignoring_child_is_killed() {
    if soldr_platform::host::facts::os() == soldr_platform::host::facts::HostOs::Windows {
        eprintln!("skip: POSIX signal forwarding contract");
        return;
    }
    let cases = [
        (TestSignal::Terminate, false, false),
        (TestSignal::Interrupt, false, false),
        (TestSignal::Terminate, true, false),
        (TestSignal::Interrupt, true, false),
        (TestSignal::Terminate, false, true),
        (TestSignal::Terminate, true, true),
    ];
    std::thread::scope(|scope| {
        let handles = cases
            .into_iter()
            .map(|(signal, debug, ignore)| {
                scope.spawn(move || run_signal_case(signal, debug, ignore))
            })
            .collect::<Vec<_>>();
        for handle in handles {
            handle.join().expect("signal forwarding case panicked");
        }
    });
}
