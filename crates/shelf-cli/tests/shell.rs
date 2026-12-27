//! The `shelf` binary as a shell sees it: pipes, exit codes and many processes at once.
//!
//! Every run uses a throwaway store and the pretend clipboard.

#![cfg(test)]

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use shelf_protocol::DeviceId;
use shelf_store::durable::write_atomic;
use shelf_store::{ShelfStore, StoreConfig};

struct Shell(tempfile::TempDir);

impl Shell {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.path().join(name);
        write_atomic(&path, bytes).unwrap();
        path
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "home(process): runs the binary under test and waits for it"
    )]
    fn start(&self, args: &[&str]) -> std::process::Child {
        Command::new(env!("CARGO_BIN_EXE_shelf"))
            .env_remove("SHELF_AGENT")
            .env("SHELF_DATA_DIR", self.0.path().join("store"))
            .arg("--fake-platform")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn pipe(&self, args: &[&str], input: &[u8]) -> Output {
        let mut child = self.start(args);
        // The command may finish without reading its input.
        drop(child.stdin.take().unwrap().write_all(input));
        child.wait_with_output().unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.pipe(args, b"")
    }

    fn ok(&self, args: &[&str], input: &[u8]) -> String {
        let out = self.pipe(args, input);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.ok(args, b"")).unwrap()
    }

    fn count(&self) -> u64 {
        self.json(&["status", "--json"])["stats"]["active_items"]
            .as_u64()
            .unwrap()
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn arg(path: &Path) -> &str {
    path.to_str().unwrap()
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\x01\x40\0\0\0\xf0";

#[test]
fn bytes_go_in_and_come_out_unchanged() {
    let sh = Shell::new();
    let id = sh.ok(&["put", "--stdin"], PNG);
    assert_eq!(sh.json(&["get", &id, "--meta"])["kind"], "image");
    assert_eq!(sh.run(&["get", &id, "--raw"]).stdout, PNG);

    let odd = b"\0\xff\xfe\x01 not text \r\n";
    let id = sh.ok(&["put", "-"], odd);
    assert_eq!(sh.run(&["get", &id, "--raw"]).stdout, odd);

    let source = sh.file("main.rs", b"fn main() {}\n");
    let id = sh.ok(&["put", "--file", arg(&source)], b"");
    assert_eq!(sh.json(&["get", &id, "--meta"])["title"], "main.rs");
    let got_text = String::from_utf8(sh.run(&["get", &id]).stdout).unwrap();
    let (hdr, body) = got_text.split_once('\n').unwrap();
    assert!(hdr.starts_with("id=") && hdr.contains("kind=text"), "{hdr}");
    assert_eq!(body, "fn main() {}\n");
    assert_eq!(sh.run(&["get", &id, "--raw"]).stdout, b"fn main() {}\n");

    let out = sh.file("taken.png", b"mine");
    let refused = sh.run(&["get", &id, "--out", arg(&out)]);
    assert_eq!(refused.status.code(), Some(2));
    assert_eq!(std::fs::read(&out).unwrap(), b"mine");
    sh.ok(&["get", &id, "--out", arg(&out), "--force"], b"");
    assert_eq!(std::fs::read(&out).unwrap(), b"fn main() {}\n");
}

#[test]
fn exit_codes_tell_failures_apart_and_help_does_nothing() {
    let sh = Shell::new();
    let code = |args: &[&str]| sh.run(args).status.code().unwrap();
    assert_eq!(code(&["latest"]), 3);
    assert_eq!(code(&["list"]), 0);
    assert_eq!(code(&["find"]), 0);
    assert_eq!(code(&["put", "hello"]), 0);
    assert_eq!(code(&["search", "hello"]), 0);
    assert_eq!(code(&["search", "absent"]), 0);
    assert_eq!(code(&["find", "absent"]), 0);
    assert_eq!(code(&["search", "hello", "--knd", "text"]), 2);
    assert_eq!(code(&["search", "type:imge"]), 2);
    assert_eq!(code(&["get", "ffffffffffff"]), 3);
    assert_eq!(code(&["put", "--file", "/nowhere/at/all"]), 2);
    assert_eq!(code(&["put"]), 2);
    assert_eq!(code(&["toggle"]), 1);

    for command in ["put", "delete", "capture", "watch", "sync", "mcp"] {
        let help = sh.ok(&[command, "--help"], b"not stored");
        assert!(help.starts_with(&format!("shelf {command}")), "{help}");
    }
    assert_eq!(sh.count(), 1);
}

#[test]
fn delete_takes_an_id_and_erases_at_once() {
    let sh = Shell::new();
    let id = sh.ok(&["put", "unwanted"], b"");
    for vague in ["latest", &id[..8]] {
        assert_eq!(sh.run(&["delete", vague]).status.code(), Some(2));
    }
    assert_eq!(sh.count(), 1);
    sh.ok(&["delete", &id], b"");
    let config = StoreConfig::new(sh.0.path().join("store"));
    let store = ShelfStore::open(&config, DeviceId::new("test")).unwrap();
    assert_eq!(store.get_item(id.parse().unwrap()).unwrap(), None);
}

#[test]
fn fifty_puts_at_once_all_land_and_none_twice() {
    let sh = Shell::new();
    let all_at_once = |text: &dyn Fn(usize) -> String| -> BTreeSet<String> {
        let running: Vec<_> = (0..50).map(|i| sh.start(&["put", &text(i)])).collect();
        running
            .into_iter()
            .map(|child| {
                let out = child.wait_with_output().unwrap();
                assert!(out.status.success(), "{}", stderr(&out));
                String::from_utf8(out.stdout).unwrap()
            })
            .collect()
    };
    // The store does not exist yet, so they also race to create it.
    assert_eq!(all_at_once(&|i| format!("clip number {i}")).len(), 50);
    assert_eq!(sh.count(), 50);
    assert_eq!(all_at_once(&|_| "the same clip".to_owned()).len(), 1);
    assert_eq!(sh.count(), 51);
}

#[test]
fn timings_say_how_long_the_app_made_a_person_wait() {
    let sh = Shell::new();
    assert_eq!(sh.run(&["status", "--timings"]).status.code(), Some(3));
    let took: Vec<f64> = (1..=100).map(f64::from).collect();
    let text = serde_json::json!({ "open": took, "paste": [] }).to_string();
    sh.file("store/timings.json", text.as_bytes());
    let said = sh.ok(&["status", "--timings"], b"");
    let open: Vec<&str> = said.lines().nth(1).unwrap().split_whitespace().collect();
    assert_eq!(open, ["open", "100", "50.0", "99.0"]);
    let paste: Vec<&str> = said.lines().nth(2).unwrap().split_whitespace().collect();
    assert_eq!(paste, ["paste", "0", "-", "-"]);
    let json = sh.json(&["status", "--timings", "--json"]);
    assert_eq!(json["open"].as_array().unwrap().len(), 100);
}

#[test]
fn read_commands_use_socket_fast_path_without_opening_sqlite() {
    use shelf_cli::ipc::{IpcListener, SocketQuery, SocketReply};
    use shelf_cli::ops::{ItemSummary, ListResult};
    use shelf_protocol::ContentKind;

    let sh = Shell::new();
    let store_dir = sh.0.path().join("store");
    let sample = ItemSummary {
        id: "01950000-0000-7000-8000-000000000001".to_owned(),
        short_id: "019500000000".to_owned(),
        kind: ContentKind::Code,
        created_at_ms: 1_766_586_000_000,
        updated_at_ms: 1_766_586_000_000,
        title: None,
        preview_text: "fn fast_path() {}".to_owned(),
        source_app: Some("Terminal".to_owned()),
        source_bundle_id: None,
        site: None,
        source_url: None,
        is_saved: false,
        details: serde_json::json!({}),
        representations: Vec::new(),
    };
    let sample_for_server = sample.clone();
    let _ipc = IpcListener::bind(&store_dir)
        .unwrap()
        .spawn_with_queries(
            |_| {},
            move |query| match query {
                SocketQuery::Latest { .. } => SocketReply::Ok {
                    payload_json: serde_json::to_string(&sample_for_server).unwrap(),
                },
                SocketQuery::List { .. } => SocketReply::Ok {
                    payload_json: serde_json::to_string(&ListResult {
                        count: 1,
                        items: vec![sample_for_server.clone()],
                    })
                    .unwrap(),
                },
                SocketQuery::Search { text, .. } if text == "empty" => SocketReply::Ok {
                    payload_json: serde_json::to_string(&ListResult {
                        count: 0,
                        items: Vec::new(),
                    })
                    .unwrap(),
                },
                SocketQuery::Search { .. } => SocketReply::Ok {
                    payload_json: serde_json::to_string(&ListResult {
                        count: 1,
                        items: vec![sample_for_server.clone()],
                    })
                    .unwrap(),
                },
                SocketQuery::Get { .. } => SocketReply::Err {
                    message: "not found".to_owned(),
                    code: 3,
                },
                SocketQuery::Find { .. } | SocketQuery::Put { .. } | SocketQuery::Copy { .. } => {
                    SocketReply::Err {
                        message: "unexpected".to_owned(),
                        code: 1,
                    }
                }
            },
        )
        .unwrap();

    assert_eq!(sh.json(&["latest", "--json"])["id"], sample.id);
    assert_eq!(sh.json(&["list", "--json"])["count"], 1);
    assert_eq!(sh.json(&["search", "fast", "--json"])["count"], 1);
    assert_eq!(sh.run(&["search", "empty"]).status.code(), Some(0));
    assert!(!store_dir.join("history.sqlite").exists());
}

#[test]
fn put_uses_socket_fast_path_without_opening_sqlite_and_falls_back_when_large() {
    use shelf_cli::ipc::{IpcListener, MAX_SOCKET_PUT_RAW_BYTES, SocketQuery, SocketReply};
    use shelf_cli::ops::{ItemSummary, PutResult};
    use shelf_protocol::ContentKind;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let sh = Shell::new();
    let store_dir = sh.0.path().join("store");
    let socket_puts = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&socket_puts);
    let fake_id = "01950000-0000-7000-8000-0000000000aa".to_owned();
    let fake_id_srv = fake_id.clone();

    let _ipc = IpcListener::bind(&store_dir)
        .unwrap()
        .spawn_with_queries(
            |_| {},
            move |query| match query {
                SocketQuery::Put { title, .. } => {
                    seen.fetch_add(1, Ordering::SeqCst);
                    let result = PutResult {
                        item: ItemSummary {
                            id: fake_id_srv.clone(),
                            short_id: "019500000000".to_owned(),
                            kind: ContentKind::Text,
                            created_at_ms: 1_766_586_000_000,
                            updated_at_ms: 1_766_586_000_000,
                            title,
                            preview_text: "via socket".to_owned(),
                            source_app: Some("Agent · cli".to_owned()),
                            source_bundle_id: Some("agent.cli".to_owned()),
                            site: None,
                            source_url: None,
                            is_saved: false,
                            details: serde_json::json!({}),
                            representations: Vec::new(),
                        },
                        deduplicated: false,
                        first_source_app: None,
                        copied_to_clipboard: false,
                        copy_error: None,
                        listener_notified: true,
                    };
                    SocketReply::Ok {
                        payload_json: serde_json::to_string(&result).unwrap(),
                    }
                }
                _ => SocketReply::Err {
                    message: "unexpected".to_owned(),
                    code: 1,
                },
            },
        )
        .unwrap();

    #[expect(
        clippy::disallowed_methods,
        reason = "home(process): runs the binary without --fake-platform to exercise socket put"
    )]
    let run_real = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_shelf"))
            .env_remove("SHELF_AGENT")
            .env("SHELF_DATA_DIR", &store_dir)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap()
    };

    // Small put goes over shelf.sock without creating history.sqlite.
    let small = run_real(&["put", "via socket"]);
    assert!(small.status.success(), "{}", stderr(&small));
    assert_eq!(String::from_utf8(small.stdout).unwrap().trim(), fake_id);
    assert_eq!(socket_puts.load(Ordering::SeqCst), 1);
    assert!(!store_dir.join("history.sqlite").exists());

    // Large file (> 256 KiB) skips the socket and falls back to SQLite.
    let big = sh.file("big.txt", &vec![b'a'; MAX_SOCKET_PUT_RAW_BYTES + 1]);
    let big_out = run_real(&["put", "--file", arg(&big)]);
    assert!(big_out.status.success(), "{}", stderr(&big_out));
    assert_eq!(socket_puts.load(Ordering::SeqCst), 1);
    assert!(store_dir.join("history.sqlite").exists());
    let stored_id = String::from_utf8(big_out.stdout).unwrap();
    assert_ne!(stored_id.trim(), fake_id);
}

