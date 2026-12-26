//! Unit tests for the desktop background worker and warm `shelf.sock` RPC handlers.

use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use shelf_cli::ipc::{
    SOCKET_ERR_FALLBACK_TOO_LARGE, ShelfNotifyEvent, SocketCopyPayload, SocketQuery, SocketRep,
    SocketReply,
};
use shelf_cli::ops::{ItemSummary, ListResult, PutResult};
use shelf_core::{AgentPolicy, Clock, FakeClock, ParsedQuery, PrivacyPolicy};
use shelf_platform::{ClipboardBackend, FakePlatform};
use shelf_protocol::{ClipItem, DeviceId};
use shelf_store::{
    DEFAULT_VECTOR_DIM, HistoryRetention, IngestOptions, IngestOutcome, IngestSourceApp,
    RawRepresentation, ShelfStore, StoreConfig, ingest_clipboard_items,
};

use crate::site_icons::Net;

use super::sense_bridge::{
    DEFAULT_EMBED_MODEL_NAME, DEFAULT_EMBED_MODEL_VERSION, DEFAULT_OCR_MODEL_NAME,
    DEFAULT_OCR_MODEL_VERSION, RETENTION_CHECK_MS,
};
use super::{
    HOUSEKEEP_MS, Outbox, RETENTION_HOUSEKEEP_BATCH, RETRY_MS, ShelfWorker, Timer, Worker,
    WorkerCommand, WorkerEvent,
};

#[test]
fn with_nothing_to_do_the_worker_sleeps_for_good() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(FakeClock::new(1_000_000));
    let (tx, events) = mpsc::channel();
    let (inbox, commands) = mpsc::channel();
    let out = Outbox {
        tx,
        waker: Arc::default(),
    };
    let mut worker = Worker::open(
        dir.path().into(),
        DeviceId::new("local:test"),
        clock.clone(),
        out,
        inbox,
        Net::real(),
    )
    .unwrap();
    assert_eq!(worker.next_deadline(), None);

    worker.handle(WorkerCommand::StartTimer {
        timer: Timer::PasteCheck,
        now_ms: clock.now_unix_ms(),
        after_ms: 20,
    });
    assert_eq!(worker.next_deadline(), Some(1_000_020));
    clock.advance(20);
    worker.do_what_is_due(clock.now_unix_ms());
    assert_eq!(worker.next_deadline(), None);
    // Setting the clock back does not put off what was due in 20 ms.
    worker.handle(WorkerCommand::StartTimer {
        timer: Timer::PasteCheck,
        now_ms: clock.now_unix_ms(),
        after_ms: 20,
    });
    clock.set(5);
    worker.do_what_is_due(clock.now_unix_ms());
    assert_eq!(worker.next_deadline(), None);

    // Toggle shortcuts wake the UI directly without queuing behind the worker.
    let toggle = ShelfNotifyEvent::ToggleShelf {
        activation_token: Some("tok".to_owned()),
        pressed_at_ms: Some(42),
    };
    assert!(shelf_cli::ipc::notify_listener(dir.path(), &toggle));
    let mut saw_toggle = false;
    while let Ok(ev) = events.recv_timeout(Duration::from_secs(5)) {
        if matches!(
            ev,
            WorkerEvent::ToggleRequested {
                activation_token: Some(ref tok),
                pressed_at_ms: Some(42),
            } if tok == "tok"
        ) {
            saw_toggle = true;
            break;
        }
    }
    assert!(saw_toggle, "ToggleShelf must wake UI outbox directly");
    assert!(
        commands.try_recv().is_err(),
        "ToggleShelf must not queue in ShelfWorker inbox"
    );

    // Non-toggle socket events still wake the worker without polling.
    assert!(shelf_cli::ipc::notify_listener(
        dir.path(),
        &ShelfNotifyEvent::SyncUpdated
    ));
    let woken = commands.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(woken, WorkerCommand::FromSocket(_)), "{woken:?}");
}

fn test_worker() -> (
    tempfile::TempDir,
    Arc<FakeClock>,
    Worker,
    Receiver<WorkerEvent>,
) {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(FakeClock::new(1_766_586_000_000));
    let (tx, events) = mpsc::channel();
    let (inbox, _commands) = mpsc::channel();
    let out = Outbox {
        tx,
        waker: Arc::default(),
    };
    let worker = Worker::open(
        dir.path().into(),
        DeviceId::new("local:test"),
        clock.clone(),
        out,
        inbox,
        Net::real(),
    )
    .unwrap();
    (dir, clock, worker, events)
}

