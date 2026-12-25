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
    let id = sh.ok(&["put"], PNG);
    assert_eq!(sh.json(&["get", &id, "--meta"])["kind"], "image");
    assert_eq!(sh.run(&["get", &id, "--raw"]).stdout, PNG);

    let odd = b"\0\xff\xfe\x01 not text \r\n";
    let id = sh.ok(&["put", "-"], odd);
    assert_eq!(sh.run(&["get", &id, "--raw"]).stdout, odd);

    let source = sh.file("main.rs", b"fn main() {}\n");
    let id = sh.ok(&["put", "--file", arg(&source)], b"");
    assert_eq!(sh.json(&["get", &id, "--meta"])["title"], "main.rs");
    assert_eq!(sh.run(&["get", &id]).stdout, b"fn main() {}\n");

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
    assert_eq!(code(&["list"]), 3);
    assert_eq!(code(&["put", "hello"]), 0);
    assert_eq!(code(&["search", "hello"]), 0);
    assert_eq!(code(&["search", "absent"]), 3);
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
            },
        )
        .unwrap();

    assert_eq!(sh.json(&["latest", "--json"])["id"], sample.id);
    assert_eq!(sh.json(&["list", "--json"])["count"], 1);
    assert_eq!(sh.json(&["search", "fast", "--json"])["count"], 1);
    assert_eq!(sh.run(&["search", "empty"]).status.code(), Some(3));
    assert!(!store_dir.join("history.sqlite").exists());
}
