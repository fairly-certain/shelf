//! `shelf` CLI binary: fast scriptable pasteboard control, headless clipboard watcher (`watch`),
//! and stdio MCP server (`mcp serve`).

use std::fs::{DirBuilder, File, TryLockError};
use std::io::{ErrorKind, IsTerminal, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use serde_json::{Value, json};
use shelf_cli::args::{Args, Command, Globals, Invocation, Surface, parse_cli};
use shelf_cli::commands::{Reply, put_bytes, run, try_socket_query};
use shelf_cli::files::write_out;
use shelf_cli::inbox::{run_inbox_command, run_standalone_inbox_command};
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
use shelf_store::default_data_dir;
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
    if command.name == "get" && args.switch("raw") {
        if json || args.switch("meta") || args.text("out").is_some() {
            return Err(usage(
                "--raw cannot be combined with --json, --meta, or --out",
            ));
        }
        if std::io::stdout().is_terminal() {
            return Err(usage(
                "refusing to write raw binary bytes to a terminal; redirect stdout or pass --out FILE",
            ));
        }
    }

    // Fast path for queries/mutations against a warm `Shelf.app` listener.
    if let Some(result) = try_socket_query(
        &data_dir,
        command,
        args,
        agent.as_deref(),
        SystemClock.now_unix_ms(),
    ) {
        return result.and_then(|reply| show(&reply, json));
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
            Some("now" | "fetch" | "serve" | "ticket" | "backfill")
        )
    {
        return print_json(&run_standalone_sync_command(&data_dir, &device_id, raw)?);
    }
    if command.name == "inbox" && raw.first().map(String::as_str) == Some("serve") {
        return print_json(&run_standalone_inbox_command(&data_dir, &device_id, raw)?);
    }

    let mut store = ShelfStore::open(&StoreConfig::new(data_dir.clone()), device_id.clone())?;
    if command.name == "sync" {
        return print_json(&run_sync_command(&store, &data_dir, &device_id, raw)?);
    }
    if command.name == "inbox" {
        return print_json(&run_inbox_command(&mut store, raw)?);
    }
    if command.name == "agents" {
        return run_agents(&store, raw);
    }
    if command.name == "listeners" {
        return shelf_cli::commands::run_listeners_command(&store, raw, agent.as_deref(), json);
    }
    if command.name == "mirror" {
        return shelf_cli::commands::mirror(&mut store, &data_dir, args)
            .and_then(|reply| show(&reply, json));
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
    let explicit_agent =
        agent.is_some() || std::env::var("SHELF_AGENT").is_ok_and(|v| !v.trim().is_empty());
    let mut ops = ShelfOps {
        store: &mut store,
        clipboard: clipboard.as_ref(),
        injector: injector.as_ref(),
        clock: &SystemClock,
        data_dir,
        device_id,
        agent_name: agent.unwrap_or_else(|| if is_mcp { DEFAULT_AGENT } else { "cli" }.to_owned()),
        explicit_agent,
    };
    if is_mcp {
        // Pass unlocked `Stdout` (which is `Send`) so non-blocking `shelf_wait` workers can write
        // progress and responses while the reader loop keeps serving `ping` and reads.
        return serve_stdio(&mut ops, std::io::stdin().lock(), std::io::stdout())
            .map(|()| 0)
            .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()));
    }

    let reply = match command.name {
        "get" if args.switch("raw") || args.text("out").is_some() || args.switch("force") => {
            return get_bytes(&mut ops, args);
        }
        "back" => {
            let raw_target = args.text("target").unwrap_or_default();
            let owned_target = if raw_target.trim() == "-" {
                let bytes = read_stdin()?;
                String::from_utf8(bytes)
                    .map_err(|_| usage("stdin for `shelf back -` must be valid UTF-8"))?
            } else {
                raw_target.to_owned()
            };
            let res = shelf_cli::back_where::run_back(
                ops.store,
                ops.clock,
                &owned_target,
                args.switch("open"),
                fake_platform,
            )?;
            let now = ops.clock.now_unix_ms();
            let reply = Reply {
                json: serde_json::to_value(&res)
                    .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))?,
                text: String::new(),
                body: Some(shelf_cli::back_where::format_back_text(&res, now)),
                notes: Vec::new(),
                exit_code: 0,
            };
            return show(&reply, json);
        }
        "put" => {
            let explicit_stdin = args.switch("stdin") || args.text("text") == Some("-");
            let has_handful = !args.list("handful").is_empty();
            if has_handful {
                if explicit_stdin {
                    return Err(usage("--handful cannot be combined with --stdin or `-`"));
                }
                run(&mut ops, command, args, Surface::Cli)?
            } else if explicit_stdin {
                if args.text("file").is_some() || args.text("text").is_some_and(|t| t != "-") {
                    return Err(usage("pass only one of text, --file, or --stdin / `-`"));
                }
                put_bytes(&mut ops, args, read_stdin()?, None)?
            } else if args.text("text").is_none() && args.text("file").is_none() {
                return Err(usage(
                    "nothing to put: pass text, --file PATH, or --stdin / `-` to read stdin",
                ));
            } else {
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
        }
        _ => {
            if command.name == "events" && args.switch("forever") && json {
                return Err(usage(
                    "--forever streams JSON lines live and cannot be combined with --json",
                ));
            }
            run(&mut ops, command, args, Surface::Cli)?
        }
    };
    show(&reply, json)
}

