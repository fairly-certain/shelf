//! Runs a parsed command and says what happened, the same way for the CLI and MCP.

use std::collections::BTreeMap;
use std::path::Path;
use std::str::FromStr;

use serde::Serialize;
use serde_json::Value;
use shelf_core::page::site_filter;
use shelf_core::{AgentAction, ParsedQuery, WireErrorCode, format_utc_timestamp};
use shelf_platform::ClipboardRepresentation;
use shelf_protocol::{CodeLanguage, ContentKind, ItemId};

use crate::args::{Args, Command, Surface};
use crate::content::{representations, resolve_type, type_name};
use crate::files;
use crate::ipc::{
    MAX_SOCKET_COPY_RAW_BYTES, MAX_SOCKET_PUT_RAW_BYTES, MUTATE_WAIT,
    SOCKET_ERR_FALLBACK_TOO_LARGE, SocketCallOutcome, SocketCopyPayload, SocketQuery, SocketRep,
    SocketReply, query_listener, query_listener_with_timeout,
};
use crate::ops::{
    AppStatus, AuditRow, CmdError, CopyResult, EventRow, ItemSummary, ListResult, Offer, PathCheck,
    PutResult, ShelfOps, StalenessStatus, StatusResult, WhyResult,
};

const DEFAULT_LIMIT: u64 = 20;
const PREVIEW_CHARS: usize = 80;

/// The outcome of a command.
#[derive(Debug)]
pub struct Reply {
    /// Everything, for `--json`.
    pub json: Value,
    /// Shelf's own words, printed on stdout. Never holds anything a clip says.
    pub text: String,
    /// What clips say, printed after `text`: the content of one, or lines and JSON that describe
    /// some. A list cannot part each preview from the ID beside it without making the reader match
    /// them up again, and a slip there copies or deletes the wrong clip. Instead [`one_line`] keeps
    /// a preview from starting a line or a column of its own.
    pub body: Option<String>,
    /// Things the caller should know that are not the answer. The CLI prints them on stderr.
    pub notes: Vec<String>,
    pub exit_code: u8,
}

impl Reply {
    fn new(result: &impl Serialize, text: String) -> Result<Self, CmdError> {
        Ok(Self {
            json: serde_json::to_value(result)
                .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))?,
            text,
            body: None,
            notes: Vec::new(),
            exit_code: 0,
        })
    }

    fn about_clips(result: &impl Serialize, lines: String) -> Result<Self, CmdError> {
        let mut reply = Self::new(result, String::new())?;
        reply.body = Some(lines);
        Ok(reply)
    }
}

/// Attempts a fast path over `shelf.sock` so warm `Shelf.app` handles `latest`, `list`, `search`,
/// `get --meta`, `put`, and `copy` without opening SQLite. Returns `None` whenever the socket is
/// unavailable, the listener predates the query RPC, `--fake-platform` is active for mutating
/// commands, or arguments/sizes require the local SQLite path.
#[must_use]
pub fn try_socket_query(
    data_dir: &Path,
    command: &Command,
    args: &Args,
    agent: Option<&str>,
    now: u64,
) -> Option<Result<Reply, CmdError>> {
    let fake_platform = std::env::args_os().any(|a| a == "--fake-platform");
    let agent = agent.map(ToOwned::to_owned);
    match command.name {
        "put" if !fake_platform => {
            return try_socket_put(data_dir, args, agent);
        }
        "copy" if !fake_platform => return try_socket_copy(data_dir, args, agent),
        "get"
            if args.switch("meta")
                && !args.switch("raw")
                && args.text("out").is_none()
                && !args.switch("force")
                && args.text("type").is_none() =>
        {
            let id = ItemId::from_str(args.text("id").unwrap_or("latest")).ok()?;
            let query = SocketQuery::Get { id, agent };
            return match query_listener(data_dir, &query)? {
                SocketReply::Ok { payload_json } => {
                    let item: ItemSummary = serde_json::from_str(&payload_json).ok()?;
                    let mut reply = match Reply::new(&item, String::new()) {
                        Ok(r) => r,
                        Err(e) => return Some(Err(e)),
                    };
                    reply.body = Some(format!("{}\n", reply.json));
                    Some(Ok(reply))
                }
                SocketReply::Err { message, code } => Some(Err(wire_error(code, message)?)),
            };
        }
        _ => {}
    }

    let count =
        |name, default| usize::try_from(args.count(name).unwrap_or(default)).unwrap_or(usize::MAX);
    let (query, is_latest) = match command.name {
        "latest" if !args.switch("live") => (
            SocketQuery::Latest {
                kind: args.kind(),
                agent,
            },
            true,
        ),
        "list"
            if args.text("app").is_none()
                && args.text("site").is_none()
                && args.text("lang").is_none()
                && args.text("device").is_none()
                && !args.switch("saved")
                && !args.switch("from-agent")
                && !args.switch("has-page")
                && !args.switch("away") =>
        {
            (
                SocketQuery::List {
                    limit: count("limit", DEFAULT_LIMIT),
                    offset: count("offset", 0),
                    kind: args.kind(),
                    agent,
                },
                false,
            )
        }
        "search"
            if args.text("app").is_none()
                && args.text("site").is_none()
                && args.text("lang").is_none()
                && args.text("device").is_none()
                && !args.switch("saved")
                && !args.switch("from-agent")
                && !args.switch("has-page")
                && !args.switch("away")
                && args.kind().is_none() =>
        {
            let words = args.text("query")?;
            if words.trim().is_empty() || mistyped_filter(words).is_some() {
                return None;
            }
            (
                SocketQuery::Search {
                    text: words.to_owned(),
                    limit: count("limit", DEFAULT_LIMIT),
                    offset: count("offset", 0),
                    agent,
                },
                false,
            )
        }
        _ => return None,
    };

    match query_listener(data_dir, &query)? {
        SocketReply::Ok { payload_json } if is_latest => {
            let item: ItemSummary = serde_json::from_str(&payload_json).ok()?;
            Some(Reply::about_clips(&item, line(&item, now)))
        }
        SocketReply::Ok { payload_json } => {
            let found: ListResult = serde_json::from_str(&payload_json).ok()?;
            let mut reply = match Reply::about_clips(
                &found,
                found.items.iter().map(|item| line(item, now)).collect(),
            ) {
                Ok(r) => r,
                Err(e) => return Some(Err(e)),
            };
            if found.items.is_empty() {
                reply.notes.push("nothing found".to_owned());
                reply.exit_code = 3;
            }
            Some(Ok(reply))
        }
        SocketReply::Err { message, code } => Some(Err(wire_error(code, message)?)),
    }
}

