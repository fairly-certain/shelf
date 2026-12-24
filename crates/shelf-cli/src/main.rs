//! `shelf` CLI binary: fast scriptable pasteboard control, headless clipboard watcher (`watch`),
//! and stdio MCP server (`mcp serve`).

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;
use std::time::Duration;

use shelf_cli::mcp::serve_stdio;
use shelf_cli::ops::{CmdError, ShelfOps};
use shelf_cli::sync_cmd::run_sync_command;
use shelf_cli::watch::{WatchConfig, run_watch_loop};
use shelf_core::{AgentAction, ParsedQuery, SystemClock, WireErrorCode};
use shelf_platform::{ClipboardBackend, FakePlatform, PasteInjectorBackend};
use shelf_protocol::{ContentKind, DeviceId};
use shelf_store::{ShelfStore, StoreConfig, default_data_dir};

fn main() -> ExitCode {
    shelf_platform::run_helper_if_requested();
    #[cfg(target_os = "linux")]
    shelf_platform::linux::begin();
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let body = serde_json::to_string(&err).unwrap_or_else(|_| err.to_string());
            drop(writeln!(std::io::stderr().lock(), "{body}"));
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "macos")]
fn open_native_backends() -> (Box<dyn ClipboardBackend>, Box<dyn PasteInjectorBackend>) {
    (
        Box::new(shelf_platform::MacClipboard::general()),
        Box::new(shelf_platform::MacPasteInjector),
    )
}