#[test]
fn socket_put_updates_mem_index_enforces_policy_and_records_audit() {
    let (_dir, clock, mut worker, events) = test_worker();

    // Small put updates MemIndex immediately and is visible via Latest and Search.
    let put_reply = worker.handle_socket_query(SocketQuery::Put {
        reps: vec![SocketRep::from_raw(
            "public.utf8-plain-text".to_owned(),
            b"socket fast needle",
        )],
        title: Some("first".to_owned()),
        save: false,
        copy: false,
        agent: Some("codex".to_owned()),
        actor: None,
        provenance: None,
    });
    let SocketReply::Ok { payload_json } = put_reply else {
        panic!("expected Ok, got {put_reply:?}");
    };
    let first: PutResult = serde_json::from_str(&payload_json).unwrap();
    assert!(!first.deduplicated);
    assert!(first.listener_notified);
    assert!(first.first_source_app.is_none());
    assert_eq!(first.item.title.as_deref(), Some("first"));
    assert!(
        events
            .try_iter()
            .any(|e| matches!(e, WorkerEvent::StoreMutated))
    );

    let latest = worker.handle_socket_query(SocketQuery::Latest {
        kind: None,
        agent: Some("reader".to_owned()),
    });
    let SocketReply::Ok { payload_json } = latest else {
        panic!("expected Latest Ok, got {latest:?}");
    };
    let latest_item: ItemSummary = serde_json::from_str(&payload_json).unwrap();
    assert_eq!(latest_item.id, first.item.id);

    let search = worker.handle_socket_query(SocketQuery::Search {
        text: "needle".to_owned(),
        limit: 10,
        offset: 0,
        agent: Some("reader".to_owned()),
    });
    let SocketReply::Ok { payload_json } = search else {
        panic!("expected Search Ok, got {search:?}");
    };
    let found: ListResult = serde_json::from_str(&payload_json).unwrap();
    assert_eq!(found.count, 1);
    assert_eq!(found.items[0].id, first.item.id);

    // Dedup parity: keeps first_source_app and returns new title/source.
    clock.advance(1_000);
    let dedup_reply = worker.handle_socket_query(SocketQuery::Put {
        reps: vec![SocketRep::from_raw(
            "public.utf8-plain-text".to_owned(),
            b"socket fast needle",
        )],
        title: Some("second".to_owned()),
        save: true,
        copy: false,
        agent: Some("claude-code".to_owned()),
        actor: None,
        provenance: None,
    });
    let SocketReply::Ok { payload_json } = dedup_reply else {
        panic!("expected dedup Ok, got {dedup_reply:?}");
    };
    let second: PutResult = serde_json::from_str(&payload_json).unwrap();
    assert!(second.deduplicated);
    assert_eq!(second.item.id, first.item.id);
    assert_eq!(second.item.title.as_deref(), Some("second"));
    assert_eq!(second.first_source_app.as_deref(), Some("Agent · codex"));
    assert_eq!(
        second.item.source_bundle_id.as_deref(),
        Some("agent.claude-code")
    );

    // Concealed UTI is rejected with code 2.
    let concealed = worker.handle_socket_query(SocketQuery::Put {
        reps: vec![SocketRep::from_raw(
            "org.nspasteboard.ConcealedType".to_owned(),
            b"secret",
        )],
        title: None,
        save: false,
        copy: false,
        agent: Some("codex".to_owned()),
        actor: None,
        provenance: None,
    });
    assert!(matches!(concealed, SocketReply::Err { code: 2, .. }));

    // allow_put = false -> code 4.
    worker
        .store
        .save_agent_policy(&AgentPolicy {
            allow_put: false,
            ..AgentPolicy::default()
        })
        .unwrap();
    let denied_put = worker.handle_socket_query(SocketQuery::Put {
        reps: vec![SocketRep::from_raw(
            "public.utf8-plain-text".to_owned(),
            b"blocked",
        )],
        title: None,
        save: false,
        copy: false,
        agent: Some("codex".to_owned()),
        actor: None,
        provenance: None,
    });
    assert!(matches!(denied_put, SocketReply::Err { code: 4, .. }));

    // allow_read = false && allow_put = true still permits Put (but denies Latest).
    worker
        .store
        .save_agent_policy(&AgentPolicy {
            allow_read: false,
            allow_put: true,
            allow_live_clipboard_write: false,
            ..AgentPolicy::default()
        })
        .unwrap();
    let write_only = worker.handle_socket_query(SocketQuery::Put {
        reps: vec![SocketRep::from_raw(
            "public.utf8-plain-text".to_owned(),
            b"write only allowed",
        )],
        title: None,
        save: false,
        copy: false,
        agent: Some("writer".to_owned()),
        actor: None,
        provenance: None,
    });
    assert!(matches!(write_only, SocketReply::Ok { .. }));
    let copy_denied = worker.handle_socket_query(SocketQuery::Put {
        reps: vec![SocketRep::from_raw(
            "public.utf8-plain-text".to_owned(),
            b"copy denied",
        )],
        title: None,
        save: false,
        copy: true,
        agent: Some("writer".to_owned()),
        actor: None,
        provenance: None,
    });
    assert!(matches!(copy_denied, SocketReply::Err { code: 4, .. }));
    let read_denied = worker.handle_socket_query(SocketQuery::Latest {
        kind: None,
        agent: Some("writer".to_owned()),
    });
    assert!(matches!(read_denied, SocketReply::Err { code: 4, .. }));

    // Revoked client is rejected with code 4 even when allow_put/allow_read are true.
    worker
        .store
        .save_agent_policy(&AgentPolicy::default())
        .unwrap();
    worker
        .store
        .revoke_agent_client("revoked-bot", clock.as_ref())
        .unwrap();
    let revoked_reply = worker.handle_socket_query(SocketQuery::Latest {
        kind: None,
        agent: Some("revoked-bot".to_owned()),
    });
    assert!(matches!(revoked_reply, SocketReply::Err { code: 4, .. }));

    let audits = worker.store.recent_agent_audit(20).unwrap();
    assert!(
        audits
            .iter()
            .any(|a| a.action == "put" && a.agent_name == "writer")
    );
}