fn wire_error_code(code: i32) -> Option<WireErrorCode> {
    match code {
        2 => Some(WireErrorCode::InvalidArgument),
        3 => Some(WireErrorCode::NotFound),
        4 => Some(WireErrorCode::PolicyDenied),
        5 => Some(WireErrorCode::ClipboardUnavailable),
        _ => None,
    }
}

fn wire_error(code: i32, message: String) -> Option<CmdError> {
    Some(CmdError::new(wire_error_code(code)?, message))
}

fn wire_error_or_internal(code: i32, message: String) -> CmdError {
    CmdError::new(
        wire_error_code(code).unwrap_or(WireErrorCode::Internal),
        message,
    )
}

#[cfg(target_os = "macos")]
fn native_clipboard() -> Box<dyn shelf_platform::ClipboardBackend> {
    Box::new(shelf_platform::MacClipboard::general())
}

#[cfg(target_os = "linux")]
fn native_clipboard() -> Box<dyn shelf_platform::ClipboardBackend> {
    Box::new(shelf_platform::LinuxClipboard::outliving_process())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn native_clipboard() -> Box<dyn shelf_platform::ClipboardBackend> {
    Box::new(shelf_platform::FakePlatform::new())
}

fn try_socket_put(
    data_dir: &Path,
    args: &Args,
    agent: Option<String>,
) -> Option<Result<Reply, CmdError>> {
    if args.text("path").is_some() || args.text("base64").is_some() {
        return None;
    }
    let (bytes, file_name, source_path, hint_path) = match (args.text("text"), args.text("file")) {
        (None, Some(file_arg)) => {
            let path = Path::new(file_arg);
            let meta = std::fs::metadata(path).ok()?;
            if !meta.is_file() || meta.len() > MAX_SOCKET_PUT_RAW_BYTES as u64 {
                return None;
            }
            let bytes = files::read(path).ok()?;
            let file_name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned());
            (bytes, file_name, Some(path.to_path_buf()), None)
        }
        (Some(text), None) if text != "-" => {
            if text.len() > MAX_SOCKET_PUT_RAW_BYTES {
                return None;
            }
            let hint_path = (!text.contains('\n') && Path::new(text).is_file()).then_some(text);
            (text.as_bytes().to_vec(), None, None, hint_path)
        }
        // Leave stdin unconsumed and conflicting args to the SQLite path.
        _ => return None,
    };
    let in_reply_to = match args
        .text("in-reply-to")
        .map(|raw| {
            ItemId::from_str(raw.trim()).map_err(|_| {
                CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!("--in-reply-to must be a full clip UUID; got {raw}"),
                )
            })
        })
        .transpose()
    {
        Ok(id) => id,
        Err(e) => return Some(Err(e)),
    };
    let declared = match args.text("type").map(resolve_type).transpose() {
        Ok(d) => d,
        Err(e) => return Some(Err(e)),
    };
    let raw_reps = match representations(bytes, declared, file_name.as_deref()) {
        Ok(r) => r,
        Err(e) => return Some(Err(e)),
    };
    let total_raw = raw_reps
        .iter()
        .map(|rep| rep.bytes.len())
        .fold(0usize, usize::saturating_add);
    if total_raw > MAX_SOCKET_PUT_RAW_BYTES {
        return None;
    }
    let copy = args.switch("copy");
    let explicit_agent =
        agent.is_some() || std::env::var("SHELF_AGENT").is_ok_and(|v| !v.trim().is_empty());
    let agent_name = agent.as_deref().unwrap_or("cli");
    let agent_src = shelf_core::agent_source_app(agent_name);
    let actor = crate::provenance::detect_actor(
        agent_name,
        explicit_agent,
        false,
        Some(agent_src.bundle_id),
    );
    let primary_bytes = raw_reps.first().map(|r| r.bytes.as_slice());
    let provenance = crate::provenance::collect_provenance(
        source_path.as_deref(),
        primary_bytes,
        in_reply_to,
        true,
    );
    let query = SocketQuery::Put {
        reps: raw_reps
            .iter()
            .map(|rep| SocketRep::from_raw(rep.uti.clone(), &rep.bytes))
            .collect(),
        title: args.text("title").map(str::to_owned).or(file_name),
        save: args.switch("save"),
        copy,
        agent,
        actor: Some(Box::new(actor)),
        provenance: provenance.map(Box::new),
    };
    match query_listener_with_timeout(data_dir, &query, MUTATE_WAIT) {
        SocketCallOutcome::Unavailable => None,
        SocketCallOutcome::TimedOut => Some(Err(CmdError::new(
            WireErrorCode::Internal,
            "timed out waiting for Shelf.app to store clip",
        ))),
        SocketCallOutcome::Reply(SocketReply::Err { code, message }) => {
            if code == i32::from(SOCKET_ERR_FALLBACK_TOO_LARGE) {
                return None;
            }
            Some(Err(wire_error_or_internal(code, message)))
        }
        SocketCallOutcome::Reply(SocketReply::Ok { payload_json }) => {
            let mut done: PutResult = serde_json::from_str(&payload_json).ok()?;
            if copy {
                let live: Vec<ClipboardRepresentation> = raw_reps
                    .into_iter()
                    .map(|rep| ClipboardRepresentation {
                        uti: rep.uti,
                        bytes: rep.bytes,
                    })
                    .collect();
                let copy_err = native_clipboard()
                    .write_representations(&live, true)
                    .err()
                    .map(|e| e.to_string());
                done.copied_to_clipboard = copy_err.is_none();
                done.copy_error = copy_err;
            }
            let mut reply = match Reply::new(&done, format!("{}\n", done.item.id)) {
                Ok(r) => r,
                Err(e) => return Some(Err(e)),
            };
            if done.deduplicated {
                reply
                    .notes
                    .push("already on the shelf; moved to the top".to_owned());
            }
            if let Some(why) = &done.copy_error {
                reply.notes.push(format!(
                    "stored, but not copied: no clipboard here ({why}). Do not put it again"
                ));
                reply.exit_code = 5;
            }
            if let Some(hint_text) = hint_path {
                reply.notes.push(format!(
                    "stored the words {hint_text}, not the file; use --file for that"
                ));
            }
            Some(Ok(reply))
        }
    }
}

