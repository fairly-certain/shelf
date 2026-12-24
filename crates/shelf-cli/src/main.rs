//! `shelf` CLI binary: fast scriptable pasteboard control, headless clipboard watcher (`watch`),
//! and stdio MCP server (`mcp serve`).

use std::io::{ErrorKind, IsTerminal, Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use serde_json::{Value, json};
use shelf_cli::args::{Args, Command, Globals, Invocation, Surface, parse_cli};
use shelf_cli::commands::{Reply, put_bytes, run};
use shelf_cli::files::write_out;
use shelf_cli::ipc::{ShelfNotifyEvent, notify_listener};
use shelf_cli::mcp::{DEFAULT_AGENT, serve_stdio};
use shelf_cli::ops::{CmdError, ShelfOps, tidy};
use shelf_cli::sync_cmd::{run_standalone_sync_command, run_sync_command};
use shelf_cli::watch::{WatchConfig, run_watch_loop};
use shelf_core::{Clock, SystemClock, WireErrorCode};
use shelf_platform::{
    ClipboardBackend, FakePlatform, MAX_REPRESENTATION_BYTES, PasteInjectorBackend,
};
use shelf_protocol::DeviceId;
use shelf_store::{ShelfStore, StoreConfig};

fn main() -> ExitCode {
    shelf_platform::run_helper_if_requested();
    #[cfg(target_os = "linux")]
    shelf_platform::linux::begin();
    let words: Vec<String> = match std::env::args_os()
        .skip(1)
        .map(std::ffi::OsString::into_string)
        .collect()
    {
        Ok(words) => words,
        Err(word) => {
            let message = format!("{} is not valid UTF-8", word.display());
            return fail(
                &CmdError::new(WireErrorCode::InvalidArgument, message),
                false,
            );
        }
    };
    match parse_cli(&words) {
        Ok(Invocation::Print(text)) => finish(print(text.as_bytes()), false),
        Ok(Invocation::Run {
            command,
            args,
            raw,
            globals,
        }) => {
            let json = globals.json;
            finish(execute(command, &args, &raw, globals), json)
        }
        Err(err) => fail(&err, words.iter().any(|w| w == "--json")),
    }
}

fn finish(done: Result<u8, CmdError>, json: bool) -> ExitCode {
    match done {
        Ok(code) => ExitCode::from(code),
        Err(err) => fail(&err, json),
    }
}

fn fail(err: &CmdError, json: bool) -> ExitCode {
    let text = if json {
        json!(err).to_string()
    } else {
        format!("shelf: {err}")
    };
    drop(writeln!(std::io::stderr().lock(), "{text}"));
    ExitCode::from(err.exit_code())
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

/// Runs one command and returns its exit code.
fn execute(
    command: &'static Command,
    args: &Args,
    raw: &[String],
    globals: Globals,
) -> Result<u8, CmdError> {
    let Globals {
        data_dir,
        agent,
        fake_platform,
        json,
    } = globals;

    // Talks straight to `shelf.sock` without opening the store.
    if command.name == "toggle" {
        return toggle(&data_dir, args.switch("spawn"));
    }
    if command.name == "mcp" && args.text("serve") != Some("serve") {
        return Err(usage("the only MCP command is: shelf mcp serve"));
    }

    let device_id = shelf_sync::device_id_for_data_dir(&data_dir).unwrap_or_else(|_| {
        DeviceId::new(if cfg!(target_os = "macos") {
            "local:mac"
        } else {
            "local:linux"
        })
    });

    // These open the store themselves, so a second connection here would sit unused.
    if command.name == "sync"
        && matches!(
            raw.first().map(String::as_str),
            Some("now" | "fetch" | "serve" | "ticket")
        )
    {
        return print_json(&run_standalone_sync_command(&data_dir, &device_id, raw)?);
    }

    let mut store = ShelfStore::open(&StoreConfig::new(data_dir.clone()), device_id.clone())?;
    if command.name == "sync" {
        return print_json(&run_sync_command(&store, &data_dir, &device_id, raw)?);
    }
    let (clipboard, injector): (Box<dyn ClipboardBackend>, Box<dyn PasteInjectorBackend>) =
        if fake_platform {
            let fake = FakePlatform::new();
            (Box::new(fake.clone()), Box::new(fake))
        } else {
            open_native_backends()
        };

    if command.name == "watch" {
        let stats = run_watch_loop(
            &mut store,
            clipboard.as_ref(),
            &SystemClock,
            &WatchConfig {
                data_dir,
                device_id,
                poll_interval: Duration::from_millis(args.count("interval-ms").unwrap_or(250)),
                max_ticks: args.count("max-ticks"),
            },
        )?;
        return print_json(&json!({
            "ticks": stats.ticks,
            "captures": stats.captures,
            "skipped_internal": stats.skipped_internal,
            "skipped_privacy": stats.skipped_privacy,
            "failed": stats.failed
        }));
    }

    let is_mcp = command.name == "mcp";
    if !is_mcp {
        tidy(&mut store, &data_dir, &SystemClock);
    }
    let mut ops = ShelfOps {
        store: &mut store,
        clipboard: clipboard.as_ref(),
        injector: injector.as_ref(),
        clock: &SystemClock,
        data_dir,
        device_id,
        agent_name: agent.unwrap_or_else(|| if is_mcp { DEFAULT_AGENT } else { "cli" }.to_owned()),
    };
    if is_mcp {
        return serve_stdio(&mut ops, std::io::stdin().lock(), std::io::stdout().lock())
            .map(|()| 0)
            .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()));
    }

    let reply = match command.name {
        "get" if args.switch("raw") || args.text("out").is_some() || args.switch("force") => {
            return get_bytes(&mut ops, args);
        }
        "put" if args.text("text").is_none_or(|t| t == "-") && args.text("file").is_none() => {
            put_bytes(&mut ops, args, read_stdin()?, None)?
        }
        "put" => {
            let mut reply = run(&mut ops, command, args, Surface::Cli)?;
            if let Some(text) = args.text("text")
                && !text.contains('\n')
                && Path::new(text).is_file()
            {
                reply.notes.push(format!(
                    "stored the words {text}, not the file; use --file for that"
                ));
            }
            reply
        }
        _ => run(&mut ops, command, args, Surface::Cli)?,
    };
    show(&reply, json)
}

