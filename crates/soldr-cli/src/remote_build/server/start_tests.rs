use super::*;
use crate::remote_build::auth::RunnerAuth;

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn remote_build_h2c_preserves_protobuf_and_artifact_encoding() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let id = "a".repeat(32);
    let output = root.path().join("sessions").join(&id).join("output");
    fs::create_dir_all(&output).unwrap();
    fs::write(output.join("attestation.json"), b"{}").unwrap();
    let contents = b"streamed artifact\n".repeat(10_000);
    fs::write(output.join("log + build.txt"), &contents).unwrap();

    let listener = kernal_api::rt::tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap();
    let client =
        soldr_fetch::fetch::RemoteBuildHttpClient::with_http2(listener.local_addr().unwrap(), true)
            .unwrap();
    let worker = kernal_api::rt::tokio::spawn(serve(
        listener,
        root.path().to_owned(),
        RunnerAuth::tunnel("test"),
        None,
        2,
    ));
    let payload = client
        .post(
            "/v1/capabilities",
            "test",
            "application/x-protobuf+zstd",
            wire::encode(&Blob::default()).unwrap(),
            wire::MAX_FRAME,
        )
        .await
        .unwrap();
    assert!(
        wire::decode::<wire::Capabilities>(&payload)
            .unwrap()
            .worktree_without_commit
    );

    let path = format!("/v1/sessions/{id}/artifact");
    for encoding in ["identity", "zstd"] {
        let response = client
            .get_with_encoding(&path, "test", &[("path", "log + build.txt")], encoding)
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.header("vary"), Some(&b"accept-encoding"[..]));
        let compressed = encoding == "zstd";
        assert_eq!(
            response.header("content-encoding"),
            compressed.then_some(&b"zstd"[..])
        );
        let data = response.into_bytes().await.unwrap();
        let decoded = if compressed {
            kernal_api::archive::streaming::zstd_decode_all(data.as_slice()).unwrap()
        } else {
            data
        };
        assert_eq!(decoded, contents);
    }
    worker.abort();
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn finished_output_survives_a_disconnected_stream() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    retention::prepare(root.path()).unwrap();
    let connection = retention::Connection::default();
    let id = "a".repeat(32);
    let archive = connection.allocate(root.path(), &id).unwrap();
    let output = archive.path().join("output");
    fs::create_dir_all(&output).unwrap();
    let (start, wait) = kernal_api::rt::tokio::sync::oneshot::channel();
    let (done, finished) = kernal_api::rt::tokio::sync::oneshot::channel();
    let session = id.clone();
    let response = control::stream_run(move |sink| async move {
        wait.await.unwrap();
        let transcript = Transcript::new(archive.path(), Some(sink), None)?;
        let result = ResultFrame {
            attestation: b"{}".to_vec(),
            ..ResultFrame::default()
        };
        let publication = publish_result(&archive, &result, &transcript, &session, None, 0).await;
        if publication.is_err() {
            archive.discard();
        }
        let _ = done.send(publication);
        Ok(())
    });
    drop(response);
    start.send(()).unwrap();
    finished.await.unwrap().unwrap();
    let retained = finished_output(root.path(), &id, &connection).unwrap();
    assert_eq!(
        fs::read(retained.path.join("attestation.json")).unwrap(),
        b"{}"
    );
    assert!(retained.path.join("stdout-stderr.jsonl").is_file());
}

#[test]
fn a_failed_session_is_distinct_from_a_pending_transcript() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let id = "a".repeat(32);
    let session = root.path().join("sessions").join(&id);
    fs::create_dir_all(&session).unwrap();
    let connection = retention::Connection::default();
    let readiness = || {
        finished_output(root.path(), &id, &connection)
            .err()
            .unwrap()
    };
    assert_eq!(readiness().kind(), io::ErrorKind::NotFound);
    fs::File::create_new(session.join("started")).unwrap();
    assert_eq!(readiness().kind(), io::ErrorKind::Other);
    retention::prepare(root.path()).unwrap();
    let _active_output = connection.allocate(root.path(), &id).unwrap();
    assert_eq!(readiness().kind(), io::ErrorKind::NotFound);
    publish_session_failure(root.path(), &id, &io::Error::other("build stopped")).unwrap();
    assert_eq!(readiness().to_string(), "build stopped");
}

#[test]
fn remote_worktree_session_acknowledges_snapshot_without_a_manifest() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    fs::create_dir_all(root.path().join("sessions")).unwrap();
    let mut request = Start {
        commit: "a".repeat(40),
        working_tree: true,
        ..Start::default()
    };
    let result = start(root.path(), request.clone(), &SessionAccess::default()).unwrap();
    let session: Session = wire::decode(&result).unwrap();
    assert!(session.working_tree_accepted);
    assert!(!session.manifest_accepted);
    request.manifest_json = Some(b"null".to_vec());
    assert!(start(root.path(), request, &SessionAccess::default()).is_err());
}

#[test]
fn remote_work_directory_requires_a_relative_worktree_path() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    fs::create_dir_all(root.path().join("sessions")).unwrap();
    let mut request = Start {
        commit: "a".repeat(40),
        working_tree: true,
        work_dir: Some("crates/cli".into()),
        ..Start::default()
    };
    assert!(start(root.path(), request.clone(), &SessionAccess::default()).is_ok());
    request.working_tree = false;
    assert!(start(root.path(), request.clone(), &SessionAccess::default()).is_err());
    request.working_tree = true;
    for path in ["../outside", "/outside", "crates/../cli"] {
        request.work_dir = Some(path.into());
        assert!(start(root.path(), request.clone(), &SessionAccess::default()).is_err());
    }
}

#[test]
fn every_session_persists_its_manifest_before_source_upload() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    fs::create_dir_all(root.path().join("sessions")).unwrap();
    let commit = "a".repeat(40);
    let populated = serde_json::json!({
        "github": {"url": "https://github.com/forge-ci/soldr"},
        "user_id": 1234,
        "parent-commit-hash": "b".repeat(40),
        "last-commit-hash": commit,
    });
    for (value, accepted) in [(serde_json::Value::Null, false), (populated, true)] {
        let response = start(
            root.path(),
            Start {
                commit: commit.clone(),
                manifest_json: accepted.then(|| serde_json::to_vec(&value).unwrap()),
                ..Start::default()
            },
            &SessionAccess::default(),
        )
        .unwrap();
        let session: Session = wire::decode(&response).unwrap();
        assert_eq!(session.manifest_accepted, accepted);
        let path = root
            .path()
            .join("sessions")
            .join(session.id)
            .join("manifest.json");
        let stored: serde_json::Value =
            serde_json::from_reader(fs::File::open(path).unwrap()).unwrap();
        assert_eq!(stored, value);
    }
}