#[cfg(target_os = "linux")]
fn open_native_backends() -> (Box<dyn ClipboardBackend>, Box<dyn PasteInjectorBackend>) {
    (
        Box::new(shelf_platform::LinuxClipboard::outliving_process()),
        Box::new(shelf_platform::LinuxPasteInjector),
    )
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn open_native_backends() -> (Box<dyn ClipboardBackend>, Box<dyn PasteInjectorBackend>) {
    let fake = FakePlatform::new();
    (Box::new(fake.clone()), Box::new(fake))
}

fn run() -> Result<(), CmdError> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.is_empty() || matches!(raw_args[0].as_str(), "-h" | "--help" | "help") {
        write_stdout(HELP_TEXT)?;
        return Ok(());
    }

    // Parse optional global flags before or after the subcommand.
    let mut data_dir = default_data_dir();
    let mut agent_name = std::env::var("SHELF_AGENT").unwrap_or_else(|_| "cli".to_owned());
    let mut use_fake_platform = false;
    let mut rest = Vec::with_capacity(raw_args.len());
    let mut i = 0;
    while i < raw_args.len() {
        match raw_args[i].as_str() {
            "--data-dir" => {
                i += 1;
                let val = raw_args.get(i).ok_or_else(|| {
                    CmdError::new(WireErrorCode::InvalidArgument, "--data-dir requires a path")
                })?;
                data_dir = PathBuf::from(val);
            }
            "--agent" => {
                i += 1;
                let val = raw_args.get(i).ok_or_else(|| {
                    CmdError::new(WireErrorCode::InvalidArgument, "--agent requires a name")
                })?;
                agent_name.clone_from(val);
            }
            "--fake-platform" => {
                use_fake_platform = true;
            }
            _ => rest.push(raw_args[i].clone()),
        }
        i += 1;
    }

    let Some(cmd) = rest.first().map(String::as_str) else {
        write_stdout(HELP_TEXT)?;
        return Ok(());
    };
    let sub = &rest[1..];

    // Fast path: `shelf toggle [--spawn]` talks straight to `shelf.sock` without opening SQLite,
    // forwarding any compositor activation token (`XDG_ACTIVATION_TOKEN` / `DESKTOP_STARTUP_ID`)
    // so Wayland/X11 grant foreground focus to the running desktop shelf.
    if cmd == "toggle" {
        let spawn_if_stopped = sub.iter().any(|a| a == "--spawn");
        let activation_token = std::env::var("XDG_ACTIVATION_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("DESKTOP_STARTUP_ID")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });
        if shelf_cli::ipc::notify_listener(
            &data_dir,
            &shelf_cli::ipc::ShelfNotifyEvent::ToggleShelf { activation_token },
        ) {
            write_stdout("{\"toggled\":true}\n")?;
            return Ok(());
        }
        if spawn_if_stopped {
            spawn_desktop_app()?;
            write_stdout("{\"toggled\":false,\"spawned\":true}\n")?;
            return Ok(());
        }
        return Err(CmdError::new(
            WireErrorCode::ClipboardUnavailable,
            "no running Shelf desktop listener on shelf.sock (pass --spawn to launch)",
        ));
    }

    let device_id = shelf_sync::device_id_for_data_dir(&data_dir).unwrap_or_else(|_| {
        DeviceId::new(if cfg!(target_os = "macos") {
            "local:mac"
        } else {
            "local:linux"
        })
    });

    // Fast path for `shelf sync now|fetch|serve|ticket`: avoids holding an extra unused SQLite
    // connection alongside the sync node's own managed handle.
    if cmd == "sync"
        && matches!(
            sub.first().map(String::as_str),
            Some("now" | "fetch" | "serve" | "ticket")
        )
    {
        let val = shelf_cli::sync_cmd::run_standalone_sync_command(&data_dir, &device_id, sub)?;
        return write_json(&val);
    }

    let mut store = ShelfStore::open(&StoreConfig::new(data_dir.clone()), device_id.clone())?;
    let (clipboard, injector): (Box<dyn ClipboardBackend>, Box<dyn PasteInjectorBackend>) =
        if use_fake_platform {
            let fake = FakePlatform::new();
            (Box::new(fake.clone()), Box::new(fake))
        } else {
            open_native_backends()
        };
    let clock = SystemClock;

    if cmd == "watch" {
        let mut interval_ms: u64 = 250;
        let mut max_ticks: Option<u64> = None;
        let mut j = 0;
        while j < sub.len() {
            match sub[j].as_str() {
                "--interval-ms" => {
                    j += 1;
                    interval_ms = parse_u64_arg(sub.get(j), "--interval-ms")?;
                }
                "--max-ticks" => {
                    j += 1;
                    max_ticks = Some(parse_u64_arg(sub.get(j), "--max-ticks")?);
                }
                other => {
                    return Err(CmdError::new(
                        WireErrorCode::InvalidArgument,
                        format!("unknown watch flag: {other}"),
                    ));
                }
            }
            j += 1;
        }
        let stats = run_watch_loop(
            &mut store,
            clipboard.as_ref(),
            &clock,
            &WatchConfig {
                data_dir,
                device_id,
                poll_interval: Duration::from_millis(interval_ms.max(25)),
                max_ticks,
            },
        )?;
        write_json(&serde_json::json!({
            "ticks": stats.ticks,
            "captures": stats.captures,
            "skipped_internal": stats.skipped_internal,
            "skipped_privacy": stats.skipped_privacy
        }))?;
        return Ok(());
    }

    let mut ops = ShelfOps {
        store: &mut store,
        clipboard: clipboard.as_ref(),
        injector: injector.as_ref(),
        clock: &clock,
        data_dir,
        device_id,
        agent_name: if cmd == "mcp" && agent_name == "cli" {
            "mcp".to_owned()
        } else {
            agent_name
        },
    };

    match cmd {
        "mcp" => {
            if sub.first().map(String::as_str) != Some("serve") {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    "usage: shelf mcp serve",
                ));
            }
            let stdin = std::io::stdin();
            let stdout = std::io::stdout();
            serve_stdio(&mut ops, stdin.lock(), stdout.lock())
                .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))?;
            Ok(())
        }
        "latest" => {
            let mut kind: Option<ContentKind> = None;
            let mut live = false;
            let mut j = 0;
            while j < sub.len() {
                match sub[j].as_str() {
                    "--kind" => {
                        j += 1;
                        kind = Some(parse_kind_arg(sub.get(j))?);
                    }
                    "--live" => live = true,
                    "--json" => {}
                    other => {
                        return Err(CmdError::new(
                            WireErrorCode::InvalidArgument,
                            format!("unknown flag: {other}"),
                        ));
                    }
                }
                j += 1;
            }
            let item = ops.latest(kind, live)?;
            write_json(&item)
        }
        "capture" => {
            let captured = ops.capture_live()?;
            write_json(&serde_json::json!({ "captured": captured }))
        }
        "list" => {
            let mut limit: usize = 20;
            let mut offset: usize = 0;
            let mut kind: Option<ContentKind> = None;
            let mut app: Option<String> = None;
            let mut saved_only = false;
            let mut j = 0;
            while j < sub.len() {
                match sub[j].as_str() {
                    "--limit" => {
                        j += 1;
                        limit = parse_usize_arg(sub.get(j), "--limit")?;
                    }
                    "--offset" => {
                        j += 1;
                        offset = parse_usize_arg(sub.get(j), "--offset")?;
                    }
                    "--kind" => {
                        j += 1;
                        kind = Some(parse_kind_arg(sub.get(j))?);
                    }
                    "--app" => {
                        j += 1;
                        let val = sub.get(j).ok_or_else(|| {
                            CmdError::new(WireErrorCode::InvalidArgument, "--app requires a value")
                        })?;
                        app = Some(val.to_ascii_lowercase());
                    }
                    "--saved" => saved_only = true,
                    "--json" => {}
                    other => {
                        return Err(CmdError::new(
                            WireErrorCode::InvalidArgument,
                            format!("unknown flag: {other}"),
                        ));
                    }
                }
                j += 1;
            }
            let q = ParsedQuery {
                kind,
                app,
                saved_only,
                terms: Vec::new(),
                excluded_terms: Vec::new(),
            };
            let res = ops.search(&q, limit, offset, AgentAction::List, None)?;
            write_json(&res)
        }
        "search" => {
            let mut query_parts = Vec::new();
            let mut limit: usize = 20;
            let mut offset: usize = 0;
            let mut j = 0;
            while j < sub.len() {
                match sub[j].as_str() {
                    "--limit" => {
                        j += 1;
                        limit = parse_usize_arg(sub.get(j), "--limit")?;
                    }
                    "--offset" => {
                        j += 1;
                        offset = parse_usize_arg(sub.get(j), "--offset")?;
                    }
                    "--json" => {}
                    token => query_parts.push(token.to_owned()),
                }
                j += 1;
            }
            let raw = query_parts.join(" ");
            let q = ParsedQuery::parse(&raw);
            let res = ops.search(&q, limit, offset, AgentAction::Search, Some(&raw))?;
            write_json(&res)
        }
        "get" => {
            let mut target = String::from("latest");
            let mut uti: Option<String> = None;
            let mut out_path: Option<PathBuf> = None;
            let mut meta_only = false;
            let mut raw_text = false;
            let mut j = 0;
            while j < sub.len() {
                match sub[j].as_str() {
                    "--uti" => {
                        j += 1;
                        uti = Some(
                            sub.get(j)
                                .ok_or_else(|| {
                                    CmdError::new(
                                        WireErrorCode::InvalidArgument,
                                        "--uti requires a value",
                                    )
                                })?
                                .clone(),
                        );
                    }
                    "--out" => {
                        j += 1;
                        out_path = Some(PathBuf::from(sub.get(j).ok_or_else(|| {
                            CmdError::new(WireErrorCode::InvalidArgument, "--out requires a path")
                        })?));
                    }
                    "--meta" => meta_only = true,
                    "--raw" => raw_text = true,
                    "--json" => raw_text = false,
                    pos if !pos.starts_with('-') => target = pos.to_owned(),
                    other => {
                        return Err(CmdError::new(
                            WireErrorCode::InvalidArgument,
                            format!("unknown flag: {other}"),
                        ));
                    }
                }
                j += 1;
            }
            let res = ops.get(
                &target,
                uti.as_deref(),
                out_path.as_deref(),
                meta_only,
                if raw_text { Some(usize::MAX) } else { None },
            )?;
            if raw_text && let Some(text) = res.text {
                write_stdout(&text)
            } else {
                write_json(&res)
            }
        }
        "put" => {
            let mut text_arg: Option<String> = None;
            let mut file_path: Option<PathBuf> = None;
            let mut copy_live = false;
            let mut save = false;
            let mut title: Option<String> = None;
            let mut uti: Option<String> = None;
            let mut j = 0;
            while j < sub.len() {
                match sub[j].as_str() {
                    "--text" => {
                        j += 1;
                        text_arg = Some(
                            sub.get(j)
                                .ok_or_else(|| {
                                    CmdError::new(
                                        WireErrorCode::InvalidArgument,
                                        "--text requires a value",
                                    )
                                })?
                                .clone(),
                        );
                    }
                    "--file" => {
                        j += 1;
                        file_path = Some(PathBuf::from(sub.get(j).ok_or_else(|| {
                            CmdError::new(WireErrorCode::InvalidArgument, "--file requires a path")
                        })?));
                    }
                    "--title" => {
                        j += 1;
                        title = Some(
                            sub.get(j)
                                .ok_or_else(|| {
                                    CmdError::new(
                                        WireErrorCode::InvalidArgument,
                                        "--title requires a value",
                                    )
                                })?
                                .clone(),
                        );
                    }
                    "--uti" => {
                        j += 1;
                        uti = Some(
                            sub.get(j)
                                .ok_or_else(|| {
                                    CmdError::new(
                                        WireErrorCode::InvalidArgument,
                                        "--uti requires a value",
                                    )
                                })?
                                .clone(),
                        );
                    }
                    "--copy" => copy_live = true,
                    "--save" => save = true,
                    "--json" => {}
                    pos if !pos.starts_with('-') && text_arg.is_none() => {
                        text_arg = Some(pos.to_owned());
                    }
                    other => {
                        return Err(CmdError::new(
                            WireErrorCode::InvalidArgument,
                            format!("unknown flag: {other}"),
                        ));
                    }
                }
                j += 1;
            }
            if text_arg.is_none() && file_path.is_none() {
                let mut stdin_buf = String::new();
                std::io::stdin()
                    .read_to_string(&mut stdin_buf)
                    .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))?;
                if !stdin_buf.is_empty() {
                    text_arg = Some(stdin_buf);
                }
            }
            let res = ops.put(
                text_arg.as_deref(),
                file_path.as_deref(),
                copy_live,
                save,
                title,
                uti.as_deref(),
            )?;
            write_json(&res)
        }
        "copy" => {
            let mut target = String::from("latest");
            let mut plain = false;
            for arg in sub {
                match arg.as_str() {
                    "--plain" => plain = true,
                    "--json" => {}
                    pos if !pos.starts_with('-') => target = pos.to_owned(),
                    other => {
                        return Err(CmdError::new(
                            WireErrorCode::InvalidArgument,
                            format!("unknown flag: {other}"),
                        ));
                    }
                }
            }
            let res = ops.copy(&target, plain)?;
            write_json(&res)
        }
        "save" | "unsave" => {
            let saved = cmd == "save";
            let target = sub.first().map(String::as_str).unwrap_or("latest");
            let res = ops.set_saved(target, saved)?;
            write_json(&res)
        }
        "delete" => {
            let target = sub.first().map(String::as_str).ok_or_else(|| {
                CmdError::new(WireErrorCode::InvalidArgument, "usage: shelf delete <id>")
            })?;
            let deleted_id = ops.delete(target)?;
            write_json(&serde_json::json!({ "deleted_id": deleted_id }))
        }
        "status" => {
            let res = ops.status()?;
            write_json(&res)
        }
        "audit" => {
            let mut limit = 50usize;
            if sub.first().map(String::as_str) == Some("--limit") {
                limit = parse_usize_arg(sub.get(1), "--limit")?;
            }
            let entries = ops.audit(limit)?;
            write_json(&entries)
        }
        "sync" => {
            let val = run_sync_command(ops.store, &ops.data_dir, &ops.device_id, sub)?;
            write_json(&val)
        }
        other => Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            format!("unknown subcommand: {other} (run `shelf --help`)"),
        )),
    }
}

