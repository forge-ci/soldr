//! Exercise the embedded host admission boundary from soldr#4451.

use super::*;
use kernal_api::rt::tokio::sync::{mpsc, Barrier, Notify};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use zccache::embedded::{
    HostAdmissionClassifier, HostAdmissionError, HostAdmissionPermit, HostCompilerRequest,
    ZccacheStartOptions,
};

struct AdmissionProbe {
    classified: mpsc::UnboundedSender<u32>,
    acquired: mpsc::UnboundedSender<u32>,
    release_exclusive: Notify,
    shared_ready: Barrier,
}

impl HostAdmissionClassifier for AdmissionProbe {
    fn requires_exclusive(
        &self,
        request: &HostCompilerRequest<'_>,
    ) -> Result<bool, HostAdmissionError> {
        let class = request.host_admission_class().expect("fixture class");
        self.classified
            .send(class)
            .expect("classification listener");
        Ok(class == 0)
    }

    fn acquire<'a>(
        &'a self,
        request: HostCompilerRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<HostAdmissionPermit, HostAdmissionError>> + Send + 'a>>
    {
        let class = request.host_admission_class().expect("fixture class");
        self.acquired.send(class).expect("admission listener");
        Box::pin(async move {
            if class == 0 {
                self.release_exclusive.notified().await;
            } else {
                self.shared_ready.wait().await;
            }
            Ok(HostAdmissionPermit::default())
        })
    }
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn resource_waiters_do_not_take_host_compiler_capacity() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("test workspace");
    let (classified_tx, mut classified) = mpsc::unbounded_channel();
    let (acquired_tx, mut acquired) = mpsc::unbounded_channel();
    let policy = Arc::new(AdmissionProbe {
        classified: classified_tx,
        acquired: acquired_tx,
        release_exclusive: Notify::new(),
        shared_ready: Barrier::new(2),
    });
    let service = ZccacheService::start_with_options_and_host_admission_classifier(
        ZccacheConfig {
            host: derive_identity(),
            cache_root: root.path().join("cache").into(),
            audit: AuditConfig {
                mode: AuditMode::Off,
                ..AuditConfig::default()
            },
            limits: ServiceLimits {
                max_parallel_compiles: Some(3),
                ..ServiceLimits::default()
            },
            runtime: RuntimeHooks::default(),
            cancellation: None,
        },
        ZccacheStartOptions::default(),
        policy.clone(),
    )
    .await
    .expect("start embedded service");

    let rustc = crate::test_support::rustc_from_env_or_path();
    let mut work = kernal_api::rt::tokio::task::JoinSet::new();
    kernal_api::rt::tokio::time::timeout(Duration::from_secs(30), async {
        for class in 0..3 {
            let name = format!("admission_fixture_{class}");
            let path = root.path().join(format!("{name}.rs"));
            std::fs::write(&path, format!("pub const VALUE: u32 = {class};"))
                .expect("write compile fixture");
            let request = ZccacheCompileRequest {
                audit: default_audit_context(),
                compiler: rustc.clone().into(),
                args: vec![
                    "--crate-name".into(),
                    name,
                    "--crate-type=lib".into(),
                    "--emit=dep-info,metadata".into(),
                    "--out-dir".into(),
                    root.path().display().to_string(),
                    path.display().to_string(),
                ],
                cwd: root.path().into(),
                env: soldr_core::core::snapshot_vars().collect(),
                stdin: Vec::new(),
            };
            let service = service.clone();
            work.spawn(async move {
                service
                    .compile_with_options(
                        request,
                        soldr_compile_options().with_host_admission_class(class),
                    )
                    .await
                    .expect("compile request")
                    .response
            });
            assert_eq!(classified.recv().await, Some(class));
            if class == 0 {
                assert_eq!(acquired.recv().await, Some(0));
            }
        }
        assert!(
            acquired.try_recv().is_err(),
            "a shared request took host capacity while the exclusive request held the gate"
        );
        policy.release_exclusive.notify_one();

        let mut shared = [
            acquired.recv().await.expect("first shared admission"),
            acquired.recv().await.expect("second shared admission"),
        ];
        shared.sort_unstable();
        assert_eq!(shared, [1, 2]);
        while let Some(result) = work.join_next().await {
            let response = result.expect("compiler task");
            // Admission applies to every local miss, even if its compiler
            // exits with a diagnostic. The join checks all children drained.
            assert!(!response.cached);
        }
    })
    .await
    .expect("compiler admissions and compiles complete");
    service
        .shutdown(ShutdownMode::Graceful)
        .await
        .expect("shutdown service");
}