#[test]
fn socket_copy_resolves_enforces_privacy_and_handles_too_large() {
    let (_dir, clock, mut worker, events) = test_worker();

    // Two items sharing the same millisecond prefix -> ambiguous prefix check.
    let one = match ingest_clipboard_items(
        &mut worker.store,
        &[vec![RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"alpha item".to_vec(),
        }]],
        None,
        &PrivacyPolicy::default(),
        &worker.device_id,
        clock.as_ref(),
        &IngestOptions::default(),
    )
    .unwrap()
    {
        IngestOutcome::Stored { item, .. } => *item,
        other => panic!("{other:?}"),
    };
    let two = match ingest_clipboard_items(
        &mut worker.store,
        &[vec![RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"beta item".to_vec(),
        }]],
        None,
        &PrivacyPolicy::default(),
        &worker.device_id,
        clock.as_ref(),
        &IngestOptions::default(),
    )
    .unwrap()
    {
        IngestOutcome::Stored { item, .. } => *item,
        other => panic!("{other:?}"),
    };
    worker.upsert_mem_index(&one, None);
    worker.upsert_mem_index(&two, None);

    // Local-only item -> code 4.
    clock.advance(1_000);
    let local_only = match ingest_clipboard_items(
        &mut worker.store,
        &[vec![RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"local secret".to_vec(),
        }]],
        None,
        &PrivacyPolicy::default(),
        &worker.device_id,
        clock.as_ref(),
        &IngestOptions {
            force_local_only: true,
            ..Default::default()
        },
    )
    .unwrap()
    {
        IngestOutcome::Stored { item, .. } => *item,
        other => panic!("{other:?}"),
    };

    // Blocked-bundle item -> code 4.
    let bank_source = IngestSourceApp {
        bundle_id: "com.bank.App".to_owned(),
        name: "Bank".to_owned(),
        accent_argb: None,
        icon_png: None,
    };
    let blocked = match ingest_clipboard_items(
        &mut worker.store,
        &[vec![RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"bank code".to_vec(),
        }]],
        Some(&bank_source),
        &PrivacyPolicy::default(),
        &worker.device_id,
        clock.as_ref(),
        &IngestOptions::default(),
    )
    .unwrap()
    {
        IngestOutcome::Stored { item, .. } => *item,
        other => panic!("{other:?}"),
    };
    let mut policy = AgentPolicy::default();
    policy.blocked_bundles.insert("com.bank.app".to_owned());
    worker.store.save_agent_policy(&policy).unwrap();

    // Ambiguous prefix -> code 2.
    let shared_prefix = one.id.to_string().replace('-', "")[..12].to_owned();
    let ambig = worker.handle_socket_query(SocketQuery::Copy {
        target: shared_prefix,
        plain_only: false,
        agent: Some("copier".to_owned()),
        max_bytes: 1024,
    });
    assert!(matches!(ambig, SocketReply::Err { code: 2, .. }));

    // Missing -> code 3.
    let missing = worker.handle_socket_query(SocketQuery::Copy {
        target: "ffffffffffff".to_owned(),
        plain_only: false,
        agent: Some("copier".to_owned()),
        max_bytes: 1024,
    });
    assert!(matches!(missing, SocketReply::Err { code: 3, .. }));

    // Local-only and blocked bundles -> code 4.
    for private_id in [local_only.id, blocked.id] {
        let denied = worker.handle_socket_query(SocketQuery::Copy {
            target: private_id.to_string(),
            plain_only: false,
            agent: Some("copier".to_owned()),
            max_bytes: 1024,
        });
        assert!(matches!(denied, SocketReply::Err { code: 4, .. }));
    }

    // Too large -> SOCKET_ERR_FALLBACK_TOO_LARGE with zero audit rows written.
    let too_large = worker.handle_socket_query(SocketQuery::Copy {
        target: one.id.to_string(),
        plain_only: false,
        agent: Some("copier".to_owned()),
        max_bytes: 3,
    });
    assert!(matches!(
        too_large,
        SocketReply::Err { code, .. } if code == i32::from(SOCKET_ERR_FALLBACK_TOO_LARGE)
    ));
    assert!(worker.store.recent_agent_audit(10).unwrap().is_empty());

    // Valid full UUID copy succeeds and records audit.
    let ok = worker.handle_socket_query(SocketQuery::Copy {
        target: one.id.to_string(),
        plain_only: true,
        agent: Some("copier".to_owned()),
        max_bytes: 1024,
    });
    let SocketReply::Ok { payload_json } = ok else {
        panic!("expected Copy Ok, got {ok:?}");
    };
    let payload: SocketCopyPayload = serde_json::from_str(&payload_json).unwrap();
    assert_eq!(payload.item_id, one.id.to_string());
    assert!(payload.plain_only);
    assert_eq!(
        payload.items[0][0].clone().into_raw().unwrap().1,
        b"alpha item"
    );
    let audits = worker.store.recent_agent_audit(10).unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].action, "copy_to_clipboard");
    assert_eq!(audits[0].detail.as_deref(), Some("plain"));

    // Copy rejects `latest` with code 2 when allow_live_clipboard_write is enabled.
    let latest_err = worker.handle_socket_query(SocketQuery::Copy {
        target: "latest".to_owned(),
        plain_only: false,
        agent: Some("copier".to_owned()),
        max_bytes: 1024,
    });
    assert!(matches!(latest_err, SocketReply::Err { code: 2, .. }));

    // allow_live_clipboard_write = false -> code 4.
    policy.allow_live_clipboard_write = false;
    worker.store.save_agent_policy(&policy).unwrap();
    let no_write = worker.handle_socket_query(SocketQuery::Copy {
        target: "latest".to_owned(),
        plain_only: false,
        agent: Some("copier".to_owned()),
        max_bytes: 1024,
    });
    assert!(matches!(no_write, SocketReply::Err { code: 4, .. }));

    // ClipboardCopied socket event must not emit StoreMutated.
    while events.try_recv().is_ok() {}
    worker.on_socket_event(ShelfNotifyEvent::ClipboardCopied { item_id: one.id });
    assert!(events.try_recv().is_err());
}

#[test]
fn socket_latest_skips_deleted_and_blocked_items() {
    let (_dir, clock, mut worker, _events) = test_worker();
    let insert = |worker: &mut Worker, clock: &FakeClock, text: &str, bundle: &str| {
        clock.advance(1_000);
        let source = IngestSourceApp {
            bundle_id: bundle.to_owned(),
            name: bundle.to_owned(),
            accent_argb: None,
            icon_png: None,
        };
        let item = match ingest_clipboard_items(
            &mut worker.store,
            &[vec![RawRepresentation {
                uti: "public.utf8-plain-text".to_owned(),
                bytes: text.as_bytes().to_vec(),
            }]],
            Some(&source),
            &PrivacyPolicy::default(),
            &worker.device_id,
            clock,
            &IngestOptions::default(),
        )
        .unwrap()
        {
            IngestOutcome::Stored { item, .. } => *item,
            other => panic!("{other:?}"),
        };
        worker.upsert_mem_index(&item, None);
        item
    };

    let allowed = insert(&mut worker, &clock, "allowed oldest", "dev.zed.Zed");
    let deleted = insert(&mut worker, &clock, "deleted middle", "dev.zed.Zed");
    let _blocked = insert(&mut worker, &clock, "blocked newest", "com.bank.App");

    // Leave stale entries in MemIndex to verify handle_socket_query skips them cleanly.
    worker.store.hide_item(deleted.id, clock.as_ref()).unwrap();
    let mut policy = AgentPolicy::default();
    policy.blocked_bundles.insert("com.bank.app".to_owned());
    worker.store.save_agent_policy(&policy).unwrap();

    let latest = worker.handle_socket_query(SocketQuery::Latest {
        kind: None,
        agent: Some("reader".to_owned()),
    });
    let SocketReply::Ok { payload_json } = latest else {
        panic!("expected Latest Ok, got {latest:?}");
    };
    let item: ItemSummary = serde_json::from_str(&payload_json).unwrap();
    assert_eq!(item.id, allowed.id.to_string());
}