#[test]
fn why_shows_local_context_trail_and_staleness_without_exposing_to_mcp() {
    use shelf_protocol::{ClipEvent, ClipEventKind, SourceContext};

    let sh = Shell::new();
    let repo_dir = sh.0.path().join("demo-repo");
    std::fs::create_dir_all(repo_dir.join(".git")).unwrap();
    write_atomic(&repo_dir.join(".git/HEAD"), b"ref: refs/heads/feat/next\n").unwrap();
    let doc_path = repo_dir.join("notes.rs");
    write_atomic(&doc_path, b"fn before() {}\n").unwrap();

    let id = sh.ok(&["put", "fn before() {}\n"], b"");
    let item_id = id.parse().unwrap();

    // Seed local-only SourceContext (recorded on branch `main`) and ClipEvent trail.
    let store_dir = sh.0.path().join("store");
    let store = ShelfStore::open(&StoreConfig::new(store_dir), DeviceId::new("mac:local")).unwrap();
    let ctx = SourceContext {
        window_title: Some("notes.rs — Zed".to_owned()),
        document_path: Some(doc_path.to_string_lossy().into_owned()),
        git_repo: Some("demo-repo".to_owned()),
        git_branch: Some("main".to_owned()),
        page_title: Some("Shelf Docs".to_owned()),
    };
    assert!(store.set_item_context(item_id, &ctx).unwrap());
    store
        .record_event(&ClipEvent {
            at_ms: 1_766_586_001_000,
            item_id: Some(item_id),
            kind: ClipEventKind::Pasted,
            app_bundle_id: Some("com.apple.Terminal".to_owned()),
            app_name: Some("Terminal".to_owned()),
            detail: Some("Return".to_owned()),
        })
        .unwrap();
    drop(store);

    // Mutate file so staleness check sees a modification and branch change.
    write_atomic(&doc_path, b"fn after() {}\n").unwrap();

    let why_json = sh.json(&["why", &id, "--json"]);
    assert_eq!(why_json["context"]["window_title"], "notes.rs — Zed");
    assert_eq!(why_json["context"]["git_repo"], "demo-repo");
    assert_eq!(why_json["context"]["git_branch"], "main");
    assert_eq!(why_json["context"]["page_title"], "Shelf Docs");
    assert_eq!(why_json["trail"]["paste_count"], 1);
    assert_eq!(why_json["trail"]["recent_targets"][0], "Terminal");
    assert_eq!(why_json["staleness"][0]["role"], "document");
    assert_eq!(why_json["staleness"][0]["branch_changed"], true);
    assert_eq!(why_json["staleness"][0]["recorded_branch"], "main");
    assert_eq!(why_json["staleness"][0]["current_branch"], "feat/next");

    let why_plain = sh.ok(&["why", &id], b"");
    assert!(why_plain.contains("notes.rs — Zed"), "{why_plain}");
    assert!(why_plain.contains("demo-repo (main)"), "{why_plain}");
    assert!(why_plain.contains("pasted     1 time"), "{why_plain}");
    assert!(why_plain.contains("Terminal"), "{why_plain}");
    assert!(
        why_plain.contains("branch main -> feat/next"),
        "{why_plain}"
    );

    // Removing the file turns staleness into missing.
    std::fs::remove_file(&doc_path).unwrap();
    let missing = sh.json(&["why", &id, "--json"]);
    assert_eq!(missing["staleness"][0]["status"], "missing");

    // `get --meta` never leaks local-only SourceContext fields.
    let meta = sh.json(&["get", &id, "--meta"]);
    assert!(meta.get("context").is_none());
    assert!(!meta.to_string().contains("notes.rs — Zed"));
}

