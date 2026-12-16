//! Broker route-acquisition deadlines and their `soldr doctor` surface.
//!
//! Split out of `broker_server.rs` (soldr#2493) to keep that file under the
//! workspace's 1,000-line production-source ceiling — this cluster has no
//! access to the broker's private connection-handling state, so it moves
//! cleanly.

use crate::core::EnvKey;
use std::time::Duration;

/// A broker that has accepted the connection but has not answered yet is busy,
/// not dead (soldr#3449): on a loaded 4-vCPU Windows runner the first reply was
/// observed at 3.4 s. A dead broker is caught earlier, by a refused or closed
/// connection, so this only bounds a hung one -- and must not be shorter than the
/// silence budget that bounds a stalled one.
const DEFAULT_FIRST_RESPONSE_MS: u64 = 10_000;
const DEFAULT_PROGRESS_SILENCE_MS: u64 = 5_000;
const CONTRIBUTOR_ROUTE_CEILING_MS: u64 = 15_000;
const FLEET_ROUTE_CEILING_MS: u64 = 120_000;
const DEFAULT_BUSY_BUDGET_MS: u64 = 1_000;

// soldr#3449: a 3.4 s first reply on a loaded runner is a busy broker, so the
// first-response budget may not undercut the stalled-broker silence budget and
// must stay inside the route ceiling.
const _: () = assert!(DEFAULT_FIRST_RESPONSE_MS >= 4_000);
const _: () = assert!(DEFAULT_FIRST_RESPONSE_MS >= DEFAULT_PROGRESS_SILENCE_MS);
const _: () = assert!(DEFAULT_FIRST_RESPONSE_MS < CONTRIBUTOR_ROUTE_CEILING_MS);

/// soldr#4902: a broker whose cgroup the kernel is throttling (`memory.high`,
/// or CFS quota exhaustion on a CPU-starved job container) cannot write its
/// first progress frame, so a silent broker under memory or CPU pressure is
/// slow, not hung. The first-response deadline is stretched to this once,
/// still inside the route ceiling.
const PRESSURE_FIRST_RESPONSE_MS: u64 = 60_000;

/// Memory PSI at or above these (`some`, `full` avg10) matches the adaptive
/// admission memory-shrink thresholds in `soldr-daemon`.
const MEMORY_PSI_SOME: f64 = 4.0;
const MEMORY_PSI_FULL: f64 = 1.0;

/// I/O PSI that explains a silent broker (soldr#4997). jw22zc3 runs with I/O
/// PSI full avg10 at 35-55 % while memory and CPU PSI sit below their
/// thresholds, so a broker blocked on a stalled disk looked merely "silent".
const IO_PSI_SOME: f64 = 20.0;
const IO_PSI_FULL: f64 = 10.0;

/// soldr#4997: a broker that has already answered (it sent progress, so its
/// connection and accept path work) and then goes quiet gets this much silence
/// in total before the client gives up, whether or not a pressure reading
/// explains it. Bounded, and never past the route ceiling.
const PROGRESS_SILENCE_GRACE_MS: u64 = 30_000;

/// CPU PSI that explains a silent broker. Lower than admission's shrink
/// threshold (30/3): this only buys a hung broker more waiting, it never
/// admits more work. A 7-CPU job container throttled in 24% of periods
/// (soldr CI-full 49145981873) is the case it exists for.
const CPU_PSI_SOME: f64 = 15.0;
const CPU_PSI_FULL: f64 = 3.0;

/// Share of CFS periods the job cgroup has been throttled for that explains a
/// silent broker: the kernel freezes every task in a throttled cgroup at once
/// (soldr#4937).
const CPU_THROTTLED_SHARE: f64 = 0.10;

type Psi = soldr_platform::host::pressure::Pressure;