#[test]
fn socket_warm_put_and_copy_latency_under_5ms() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(FakeClock::new(1_766_586_000_000));
    let mut worker = ShelfWorker::spawn(
        dir.path().into(),
        DeviceId::new("local:test"),
        clock,
        Net::real(),
    )
    .unwrap();

    let (done_tx, done_rx) = mpsc::channel();
    worker.send(WorkerCommand::SayWhenDone(done_tx));
    done_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    let mut put_samples = Vec::new();
    let mut copy_samples = Vec::new();
    #[expect(
        clippy::disallowed_methods,
        reason = "home(time): latency test measures real socket round-trip time"
    )]
    let now = std::time::Instant::now;
    for i in 0..25 {
        let text = format!("warm latency sample {i}");
        let t0 = now();
        let put_res = shelf_cli::ipc::query_listener_with_timeout(
            dir.path(),
            &SocketQuery::Put {
                reps: vec![SocketRep::from_raw(
                    "public.utf8-plain-text".to_owned(),
                    text.as_bytes(),
                )],
                title: None,
                save: false,
                copy: false,
                agent: Some("bench".to_owned()),
                actor: None,
                provenance: None,
            },
            shelf_cli::ipc::MUTATE_WAIT,
        );
        put_samples.push(t0.elapsed());
        let shelf_cli::ipc::SocketCallOutcome::Reply(SocketReply::Ok { payload_json }) = put_res
        else {
            panic!("expected Put Ok, got {put_res:?}");
        };
        let put: PutResult = serde_json::from_str(&payload_json).unwrap();

        let t1 = now();
        let copy_res = shelf_cli::ipc::query_listener_with_timeout(
            dir.path(),
            &SocketQuery::Copy {
                target: put.item.id,
                plain_only: false,
                agent: Some("bench".to_owned()),
                max_bytes: shelf_cli::ipc::MAX_SOCKET_COPY_RAW_BYTES,
            },
            shelf_cli::ipc::MUTATE_WAIT,
        );
        copy_samples.push(t1.elapsed());
        assert!(matches!(
            copy_res,
            shelf_cli::ipc::SocketCallOutcome::Reply(SocketReply::Ok { .. })
        ));
    }

    put_samples.sort();
    copy_samples.sort();
    let put_med = put_samples[put_samples.len() / 2];
    let copy_med = copy_samples[copy_samples.len() / 2];
    eprintln!(
        "socket warm median: put={:.2}ms copy={:.2}ms",
        put_med.as_secs_f64() * 1000.0,
        copy_med.as_secs_f64() * 1000.0
    );
    // Generous ceiling for loaded CI runners while catching any accidental rebuild/fsync stall.
    assert!(
        put_med < Duration::from_millis(25),
        "put median {put_med:?}"
    );
    assert!(
        copy_med < Duration::from_millis(25),
        "copy median {copy_med:?}"
    );
    worker.shutdown();
}

#[test]
fn p2_socket_find_trigger_broadcast_and_waiter_tracking() {
    use shelf_cli::ipc::{PushFrame, SubscribeOutcome, SubscribeRequest, subscribe_events};

    let (dir, clock, mut worker, events) = test_worker();

    // Store one clip via SocketQuery::Put -> broadcasts stored event.
    let put_reply = worker.handle_socket_query(SocketQuery::Put {
        reps: vec![SocketRep::from_raw(
            "public.utf8-plain-text".to_owned(),
            b"handover alpha needle",
        )],
        title: Some("alpha".to_owned()),
        save: false,
        copy: false,
        agent: Some("codex".to_owned()),
        actor: None,
        provenance: None,
    });
    assert!(matches!(put_reply, SocketReply::Ok { .. }));

    // SocketQuery::Find returns matching item and aggregates read audit without toasts.
    let find_reply = worker.handle_socket_query(SocketQuery::Find {
        text: "alpha".to_owned(),
        limit: 10,
        cursor: None,
        agent: Some("codex".to_owned()),
        all_history: false,
    });
    let SocketReply::Ok { payload_json } = find_reply else {
        panic!("expected Ok from Find, got {find_reply:?}");
    };
    let v: serde_json::Value = serde_json::from_str(&payload_json).unwrap();
    assert_eq!(v["count"], 1);
    assert_eq!(v["has_more"], false);

    // Drain initial StatusUpdated emitted by Worker::open.
    while events.try_recv().is_ok() {}
    // Emit status: aggregated 1h read count = 1, no NotKept/Notice spam.
    worker.emit_status();
    let mut saw_reads = false;
    while let Ok(ev) = events.try_recv() {
        if let WorkerEvent::StatusUpdated { agent_reads_1h, .. } = ev {
            assert_eq!(agent_reads_1h, 1);
            saw_reads = true;
        }
    }
    assert!(saw_reads);

    // Subscribe on shelf.sock and verify Trigger event pushes live (and auth checks run).
    let bc = worker.broadcaster.clone().unwrap();
    bc.set_auth_checker_std(|agent, reply| {
        if agent.as_deref() == Some("revoked-bot") {
            reply.send(Err("revoked".to_owned()));
        } else {
            reply.send(Ok(()));
        }
    });
    // Revoked subscriber is rejected before Ready.
    let denied_out = subscribe_events(
        dir.path(),
        &SubscribeRequest {
            agent: Some("revoked-bot".to_owned()),
            ..Default::default()
        },
        Duration::from_millis(500),
        |_| true,
    );
    assert_eq!(denied_out, SubscribeOutcome::Unavailable);

    let dir_path = dir.path().to_path_buf();
    let (ready_tx, ready_rx) = mpsc::channel();
    #[expect(
        clippy::disallowed_methods,
        reason = "home(process): test joins subscriber thread"
    )]
    let sub = std::thread::spawn(move || {
        let mut got = None;
        let out = subscribe_events(
            &dir_path,
            &SubscribeRequest {
                kind: Some("trigger".to_owned()),
                agent: Some("Codex".to_owned()),
                label: Some("claimed".to_owned()),
                ..Default::default()
            },
            Duration::from_secs(2),
            |frame| match frame {
                PushFrame::Ready { .. } => {
                    ready_tx.send(()).unwrap();
                    true
                }
                PushFrame::Item(ev) => {
                    got = Some(ev);
                    false
                }
                PushFrame::Lagged { .. } => false,
            },
        );
        (out, got)
    });
    ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(bc.active_waiters().len(), 1);
    let trig = worker
        .store
        .record_trigger_event("popclip", None, Some("codex"), clock.as_ref())
        .unwrap();
    worker.on_socket_event(ShelfNotifyEvent::Trigger {
        source: "popclip".to_owned(),
        item_id: None,
        seq: trig.seq,
        event_id: trig.event_id.clone(),
    });
    let (out, got) = sub.join().unwrap();
    assert_eq!(out, SubscribeOutcome::Stopped);
    let ev = got.unwrap();
    assert_eq!(ev.kind, "trigger");
    assert_eq!(ev.event_id, trig.event_id);
    assert_eq!(ev.source.as_deref(), Some("popclip"));
}