#[test]
fn events_lists_recent_rows_and_clear_wipes_them() {
    use shelf_protocol::{ClipEvent, ClipEventKind};

    let sh = Shell::new();
    let id = sh.ok(&["put", "hello events"], b"");
    let item_id = id.parse().unwrap();

    let store_dir = sh.0.path().join("store");
    let store = ShelfStore::open(&StoreConfig::new(store_dir), DeviceId::new("mac:local")).unwrap();
    for i in 0..3u64 {
        store
            .record_event(&ClipEvent {
                at_ms: 1_766_586_000_000 + i * 1_000,
                item_id: Some(item_id),
                kind: ClipEventKind::Pasted,
                app_bundle_id: Some("dev.zed.Zed".to_owned()),
                app_name: Some("Zed".to_owned()),
                detail: Some(format!("paste-{i}")),
            })
            .unwrap();
    }
    drop(store);

    let limited = sh.json(&["events", "--limit", "2", "--json"]);
    assert_eq!(limited.as_array().unwrap().len(), 2);
    assert_eq!(limited[0]["kind"], "pasted");
    assert_eq!(limited[0]["app_name"], "Zed");
    assert_eq!(limited[0]["detail"], "paste-2");
    assert_eq!(limited[1]["detail"], "paste-1");

    let text = sh.ok(&["events", "--limit", "2"], b"");
    assert!(text.contains("\tpasted\t"), "{text}");
    assert!(text.contains("\tZed\tpaste-2"), "{text}");

    assert_eq!(
        sh.run(&["events", "--clear", "--limit", "5"]).status.code(),
        Some(2)
    );
    let cleared = sh.json(&["events", "--clear", "--json"]);
    assert_eq!(cleared["cleared"], true);

    let after = sh.json(&["events", "--json"]);
    assert_eq!(after.as_array().unwrap().len(), 0);
}