fn try_socket_copy(
    data_dir: &Path,
    args: &Args,
    agent: Option<String>,
) -> Option<Result<Reply, CmdError>> {
    let query = SocketQuery::Copy {
        target: args.text("id").unwrap_or("latest").to_owned(),
        plain_only: args.switch("plain"),
        agent,
        max_bytes: MAX_SOCKET_COPY_RAW_BYTES,
    };
    match query_listener_with_timeout(data_dir, &query, MUTATE_WAIT) {
        SocketCallOutcome::Unavailable => None,
        SocketCallOutcome::TimedOut => Some(Err(CmdError::new(
            WireErrorCode::Internal,
            "timed out waiting for Shelf.app to copy clip",
        ))),
        SocketCallOutcome::Reply(SocketReply::Err { code, .. })
            if code == i32::from(SOCKET_ERR_FALLBACK_TOO_LARGE) =>
        {
            None
        }
        SocketCallOutcome::Reply(SocketReply::Err { code, message }) => {
            Some(Err(wire_error_or_internal(code, message)))
        }
        SocketCallOutcome::Reply(SocketReply::Ok { payload_json }) => {
            let payload: SocketCopyPayload = serde_json::from_str(&payload_json).ok()?;
            let mut items = Vec::with_capacity(payload.items.len());
            for pb_item in payload.items {
                let mut reps = Vec::with_capacity(pb_item.len());
                for rep in pb_item {
                    let (uti, bytes) = rep.into_raw().ok()?;
                    reps.push(ClipboardRepresentation { uti, bytes });
                }
                items.push(reps);
            }
            let representations_written = items.iter().map(Vec::len).sum();
            let change_count = match native_clipboard().write_items(&items, true) {
                Ok(cc) => cc,
                Err(err) => {
                    return Some(Err(CmdError::new(
                        WireErrorCode::ClipboardUnavailable,
                        err.to_string(),
                    )));
                }
            };
            let done = CopyResult {
                item_id: payload.item_id,
                plain_only: payload.plain_only,
                representations_written,
                change_count,
            };
            Some(Reply::new(&done, format!("copied {}\n", done.item_id)))
        }
    }
}