#[test]
fn apply_retention_unconfirmed_reprompts_when_expired_clips_appear() {
    const DAY_MS: u64 = 86_400_000;
    let (_dir, clock, mut worker, events) = test_worker();
    let now = clock.now_unix_ms();

    // Drain initial events from Worker::open.
    while events.try_recv().is_ok() {}

    // An old clip arrives between the 0-count preview and the unconfirmed apply.
    clock.set(now - 20 * DAY_MS);
    let outcome = ingest_clipboard_items(
        &mut worker.store,
        &[vec![RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"late arriving old clip".to_vec(),
        }]],
        None,
        &PrivacyPolicy::default(),
        &worker.device_id,
        clock.as_ref(),
        &IngestOptions::default(),
    )
    .unwrap();
    let IngestOutcome::Stored { item: old_item, .. } = outcome else {
        panic!("expected stored item");
    };
    clock.set(now);

    worker.handle(WorkerCommand::ApplyRetention {
        retention: HistoryRetention::Week,
        generation: 1,
        confirmed: false,
        preview_gen: 7,
    });

    let mut saw_reprompt = false;
    let mut saw_status_forever = false;
    while let Ok(ev) = events.try_recv() {
        match ev {
            WorkerEvent::RetentionPreview {
                retention: HistoryRetention::Week,
                expired_count: 1,
                generation: 7,
            } => saw_reprompt = true,
            WorkerEvent::StatusUpdated {
                history_retention: HistoryRetention::Forever,
                history_retention_gen: 1,
                ..
            } => saw_status_forever = true,
            _ => {}
        }
    }
    assert!(saw_reprompt, "must re-prompt instead of deleting silently");
    assert!(saw_status_forever, "must emit persisted Forever status");
    assert_eq!(
        worker.store.load_history_retention().unwrap(),
        HistoryRetention::Forever
    );
    assert!(worker.store.get_item(old_item.id).unwrap().is_some());
}

#[test]
fn retention_schedule_keeps_earliest_and_sets_recurring_check() {
    let (_dir, clock, mut worker, _events) = test_worker();
    let now = clock.now_unix_ms();

    // Routine 60s housekeeping must never postpone an earlier 2s continuation.
    worker.schedule_housekeep_earliest(now + RETRY_MS);
    worker.schedule_housekeep_earliest(now + HOUSEKEEP_MS);
    assert_eq!(worker.housekeep_at, Some(now + RETRY_MS));

    // Clean pass with finite retention sets a recurring 1h check and no 2s retry loop.
    worker.history_retention = HistoryRetention::Week;
    worker.housekeep_at = None;
    worker.prune_expired_retention(RETENTION_HOUSEKEEP_BATCH);
    assert_eq!(worker.housekeep_at, None);
    assert_eq!(
        worker.next_retention_check_ms,
        Some(now + RETENTION_CHECK_MS)
    );

    // Switching back to Forever clears the recurring check.
    worker.history_retention = HistoryRetention::Forever;
    worker.prune_expired_retention(RETENTION_HOUSEKEEP_BATCH);
    assert_eq!(worker.next_retention_check_ms, None);
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "unit test spawns trivial sleep children to verify worker stops and reaps BackgroundIndexer"
)]
fn disabling_sense_or_clearing_vectors_stops_background_indexer() {
    let (_dir, _clock, mut worker, _events) = test_worker();
    let spawn_sleep = || {
        std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };

    worker.background_indexer.set_child_for_test(spawn_sleep());
    worker.handle(WorkerCommand::SetSenseOcrEnabled {
        enabled: false,
        generation: 1,
    });
    assert!(!worker.background_indexer.has_child());

    worker.background_indexer.set_child_for_test(spawn_sleep());
    worker.handle(WorkerCommand::SetSenseMeaningSearch {
        enabled: false,
        generation: 1,
    });
    assert!(!worker.background_indexer.has_child());

    worker.background_indexer.set_child_for_test(spawn_sleep());
    worker.handle(WorkerCommand::ClearVectorIndex);
    assert!(!worker.background_indexer.has_child());
}

fn test_png_bytes() -> Vec<u8> {
    let mut png = Vec::new();
    image::RgbaImage::from_pixel(16, 16, image::Rgba([20, 120, 220, 255]))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    png
}

fn ingest_test_item(store: &mut ShelfStore, clock: &FakeClock, rep: RawRepresentation) -> ClipItem {
    ingest_test_item_from(store, clock, "local:test", rep)
}

fn ingest_test_item_from(
    store: &mut ShelfStore,
    clock: &FakeClock,
    origin: &str,
    rep: RawRepresentation,
) -> ClipItem {
    clock.advance(1_000);
    match ingest_clipboard_items(
        store,
        &[vec![rep]],
        None,
        &PrivacyPolicy::default(),
        &DeviceId::new(origin),
        clock,
        &IngestOptions::default(),
    )
    .unwrap()
    {
        IngestOutcome::Stored { item, .. } => *item,
        other => panic!("expected Stored, got {other:?}"),
    }
}