fn run_agents(store: &ShelfStore, raw: &[String]) -> Result<u8, CmdError> {
    match raw.first().map(String::as_str).unwrap_or("list") {
        "list" => {
            let approvals = store.load_agent_client_approvals()?;
            print_json(&json!(approvals))
        }
        "approve" => {
            let name = raw
                .get(1)
                .ok_or_else(|| usage("shelf agents approve NAME"))?;
            store.approve_agent_client(name, &SystemClock)?;
            print_json(&json!({ "approved": name }))
        }
        "revoke" => {
            let name = raw
                .get(1)
                .ok_or_else(|| usage("shelf agents revoke NAME"))?;
            store.revoke_agent_client(name, &SystemClock)?;
            print_json(&json!({ "revoked": name }))
        }
        other => Err(usage(&format!(
            "unknown agents subcommand {other}; use list, approve NAME, or revoke NAME"
        ))),
    }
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
            "nothing on stdin: pipe bytes in, or pass text or --file",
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

/// Shows or hides the running app, forwarding any compositor activation token.
fn toggle(data_dir: &Path, for_a_key: bool) -> Result<u8, CmdError> {
    let activation_token = ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|token| !token.trim().is_empty());
    let ask = |pressed_at_ms| {
        let event = ShelfNotifyEvent::ToggleShelf {
            activation_token: activation_token.clone(),
            pressed_at_ms,
        };
        notify_listener(data_dir, &event)
    };
    if !for_a_key {
        return if ask(None) {
            print_json(&json!({ "toggled": true }))
        } else {
            Err(CmdError::new(
                WireErrorCode::Internal,
                "the Shelf app is not running; add --spawn to start it",
            ))
        };
    }
    let pressed_at_ms = pressed_at_ms();
    if ask(pressed_at_ms) {
        return print_json(&json!({ "asked": true }));
    }
    let Some(turn) = StartTurn::take(data_dir, pressed_at_ms) else {
        return print_json(&json!({
            "asked": false,
            "reason": "Shelf is already starting and will open",
        }));
    };
    for asked in 0..ASKS_FOR_START {
        if asked % ASKS_PER_START == 0 {
            start_app(data_dir)?;
        }
        if ask(turn.last_pressed_at_ms()) {
            return print_json(&json!({ "asked": true, "spawned": true }));
        }
        std::thread::park_timeout(ASK_EVERY);
    }
    Err(CmdError::new(
        WireErrorCode::Internal,
        "the Shelf app was started but does not answer",
    ))
}

struct StartTurn {
    file: Option<File>,
    pressed_at_ms: Option<u64>,
}