/// Runs any command that needs only a store and a clipboard. `asked_by` is where it came from.
pub fn run(
    ops: &mut ShelfOps<'_>,
    command: &Command,
    args: &Args,
    asked_by: Surface,
) -> Result<Reply, CmdError> {
    let now = ops.clock.now_unix_ms();
    let id = args.text("id").unwrap_or("latest");
    match command.name {
        "latest" => {
            let item = ops.latest(args.kind(), args.switch("live"))?;
            Reply::about_clips(&item, line(&item, now))
        }
        "capture" => match ops.capture_live()? {
            Some(item) => Reply::about_clips(&item, line(&item, now)),
            None => Err(CmdError::new(
                WireErrorCode::NotFound,
                "nothing captured: the clipboard is empty, marked private, or was filled by Shelf",
            )),
        },
        "list" => find(ops, args, AgentAction::List, asked_by, now),
        "search" => find(ops, args, AgentAction::Search, asked_by, now),
        "get" if args.switch("meta") => {
            let item = ops.describe(id)?;
            let mut reply = Reply::new(&item, String::new())?;
            if let Ok(parsed_id) = ItemId::from_str(&item.id)
                && let Ok((actor, provenance)) = ops.store.item_provenance(parsed_id)
            {
                if let Some(actor) = actor
                    && let Ok(val) = serde_json::to_value(&actor)
                {
                    reply.json["actor"] = val;
                }
                if let Some(prov) = provenance {
                    if let Some(sref) = &prov.source_ref {
                        let verdict = crate::provenance::verify_source_ref(sref, None);
                        reply.json["staleness_verdict"] = serde_json::json!(verdict);
                    }
                    if let Ok(val) = serde_json::to_value(&prov) {
                        reply.json["provenance"] = val;
                    }
                }
            }
            reply.body = Some(format!("{}\n", reply.json));
            Ok(reply)
        }
        "get" => get(ops, args, id),
        "put" => put(ops, args, asked_by),
        "copy" => {
            let done = ops.copy(id, args.switch("plain"))?;
            Reply::new(&done, format!("copied {}\n", done.item_id))
        }
        "save" | "unsave" => {
            let saved = command.name == "save" && args.switch_or("saved", true);
            let item = ops.set_saved(id, saved)?;
            let word = if saved { "saved" } else { "unsaved" };
            Reply::new(&item, format!("{word} {}\n", item.id))
        }
        "delete" => {
            let (id, unfinished) = ops.delete(id, asked_by == Surface::Cli)?;
            let mut reply = Reply::new(
                &serde_json::json!({ "deleted_id": id }),
                format!("deleted {id}\n"),
            )?;
            if let Some(why) = unfinished {
                reply.notes.push(format!(
                    "traces of it are still on this disk ({why}); Shelf removes them as soon as it can"
                ));
            }
            Ok(reply)
        }
        "status" if args.switch("timings") => timings(&ops.data_dir),
        "status" => {
            let status = ops.status()?;
            Reply::new(&status, status_text(&status))
        }
        "why" => {
            let why = ops.why(id)?;
            Reply::about_clips(&why, why_text(&why, now))
        }
        "events" if args.switch("clear") => {
            if args.count("limit").is_some() {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    "--limit cannot be used with --clear",
                ));
            }
            ops.clear_events()?;
            Reply::new(
                &serde_json::json!({ "cleared": true }),
                "cleared local clip events\n".to_owned(),
            )
        }
        "events" => {
            let limit = args.count("limit").unwrap_or(50);
            let rows = ops.events(usize::try_from(limit).unwrap_or(usize::MAX))?;
            Reply::about_clips(&rows, rows.iter().map(|row| event_line(row, now)).collect())
        }
        "audit" => {
            let limit = args.count("limit").unwrap_or(50);
            let rows = ops.audit(usize::try_from(limit).unwrap_or(usize::MAX))?;
            Reply::new(&rows, rows.iter().map(|row| audit_line(row, now)).collect())
        }
        other => Err(CmdError::new(
            WireErrorCode::Internal,
            format!("{other} cannot run here"),
        )),
    }
}

/// The one way a list or search is asked for, from flags or from MCP.
const AGENT_DEFAULT_WINDOW_MS: u64 = 24 * 60 * 60 * 1_000;