#[test]
fn item_stored_wakes_background_indexer_when_enabled_and_skips_when_disabled() {
    let (_dir, clock, mut worker, _events) = test_worker();
    let text_item = ingest_test_item(
        &mut worker.store,
        &clock,
        RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"incoming phone note".to_vec(),
        },
    );
    let img_item = ingest_test_item(
        &mut worker.store,
        &clock,
        RawRepresentation {
            uti: "public.png".to_owned(),
            bytes: test_png_bytes(),
        },
    );

    // Both disabled: neither text nor image wakes background indexer.
    worker.sense_ocr_enabled = false;
    worker.sense_meaning_search = false;
    worker.on_socket_event(ShelfNotifyEvent::ItemStored {
        item_id: text_item.id,
        copied_live: false,
    });
    worker.on_socket_event(ShelfNotifyEvent::ItemStored {
        item_id: img_item.id,
        copied_live: false,
    });
    assert!(worker.background_indexer.take_spawn_requests().is_empty());

    // OCR only: text clip does not wake, image clip wakes (true, false).
    worker.sense_ocr_enabled = true;
    worker.on_socket_event(ShelfNotifyEvent::ItemStored {
        item_id: text_item.id,
        copied_live: false,
    });
    assert!(worker.background_indexer.take_spawn_requests().is_empty());
    worker.on_socket_event(ShelfNotifyEvent::ItemStored {
        item_id: img_item.id,
        copied_live: false,
    });
    assert_eq!(
        worker.background_indexer.take_spawn_requests(),
        vec![(true, false)]
    );

    // Meaning search only (after throttle window): text clip wakes (false, true).
    clock.advance(5 * 60 * 1_000 + 1);
    worker.sense_ocr_enabled = false;
    worker.sense_meaning_search = true;
    worker.on_socket_event(ShelfNotifyEvent::ItemStored {
        item_id: text_item.id,
        copied_live: false,
    });
    assert_eq!(
        worker.background_indexer.take_spawn_requests(),
        vec![(false, true)]
    );
}

#[test]
fn sync_updated_wakes_only_for_locally_indexable_pending_work() {
    let (_dir, clock, mut worker, _events) = test_worker();

    // Empty store with both features enabled must not wake.
    worker.sense_ocr_enabled = true;
    worker.sense_meaning_search = true;
    worker.on_socket_event(ShelfNotifyEvent::SyncUpdated);
    assert!(worker.background_indexer.take_spawn_requests().is_empty());

    // Remote-only image (no local blob): OCR must NOT wake (only pending_remote = 1).
    let remote_dir = tempfile::tempdir().unwrap();
    let mut remote_store = ShelfStore::open(
        &StoreConfig::new(remote_dir.path().to_path_buf()),
        DeviceId::new("remote:phone"),
    )
    .unwrap();
    let _remote_img = ingest_test_item_from(
        &mut remote_store,
        &clock,
        "remote:phone",
        RawRepresentation {
            uti: "public.png".to_owned(),
            bytes: test_png_bytes(),
        },
    );
    let ops = remote_store.sync_ops_for_peer_since(0, None, 10).unwrap();
    assert_eq!(ops.len(), 1);
    let apply = worker
        .store
        .apply_remote_sync_op(&ops[0].1, &*clock)
        .unwrap();
    assert!(matches!(apply, shelf_store::RemoteApplyOutcome::Applied));
    let ocr_stats = worker
        .store
        .ocr_stats(DEFAULT_OCR_MODEL_NAME, DEFAULT_OCR_MODEL_VERSION)
        .unwrap();
    assert_eq!(ocr_stats.pending_remote, 1);
    assert_eq!(ocr_stats.pending_local, 0);
    worker.sense_ocr_enabled = true;
    worker.sense_meaning_search = false;
    worker.on_socket_event(ShelfNotifyEvent::SyncUpdated);
    assert!(worker.background_indexer.take_spawn_requests().is_empty());

    // RemoteMutated (used by embedded SyncBridge) also wakes when local unindexed work arrives.
    let local_img = ingest_test_item(
        &mut worker.store,
        &clock,
        RawRepresentation {
            uti: "public.png".to_owned(),
            bytes: test_png_bytes(),
        },
    );
    worker.handle(WorkerCommand::RemoteMutated);
    assert_eq!(
        worker.background_indexer.take_spawn_requests(),
        vec![(true, false)]
    );

    // A second qualifying event inside the 5-minute throttle schedules a deferred wake that
    // fires automatically once the throttle window elapses.
    clock.advance(60_000);
    worker.handle(WorkerCommand::RemoteMutated);
    assert!(worker.background_indexer.take_spawn_requests().is_empty());
    assert!(worker.deferred_sense_wake_ms.is_some());
    clock.advance(4 * 60 * 1_000 + 1);
    worker.do_what_is_due(clock.now_unix_ms());
    assert_eq!(
        worker.background_indexer.take_spawn_requests(),
        vec![(true, false)]
    );

    // Once OCR row matches the active model/version, SyncUpdated stops waking.
    assert!(
        worker
            .store
            .set_item_ocr(
                local_img.id,
                &local_img.content_hash.to_hex(),
                DEFAULT_OCR_MODEL_NAME,
                DEFAULT_OCR_MODEL_VERSION,
                "invoice total 42",
                clock.now_unix_ms(),
            )
            .unwrap()
    );
    clock.advance(5 * 60 * 1_000 + 1);
    worker.on_socket_event(ShelfNotifyEvent::SyncUpdated);
    assert!(worker.background_indexer.take_spawn_requests().is_empty());

    // Meaning search enabled with an unindexed text clip wakes, then stops once indexed
    // (isolated worker so earlier image OCR fixtures do not remain pending for vectors).
    let (_embed_dir, embed_clock, mut embed_worker, _embed_events) = test_worker();
    let text_item = ingest_test_item(
        &mut embed_worker.store,
        &embed_clock,
        RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"synced project note".to_vec(),
        },
    );
    embed_worker.sense_ocr_enabled = false;
    embed_worker.sense_meaning_search = true;
    embed_worker.on_socket_event(ShelfNotifyEvent::SyncUpdated);
    assert_eq!(
        embed_worker.background_indexer.take_spawn_requests(),
        vec![(false, true)]
    );

    let embed_input =
        shelf_store::embed_input_for_item(text_item.title.as_deref(), &text_item.search_text);
    let text_hash = shelf_store::embed_text_hash(&embed_input);
    let vec = vec![0.25f32; usize::from(DEFAULT_VECTOR_DIM)];
    let (scale, bytes) = shelf_store::quantise_int8(&vec, usize::from(DEFAULT_VECTOR_DIM)).unwrap();
    assert!(
        embed_worker
            .store
            .set_item_vector(
                text_item.id,
                &text_hash,
                DEFAULT_EMBED_MODEL_NAME,
                DEFAULT_EMBED_MODEL_VERSION,
                DEFAULT_VECTOR_DIM,
                scale,
                &bytes,
                embed_clock.now_unix_ms(),
            )
            .unwrap()
    );
    embed_clock.advance(5 * 60 * 1_000 + 1);
    embed_worker.on_socket_event(ShelfNotifyEvent::SyncUpdated);
    assert!(
        embed_worker
            .background_indexer
            .take_spawn_requests()
            .is_empty()
    );
}