impl StartTurn {
    #[expect(
        clippy::disallowed_methods,
        reason = "home(fs): a lock and a number for as long as the app starts, nothing to keep"
    )]
    fn take(data_dir: &Path, pressed_at_ms: Option<u64>) -> Option<Self> {
        let file = DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(data_dir)
            .and_then(|()| {
                let mut options = File::options();
                options.read(true).write(true).create(true).truncate(false);
                options.mode(0o600).open(data_dir.join("starting"))
            })
            .ok();
        if let Some(file) = &file {
            if matches!(file.try_lock(), Err(TryLockError::WouldBlock)) {
                let digits = format!("{:020}", pressed_at_ms.unwrap_or_default());
                drop(file.write_all_at(digits.as_bytes(), 0));
                return None;
            }
            drop(file.set_len(0));
        }
        Some(Self {
            file,
            pressed_at_ms,
        })
    }

    fn last_pressed_at_ms(&self) -> Option<u64> {
        let mut digits = [0; 20];
        let others = self.file.as_ref().and_then(|file| {
            file.read_exact_at(&mut digits, 0).ok()?;
            str::from_utf8(&digits).ok()?.parse().ok()
        });
        self.pressed_at_ms.max(others)
    }
}

fn usage(message: &str) -> CmdError {
    CmdError::new(WireErrorCode::InvalidArgument, message)
}

fn print_json(value: &Value) -> Result<u8, CmdError> {
    print(format!("{value:#}\n").as_bytes())
}

fn print(bytes: &[u8]) -> Result<u8, CmdError> {
    if bytes.is_empty() {
        return Ok(0);
    }
    let mut out = std::io::stdout().lock();
    match out.write_all(bytes).and_then(|()| out.flush()) {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => {
            Err(CmdError::new(WireErrorCode::Internal, e.to_string()))
        }
        _ => Ok(0),
    }
}

const ASKS_FOR_START: u32 = 1_500;
const ASK_EVERY: Duration = Duration::from_millis(20);
const ASKS_PER_START: u32 = if cfg!(target_os = "linux") {
    50
} else {
    ASKS_FOR_START
};

fn pressed_at_ms() -> Option<u64> {
    #[cfg(target_os = "linux")]
    return Some(shelf_platform::linux::app::started_at_ms());
    #[cfg(not(target_os = "linux"))]
    None
}

#[cfg(target_os = "linux")]
fn start_app(data_dir: &Path) -> Result<(), CmdError> {
    if data_dir != default_data_dir() {
        return Err(usage(
            "--spawn starts the installed app, which has another store",
        ));
    }
    shelf_platform::linux::app::start()
        .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))
}

#[cfg(not(target_os = "linux"))]
#[expect(
    clippy::disallowed_methods,
    reason = "home(process): detached shelf-desktop launch requested explicitly via `shelf toggle --spawn`"
)]
fn start_app(data_dir: &Path) -> Result<(), CmdError> {
    let folder = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .ok()
        .and_then(|p| p.parent().map(Path::to_owned));
    let bundle = folder.as_deref().and_then(|f| {
        f.ancestors()
            .find(|a| a.extension().is_some_and(|e| e == "app"))
    });
    let is_usual = data_dir == default_data_dir() && std::env::var_os("SHELF_DATA_DIR").is_none();
    let mut command = if let Some(bundle) = bundle.filter(|_| is_usual) {
        let mut open = std::process::Command::new("/usr/bin/open");
        open.arg("-a").arg(bundle);
        open
    } else {
        let beside = folder.map(|f| f.join("shelf-desktop"));
        let program = beside.filter(|p| p.is_file());
        let mut run = std::process::Command::new(program.unwrap_or_else(|| "shelf-desktop".into()));
        run.env("SHELF_DATA_DIR", data_dir);
        run
    };
    command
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_command_of_a_held_key_waits_for_the_app_and_it_knows_of_the_last() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("not there yet");
        let first = StartTurn::take(&store, Some(1_000)).unwrap();
        assert_eq!(first.last_pressed_at_ms(), Some(1_000));
        assert!(StartTurn::take(&store, Some(1_530)).is_none());
        assert!(StartTurn::take(&store, Some(1_560)).is_none());
        assert_eq!(first.last_pressed_at_ms(), Some(1_560));
        drop(first);
        let next = StartTurn::take(&store, Some(20)).unwrap();
        assert_eq!(next.last_pressed_at_ms(), Some(20));
    }
}