/// What the client saw of its own cgroup (falling back to the host) when the
/// first-response deadline expired.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PressureReading {
    pub(crate) memory: Option<Psi>,
    pub(crate) cpu: Option<Psi>,
    pub(crate) io: Option<Psi>,
    /// Cumulative throttled share of CFS periods (`cpu.stat`), if a quota exists.
    pub(crate) cpu_throttled: Option<f64>,
}

/// Why a silent broker is considered slow rather than hung.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Cause {
    pub(crate) kind: &'static str,
    pub(crate) detail: String,
}

impl PressureReading {
    pub(crate) fn sample() -> Self {
        use soldr_platform::host::pressure::PressureSampler;
        Self {
            memory: PressureSampler::sample_memory_pressure(),
            cpu: PressureSampler::sample_cpu_pressure(),
            io: None,
            cpu_throttled: PressureSampler::sample_cpu_throttle_share(),
        }
    }

    /// Fold in the stalled share of the wait itself, `[memory, io, cpu]`,
    /// keeping the worse of it and the `avg10` reading (soldr#4997).
    pub(crate) fn with_window(mut self, window: [Psi; 3]) -> Self {
        let worst = |avg: Option<Psi>, window: Psi| Some(avg.map_or(window, |avg| avg.max(window)));
        self.memory = worst(self.memory, window[0]);
        self.io = worst(self.io, window[1]);
        self.cpu = worst(self.cpu, window[2]);
        self
    }

    /// The pressure that explains the silence: memory, then CPU PSI, then
    /// CFS quota throttling.
    fn explaining(self) -> Option<Cause> {
        let psi_detail = |psi: Psi| format!("some={:.1} full={:.1}", psi.some, psi.full);
        if let Some(psi) = self
            .memory
            .filter(|psi| psi.at_least(MEMORY_PSI_SOME, MEMORY_PSI_FULL))
        {
            return Some(Cause {
                kind: "memory",
                detail: psi_detail(psi),
            });
        }
        if let Some(psi) = self.io.filter(|psi| psi.at_least(IO_PSI_SOME, IO_PSI_FULL)) {
            return Some(Cause {
                kind: "I/O",
                detail: psi_detail(psi),
            });
        }
        if let Some(psi) = self
            .cpu
            .filter(|psi| psi.at_least(CPU_PSI_SOME, CPU_PSI_FULL))
        {
            return Some(Cause {
                kind: "CPU",
                detail: psi_detail(psi),
            });
        }
        self.cpu_throttled
            .filter(|share| *share >= CPU_THROTTLED_SHARE)
            .map(|share| Cause {
                kind: "CPU quota throttling",
                detail: format!("throttled={:.0}% of periods", share * 100.0),
            })
    }
}

/// The longer first-response budget to grant a silent broker, if memory or CPU
/// pressure explains the silence. `None` keeps the plain deadline.
pub(crate) fn pressure_first_response(
    deadlines: &BrokerDeadlines,
    reading: PressureReading,
) -> Option<(Duration, Cause)> {
    let cause = reading.explaining()?;
    let extended = Duration::from_millis(PRESSURE_FIRST_RESPONSE_MS).min(
        deadlines
            .route_ceiling
            .saturating_sub(Duration::from_millis(1)),
    );
    (extended > deadlines.first_response).then_some((extended, cause))
}

/// Cumulative PSI stall counters bracketing the current wait, so the reading
/// taken when a deadline expires covers the wait itself and not a ten-second
/// average (soldr#4997). `mark` restarts the window at each broker frame.
pub(crate) struct StallWatch {
    baseline: std::cell::Cell<
        Option<(
            soldr_platform::host::pressure::StallTotals,
            std::time::Instant,
        )>,
    >,
}

impl StallWatch {
    pub(crate) fn start() -> Self {
        let watch = Self {
            baseline: std::cell::Cell::new(None),
        };
        watch.mark();
        watch
    }