#[test]
fn search_supports_lang_and_new_inline_filters() {
    let sh = Shell::new();
    let rust_id = sh.ok(
        &[
            "put",
            "pub fn answer() -> u32 {\n    let x: u32 = 42;\n    x\n}",
        ],
        b"",
    );
    let _text_id = sh.ok(&["put", "just a plain sentence with no code"], b"");

    let found = sh.json(&["search", "lang:rust", "--json"]);
    assert_eq!(found["count"], 1);
    assert_eq!(found["items"][0]["id"], rust_id);

    let by_flag = sh.json(&["list", "--lang", "rust", "--json"]);
    assert_eq!(by_flag["count"], 1);
    assert_eq!(by_flag["items"][0]["id"], rust_id);

    let agent_only = sh.json(&["search", "from:agent", "--json"]);
    assert_eq!(agent_only["count"], 2);

    assert_eq!(sh.run(&["search", "lang:notalang"]).status.code(), Some(2));
    assert_eq!(
        sh.run(&["list", "--lang", "notalang"]).status.code(),
        Some(2)
    );

    let help = sh.ok(&["search", "--help"], b"");
    for token in [
        "lang:",
        "device:",
        "from:agent",
        "has:page",
        "is:away",
        "after:",
    ] {
        assert!(help.contains(token), "missing {token} in:\n{help}");
    }
}