fn find(
    ops: &mut ShelfOps<'_>,
    args: &Args,
    action: AgentAction,
    asked_by: Surface,
    now: u64,
) -> Result<Reply, CmdError> {
    let words = args.text("query").unwrap_or_default();
    let mut query = ops.store.parse_query(words, ops.clock)?;
    if let Some(slip) = mistyped_filter(words) {
        return Err(CmdError::new(WireErrorCode::InvalidArgument, slip));
    }
    query.kind = args.kind().or(query.kind);
    if let Some(lang) = args.text("lang") {
        let parsed = CodeLanguage::from_str(lang).map_err(|_| {
            CmdError::new(
                WireErrorCode::InvalidArgument,
                format!(
                    "--lang must be a known language such as rust, python, ts or json; got {lang}"
                ),
            )
        })?;
        query.lang = Some(parsed);
    }
    query.app = args.text("app").map(str::to_lowercase).or(query.app);
    let site = args.text("site").map(site_filter);
    query.site = site.filter(|site| !site.is_empty()).or(query.site);
    query.device = args.text("device").map(str::to_lowercase).or(query.device);
    query.saved_only |= args.switch("saved");
    query.agent_only |= args.switch("from-agent");
    query.has_page |= args.switch("has-page");
    query.away_only |= args.switch("away");
    if action == AgentAction::Search && query == ParsedQuery::default() {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "search needs a word or a filter; list shows everything",
        ));
    }
    // Narrow default MCP reads to recent 24h + all saved clips unless the caller opts into full
    // history or supplies an explicit date/saved scope.
    if asked_by == Surface::Mcp
        && !args.switch("all-history")
        && !query.saved_only
        && query.after_ms.is_none()
        && query.before_ms.is_none()
    {
        query.recent_or_saved_after_ms = Some(now.saturating_sub(AGENT_DEFAULT_WINDOW_MS));
    }
    let count =
        |name, default| usize::try_from(args.count(name).unwrap_or(default)).unwrap_or(usize::MAX);
    let found = ops.search(
        &query,
        count("limit", DEFAULT_LIMIT),
        count("offset", 0),
        action,
    )?;
    let mut reply = Reply::about_clips(
        &found,
        found.items.iter().map(|item| line(item, now)).collect(),
    )?;
    if found.items.is_empty() {
        reply.notes.push("nothing found".to_owned());
        reply.exit_code = 3;
    }
    Ok(reply)
}

/// `type:imge` or `lang:rsut` would otherwise be searched for as a word and quietly find nothing.
fn mistyped_filter(words: &str) -> Option<String> {
    if words.contains('"') {
        return None;
    }
    for word in words.split_whitespace() {
        let Some((name, value)) = word.split_once(':') else {
            continue;
        };
        match name.to_ascii_lowercase().as_str() {
            "type" | "kind" if value.parse::<ContentKind>().is_err() => {
                return Some(format!(
                    "{word} is not a kind; use text, code, link, image, file or colour"
                ));
            }
            "lang" | "l" if value.parse::<CodeLanguage>().is_err() => {
                return Some(format!(
                    "{word} is not a known language; use rust, python, ts, js, sql, json, shell, diff, etc."
                ));
            }
            _ => {}
        }
    }
    None
}

fn get(ops: &mut ShelfOps<'_>, args: &Args, id: &str) -> Result<Reply, CmdError> {
    let got = ops.get(id, args.text("type"))?;
    let size = size(got.byte_size);
    let mut reply = Reply::new(&got, String::new())?;
    if let Some(path) = &got.path {
        let path = path.display();
        if got.truncated {
            reply.notes.push(format!(
                "this is only the beginning; all {size} are in {path}"
            ));
        } else {
            reply.text = format!("{path}\n");
            reply.notes.push(format!(
                "{size} of {}, kept there for a day",
                type_name(&got.mime)
            ));
        }
    }
    for warning in
        crate::provenance::scan_secret_warnings(got.text.as_deref(), got.item.source_url.as_deref())
    {
        reply.notes.push(warning);
    }
    reply.body = got.text;
    Ok(reply)
}

fn put(ops: &mut ShelfOps<'_>, args: &Args, asked_by: Surface) -> Result<Reply, CmdError> {
    let bad = |message: &str| CmdError::new(WireErrorCode::InvalidArgument, message);
    let declared = args.text("type").map(resolve_type).transpose()?;
    let given = ["text", "file", "path", "base64"]
        .into_iter()
        .filter_map(|name| args.text(name).map(|value| (name, value)))
        .collect::<Vec<_>>();
    let [(source, value)] = given[..] else {
        return Err(bad("put needs exactly one of text, a file, or content"));
    };
    let path = Path::new(value);
    let bytes = match source {
        "text" => value.as_bytes().to_vec(),
        "file" => files::read(path)?,
        "path" => files::read_offered(path, &ops.data_dir, std::env::home_dir().as_deref())?,
        _ if declared.is_none() => return Err(bad("base64 needs type, such as image/png")),
        _ => decode_base64(value)?,
    };
    put_bytes_with_surface(
        ops,
        args,
        bytes,
        matches!(source, "file" | "path").then_some(path),
        asked_by,
    )
}

/// Stores `bytes`, from a file when `path` is given. The CLI also calls this for stdin.
pub fn put_bytes(
    ops: &mut ShelfOps<'_>,
    args: &Args,
    bytes: Vec<u8>,
    path: Option<&Path>,
) -> Result<Reply, CmdError> {
    put_bytes_with_surface(ops, args, bytes, path, Surface::Cli)
}