    pub(crate) fn mark(&self) {
        use soldr_platform::host::pressure::PressureSampler;
        self.baseline.set(
            PressureSampler::sample_stall_totals()
                .map(|totals| (totals, std::time::Instant::now())),
        );
    }

    pub(crate) fn reading(&self) -> PressureReading {
        use soldr_platform::host::pressure::PressureSampler;
        let reading = PressureReading::sample();
        let window = self.baseline.get().and_then(|(before, at)| {
            Some(PressureSampler::sample_stall_totals()?.share_since(before, at.elapsed()))
        });
        window.map_or(reading, |window| reading.with_window(window))
    }
}

/// The broker's view of one client's route wait (soldr#4997). The client logs
/// its deadline expiries and extensions itself, which a broker-side journal
/// never shows, so the broker names every gap between its own frames that
/// reached the client's deadlines, and the hard route ceiling.
pub(crate) struct RouteWatch {
    silence: Duration,
    grace: Duration,
    ceiling: Duration,
    last_frame: std::time::Instant,
}

impl RouteWatch {
    pub(crate) fn new(deadlines: &BrokerDeadlines) -> Self {
        Self {
            silence: deadlines.progress_silence,
            grace: progress_silence_grace(deadlines, PressureReading::default()).0,
            ceiling: deadlines.route_ceiling,
            last_frame: std::time::Instant::now(),
        }
    }

    /// Record a frame about to be written at `now`; the message to log if the
    /// gap since the previous one outlasted the client's silence budget.
    pub(crate) fn gap_note(&mut self, service: &str, now: std::time::Instant) -> Option<String> {
        let gap = now.saturating_duration_since(std::mem::replace(&mut self.last_frame, now));
        if gap < self.silence {
            return None;
        }
        let client = if gap >= self.grace {
            format!(
                "past the client's extended {}ms silence budget: it has given up",
                self.grace.as_millis()
            )
        } else {
            format!(
                "past the client's {}ms progress-silence deadline: it fails unless it extends it (once, to {}ms)",
                self.silence.as_millis(),
                self.grace.as_millis()
            )
        };
        Some(format!(
            "soldr broker: route {service} wrote no progress frame for {}ms, {client} (broker runtime or disk stalled; soldr#4997)",
            gap.as_millis()
        ))
    }

    /// Log (and return) a frame gap, with whatever pressure explains it.
    pub(crate) fn frame(&mut self, service: &str) -> Option<String> {
        let note = self.gap_note(service, std::time::Instant::now())?;
        let note = match PressureReading::sample().explaining() {
            Some(cause) => format!("{note}; {} pressure ({})", cause.kind, cause.detail),
            None => format!("{note}; no pressure reading explains it"),
        };
        eprintln!("{note}");
        Some(note)
    }

    /// The hard route ceiling expired: no client extension can outlast it.
    pub(crate) fn ceiling_expired(&self, service: &str, attempts: u32) -> String {
        let note = format!(
            "soldr broker: route {service} reached its {}ms route-acquisition ceiling after {attempts} attempts; refusing (soldr#4997)",
            self.ceiling.as_millis()
        );
        eprintln!("{note}");
        note
    }
}

/// The silence budget (total, since the broker's last frame) for a broker that
/// has already sent progress and then stalled, with the reason.
pub(crate) fn progress_silence_grace(
    deadlines: &BrokerDeadlines,
    reading: PressureReading,
) -> (Duration, Cause) {
    let cause = reading.explaining().unwrap_or(Cause {
        kind: "broker heartbeat stalled",
        detail: "no pressure reading explains it; the broker answered earlier".into(),
    });
    let grace = Duration::from_millis(PROGRESS_SILENCE_GRACE_MS).min(
        deadlines
            .route_ceiling
            .saturating_sub(Duration::from_millis(1)),
    );
    (grace, cause)
}