fn parse_kind_arg(arg: Option<&String>) -> Result<ContentKind, CmdError> {
    let raw = arg
        .ok_or_else(|| CmdError::new(WireErrorCode::InvalidArgument, "--kind requires a value"))?;
    ContentKind::from_str(raw)
        .map_err(|e| CmdError::new(WireErrorCode::InvalidArgument, e.to_string()))
}

fn parse_usize_arg(arg: Option<&String>, flag: &str) -> Result<usize, CmdError> {
    let raw = arg.ok_or_else(|| {
        CmdError::new(
            WireErrorCode::InvalidArgument,
            format!("{flag} requires an integer"),
        )
    })?;
    raw.parse::<usize>().map_err(|_| {
        CmdError::new(
            WireErrorCode::InvalidArgument,
            format!("invalid integer for {flag}: {raw}"),
        )
    })
}

fn parse_u64_arg(arg: Option<&String>, flag: &str) -> Result<u64, CmdError> {
    let raw = arg.ok_or_else(|| {
        CmdError::new(
            WireErrorCode::InvalidArgument,
            format!("{flag} requires an integer"),
        )
    })?;
    raw.parse::<u64>().map_err(|_| {
        CmdError::new(
            WireErrorCode::InvalidArgument,
            format!("invalid integer for {flag}: {raw}"),
        )
    })
}