fn show(reply: &Reply, json: bool) -> Result<u8, CmdError> {
    for note in &reply.notes {
        drop(writeln!(std::io::stderr().lock(), "shelf: {note}"));
    }
    if json {
        print_json(&reply.json)?;
    } else {
        print(reply.text.as_bytes())?;
        if let Some(body) = &reply.body {
            print(body.as_bytes())?;
            if !body.ends_with('\n') && std::io::stdout().is_terminal() {
                print(b"\n")?;
            }
        }
    }
    Ok(reply.exit_code)
}

/// `shelf get --raw` and `shelf get --out FILE`.
fn get_bytes(ops: &mut ShelfOps<'_>, args: &Args) -> Result<u8, CmdError> {
    let out = args.text("out").map(Path::new);
    if args.switch("force") && out.is_none() {
        return Err(usage("--force only goes with --out"));
    }
    if [args.switch("raw"), out.is_some(), args.switch("meta")]
        .into_iter()
        .filter(|given| *given)
        .count()
        > 1
    {
        return Err(usage("use only one of --raw, --out and --meta"));
    }
    let content = ops.read(args.text("id").unwrap_or("latest"), args.text("type"))?;
    match out {
        Some(path) => {
            write_out(path, &content.bytes, args.switch("force"))?;
            print(format!("{}\n", path.display()).as_bytes())
        }
        None => print(&content.bytes),
    }
}

