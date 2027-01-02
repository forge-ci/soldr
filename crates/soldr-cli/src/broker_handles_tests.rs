use super::*;
use crate::core::wire::proto::WireSuspectKind;

fn suspect(slot: u64, object: u64) -> WireHandleSuspect {
    WireHandleSuspect {
        kind: WireSuspectKind::ClosedSocket.into(),
        slot,
        object,
    }
}

fn daemon(generation: u64, suspects: Vec<WireHandleSuspect>) -> Observed {
    Observed {
        key: ProcessKey {
            service: Service::Daemon,
            pid: 7,
            generation,
        },
        handles: Ok(WireHandleReport {
            open: Some(40),
            soft_limit: Some(1024),
            leaked: 0,
            sees_closed_peers: true,
            suspects,
            ..Default::default()
        }),
    }
}

/// The leaked count after `looks`, one per poll.
fn leaked_after(looks: Vec<Observed>) -> usize {
    let polls = u32::try_from(looks.len()).expect("few looks") - 1;
    let poll = Duration::from_millis(20);
    let mut looks = looks.into_iter();
    let mut last = None;
    let (observed, persistent) = watch(poll * polls, poll, || {
        last = looks.next().or_else(|| last.clone());
        Ok(last.clone().into_iter().collect())
    })
    .expect("watch");
    persistent.of(observed[0].key).len()
}

#[test]
fn only_handles_that_outlive_the_grace_period_are_leaked() {
    let stuck = suspect(5, 1);
    assert_eq!(leaked_after(vec![daemon(1, vec![stuck]); 3]), 1);
    // It closed in time.
    let closing = vec![daemon(1, vec![stuck]), daemon(1, vec![])];
    assert_eq!(leaked_after(closing), 0);
    // The same number, but another socket: another build is using the daemon.
    let busy = vec![daemon(1, vec![stuck]), daemon(1, vec![suspect(5, 2)])];
    assert_eq!(leaked_after(busy), 0);
    // A new daemon with the same pid.
    let restarted = vec![daemon(1, vec![stuck]), daemon(2, vec![stuck])];
    assert_eq!(leaked_after(restarted), 0);
}

#[test]
fn a_process_that_cannot_be_checked_is_never_reported_clean() {
    let clean = daemon(1, Vec::new());
    let mut old = clean.clone();
    old.handles = reported(None);
    let mut blind = clean.clone();
    if let Ok(handles) = &mut blind.handles {
        handles.sees_closed_peers = false;
    }
    assert_eq!(exit_code(&[row(&clean, 0)]), 0);
    assert_eq!(
        exit_code(&[row(&clean, 0), row(&old, 0)]),
        UNCHECKED_EXIT_CODE
    );
    assert_eq!(exit_code(&[row(&blind, 0)]), UNCHECKED_EXIT_CODE);
    assert_eq!(
        exit_code(&[row(&old, 0), row(&clean, 2)]),
        HANDLE_LEAK_EXIT_CODE
    );
}

#[test]
fn broker_status_keeps_its_fields_and_gains_the_handles() {
    let reply = |body: &str| {
        AdminReply {
            body: body.to_owned(),
            ..Default::default()
        }
        .encode_to_vec()
    };
    let body = |payload: Vec<u8>| AdminReply::decode(payload.as_slice()).expect("reply").body;

    let json =
        body(extend_status_reply(&reply(r#"{"broker_pid":7}"#), true, &report()).expect("json"));
    let snapshot =
        crate::broker_cmd::BrokerAdminSnapshot::from_json_str(&json).expect("parse the snapshot");
    assert_eq!(snapshot.broker_pid, Some(7));
    assert!(snapshot.handles.expect("handles").open.expect("open") > 0);

    let text = body(extend_status_reply(&reply("broker_pid: 7"), false, &report()).expect("text"));
    assert!(text.starts_with("broker_pid: 7\nhandles: "), "{text}");
}

#[test]
fn a_broker_that_predates_the_report_is_unknown() {
    let snapshot = crate::broker_cmd::BrokerAdminSnapshot::from_json_str(r#"{"broker_pid":7}"#)
        .expect("parse the snapshot");
    assert_eq!(snapshot.handles, None);
    assert!(status_text(None).contains("unknown"));
}

/// Both `status` commands show the verdict of the process itself, unchanged.
#[test]
fn status_shows_the_process_verdict_as_text_and_json() {
    let handles = WireHandleReport {
        resources_text: Some("resources: LEAKING - 218 sockets".to_owned()),
        resources_json: Some(r#"{"verdict":"leaking"}"#.to_owned()),
        ..Default::default()
    };
    assert_eq!(
        status_text(Some(&handles)),
        "resources: LEAKING - 218 sockets"
    );
    assert_eq!(resources_json(Some(&handles))["verdict"], "leaking");
    assert!(resources_json(None).is_null());
}