fn write_json<T: serde::Serialize>(val: &T) -> Result<(), CmdError> {
    let json = serde_json::to_string_pretty(val)
        .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))?;
    write_stdout(&format!("{json}\n"))
}

fn write_stdout(s: &str) -> Result<(), CmdError> {
    let mut out = std::io::stdout().lock();
    out.write_all(s.as_bytes())
        .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(process): detached shelf-desktop launch requested explicitly via `shelf toggle --spawn`"
)]
fn spawn_desktop_app() -> Result<(), CmdError> {
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("shelf-desktop")))
        .filter(|p| p.is_file());
    let bin = sibling.unwrap_or_else(|| PathBuf::from("shelf-desktop"));
    std::process::Command::new(bin)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| {
            CmdError::new(
                WireErrorCode::Internal,
                format!("failed to spawn shelf-desktop: {e}"),
            )
        })?;
    Ok(())
}

const HELP_TEXT: &str = "\
shelf — Fairly Certain agent-first clipboard shelf CLI & MCP server

USAGE:
  shelf [GLOBAL FLAGS] <COMMAND> [ARGS]

GLOBAL FLAGS:
  --data-dir <dir>   Override Shelf store directory (default: macOS App Support / XDG)
  --agent <name>     Tag agent provenance (or set SHELF_AGENT env var)

COMMANDS:
  toggle [--spawn]                          Toggle running Shelf visual UI (or launch with --spawn)
  latest [--kind K] [--live]                Newest item metadata (--live captures OS clipboard first)
  capture                                   Capture current OS clipboard into Shelf once
  list [--limit N] [--kind K] [--app A] [--saved]
  search <query...> [--limit N]             FTS5 search (supports type:, app:, is:saved, -term, \"phrase\")
  get [id|latest] [--uti U] [--out path] [--raw] [--meta]
  put [text|--text T|--file P] [--copy] [--save] [--title T] [--uti U]
  copy [id|latest] [--plain]                Promote Shelf item onto live OS clipboard
  save [id|latest] / unsave [id|latest]     Toggle Saved / Starred flag
  delete <id>                               Soft-delete (tombstone) item
  status                                    Store stats, Accessibility state, and active policy
  audit [--limit N]                         Recent agent read/write audit trail
  watch [--interval-ms 250]                 Run headless background clipboard capture daemon
  sync <status|ticket|pair|pending|approve|reject|unpair|peers|now|fetch|serve>
                                            Sovereign E2EE P2P clipboard sync over Iroh
  mcp serve                                 Start stdio JSON-RPC 2.0 MCP server
";