fn read_stdin() -> Result<Vec<u8>, CmdError> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Err(usage(
            "nothing to put: pipe something in, or give text or --file",
        ));
    }
    let limit = u64::try_from(MAX_REPRESENTATION_BYTES).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    stdin
        .lock()
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| CmdError::new(WireErrorCode::Internal, format!("cannot read stdin: {e}")))?;
    if bytes.len() > MAX_REPRESENTATION_BYTES {
        return Err(CmdError::new(
            WireErrorCode::BlobTooLarge,
            format!(
                "stdin is over the {} MiB limit",
                MAX_REPRESENTATION_BYTES / (1024 * 1024)
            ),
        ));
    }
    Ok(bytes)
}

/// Shows or hides the running app, forwarding any compositor activation token
/// (`XDG_ACTIVATION_TOKEN` / `DESKTOP_STARTUP_ID`) so Wayland and X11 let it take focus.
///
/// With `--spawn`, an app that is not running is started first, and then asked the same way.
fn toggle(data_dir: &Path, spawn_if_stopped: bool) -> Result<u8, CmdError> {
    let activation_token = ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|token| !token.trim().is_empty());
    let ask = || {
        let event = ShelfNotifyEvent::ToggleShelf {
            activation_token: activation_token.clone(),
            asked_ms_ago: asked_ms_ago(),
        };
        notify_listener(data_dir, &event)
    };
    if ask() {
        return print_json(&json!({ "toggled": true }));
    }
    if spawn_if_stopped {
        let deadline = SystemClock.now_unix_ms() + START_WITHIN_MS;
        for asked in 0.. {
            // Again now and then: a copy that is just quitting still counts as running at first.
            if asked % ASKS_PER_START == 0 {
                start_app()?;
            }
            if ask() {
                return print_json(&json!({ "toggled": true, "spawned": true }));
            }
            if SystemClock.now_unix_ms() > deadline {
                break;
            }
            std::thread::park_timeout(Duration::from_millis(20));
        }
        return Err(CmdError::new(
            WireErrorCode::Internal,
            "the Shelf app was started but does not answer",
        ));
    }
    Err(CmdError::new(
        WireErrorCode::Internal,
        "the Shelf app is not running; add --spawn to start it",
    ))
}

fn usage(message: &str) -> CmdError {
    CmdError::new(WireErrorCode::InvalidArgument, message)
}

fn print_json(value: &Value) -> Result<u8, CmdError> {
    print(format!("{value:#}\n").as_bytes())
}

/// Writes to stdout. A reader that has seen enough (`shelf list | head -1`) is not an error.
fn print(bytes: &[u8]) -> Result<u8, CmdError> {
    let mut out = std::io::stdout().lock();
    match out.write_all(bytes).and_then(|()| out.flush()) {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => {
            Err(CmdError::new(WireErrorCode::Internal, e.to_string()))
        }
        _ => Ok(0),
    }
}

/// How long the app may take to listen once it has been started.
const START_WITHIN_MS: u64 = 10_000;
const ASKS_PER_START: u32 = if cfg!(target_os = "linux") { 50 } else { 500 };

/// How long ago the desktop started this command, which is when its shortcut was pressed.
fn asked_ms_ago() -> u64 {
    #[cfg(target_os = "linux")]
    return shelf_platform::linux::app::started_ms_ago().unwrap_or(0);
    #[cfg(not(target_os = "linux"))]
    0
}

/// On Linux only the desktop's service manager starts the app, so there is never a second one.
#[cfg(target_os = "linux")]
fn start_app() -> Result<(), CmdError> {
    shelf_platform::linux::app::start()
        .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))
}

#[cfg(not(target_os = "linux"))]
#[expect(
    clippy::disallowed_methods,
    reason = "home(process): detached shelf-desktop launch requested explicitly via `shelf toggle --spawn`"
)]
fn start_app() -> Result<(), CmdError> {
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("shelf-desktop")))
        .filter(|p| p.is_file());
    let bin = sibling.unwrap_or_else(|| "shelf-desktop".into());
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