#[test]
fn hundred_concurrent_cli_puts_and_finds_have_zero_errors() {
    let sh = Shell::new();
    let mut children = Vec::with_capacity(100);
    for i in 0..100 {
        let child = if i < 80 {
            sh.start(&["put", &format!("concurrent-item-{i}")])
        } else {
            sh.start(&["find", "concurrent-item", "--limit", "10"])
        };
        children.push((i, child));
    }
    let mut put_ids = BTreeSet::new();
    for (i, child) in children {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "proc {i} failed: {}", stderr(&out));
        let text = String::from_utf8(out.stdout).unwrap();
        if i < 80 {
            put_ids.insert(text.trim().to_owned());
        }
    }
    assert_eq!(put_ids.len(), 80);
    assert_eq!(sh.count(), 80);
}

#[test]
fn wave2_cli_ergonomics_also_trigger_wait_and_raw_guards() {
    let sh = Shell::new();
    // put with no args must fail immediately (exit 2), never hang on stdin.
    assert_eq!(sh.run(&["put"]).status.code(), Some(2));
    // --raw combined with --json or --meta is rejected (exit 2).
    assert_eq!(
        sh.run(&["get", "latest", "--raw", "--json"]).status.code(),
        Some(2)
    );
    assert_eq!(
        sh.run(&["get", "latest", "--raw", "--meta"]).status.code(),
        Some(2)
    );

    let extra_file = sh.file("extra.json", br#"{"ok":true}"#);
    let spec = format!("application/json=@{}", arg(&extra_file));
    let id = sh.ok(
        &[
            "put",
            "hello multi",
            "--also",
            "text/html=<b>hello</b>",
            "--also",
            &spec,
        ],
        b"",
    );
    let meta = sh.json(&["get", &id, "--meta"]);
    let reps = meta["representations"].as_array().unwrap();
    assert!(reps.len() >= 3, "expected >=3 reps, got {reps:?}");

    // Mutating commands reject `latest`.
    for cmd in ["copy", "save", "unsave", "delete"] {
        assert_eq!(sh.run(&[cmd, "latest"]).status.code(), Some(2), "{cmd}");
    }

    // Trigger + wait round-trip and wait timeout exits 0.
    let timed_out = sh.json(&["wait", "--timeout-sec", "0", "--json"]);
    assert_eq!(timed_out["timed_out"], true);
    let trig = sh.json(&["trigger", "--source", "popclip", "--item", &id, "--json"]);
    let trig_seq = trig["seq"].as_i64().unwrap();
    let waited = sh.json(&[
        "wait",
        "--after-seq",
        &trig_seq.saturating_sub(1).to_string(),
        "--gesture",
        "popclip",
        "--timeout-sec",
        "1",
        "--json",
    ]);
    assert_eq!(waited["timed_out"], false);
    assert_eq!(waited["event"]["seq"], trig_seq);

    // Keyset pagination over CLI `find`.
    for i in 0..5 {
        sh.ok(&["put", &format!("page-item-{i}")], b"");
    }
    let p1 = sh.json(&["find", "page-item", "--limit", "2", "--json"]);
    assert_eq!(p1["count"], 2);
    assert_eq!(p1["has_more"], true);
    let cursor = p1["next_cursor"].as_str().unwrap();
    let p2 = sh.json(&[
        "find",
        "page-item",
        "--limit",
        "2",
        "--cursor",
        cursor,
        "--json",
    ]);
    assert_eq!(p2["count"], 2);
}

#[cfg(unix)]
#[test]
fn events_follow_forever_exits_and_cleans_lease_on_sigint_and_sigterm_with_blocked_pipe() {
    let clock = shelf_core::SystemClock;
    for sig in [rustix::process::Signal::INT, rustix::process::Signal::TERM] {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        let observer =
            ShelfStore::open(&StoreConfig::new(store_dir.clone()), DeviceId::new("obs")).unwrap();

        #[expect(
            clippy::disallowed_methods,
            reason = "home(process): spawns the real shelf binary with a full unread pipe to verify signal cleanup"
        )]
        let mut child = Command::new(env!("CARGO_BIN_EXE_shelf"))
            .args([
                "--data-dir",
                arg(&store_dir),
                "--fake-platform",
                "--agent",
                "PipeAgent",
                "events",
                "--follow",
                "--after-seq",
                "0",
                "--kind",
                "trigger",
                "--forever",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // Hold the read end open and unread so the OS stdout pipe buffer saturates completely.
        let _unread_stdout = child.stdout.take().unwrap();

        let mut registered = false;
        for _ in 0..120 {
            if !observer
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .is_empty()
            {
                registered = true;
                break;
            }
            std::thread::park_timeout(std::time::Duration::from_millis(25));
        }
        assert!(
            registered,
            "shelf binary must register its listener lease for {sig:?}"
        );

        let detail = "x".repeat(160);
        for _ in 0..600 {
            observer
                .record_trigger_event_with_detail(
                    "ask_agent",
                    None,
                    Some("phone"),
                    Some(&detail),
                    &clock,
                )
                .unwrap();
        }
        std::thread::park_timeout(std::time::Duration::from_millis(250));

        let pid = rustix::process::Pid::from_raw(child.id() as i32).unwrap();
        rustix::process::kill_process(pid, sig).unwrap();

        let mut exited = None;
        for _ in 0..160 {
            if let Some(status) = child.try_wait().unwrap() {
                exited = Some(status);
                break;
            }
            std::thread::park_timeout(std::time::Duration::from_millis(25));
        }
        let status = exited.unwrap_or_else(|| {
            drop(child.kill());
            drop(child.wait());
            panic!("shelf binary hung on blocked stdout pipe after {sig:?}");
        });
        assert!(
            status.success(),
            "shelf binary must exit cleanly on {sig:?}, got {status}"
        );
        assert!(
            observer
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .is_empty(),
            "shelf binary must remove its trigger listener lease on {sig:?}"
        );
    }
}