fn put_bytes_with_surface(
    ops: &mut ShelfOps<'_>,
    args: &Args,
    bytes: Vec<u8>,
    path: Option<&Path>,
    asked_by: Surface,
) -> Result<Reply, CmdError> {
    let file_name = path
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned());
    let declared = args.text("type").map(resolve_type).transpose()?;
    let in_reply_to = args
        .text("in-reply-to")
        .map(|raw| {
            ItemId::from_str(raw.trim()).map_err(|_| {
                CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!("--in-reply-to must be a full clip UUID; got {raw}"),
                )
            })
        })
        .transpose()?;
    let explicit_agent = args.text("agent").is_some()
        || std::env::var("SHELF_AGENT").is_ok_and(|v| !v.trim().is_empty());
    let done = ops.put(Offer {
        representations: representations(bytes, declared, file_name.as_deref())?,
        title: args.text("title").map(str::to_owned).or(file_name),
        save: args.switch("save"),
        copy: args.switch("copy"),
        source_path: path.map(Path::to_path_buf),
        in_reply_to,
        explicit_agent,
        is_mcp: asked_by == Surface::Mcp,
    })?;
    let mut reply = Reply::new(&done, format!("{}\n", done.item.id))?;
    if done.deduplicated {
        reply
            .notes
            .push("already on the shelf; moved to the top".to_owned());
    }
    if let Some(why) = &done.copy_error {
        reply.notes.push(format!(
            "stored, but not copied: no clipboard here ({why}). Do not put it again"
        ));
        reply.exit_code = 5;
    }
    Ok(reply)
}

fn decode_base64(text: &str) -> Result<Vec<u8>, CmdError> {
    use base64::Engine;
    let packed: String = text.split_whitespace().collect();
    base64::engine::general_purpose::STANDARD
        .decode(packed)
        .map_err(|e| CmdError::new(WireErrorCode::InvalidArgument, format!("bad base64: {e}")))
}

/// `ID  age  kind  app  preview`, separated by tabs.
fn line(item: &ItemSummary, now: u64) -> String {
    let app = item.source_app.as_deref().unwrap_or("-");
    format!(
        "{}\t{}\t{}{}\t{}\t{}\n",
        item.short_id,
        age(item.updated_at_ms, now),
        item.kind,
        if item.is_saved { "*" } else { "" },
        one_line(app.strip_prefix("Agent · ").unwrap_or(app)),
        label(item)
    )
}

fn label(item: &ItemSummary) -> String {
    let preview = one_line(&item.preview_text);
    let title = item.title.as_deref().map(one_line).filter(|title| {
        // Shelf titles code with its language and links with their host. Neither adds anything.
        let is_language = serde_json::from_value::<shelf_protocol::CodeMeta>(item.details.clone())
            .is_ok_and(|code| code.language.label() == title);
        !title.is_empty() && !preview.contains(title.as_str()) && !is_language
    });
    match (title, preview.is_empty()) {
        (Some(title), false) => format!("{title}: {preview}"),
        (Some(title), true) => title,
        (None, false) => preview,
        (None, true) => item.representations.first().map_or_else(
            || "(empty)".to_owned(),
            |rep| {
                let bytes = usize::try_from(rep.byte_size).unwrap_or(usize::MAX);
                format!("({}, {})", one_line(&rep.uti), size(bytes))
            },
        ),
    }
}

/// Clip text comes from anywhere, so control characters are dropped as well as line breaks, and
/// so is what would hide or reorder the rest.
fn one_line(text: &str) -> String {
    let mut out = String::new();
    let shown: String = text.chars().filter(|c| !is_trick(*c)).collect();
    let words = shown
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty());
    let mut room = PREVIEW_CHARS;
    for word in words {
        let gap = usize::from(!out.is_empty());
        let length = word.chars().count() + gap;
        if gap == 1 {
            out.push(' ');
        }
        if length > room {
            out.extend(word.chars().take(room.saturating_sub(gap)));
            out.push('…');
            return out;
        }
        out.push_str(word);
        room -= length;
    }
    out
}

/// Characters nobody can see that hide text or turn its direction round. The two joiners are
/// not among them: emoji, Persian and several Indian scripts need those.
fn is_trick(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{61c}'
            | '\u{180e}'
            | '\u{200b}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

fn age(then: u64, now: u64) -> String {
    let seconds = now.saturating_sub(then) / 1000;
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3_600 => format!("{}m", seconds / 60),
        3_600..86_400 => format!("{}h", seconds / 3_600),
        _ => format!("{}d", seconds / 86_400),
    }
}

fn size(bytes: usize) -> String {
    match bytes {
        0..1_000 => format!("{bytes} bytes"),
        1_000..1_000_000 => format!("{} KB", bytes / 1_000),
        _ => format!("{}.{} MB", bytes / 1_000_000, bytes % 1_000_000 / 100_000),
    }
}