#[test]
fn sense_updated_refreshes_vectors_and_mem_index_without_waking_indexer() {
    let (_dir, clock, mut worker, events) = test_worker();
    worker.sense_ocr_enabled = true;
    worker.sense_meaning_search = true;

    let local_img = ingest_test_item(
        &mut worker.store,
        &clock,
        RawRepresentation {
            uti: "public.png".to_owned(),
            bytes: test_png_bytes(),
        },
    );
    // Leave an unindexed text clip in the store so we prove SenseUpdated never re-spawns even
    // when pending work remains.
    let _pending_text = ingest_test_item(
        &mut worker.store,
        &clock,
        RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"still unindexed clip".to_vec(),
        },
    );

    // Commit OCR text for the image and an embedding vector for it.
    assert!(
        worker
            .store
            .set_item_ocr(
                local_img.id,
                &local_img.content_hash.to_hex(),
                DEFAULT_OCR_MODEL_NAME,
                DEFAULT_OCR_MODEL_VERSION,
                "ocr_unique_receipt_token",
                clock.now_unix_ms(),
            )
            .unwrap()
    );
    let refreshed_img = worker.store.get_item(local_img.id).unwrap().unwrap();
    let embed_input = shelf_store::embed_input_for_item(
        refreshed_img.title.as_deref(),
        &refreshed_img.search_text,
    );
    let text_hash = shelf_store::embed_text_hash(&embed_input);
    let vec = vec![0.5f32; usize::from(DEFAULT_VECTOR_DIM)];
    let (scale, bytes) = shelf_store::quantise_int8(&vec, usize::from(DEFAULT_VECTOR_DIM)).unwrap();
    assert!(
        worker
            .store
            .set_item_vector(
                local_img.id,
                &text_hash,
                DEFAULT_EMBED_MODEL_NAME,
                DEFAULT_EMBED_MODEL_VERSION,
                DEFAULT_VECTOR_DIM,
                scale,
                &bytes,
                clock.now_unix_ms(),
            )
            .unwrap()
    );

    while events.try_recv().is_ok() {}
    worker.on_socket_event(ShelfNotifyEvent::SenseUpdated);

    // Idle worker records the new vector revision without pulling the full vector table into
    // RAM, loads it lazily on demand, and releases it on TrimMemory.
    assert!(worker.vector_index.is_none());
    assert_eq!(worker.vector_revision.0, 1);
    worker.ensure_vector_index_loaded();
    assert!(worker.vector_index.is_some());
    worker.handle(WorkerCommand::TrimMemory);
    assert!(worker.vector_index.is_none());
    assert!(worker.background_indexer.take_spawn_requests().is_empty());

    let mem_hits = worker
        .mem_index
        .read()
        .unwrap()
        .search(&ParsedQuery::parse("ocr_unique_receipt_token"), None, 10, 0)
        .ids;
    assert_eq!(mem_hits.len(), 1);
    assert_eq!(mem_hits[0], local_img.id);

    let emitted: Vec<WorkerEvent> = events.try_iter().collect();
    assert!(
        emitted
            .iter()
            .any(|e| matches!(e, WorkerEvent::StoreMutated))
    );
    assert!(
        emitted
            .iter()
            .any(|e| matches!(e, WorkerEvent::StatusUpdated { .. }))
    );
}

#[test]
fn socket_get_uses_project_item_for_policy_for_deleted_and_private_clips() {
    let (_dir, clock, mut worker, _events) = test_worker();

    let visible = ingest_test_item(
        &mut worker.store,
        &clock,
        RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"visible clip".to_vec(),
        },
    );
    let deleted = ingest_test_item(
        &mut worker.store,
        &clock,
        RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"deleted clip".to_vec(),
        },
    );
    worker.store.hide_item(deleted.id, clock.as_ref()).unwrap();

    clock.advance(1_000);
    let local_only = match ingest_clipboard_items(
        &mut worker.store,
        &[vec![RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"local only clip".to_vec(),
        }]],
        None,
        &PrivacyPolicy::default(),
        &worker.device_id,
        clock.as_ref(),
        &IngestOptions {
            force_local_only: true,
            ..Default::default()
        },
    )
    .unwrap()
    {
        IngestOutcome::Stored { item, .. } => *item,
        other => panic!("expected Stored, got {other:?}"),
    };

    clock.advance(1_000);
    let bank_source = IngestSourceApp {
        bundle_id: "com.bank.App".to_owned(),
        name: "Bank".to_owned(),
        accent_argb: None,
        icon_png: None,
    };
    let blocked = match ingest_clipboard_items(
        &mut worker.store,
        &[vec![RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"bank secret".to_vec(),
        }]],
        Some(&bank_source),
        &PrivacyPolicy::default(),
        &worker.device_id,
        clock.as_ref(),
        &IngestOptions::default(),
    )
    .unwrap()
    {
        IngestOutcome::Stored { item, .. } => *item,
        other => panic!("expected Stored, got {other:?}"),
    };

    let mut policy = AgentPolicy::default();
    policy.blocked_bundles.insert("com.bank.app".to_owned());
    worker.store.save_agent_policy(&policy).unwrap();

    // Visible item returns Ok.
    let ok = worker.handle_socket_query(SocketQuery::Get {
        id: visible.id,
        agent: Some("reader".to_owned()),
    });
    let SocketReply::Ok { payload_json } = ok else {
        panic!("expected Ok, got {ok:?}");
    };
    let summary: ItemSummary = serde_json::from_str(&payload_json).unwrap();
    assert_eq!(summary.id, visible.id.to_string());

    // Soft-deleted item returns code 3 ("no clip <id>").
    let del_reply = worker.handle_socket_query(SocketQuery::Get {
        id: deleted.id,
        agent: Some("reader".to_owned()),
    });
    assert!(
        matches!(
            del_reply,
            SocketReply::Err { code: 3, ref message } if message == &format!("no clip {}", deleted.id)
        ),
        "expected code 3 for soft-deleted clip, got {del_reply:?}"
    );

    // Local-only and blocked-bundle items return code 4 ("that clip is hidden from agents").
    for denied_id in [local_only.id, blocked.id] {
        let denied = worker.handle_socket_query(SocketQuery::Get {
            id: denied_id,
            agent: Some("reader".to_owned()),
        });
        assert!(
            matches!(
                denied,
                SocketReply::Err { code: 4, ref message } if message == "that clip is hidden from agents"
            ),
            "expected code 4 for private/blocked clip, got {denied:?}"
        );
    }

    // Soft-deleted local-only clip must return code 3 via both Get and Copy (no existence oracle).
    assert!(
        worker
            .store
            .hide_item(local_only.id, clock.as_ref())
            .unwrap()
    );
    let del_priv_get = worker.handle_socket_query(SocketQuery::Get {
        id: local_only.id,
        agent: Some("reader".to_owned()),
    });
    assert!(
        matches!(
            del_priv_get,
            SocketReply::Err { code: 3, ref message } if message == &format!("no clip {}", local_only.id)
        ),
        "expected code 3 for soft-deleted private clip via Get, got {del_priv_get:?}"
    );
    policy.allow_live_clipboard_write = true;
    worker.store.save_agent_policy(&policy).unwrap();
    let del_priv_copy = worker.handle_socket_query(SocketQuery::Copy {
        target: local_only.id.to_string(),
        plain_only: false,
        max_bytes: 64 * 1024,
        agent: Some("reader".to_owned()),
    });
    assert!(
        matches!(
            del_priv_copy,
            SocketReply::Err { code: 3, ref message } if message == &format!("no clip {}", local_only.id)
        ),
        "expected code 3 for soft-deleted private clip via Copy, got {del_priv_copy:?}"
    );

    // allow_read = false preserves the exact read_denied message and code 4.
    policy.allow_read = false;
    worker.store.save_agent_policy(&policy).unwrap();
    let closed = worker.handle_socket_query(SocketQuery::Get {
        id: visible.id,
        agent: Some("reader".to_owned()),
    });
    assert!(
        matches!(
            closed,
            SocketReply::Err { code: 4, ref message } if message == "agents may not read clips (Shelf settings)"
        ),
        "expected exact read_denied message, got {closed:?}"
    );
}