/// Extend a stalled broker's progress-silence deadline once and log why.
pub(crate) fn stretch_progress_silence(
    deadlines: &BrokerDeadlines,
    reading: PressureReading,
    context: &str,
) -> Option<Duration> {
    let (grace, cause) = progress_silence_grace(deadlines, reading);
    (grace > deadlines.progress_silence).then(|| {
        eprintln!(
            "soldr: broker silent for {}ms after progress under {} ({}); extending the progress-silence deadline to {}ms ({context})",
            deadlines.progress_silence.as_millis(),
            cause.kind,
            cause.detail,
            grace.as_millis()
        );
        grace
    })
}

/// Stretch a silent broker's first-response deadline under memory or CPU
/// pressure and log why (once: the caller only asks while the plain deadline
/// is in force).
pub(crate) fn stretch_first_response(
    deadlines: &BrokerDeadlines,
    reading: PressureReading,
    context: &str,
) -> Option<Duration> {
    let (extended, cause) = pressure_first_response(deadlines, reading)?;
    eprintln!(
        "soldr: broker silent for {}ms under {} ({}); extending the first-response deadline to {}ms ({context})",
        deadlines.first_response.as_millis(),
        cause.kind,
        cause.detail,
        extended.as_millis()
    );
    Some(extended)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct BrokerDeadlines {
    pub(crate) busy_budget: Duration,
    pub(crate) first_response: Duration,
    pub(crate) progress_silence: Duration,
    pub(crate) route_ceiling: Duration,
}

impl BrokerDeadlines {
    /// The built-in fleet budgets, ignoring the environment. Tests use this so a CI
    /// override such as `SOLDR_BROKER_FIRST_RESPONSE_MS` cannot change what
    /// they prove about the defaults.
    #[cfg(test)]
    pub(crate) fn defaults() -> Self {
        Self {
            busy_budget: Duration::from_millis(DEFAULT_BUSY_BUDGET_MS),
            first_response: Duration::from_millis(DEFAULT_FIRST_RESPONSE_MS),
            progress_silence: Duration::from_millis(DEFAULT_PROGRESS_SILENCE_MS),
            route_ceiling: Duration::from_millis(FLEET_ROUTE_CEILING_MS),
        }
    }

    pub(crate) fn from_env() -> Self {
        Self {
            busy_budget: env_duration(EnvKey::SoldrBrokerBusyBudgetMs, DEFAULT_BUSY_BUDGET_MS),
            first_response: env_duration(
                EnvKey::SoldrBrokerFirstResponseMs,
                DEFAULT_FIRST_RESPONSE_MS,
            ),
            progress_silence: env_duration(
                EnvKey::SoldrBrokerProgressSilenceMs,
                DEFAULT_PROGRESS_SILENCE_MS,
            ),
            route_ceiling: env_duration(
                EnvKey::SoldrRouteAcquireCeilingMs,
                configured_route_ceiling_ms(),
            ),
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct DoctorBrokerDeadline {
    pub(crate) name: &'static str,
    pub(crate) env_var: &'static str,
    pub(crate) default_ms: u64,
    pub(crate) effective_ms: u64,
    pub(crate) source: &'static str,
}

pub(crate) fn doctor_deadlines() -> Vec<DoctorBrokerDeadline> {
    let effective = BrokerDeadlines::from_env();
    [
        (
            "broker busy retry",
            EnvKey::SoldrBrokerBusyBudgetMs,
            DEFAULT_BUSY_BUDGET_MS,
            effective.busy_budget,
        ),
        (
            "broker first response",
            EnvKey::SoldrBrokerFirstResponseMs,
            DEFAULT_FIRST_RESPONSE_MS,
            effective.first_response,
        ),
        (
            "broker progress silence",
            EnvKey::SoldrBrokerProgressSilenceMs,
            DEFAULT_PROGRESS_SILENCE_MS,
            effective.progress_silence,
        ),
        (
            "broker route ceiling",
            EnvKey::SoldrRouteAcquireCeilingMs,
            configured_route_ceiling_ms(),
            effective.route_ceiling,
        ),
    ]
    .into_iter()
    .map(
        |(name, env_var, default_ms, duration)| DoctorBrokerDeadline {
            name,
            env_var: env_var.name(),
            default_ms,
            effective_ms: duration.as_millis() as u64,
            source: match env_var.var() {
                Ok(value) if value.trim().parse::<u64>().is_ok_and(|value| value > 0) => "override",
                Ok(_) => "default (override ignored: expected positive milliseconds)",
                Err(_) => "default",
            },
        },
    )
    .collect()
}

/// The tuning variable for a deadline class named by a timeout error.
pub(crate) fn deadline_env_var(class: &str) -> &'static str {
    match class {
        "route acquisition ceiling" => "SOLDR_ROUTE_ACQUIRE_CEILING_MS",
        "first-response deadline" => "SOLDR_BROKER_FIRST_RESPONSE_MS",
        _ => "SOLDR_BROKER_PROGRESS_SILENCE_MS",
    }
}

pub(crate) fn print_doctor_deadlines() {
    println!("\nbroker route deadlines:");
    for row in doctor_deadlines() {
        println!(
            "  {:<24} {:>7} ms  [{} via {}]",
            row.name, row.effective_ms, row.source, row.env_var
        );
    }
}

fn configured_route_ceiling_ms() -> u64 {
    route_ceiling_for_env(
        EnvKey::ForgeCi.var().ok().as_deref(),
        EnvKey::ForgeNodeCache.var().ok().as_deref(),
        EnvKey::SoldrForgeWorkerBuild.get_os().is_some(),
        EnvKey::SoldrRemoteGate.var().ok().as_deref(),
    )
}

fn route_ceiling_for_env(
    forge_ci: Option<&str>,
    forge_node_cache: Option<&str>,
    worker_build: bool,
    remote_gate: Option<&str>,
) -> u64 {
    route_ceiling_default_ms(
        forge_ci == Some("1")
            || forge_node_cache == Some("1")
            || worker_build
            || remote_gate == Some("1"),
    )
}

fn route_ceiling_default_ms(fleet: bool) -> u64 {
    if fleet {
        FLEET_ROUTE_CEILING_MS
    } else {
        CONTRIBUTOR_ROUTE_CEILING_MS
    }
}

fn env_duration(name: EnvKey, default_ms: u64) -> Duration {
    Duration::from_millis(
        name.var()
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(default_ms),
    )
}

pub(crate) fn handshake_timeout_reason(
    awaiting_handoff: bool,
    reached_ceiling: bool,
    awaiting_first_response: bool,
    limit: Duration,
) -> String {
    if awaiting_handoff {
        return "broker did not confirm either handoff ownership or same-connection proxy fallback"
            .into();
    }
    let class = if reached_ceiling {
        "route acquisition ceiling"
    } else if awaiting_first_response {
        "first-response deadline"
    } else {
        "progress-silence deadline"
    };
    format!(
        "broker {class} exceeded (limit {}ms; raise {} if the broker is only busy)",
        limit.as_millis(),
        deadline_env_var(class)
    )
}

pub(crate) fn handshake_context(
    request_id: u64,
    elapsed: Duration,
    last_progress: Option<&crate::broker_server::RouteProgress>,
    handoff: Option<(u64, &str, &str)>,
) -> String {
    let phase = handoff.map_or_else(
        || "phase=route-acquisition".into(),
        |(id, backend, version)| {
            format!("phase=handoff connection_id={id} backend={backend} daemon_version={version}")
        },
    );
    let progress = last_progress.map_or_else(
        || "no progress received".into(),
        |last| {
            format!(
                "stage={} attempt={} broker_elapsed_ms={} result={}",
                last.stage, last.attempt, last.elapsed_ms, last.latest_result
            )
        },
    );
    format!(
        "request_id={request_id} {phase} elapsed_ms={} last_progress=[{progress}]",
        elapsed.as_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_ceiling_defaults_to_15_seconds_for_contributors_and_120_for_fleet() {
        assert_eq!(route_ceiling_default_ms(false), 15_000);
        assert_eq!(route_ceiling_default_ms(true), 120_000);
    }

    fn psi(some: f64, full: f64) -> Psi {
        Psi { some, full }
    }

    fn memory(some: f64, full: f64) -> PressureReading {
        PressureReading {
            memory: Some(psi(some, full)),
            ..PressureReading::default()
        }
    }

    fn cpu(some: f64, full: f64) -> PressureReading {
        PressureReading {
            cpu: Some(psi(some, full)),
            ..PressureReading::default()
        }
    }

    #[test]
    fn the_broker_names_every_frame_gap_that_reached_a_client_deadline() {
        let d = BrokerDeadlines::defaults();
        let mut watch = RouteWatch::new(&d);
        let t0 = watch.last_frame;
        let at = |ms| t0 + Duration::from_millis(ms);
        assert!(watch.gap_note("svc", at(1_000)).is_none());
        assert!(watch.gap_note("svc", at(5_999)).is_none());
        let late = watch.gap_note("svc", at(11_000)).unwrap();
        assert!(late.contains("svc") && late.contains("5001ms"), "{late}");
        assert!(late.contains("progress-silence deadline"), "{late}");
        assert!(late.contains("extends it (once, to 30000ms)"), "{late}");
        let gone = watch.gap_note("svc", at(41_000)).unwrap();
        assert!(gone.contains("it has given up"), "{gone}");
        // The gap restarts at every frame.
        assert!(watch.gap_note("svc", at(42_000)).is_none());
        assert!(watch
            .ceiling_expired("svc", 3)
            .contains("120000ms route-acquisition ceiling after 3 attempts"));
    }

    fn io(some: f64, full: f64) -> PressureReading {
        PressureReading {
            io: Some(psi(some, full)),
            ..PressureReading::default()
        }
    }

    #[test]
    fn io_pressure_explains_a_silent_broker() {
        let d = BrokerDeadlines::defaults();
        for reading in [io(20.0, 0.0), io(0.0, 10.0), io(90.0, 50.0)] {
            let (extended, cause) = pressure_first_response(&d, reading).unwrap();
            assert_eq!(extended, Duration::from_secs(60));
            assert_eq!(cause.kind, "I/O");
        }
        assert!(pressure_first_response(&d, io(19.9, 9.9)).is_none());
    }

    #[test]
    fn progress_silence_grace_is_bounded_and_always_available_to_a_live_broker() {
        let d = BrokerDeadlines::defaults();
        let (grace, cause) = progress_silence_grace(&d, io(60.0, 40.0));
        assert_eq!(grace, Duration::from_secs(30));
        assert_eq!(cause.kind, "I/O");
        // No reading explains it: the broker is still alive, so still granted.
        let (grace, cause) = progress_silence_grace(&d, PressureReading::default());
        assert_eq!(grace, Duration::from_secs(30));
        assert_eq!(cause.kind, "broker heartbeat stalled");
        // Never past the route ceiling.
        let tight = BrokerDeadlines {
            route_ceiling: Duration::from_secs(8),
            ..d
        };
        assert_eq!(
            progress_silence_grace(&tight, PressureReading::default()).0,
            Duration::from_millis(7_999)
        );
    }

    #[test]
    fn windowed_stalls_catch_a_throttle_the_avg10_average_hides() {
        // avg10 says calm; the 5 s wait itself spent 40% of its time in I/O stall.
        let calm = PressureReading::default();
        let stalls = [psi(0.0, 0.0), psi(40.0, 12.0), psi(0.0, 0.0)];
        let merged = calm.with_window(stalls);
        assert_eq!(merged.explaining().unwrap().kind, "I/O");
        let brief = calm.with_window([psi(0.0, 0.0), psi(3.0, 0.0), psi(0.0, 0.0)]);
        assert!(brief.explaining().is_none());
        // The higher of the two readings wins.
        let hot = io(30.0, 0.0).with_window([psi(0.0, 0.0), psi(5.0, 0.0), psi(0.0, 0.0)]);
        assert_eq!(hot.io.unwrap().some, 30.0);
    }

    #[test]
    fn pressure_stretches_the_first_response_deadline_inside_the_ceiling() {
        let d = BrokerDeadlines::defaults();
        for (reading, kind) in [
            (memory(4.0, 0.0), "memory"),
            (memory(0.0, 1.0), "memory"),
            (memory(50.0, 20.0), "memory"),
            (cpu(15.0, 0.0), "CPU"),
            (cpu(0.0, 3.0), "CPU"),
            (cpu(80.0, 30.0), "CPU"),
        ] {
            let (extended, cause) = pressure_first_response(&d, reading).unwrap();
            assert_eq!(extended, Duration::from_secs(60));
            assert_eq!(cause.kind, kind);
            assert!(extended < d.route_ceiling);
        }
        assert!(pressure_first_response(&d, memory(3.9, 0.9)).is_none());
        assert!(pressure_first_response(&d, cpu(14.9, 2.9)).is_none());
        assert!(pressure_first_response(&d, PressureReading::default()).is_none());
        // Memory is named first when both are pressured.
        let both = PressureReading {
            memory: Some(psi(9.0, 0.0)),
            cpu: Some(psi(90.0, 9.0)),
            io: None,
            cpu_throttled: Some(0.5),
        };
        assert_eq!(pressure_first_response(&d, both).unwrap().1.kind, "memory");
        // CFS throttling alone (the CI-full 49145981873 job: 797/3372 = 24%).
        let throttled = |share| PressureReading {
            cpu_throttled: Some(share),
            ..PressureReading::default()
        };
        let (_, cause) = pressure_first_response(&d, throttled(797.0 / 3372.0)).unwrap();
        assert_eq!(cause.kind, "CPU quota throttling");
        assert_eq!(cause.detail, "throttled=24% of periods");
        assert!(pressure_first_response(&d, throttled(0.099)).is_none());
        // A lower route ceiling still bounds the stretch; an operator budget
        // already above it is left alone.
        let tight = BrokerDeadlines {
            route_ceiling: Duration::from_secs(30),
            ..d
        };
        assert_eq!(
            pressure_first_response(&tight, cpu(90.0, 0.0)).unwrap().0,
            Duration::from_millis(29_999)
        );
        let generous = BrokerDeadlines {
            first_response: Duration::from_secs(90),
            ..d
        };
        assert!(pressure_first_response(&generous, cpu(90.0, 0.0)).is_none());
    }

    #[test]
    fn every_deadline_class_names_its_tuning_variable() {
        assert_eq!(
            deadline_env_var("first-response deadline"),
            "SOLDR_BROKER_FIRST_RESPONSE_MS"
        );
        assert_eq!(
            deadline_env_var("route acquisition ceiling"),
            "SOLDR_ROUTE_ACQUIRE_CEILING_MS"
        );
        assert_eq!(
            deadline_env_var("progress-silence deadline"),
            "SOLDR_BROKER_PROGRESS_SILENCE_MS"
        );
    }

    #[test]
    fn remote_gate_env_uses_fleet_route_ceiling_default() {
        assert_eq!(
            route_ceiling_for_env(None, None, false, None),
            CONTRIBUTOR_ROUTE_CEILING_MS
        );
        assert_eq!(
            route_ceiling_for_env(None, None, false, Some("1")),
            FLEET_ROUTE_CEILING_MS
        );
        assert_eq!(
            route_ceiling_for_env(None, None, false, Some("0")),
            CONTRIBUTOR_ROUTE_CEILING_MS
        );
    }
}