/// What the app wrote about its own waits. Durations only.
fn timings(data_dir: &Path) -> Result<Reply, CmdError> {
    let file = data_dir.join("timings.json");
    let internal = |e: String| CmdError::new(WireErrorCode::Internal, e);
    let text = std::fs::read_to_string(&file).map_err(|_| {
        CmdError::new(
            WireErrorCode::NotFound,
            "no timings yet: the app writes them while it rests",
        )
    })?;
    let all: BTreeMap<String, Vec<f64>> =
        serde_json::from_str(&text).map_err(|e| internal(e.to_string()))?;
    let mut lines = String::from("wait        times   median ms     p99 ms\n");
    for (name, took) in &all {
        let mut took = took.clone();
        took.sort_by(f64::total_cmp);
        // The smallest one that this share of them do not exceed.
        let at = |percent: usize| {
            let rank = (took.len() * percent).div_ceil(100).max(1);
            took.get(rank - 1)
                .map_or_else(|| "-".to_owned(), |ms| format!("{ms:.1}"))
        };
        lines.push_str(&format!(
            "{name:10} {:6} {:>11} {:>10}\n",
            took.len(),
            at(50),
            at(99)
        ));
    }
    Reply::new(&all, lines)
}

fn app_text(app: &AppStatus) -> String {
    let running = match (app.pid, &app.program) {
        (Some(pid), Some(program)) if app.outdated => {
            format!("an older version is running, process {pid}, {program}")
        }
        (Some(pid), Some(program)) => format!("running, process {pid}, {program}"),
        _ => "not running".to_owned(),
    };
    let shortcut = match app.shortcuts.as_slice() {
        [] => format!("none: {}", app.shortcut_note),
        keys => format!("{} ({})", keys.join(", "), app.shortcut_note),
    };
    let copies = match app.other_copies.as_slice() {
        [] => String::new(),
        pids => {
            let pids: Vec<String> = pids.iter().map(ToString::to_string).collect();
            format!(
                "copies     {} more running, process {}, which should not be; restart the service\n",
                pids.len(),
                pids.join(" and ")
            )
        }
    };
    format!("app        {running}\nshortcut   {shortcut}\n{copies}")
}

fn status_text(status: &StatusResult) -> String {
    let yes = |allowed: bool| if allowed { "yes" } else { "no" };
    let policy = &status.agent_policy;
    let app = status.app.as_ref().map(app_text).unwrap_or_default();
    format!(
        "version    {}\ndata       {}\nclips      {} ({} saved)\nclipboard  {}\nagents     read {}, add {}, write the clipboard {}\n{app}",
        status.version,
        status.data_dir,
        status.stats.active_items,
        status.stats.saved_items,
        if status.clipboard_change_count.is_some() {
            "available"
        } else {
            "none here"
        },
        yes(policy.allow_read),
        yes(policy.allow_put),
        yes(policy.allow_live_clipboard_write),
    )
}

fn audit_line(row: &AuditRow, now: u64) -> String {
    format!(
        "{}\t{}\t{}\t{}\t{}\n",
        age(row.timestamp_ms, now),
        one_line(&row.agent_name),
        row.action,
        row.item_id.as_deref().unwrap_or("-"),
        one_line(row.detail.as_deref().unwrap_or("")),
    )
}

fn event_line(row: &EventRow, now: u64) -> String {
    format!(
        "{}\t{}\t{}\t{}\t{}\n",
        age(row.at_ms, now),
        row.kind,
        row.item_id.as_deref().unwrap_or("-"),
        one_line(row.app_name.as_deref().unwrap_or("-")),
        one_line(row.detail.as_deref().unwrap_or("")),
    )
}

fn clean_field(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if is_trick(ch) {
            continue;
        }
        if ch.is_whitespace() || ch.is_control() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }
    out
}

fn utc_time(ms: u64) -> String {
    let secs = i64::try_from(ms / 1_000).unwrap_or(0);
    format_utc_timestamp(secs)
}