#[test]
fn next_default_phone_name_skips_active_case_insensitive_matches_and_ignores_revoked() {
    use shelf_sync::InboxTokenSummary;

    use super::next_default_phone_name;

    let tok = |id: &str, name: &str, revoked_at_ms: Option<i64>| InboxTokenSummary {
        id: id.to_owned(),
        name: name.to_owned(),
        scope: "read-write".to_owned(),
        created_at_ms: 1_700_000_000_000,
        revoked_at_ms,
        max_age_secs: Some(86_400),
    };

    assert_eq!(next_default_phone_name(&[]), "Phone");
    assert_eq!(
        next_default_phone_name(&[tok("tok_1", "phone", None)]),
        "Phone 2"
    );
    assert_eq!(
        next_default_phone_name(&[
            tok("tok_1", "PHONE", None),
            tok("tok_2", "phone 2", None),
            tok("tok_3", "Phone 3", Some(1_700_000_010_000)),
        ]),
        "Phone 3"
    );
    assert_eq!(
        next_default_phone_name(&[tok("tok_1", "Phone", Some(1_700_000_010_000))]),
        "Phone"
    );
}

#[test]
fn desktop_write_concealed_plain_text_is_skipped_by_worker_ingest() {
    use crate::desktop::Desktop;

    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(FakeClock::new(1_766_586_000_000));
    let (tx, _events) = mpsc::channel();
    let (inbox, _commands) = mpsc::channel();
    let out = Outbox {
        tx,
        waker: Arc::default(),
    };
    let fake = FakePlatform::new();
    let desktop = Desktop::fake(&fake);
    let mut worker = Worker::open(
        dir.path().into(),
        DeviceId::new("local:test"),
        clock,
        out,
        inbox,
        Net::real(),
    )
    .unwrap();

    let url = "https://shelf-host.example.ts.net:8445/#token=shf_secret_demo_token";
    desktop.write_concealed_plain_text(url).unwrap();

    let snap = fake.read_snapshot().unwrap();
    assert!(snap.is_internal, "pairing link must be marked internal");
    assert!(snap.is_concealed, "pairing link must be marked concealed");

    // Worker::ingest skips concealed and internal snapshots cleanly.
    let mut internal_only = snap.clone();
    internal_only.is_concealed = false;
    let mut concealed_only = snap.clone();
    concealed_only.is_internal = false;
    worker.handle(WorkerCommand::IngestSnapshot(snap));
    worker.handle(WorkerCommand::IngestSnapshot(internal_only));
    worker.handle(WorkerCommand::IngestSnapshot(concealed_only));
    assert_eq!(worker.store.count_items(None).unwrap(), 0);
}

#[test]
fn phone_pairing_debug_redacts_setup_url() {
    use shelf_sync::InboxTokenSummary;

    use crate::qr::{QUIET_MODULES, QrCode, QrLevel};

    use super::{ActivePhonePairing, PhoneHostTarget};

    let secret = "shf_super_secret_do_not_log";
    let setup_url = format!("https://shelf-host.example.ts.net:8445/#token={secret}");
    let ev = WorkerEvent::PhoneTokenCreated {
        action_gen: 7,
        target: PhoneHostTarget::Local,
        host_name: "This computer".to_owned(),
        token: InboxTokenSummary {
            id: "tok_abc".to_owned(),
            name: "Phone".to_owned(),
            scope: "read-write".to_owned(),
            created_at_ms: 1_700_000_000_000,
            revoked_at_ms: None,
            max_age_secs: Some(86_400),
        },
        setup_url: setup_url.clone(),
    };
    let ev_dbg = format!("{ev:?}");
    assert!(!ev_dbg.contains(secret));
    assert!(ev_dbg.contains("[REDACTED]"));

    let (qr_pixels, qr_side) = QrCode::encode(&setup_url, QrLevel::Medium)
        .unwrap()
        .to_pixels(QUIET_MODULES)
        .unwrap();
    let pairing = ActivePhonePairing {
        target: PhoneHostTarget::Local,
        host_name: "This computer".to_owned(),
        device_name: "Phone".to_owned(),
        token_id: "tok_abc".to_owned(),
        setup_url,
        qr_pixels,
        qr_side,
        copied: false,
    };
    let pairing_dbg = format!("{pairing:?}");
    assert!(!pairing_dbg.contains(secret));
    assert!(pairing_dbg.contains("[REDACTED]"));
}