fn why_text(why: &WhyResult, now: u64) -> String {
    let mut out = format!("id         {} ({})\n", why.id, why.short_id);
    let mut flags = vec![why.kind.as_str()];
    if why.is_saved {
        flags.push("saved");
    }
    if why.is_local_only {
        flags.push("local-only");
    }
    out.push_str(&format!("kind       {}\n", flags.join(", ")));
    out.push_str(&format!(
        "copied     {} ({} ago)\n",
        utc_time(why.created_at_ms),
        age(why.created_at_ms, now)
    ));
    if why.updated_at_ms != why.created_at_ms {
        out.push_str(&format!(
            "updated    {} ({} ago)\n",
            utc_time(why.updated_at_ms),
            age(why.updated_at_ms, now)
        ));
    }
    match (&why.source_app, &why.source_bundle_id) {
        (Some(app), Some(bundle)) => {
            out.push_str(&format!(
                "app        {} ({})\n",
                clean_field(app),
                clean_field(bundle)
            ));
        }
        (Some(app), None) => out.push_str(&format!("app        {}\n", clean_field(app))),
        (None, Some(bundle)) => out.push_str(&format!("app        {}\n", clean_field(bundle))),
        (None, None) => out.push_str("app        -\n"),
    }
    out.push_str(&format!("device     {}\n", clean_field(&why.origin_device)));
    if let Some(url) = &why.source_url {
        out.push_str(&format!("page       {}\n", clean_field(url)));
    }
    if let Some(ctx) = &why.context {
        if let Some(window) = &ctx.window_title {
            out.push_str(&format!("window     {}\n", clean_field(window)));
        }
        if let Some(doc) = &ctx.document_path {
            out.push_str(&format!("document   {}\n", clean_field(doc)));
        }
        match (&ctx.git_repo, &ctx.git_branch) {
            (Some(repo), Some(branch)) => {
                out.push_str(&format!(
                    "repo       {} ({})\n",
                    clean_field(repo),
                    clean_field(branch)
                ));
            }
            (Some(repo), None) => out.push_str(&format!("repo       {}\n", clean_field(repo))),
            (None, Some(branch)) => out.push_str(&format!("branch     {}\n", clean_field(branch))),
            (None, None) => {}
        }
        if let Some(title) = &ctx.page_title {
            out.push_str(&format!("title      {}\n", clean_field(title)));
        }
    }
    let noun = if why.trail.paste_count == 1 {
        "time"
    } else {
        "times"
    };
    if let Some(last_ms) = why.trail.last_pasted_ms {
        out.push_str(&format!(
            "pasted     {} {noun} (last {} ago)\n",
            why.trail.paste_count,
            age(last_ms, now)
        ));
    } else {
        out.push_str(&format!("pasted     {} {noun}\n", why.trail.paste_count));
    }
    if !why.trail.recent_targets.is_empty() {
        let targets: Vec<String> = why
            .trail
            .recent_targets
            .iter()
            .map(|t| clean_field(t))
            .collect();
        out.push_str(&format!("targets    {}\n", targets.join(", ")));
    }
    if let Some(actor) = &why.actor {
        let label = actor.attestation.plain_label(Some(&why.origin_device));
        out.push_str(&format!("actor      {} ({label})\n", actor.kind.as_str()));
    }
    if let Some(prov) = &why.provenance {
        if let Some(repo) = &prov.repo {
            let branch = prov.branch.as_deref().unwrap_or("-");
            let commit = prov.commit_short.as_deref().unwrap_or("-");
            let dirty = match prov.dirty {
                Some(true) => " dirty",
                _ => "",
            };
            out.push_str(&format!(
                "git        {}@{branch} ({commit}{dirty})\n",
                clean_field(repo)
            ));
        }
        if let Some(parent) = prov.in_reply_to {
            out.push_str(&format!("reply-to   {parent}\n"));
        }
    }
    if let Some(verdict) = why.staleness_verdict {
        out.push_str(&format!("freshness  {verdict}\n"));
    }
    if why.occurrences.len() > 1 {
        out.push_str(&format!(
            "seen       {} occurrences\n",
            why.occurrences.len()
        ));
    }
    for warning in &why.warnings {
        out.push_str(&format!("caution    {warning}\n"));
    }
    for check in &why.staleness {
        out.push_str(&staleness_line(check));
    }
    out
}

fn staleness_line(check: &PathCheck) -> String {
    let label = format!("{:<10}", check.role);
    let state = match check.status {
        StalenessStatus::Unchanged => "unchanged",
        StalenessStatus::Modified => "modified since copied",
        StalenessStatus::Missing => "missing or moved",
    };
    let branch_note = if check.branch_changed {
        let was = check.recorded_branch.as_deref().unwrap_or("none");
        let now = check.current_branch.as_deref().unwrap_or("none");
        format!("; branch {was} -> {now}")
    } else {
        String::new()
    };
    format!(
        "{label} {} ({state}{branch_note})\n",
        clean_field(&check.path)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_are_one_short_line_without_control_characters() {
        assert_eq!(one_line("a\n\tb  c"), "a b c");
        assert_eq!(one_line("\u{1b}[31mred\u{7}"), "[31mred");
        // These reorder or hide text. Joiners stay, because emoji and Persian need them.
        assert_eq!(one_line("a\u{202e}b\u{200b}c\u{e0041} \u{feff}"), "abc");
        assert_eq!(one_line("👩\u{200d}💻"), "👩\u{200d}💻");
        let long = one_line(&"x".repeat(500));
        assert_eq!(long.chars().count(), PREVIEW_CHARS + 1);
        assert_eq!(
            one_line(&"é ".repeat(200)).chars().count(),
            PREVIEW_CHARS + 1
        );
        assert_eq!(age(0, 59_999), "59s");
        assert_eq!(age(0, 7_200_000), "2h");
    }
}
