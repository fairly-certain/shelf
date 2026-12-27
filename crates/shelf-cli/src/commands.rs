//! Runs a parsed command and says what happened, the same way for the CLI and MCP.

use std::collections::BTreeMap;
use std::path::Path;
use std::str::FromStr;

use serde::Serialize;
use serde_json::Value;
use shelf_core::page::site_filter;
use shelf_core::{AgentAction, ParsedQuery, WireErrorCode, format_utc_timestamp};
use shelf_platform::ClipboardRepresentation;
use shelf_protocol::formats::{
    HANDFUL_UTI, SHELF_INTERNAL_UTI, SOURCE_URL_UTI, is_textual_mime, uti_to_mime,
};
use shelf_protocol::{
    CodeLanguage, ContentKind, HandfulManifest, HandfulMember, HandfulPlainSummary, ItemId,
    render_handful_plain_text, validate_handful_role,
};
use shelf_store::{
    AUTO_WAIT_LISTENER_TTL_SECS, EVENT_KIND_TRIGGER, RawRepresentation, RegisterListenerOutcome,
    SearchCursor, ShelfStore, StoreConfig, UnregisterListenerOutcome,
};

use crate::args::{Args, Command, MAX_WAIT_SECS, Surface};
use crate::content::{PLAIN_TEXT, is_plain_text, representations, resolve_type, type_name};
use crate::files;
use crate::ipc::{
    MAX_SOCKET_PUT_RAW_BYTES, MUTATE_WAIT, PushEvent, PushFrame, SOCKET_ERR_FALLBACK_TOO_LARGE,
    ShelfNotifyEvent, SocketCallOutcome, SocketQuery, SocketRep, SocketReply, SubscribeOutcome,
    SubscribeRequest, notify_listener, query_listener, query_listener_with_timeout,
    subscribe_events_cancellable,
};
use crate::ops::{
    AppStatus, AuditRow, CmdError, HandfulMemberResult, ItemSummary, ListResult, Offer,
    PagedListResult, PathCheck, PutResult, ShelfOps, StalenessStatus, StatusResult, WhyResult,
};

const DEFAULT_LIMIT: u64 = 20;
const DEFAULT_FIND_LIMIT: u64 = 10;
const DEFAULT_WAIT_SECS: u64 = 45;
const PREVIEW_CHARS: usize = 60;
const WAIT_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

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
    let count =
        |name, default| usize::try_from(args.count(name).unwrap_or(default)).unwrap_or(usize::MAX);
    match command.name {
        "put" if !fake_platform => {
            return try_socket_put(data_dir, args, agent);
        }
        "find"
            if args.kind().is_none()
                && args.text("app").is_none()
                && args.text("site").is_none()
                && args.text("lang").is_none()
                && args.text("device").is_none()
                && !args.switch("saved")
                && !args.switch("from-agent")
                && !args.switch("has-page")
                && !args.switch("away")
                && !args.switch("meaning")
                && args.text("min-score").is_none() =>
        {
            let raw_words = args.text("query").unwrap_or_default();
            let (cleaned_words, _, saved_token) = strip_find_tokens(raw_words);
            if saved_token || mistyped_filter(&cleaned_words).is_some() {
                return None;
            }
            let query = SocketQuery::Find {
                text: cleaned_words,
                limit: count("limit", DEFAULT_FIND_LIMIT),
                cursor: args.text("cursor").map(str::to_owned),
                agent,
                all_history: true,
            };
            return match query_listener(data_dir, &query)? {
                SocketReply::Ok { payload_json } => {
                    let found: PagedListResult = serde_json::from_str(&payload_json).ok()?;
                    Some(format_paged_find_reply(&found, now))
                }
                SocketReply::Err { message, code } => Some(Err(wire_error(code, message)?)),
            };
        }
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
                    let value: Value = serde_json::from_str(&payload_json).ok()?;
                    // Handful clips need policy-filtered `handful_members` from SQLite.
                    if value
                        .get("representations")
                        .and_then(Value::as_array)
                        .is_some_and(|reps| {
                            reps.iter().any(|rep| {
                                rep.get("uti").and_then(Value::as_str) == Some(HANDFUL_UTI)
                            })
                        })
                    {
                        return None;
                    }
                    let body = format!("{value}\n");
                    Some(Ok(Reply {
                        json: value,
                        text: String::new(),
                        body: Some(body),
                        notes: Vec::new(),
                        exit_code: 0,
                    }))
                }
                SocketReply::Err { message, code } => Some(Err(wire_error(code, message)?)),
            };
        }
        _ => {}
    }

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
                && args.text("cursor").is_none()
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
                && args.text("cursor").is_none()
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
                reply.exit_code = 0;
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
    if args.switch("stdin")
        || !args.list("handful").is_empty()
        || args.text("path").is_some()
        || args.text("base64").is_some()
        || args
            .any_text("idempotency-key", "idempotency_key")
            .is_some()
    {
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
        .any_text("in-reply-to", "in_reply_to")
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
    let raw_reps = match build_put_representations(
        args,
        data_dir,
        bytes,
        declared,
        file_name.as_deref(),
        Surface::Cli,
    ) {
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
            reply.json["copied_live"] = serde_json::json!(done.copied_to_clipboard);
            if let Some(why) = &done.copy_error {
                reply.notes.push(format!(
                    "stored, but not copied: no clipboard here ({why}). Do not put it again"
                ));
                reply.exit_code = 0;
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
        "find" => find(ops, args, AgentAction::Search, asked_by, now, true),
        "list" => find(ops, args, AgentAction::List, asked_by, now, false),
        "search" => find(ops, args, AgentAction::Search, asked_by, now, false),
        "get" if args.switch("meta") => {
            let item = ops.describe(id)?;
            let mut reply = Reply::new(&item, String::new())?;
            if let Ok(parsed_id) = ItemId::from_str(&item.id) {
                if let Ok((actor, provenance)) = ops.store.item_provenance(parsed_id) {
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
                if let Ok(Some(members)) = ops.describe_handful_members(parsed_id)
                    && let Ok(val) = serde_json::to_value(&members)
                {
                    reply.json["handful_members"] = val;
                }
            }
            reply.body = Some(format!("{}\n", reply.json));
            Ok(reply)
        }
        "get" => get(ops, args, id),
        "put" => put(ops, args, asked_by),
        "copy" => {
            let mode = args
                .text("as")
                .or_else(|| args.switch("plain").then_some("plain"));
            let done = ops.copy_as(id, mode)?;
            Reply::new(&done, format!("copied {}\n", done.item_id))
        }
        "undo-copy" => {
            let done = ops.undo_copy()?;
            let text = if done.restored {
                format!(
                    "restored {}\n",
                    done.restored_item_id.as_deref().unwrap_or("-")
                )
            } else {
                format!(
                    "not restored: {}\n",
                    done.reason.as_deref().unwrap_or("nothing to undo")
                )
            };
            Reply::new(&done, text)
        }
        "trigger" => {
            let source = args.text("source").unwrap_or_default();
            let done = ops.trigger(source, args.text("item"), args.text("detail"))?;
            Reply::new(&done, format!("event {}\n", done.seq))
        }
        "wait" => wait_cmd(ops, args, asked_by),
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
        "back" => {
            let target = args.text("target").unwrap_or_default();
            let fake_platform = std::env::args_os().any(|a| a == "--fake-platform");
            let res = crate::back_where::run_back(
                ops.store,
                ops.clock,
                target,
                args.switch("open"),
                fake_platform,
            )?;
            Reply::about_clips(&res, crate::back_where::format_back_text(&res, now))
        }
        "where" => {
            let limit = usize::try_from(args.count("limit").unwrap_or(50)).unwrap_or(50);
            let res = crate::back_where::run_where(ops.store, ops.clock, id, limit)?;
            Reply::about_clips(&res, crate::back_where::format_where_text(&res, now))
        }
        "events" if args.switch("clear") => {
            if args.count("limit").is_some() {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    "--limit cannot be used with --clear",
                ));
            }
            if args.switch("forever") {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    "--forever cannot be used with --clear",
                ));
            }
            if args.switch("follow") {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    "--follow cannot be used with --clear",
                ));
            }
            if args.text("kind").is_some() {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    "--kind cannot be used with --clear",
                ));
            }
            if args.text("source").is_some() {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    "--source cannot be used with --clear",
                ));
            }
            if args.count("after-seq").is_some() {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    "--after-seq cannot be used with --clear",
                ));
            }
            if args.count("timeout-sec").is_some() {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    "--timeout-sec cannot be used with --clear",
                ));
            }
            ops.clear_events()?;
            Reply::new(
                &serde_json::json!({ "cleared": true }),
                "cleared local clip events\n".to_owned(),
            )
        }
        "events" if args.switch("follow") => follow_events_cmd(ops, args),
        "events" if args.switch("forever") => Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "--forever requires --follow",
        )),
        "events" if args.count("after-seq").is_some() => {
            let (kind_filter, source_filter) = parse_event_filters(args)?;
            let after_seq = i64::try_from(args.count("after-seq").unwrap_or(0)).unwrap_or(0);
            let limit = usize::try_from(args.count("limit").unwrap_or(50)).unwrap_or(50);
            let boot_epoch = ops.store.boot_epoch();
            let entries = ops.store.events_after_filtered(
                after_seq,
                kind_filter.as_deref(),
                source_filter.as_deref(),
                limit,
            )?;
            let rows: Vec<serde_json::Value> = entries
                .iter()
                .map(|ev| local_event_json(ev, boot_epoch))
                .collect();
            let body: String = entries
                .iter()
                .map(|ev| {
                    format!(
                        "{}\t{}\t{}\t{}\t{}\n",
                        ev.seq,
                        ev.kind,
                        ev.item_id.map_or_else(|| "-".to_owned(), |i| i.to_string()),
                        one_line(ev.source.as_deref().unwrap_or("-")),
                        one_line(
                            ev.detail
                                .as_deref()
                                .or(ev.actor_name.as_deref())
                                .unwrap_or("")
                        ),
                    )
                })
                .collect();
            Reply::about_clips(&rows, body)
        }
        "events" => {
            let (kind_filter, source_filter) = parse_event_filters(args)?;
            let limit = usize::try_from(args.count("limit").unwrap_or(50)).unwrap_or(usize::MAX);
            let boot_epoch = ops.store.boot_epoch();
            let entries = ops.store.recent_durable_events_filtered(
                kind_filter.as_deref(),
                source_filter.as_deref(),
                limit,
            )?;
            let rows: Vec<serde_json::Value> = entries
                .iter()
                .map(|ev| local_event_json(ev, boot_epoch))
                .collect();
            let body: String = entries
                .iter()
                .map(|ev| {
                    format!(
                        "{}\t{}\t{}\t{}\t{}\n",
                        age(ev.at_ms, now),
                        ev.kind,
                        ev.item_id.map_or_else(|| "-".to_owned(), |i| i.to_string()),
                        one_line(ev.source.as_deref().unwrap_or("-")),
                        one_line(
                            ev.detail
                                .as_deref()
                                .or(ev.actor_name.as_deref())
                                .unwrap_or("")
                        ),
                    )
                })
                .collect();
            Reply::about_clips(&rows, body)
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
    is_find_cmd: bool,
) -> Result<Reply, CmdError> {
    let raw_words = args.text("query").unwrap_or_default();
    let (cleaned_words, all_history_token, saved_token) = strip_find_tokens(raw_words);
    let mut query = ops.store.parse_query(&cleaned_words, ops.clock)?;
    if let Some(slip) = mistyped_filter(&cleaned_words) {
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
    query.saved_only |= args.switch("saved") || saved_token;
    query.agent_only |= args.switch("from-agent");
    query.has_page |= args.switch("has-page");
    query.away_only |= args.switch("away");
    if !is_find_cmd && action == AgentAction::Search && query == ParsedQuery::default() {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "search needs a word or a filter; list shows everything",
        ));
    }
    // Narrow default MCP reads to recent 24h + all saved clips unless the caller opts into full
    // history or supplies an explicit date/saved scope.
    if asked_by == Surface::Mcp
        && !args.switch("all-history")
        && !all_history_token
        && !query.saved_only
        && query.after_ms.is_none()
        && query.before_ms.is_none()
    {
        query.recent_or_saved_after_ms = Some(now.saturating_sub(AGENT_DEFAULT_WINDOW_MS));
    }
    let default_limit = if is_find_cmd {
        DEFAULT_FIND_LIMIT
    } else {
        DEFAULT_LIMIT
    };
    let limit = usize::try_from(args.count("limit").unwrap_or(default_limit)).unwrap_or(usize::MAX);
    let cursor = match args.text("cursor") {
        Some(token) => Some(SearchCursor::decode(token).ok_or_else(|| {
            CmdError::new(
                WireErrorCode::InvalidArgument,
                "invalid pagination cursor; pass the exact next_cursor returned by the previous call",
            )
        })?),
        None => None,
    };
    let mut reply = if cursor.is_some() || is_find_cmd {
        let found = ops.search_paged(&query, limit, cursor, action)?;
        format_paged_find_reply(&found, now)?
    } else {
        let offset = usize::try_from(args.count("offset").unwrap_or(0)).unwrap_or(usize::MAX);
        let found = ops.search(&query, limit, offset, action)?;
        let mut reply = Reply::about_clips(
            &found,
            found.items.iter().map(|item| line(item, now)).collect(),
        )?;
        if found.items.is_empty() {
            reply.notes.push("nothing found".to_owned());
            reply.exit_code = 0;
        }
        reply
    };
    if is_find_cmd && asked_by == Surface::Cli && args.switch("meaning") {
        let min_score = parse_min_score(args)?;
        let free_text = crate::meaning::free_text_query(&query);
        if !free_text.is_empty() {
            let exact_ids = match reply.json["items"].as_array() {
                Some(items) => items
                    .iter()
                    .filter_map(|item| item["id"].as_str())
                    .filter_map(|id| ItemId::from_str(id).ok())
                    .collect(),
                None => std::collections::HashSet::new(),
            };
            let outcome =
                crate::meaning::search_meaning(ops, &query, limit, min_score, &exact_ids)?;
            crate::meaning::apply_meaning_outcome(&mut reply, &outcome, now);
        }
    } else if is_find_cmd && asked_by == Surface::Cli && args.text("min-score").is_some() {
        let _ = parse_min_score(args)?;
    }
    if asked_by == Surface::Mcp {
        reply.notes.clear();
    }
    Ok(reply)
}

fn parse_min_score(args: &Args) -> Result<f32, CmdError> {
    let Some(raw) = args.text("min-score") else {
        return Ok(shelf_store::DEFAULT_MEANING_MIN_SCORE);
    };
    let val = raw.trim().parse::<f32>().map_err(|_| {
        CmdError::new(
            WireErrorCode::InvalidArgument,
            format!("--min-score must be a number from -1.0 to 1.0; got {raw}"),
        )
    })?;
    if !val.is_finite() || !(-1.0..=1.0).contains(&val) {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            format!("--min-score must be a finite number from -1.0 to 1.0; got {raw}"),
        ));
    }
    Ok(val)
}

/// Extracts standalone `all-history` / `all:history` and `saved` tokens without breaking phrases.
fn strip_find_tokens(input: &str) -> (String, bool, bool) {
    let mut kept = Vec::new();
    let mut all_history = false;
    let mut saved = false;
    let mut in_quotes = false;
    for tok in input.split_whitespace() {
        let quotes = tok.bytes().filter(|&b| b == b'"').count();
        if !in_quotes {
            if tok.eq_ignore_ascii_case("all-history") || tok.eq_ignore_ascii_case("all:history") {
                all_history = true;
                continue;
            }
            if tok.eq_ignore_ascii_case("saved") {
                saved = true;
                continue;
            }
        }
        kept.push(tok);
        if quotes % 2 == 1 {
            in_quotes = !in_quotes;
        }
    }
    (kept.join(" "), all_history, saved)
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
    let line_offset = args.count("offset").and_then(|n| usize::try_from(n).ok());
    let line_limit = args.count("limit").and_then(|n| usize::try_from(n).ok());
    let max_bytes = args
        .any_count("max-bytes", "max_bytes")
        .and_then(|n| usize::try_from(n).ok());
    let got = ops.get_with_options(id, args.text("type"), line_offset, line_limit, max_bytes)?;
    let now = ops.clock.now_unix_ms();
    let actor = got
        .actor
        .as_ref()
        .and_then(|a| a.name.as_deref())
        .or(got.item.source_app.as_deref())
        .unwrap_or("-");
    let actor = actor.strip_prefix("Agent · ").unwrap_or(actor);
    let mut header = format!(
        "id={} kind={} age={} actor={}",
        got.item.short_id,
        got.item.kind,
        age(got.item.updated_at_ms, now),
        one_line(actor)
    );
    if let Some(ref act) = got.actor {
        header.push_str(&format!(" ({})", act.attestation.as_str()));
    }
    if let Some(verdict) = got.staleness_verdict {
        header.push_str(&format!(" freshness={verdict}"));
    }
    if let (Some((start, end)), Some(total)) = (got.line_range, got.total_lines) {
        header.push_str(&format!(" lines={start}..{end}/{total}"));
    }
    let size_label = size(got.byte_size);
    if got.spilled {
        header.push_str(&format!(
            " spilled={} ({size_label}, {})",
            type_name(&got.mime),
            got.sha256.as_deref().map_or("-", |s| &s[..s.len().min(12)])
        ));
    }
    header.push('\n');

    let mut reply = Reply::new(&got, header)?;
    if let Some(ref members) = got.handful_members {
        for member in members {
            if let (Some(path), Some(mime)) = (&member.path, &member.mime) {
                let bytes = member.byte_size.unwrap_or(0);
                reply.notes.push(format!(
                    "{} ({}) saved in {} (24h)",
                    size(bytes),
                    type_name(mime),
                    path.display()
                ));
            }
        }
        for warning in &got.warnings {
            reply.notes.push(warning.clone());
        }
        reply.body = Some(format_handful_body(got.item.title.as_deref(), members));
        return Ok(reply);
    }
    if let Some(path) = &got.path {
        let path_str = path.display();
        reply.notes.push(format!(
            "{size_label} of {} saved in {path_str} (24h)",
            type_name(&got.mime)
        ));
    }
    for warning in &got.warnings {
        reply.notes.push(warning.clone());
    }
    reply.body = got.text;
    Ok(reply)
}

fn format_handful_body(title: Option<&str>, members: &[HandfulMemberResult]) -> String {
    let mut out = String::new();
    match title.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => out.push_str(&format!("Handful: {t} ({} items)\n", members.len())),
        None => out.push_str(&format!("Handful ({} items)\n", members.len())),
    }
    for (idx, m) in members.iter().enumerate() {
        let tag = m
            .role
            .as_deref()
            .or_else(|| m.kind.map(ContentKind::as_str))
            .unwrap_or("clip");
        out.push_str(&format!(
            "\n--- {}. [{}] {} ({}) ---\n",
            idx + 1,
            tag,
            m.short_id,
            m.status
        ));
        match m.status {
            "missing" => out.push_str("(missing or erased)\n"),
            _ => {
                if let Some(ref path) = m.path {
                    let mime = m.mime.as_deref().unwrap_or("application/octet-stream");
                    let bytes = m.byte_size.unwrap_or(0);
                    out.push_str(&format!(
                        "[spilled {} B {mime}] {}\n",
                        bytes,
                        path.display()
                    ));
                }
                if let Some(ref text) = m.text {
                    out.push_str(text);
                    if !text.ends_with('\n') {
                        out.push('\n');
                    }
                }
            }
        }
    }
    out
}

/// Shows, enables, or disables mirroring the latest clip to a directory (`shelf mirror`).
pub fn mirror(store: &mut ShelfStore, data_dir: &Path, args: &Args) -> Result<Reply, CmdError> {
    let dir_arg = args.text("dir");
    let off = args.switch("off");
    if off && dir_arg.is_some() {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "pass either DIR or --off, not both",
        ));
    }
    if off {
        store.set_mirror_latest_dir(None)?;
        let notified = notify_listener(data_dir, &ShelfNotifyEvent::MirrorConfigChanged);
        return Reply::new(
            &serde_json::json!({
                "enabled": false,
                "dir": serde_json::Value::Null,
                "listener_notified": notified,
            }),
            "off\n".to_owned(),
        );
    }
    if let Some(raw_dir) = dir_arg {
        let trimmed = raw_dir.trim();
        if trimmed.is_empty() {
            return Err(CmdError::new(
                WireErrorCode::InvalidArgument,
                "mirror directory must not be empty",
            ));
        }
        let expanded = expand_tilde_path(trimmed)?;
        let saved = store.set_mirror_latest_dir(Some(&expanded))?;
        let display = saved
            .as_deref()
            .unwrap_or(expanded.as_path())
            .to_string_lossy()
            .into_owned();
        let notified = notify_listener(data_dir, &ShelfNotifyEvent::MirrorConfigChanged);
        return Reply::new(
            &serde_json::json!({
                "enabled": true,
                "dir": display,
                "listener_notified": notified,
            }),
            format!("{display}\n"),
        );
    }
    match store.mirror_latest_dir() {
        Some(dir) => {
            let display = dir.to_string_lossy().into_owned();
            Reply::new(
                &serde_json::json!({
                    "enabled": true,
                    "dir": display,
                }),
                format!("{display}\n"),
            )
        }
        None => Reply::new(
            &serde_json::json!({
                "enabled": false,
                "dir": serde_json::Value::Null,
            }),
            "off\n".to_owned(),
        ),
    }
}

fn expand_tilde_path(raw: &str) -> Result<std::path::PathBuf, CmdError> {
    if raw == "~" {
        return std::env::home_dir().ok_or_else(|| {
            CmdError::new(
                WireErrorCode::InvalidArgument,
                "cannot expand `~`: home directory is unavailable",
            )
        });
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        let home = std::env::home_dir().ok_or_else(|| {
            CmdError::new(
                WireErrorCode::InvalidArgument,
                "cannot expand `~/`: home directory is unavailable",
            )
        })?;
        return Ok(home.join(rest));
    }
    Ok(std::path::PathBuf::from(raw))
}

fn put(ops: &mut ShelfOps<'_>, args: &Args, asked_by: Surface) -> Result<Reply, CmdError> {
    if !args.list("handful").is_empty() {
        return put_handful(ops, args, asked_by);
    }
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

fn put_handful(ops: &mut ShelfOps<'_>, args: &Args, asked_by: Surface) -> Result<Reply, CmdError> {
    let bad = |message: &str| CmdError::new(WireErrorCode::InvalidArgument, message);
    for conflict in ["text", "file", "path", "base64", "type"] {
        if args.text(conflict).is_some() {
            return Err(bad(&format!(
                "--handful cannot be combined with {conflict}"
            )));
        }
    }
    if args.switch("stdin") {
        return Err(bad("--handful cannot be combined with --stdin"));
    }
    if args.any_switch("also-html-from-md", "also_html_from_md") {
        return Err(bad("--handful cannot be combined with --also-html-from-md"));
    }

    let mut raw_specs = Vec::new();
    for entry in args.list("handful") {
        let Some(raw) = entry.as_str() else {
            return Err(bad("handful entries must be strings of the form ID[:ROLE]"));
        };
        for part in raw.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                return Err(bad("handful member reference must not be empty"));
            }
            raw_specs.push(trimmed.to_owned());
        }
    }
    if raw_specs.is_empty() {
        return Err(bad("handful must contain at least one member clip"));
    }

    let mut members = Vec::with_capacity(raw_specs.len());
    let mut owned_summaries: Vec<(String, Option<String>, &'static str)> =
        Vec::with_capacity(raw_specs.len());
    for spec in &raw_specs {
        let (id_part, role_opt) = match spec.split_once(':') {
            Some((id_s, role_s)) => (id_s.trim(), Some(role_s)),
            None => (spec.as_str(), None),
        };
        if id_part.is_empty() {
            return Err(bad(&format!("missing clip ID in handful spec {spec:?}")));
        }
        let role = role_opt
            .map(validate_handful_role)
            .transpose()
            .map_err(|msg| CmdError::new(WireErrorCode::InvalidArgument, msg))?;
        let (item, short_id) = ops.resolve_handful_member(id_part)?;
        members.push(HandfulMember {
            item_id: item.id,
            role: role.clone(),
        });
        owned_summaries.push((short_id, role, item.kind.as_str()));
    }

    let title = args.text("title").map(str::to_owned);
    let manifest = HandfulManifest::new(title, members)
        .map_err(|msg| CmdError::new(WireErrorCode::InvalidArgument, msg))?;
    let manifest_json = manifest
        .to_json_bytes()
        .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))?;
    let plain_summaries: Vec<HandfulPlainSummary<'_>> = owned_summaries
        .iter()
        .map(|(short_id, role, kind)| HandfulPlainSummary {
            short_id: short_id.as_str(),
            role: role.as_deref(),
            kind,
        })
        .collect();
    let plain_text = render_handful_plain_text(manifest.title.as_deref(), &plain_summaries);

    let mut reps = vec![
        RawRepresentation {
            uti: PLAIN_TEXT.to_owned(),
            bytes: plain_text.into_bytes(),
        },
        RawRepresentation {
            uti: HANDFUL_UTI.to_owned(),
            bytes: manifest_json,
        },
    ];
    let extras = parse_also_reps_with_data_dir(args, &ops.data_dir, asked_by)?;
    let mut seen_utis: std::collections::BTreeSet<String> =
        reps.iter().map(|r| r.uti.clone()).collect();
    for extra in extras {
        if !seen_utis.insert(extra.uti.clone()) {
            return Err(CmdError::new(
                WireErrorCode::InvalidArgument,
                format!("duplicate representation type in also: {}", extra.uti),
            ));
        }
        reps.push(extra);
    }

    let in_reply_to = args
        .any_text("in-reply-to", "in_reply_to")
        .map(|raw| {
            ItemId::from_str(raw.trim()).map_err(|_| {
                CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!("--in-reply-to must be a full clip UUID; got {raw}"),
                )
            })
        })
        .transpose()?;
    let idempotency_key = args
        .any_text("idempotency-key", "idempotency_key")
        .map(str::to_owned);
    let explicit_agent = args.text("agent").is_some()
        || std::env::var("SHELF_AGENT").is_ok_and(|v| !v.trim().is_empty());
    let copy_requested = asked_by == Surface::Cli && args.switch("copy");
    let done = ops.put(Offer {
        representations: reps,
        title: manifest.title,
        save: args.switch("save"),
        copy: copy_requested,
        source_path: None,
        in_reply_to,
        explicit_agent,
        is_mcp: asked_by == Surface::Mcp,
        idempotency_key,
    })?;
    let mut reply = Reply::new(&done, format!("{}\n", done.item.id))?;
    reply.json["copied_live"] = serde_json::json!(done.copied_to_clipboard);
    if done.deduplicated {
        reply
            .notes
            .push("already on the shelf; moved to the top".to_owned());
    }
    if let Some(why) = &done.copy_error {
        reply.notes.push(format!(
            "stored, but not copied: no clipboard here ({why}). Do not put it again"
        ));
        reply.exit_code = 0;
    }
    Ok(reply)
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
    let reps = build_put_representations(
        args,
        &ops.data_dir,
        bytes,
        declared,
        file_name.as_deref(),
        asked_by,
    )?;
    let in_reply_to = args
        .any_text("in-reply-to", "in_reply_to")
        .map(|raw| {
            ItemId::from_str(raw.trim()).map_err(|_| {
                CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!("--in-reply-to must be a full clip UUID; got {raw}"),
                )
            })
        })
        .transpose()?;
    let idempotency_key = args
        .any_text("idempotency-key", "idempotency_key")
        .map(str::to_owned);
    let explicit_agent = args.text("agent").is_some()
        || std::env::var("SHELF_AGENT").is_ok_and(|v| !v.trim().is_empty());
    let copy_requested = asked_by == Surface::Cli && args.switch("copy");
    let done = ops.put(Offer {
        representations: reps,
        title: args.text("title").map(str::to_owned).or(file_name),
        save: args.switch("save"),
        copy: copy_requested,
        source_path: path.map(Path::to_path_buf),
        in_reply_to,
        explicit_agent,
        is_mcp: asked_by == Surface::Mcp,
        idempotency_key,
    })?;
    let mut reply = Reply::new(&done, format!("{}\n", done.item.id))?;
    reply.json["copied_live"] = serde_json::json!(done.copied_to_clipboard);
    if done.deduplicated {
        reply
            .notes
            .push("already on the shelf; moved to the top".to_owned());
    }
    if let Some(why) = &done.copy_error {
        reply.notes.push(format!(
            "stored, but not copied: no clipboard here ({why}). Do not put it again"
        ));
        reply.exit_code = 0;
    }
    Ok(reply)
}

fn reject_reserved_uti(uti: &str) -> Result<(), CmdError> {
    if uti.eq_ignore_ascii_case(HANDFUL_UTI)
        || uti.eq_ignore_ascii_case(SHELF_INTERNAL_UTI)
        || uti.eq_ignore_ascii_case(SOURCE_URL_UTI)
    {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "reserved internal type cannot be set directly; use --handful for bundles",
        ));
    }
    Ok(())
}

fn build_put_representations(
    args: &Args,
    data_dir: &Path,
    bytes: Vec<u8>,
    declared: Option<&str>,
    file_name: Option<&str>,
    asked_by: Surface,
) -> Result<Vec<RawRepresentation>, CmdError> {
    if let Some(uti) = declared {
        reject_reserved_uti(uti)?;
    }
    let mut reps = representations(bytes, declared, file_name)?;
    for rep in &reps {
        reject_reserved_uti(&rep.uti)?;
    }
    let extras = parse_also_reps_with_data_dir(args, data_dir, asked_by)?;
    let mut seen_utis: std::collections::BTreeSet<String> =
        reps.iter().map(|r| r.uti.clone()).collect();
    for extra in extras {
        if !seen_utis.insert(extra.uti.clone()) {
            return Err(CmdError::new(
                WireErrorCode::InvalidArgument,
                format!("duplicate representation type in also: {}", extra.uti),
            ));
        }
        reps.push(extra);
    }
    if args.any_switch("also-html-from-md", "also_html_from_md") {
        let Some(primary) = reps.first() else {
            return Err(CmdError::new(
                WireErrorCode::InvalidArgument,
                "--also-html-from-md requires valid UTF-8 text content",
            ));
        };
        if primary.uti == "public.utf16-plain-text"
            || primary.uti == "public.utf16-external-plain-text"
            || !is_textual_mime(uti_to_mime(&primary.uti))
        {
            return Err(CmdError::new(
                WireErrorCode::InvalidArgument,
                "--also-html-from-md requires valid UTF-8 text content",
            ));
        }
        let primary_text = std::str::from_utf8(&primary.bytes).map_err(|_| {
            CmdError::new(
                WireErrorCode::InvalidArgument,
                "--also-html-from-md requires valid UTF-8 text content",
            )
        })?;
        if !seen_utis.insert("public.html".to_owned()) {
            return Err(CmdError::new(
                WireErrorCode::InvalidArgument,
                "duplicate representation type: public.html is already present",
            ));
        }
        let html = crate::md_html::markdown_to_html(primary_text);
        if !is_plain_text(&primary.uti) && !seen_utis.contains(PLAIN_TEXT) {
            let md_bytes = primary.bytes.clone();
            reps.push(RawRepresentation {
                uti: PLAIN_TEXT.to_owned(),
                bytes: md_bytes,
            });
            seen_utis.insert(PLAIN_TEXT.to_owned());
        }
        reps.push(RawRepresentation {
            uti: "public.html".to_owned(),
            bytes: html.into_bytes(),
        });
    }
    Ok(reps)
}

fn parse_also_reps_with_data_dir(
    args: &Args,
    data_dir: &Path,
    asked_by: Surface,
) -> Result<Vec<RawRepresentation>, CmdError> {
    let bad = |msg: String| CmdError::new(WireErrorCode::InvalidArgument, msg);
    let mut out = Vec::new();
    let home = std::env::home_dir();
    for entry in args.list("also") {
        let (type_str, payload) = match entry {
            Value::String(spec) => {
                let (ty, val) = spec.split_once('=').ok_or_else(|| {
                    bad(format!(
                        "also entry must be TYPE=LITERAL or TYPE=@PATH; got {spec}"
                    ))
                })?;
                let bytes = if let Some(path_str) = val.strip_prefix('@') {
                    let path = Path::new(path_str);
                    if asked_by == Surface::Mcp {
                        files::read_offered(path, data_dir, home.as_deref())?
                    } else {
                        files::read(path)?
                    }
                } else {
                    val.as_bytes().to_vec()
                };
                (ty.trim().to_owned(), bytes)
            }
            Value::Object(obj) => {
                let ty = obj
                    .get("type")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| bad("also object needs type".to_owned()))?;
                let bytes = match (obj.get("text"), obj.get("path")) {
                    (Some(Value::String(t)), None | Some(Value::Null)) => t.as_bytes().to_vec(),
                    (None | Some(Value::Null), Some(Value::String(p))) => {
                        let path = Path::new(p);
                        if asked_by == Surface::Mcp {
                            files::read_offered(path, data_dir, home.as_deref())?
                        } else {
                            files::read(path)?
                        }
                    }
                    _ => {
                        return Err(bad(
                            "also object needs exactly one of text or path".to_owned()
                        ));
                    }
                };
                (ty.to_owned(), bytes)
            }
            _ => return Err(bad("invalid also entry".to_owned())),
        };
        if payload.is_empty() {
            return Err(bad(format!("empty payload for also type {type_str}")));
        }
        let uti = resolve_type(&type_str)?.to_owned();
        reject_reserved_uti(&uti)?;
        out.push(RawRepresentation {
            uti,
            bytes: payload,
        });
    }
    Ok(out)
}

fn decode_base64(text: &str) -> Result<Vec<u8>, CmdError> {
    use base64::Engine;
    let packed: String = text.split_whitespace().collect();
    base64::engine::general_purpose::STANDARD
        .decode(packed)
        .map_err(|e| CmdError::new(WireErrorCode::InvalidArgument, format!("bad base64: {e}")))
}

/// `ID  age  kind  app  preview`, separated by tabs.
pub(crate) fn line(item: &ItemSummary, now: u64) -> String {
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

fn format_paged_find_reply(found: &PagedListResult, now: u64) -> Result<Reply, CmdError> {
    let mut body: String = found.items.iter().map(|item| line(item, now)).collect();
    if let Some(ref next) = found.next_cursor {
        body.push_str(&format!("…more cursor={next}\n"));
    }
    let mut reply = Reply::about_clips(found, body)?;
    if found.items.is_empty() {
        reply.text = "0 matches\n".to_owned();
        reply.body = None;
        reply.exit_code = 0;
    }
    Ok(reply)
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

/// Parameters for [`wait_for_event`], shared by CLI `shelf wait` and non-blocking MCP `shelf_wait`.
#[derive(Debug, Clone)]
pub struct WaitSpec {
    pub after_seq: i64,
    pub kind: Option<String>,
    pub gesture: Option<String>,
    pub device: Option<String>,
    pub agent: Option<String>,
    pub label: Option<String>,
    pub timeout_sec: u64,
}

impl WaitSpec {
    #[must_use]
    pub fn from_args(args: &Args, default_after_seq: i64) -> Self {
        let after_seq = args
            .any_count("after-seq", "after_seq")
            .and_then(|n| i64::try_from(n).ok())
            .unwrap_or(default_after_seq);
        let timeout_sec = args
            .any_count("timeout-sec", "timeout_sec")
            .unwrap_or(DEFAULT_WAIT_SECS)
            .min(MAX_WAIT_SECS);
        Self {
            after_seq,
            kind: args
                .text("kind")
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty()),
            gesture: args
                .text("gesture")
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty()),
            device: args
                .text("device")
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty()),
            agent: None,
            label: None,
            timeout_sec,
        }
    }
}

/// Checks whether a [`shelf_store::DurableEvent`] matches `spec`'s optional filters.
#[must_use]
pub fn durable_event_matches(
    store: &ShelfStore,
    spec: &WaitSpec,
    event: &shelf_store::DurableEvent,
) -> bool {
    if let Some(ref want_kind) = spec.kind
        && !event.kind.eq_ignore_ascii_case(want_kind)
    {
        return false;
    }
    if let Some(ref want_gesture) = spec.gesture {
        let source_ok = event
            .source
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case(want_gesture.as_str()));
        if !source_ok {
            return false;
        }
    }
    if let Some(ref want_device) = spec.device {
        let dev_ok = event
            .device_id
            .to_ascii_lowercase()
            .contains(want_device.as_str());
        let item_dev_ok = event.item_id.is_some_and(|id| {
            store.get_item(id).ok().flatten().is_some_and(|item| {
                item.origin_device
                    .as_str()
                    .to_ascii_lowercase()
                    .contains(want_device.as_str())
            })
        });
        if !dev_ok && !item_dev_ok {
            return false;
        }
    }
    true
}

fn push_event_matches(store: &ShelfStore, spec: &WaitSpec, ev: &PushEvent) -> bool {
    if let Some(ref want_kind) = spec.kind
        && !ev.kind.eq_ignore_ascii_case(want_kind)
    {
        return false;
    }
    if let Some(ref want_gesture) = spec.gesture {
        let source_ok = ev
            .source
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case(want_gesture.as_str()));
        if !source_ok {
            return false;
        }
    }
    if let Some(ref want_device) = spec.device {
        let dev_ok = ev
            .device
            .as_deref()
            .is_some_and(|d| d.to_ascii_lowercase().contains(want_device.as_str()));
        let item_dev_ok = ev.item_id.is_some_and(|id| {
            store.get_item(id).ok().flatten().is_some_and(|item| {
                item.origin_device
                    .as_str()
                    .to_ascii_lowercase()
                    .contains(want_device.as_str())
            })
        });
        if !dev_ok && !item_dev_ok {
            return false;
        }
    }
    true
}

fn local_event_json(ev: &shelf_store::DurableEvent, boot_epoch: u64) -> serde_json::Value {
    serde_json::json!({
        "seq": ev.seq,
        "boot_epoch": boot_epoch,
        "event_id": ev.event_id,
        "at_ms": ev.at_ms,
        "kind": ev.kind,
        "item_id": ev.item_id.map(|i| i.to_string()),
        "source": ev.source,
        "app_name": ev.source,
        "device": ev.device_id,
        "actor_name": ev.actor_name,
        "detail": ev.detail,
    })
}

fn durable_event_json(ev: &shelf_store::DurableEvent, boot_epoch: u64) -> serde_json::Value {
    serde_json::json!({
        "seq": ev.seq,
        "boot_epoch": boot_epoch,
        "event_id": ev.event_id,
        "at_ms": ev.at_ms,
        "kind": ev.kind,
        "item_id": ev.item_id.map(|i| i.to_string()),
        "source": ev.source,
        "app_name": ev.source,
        "device": ev.device_id,
        "actor_name": ev.actor_name,
        "detail": ev.detail,
    })
}

fn push_event_json(ev: &PushEvent) -> serde_json::Value {
    serde_json::json!({
        "seq": ev.seq,
        "boot_epoch": ev.boot_epoch,
        "event_id": ev.event_id,
        "at_ms": ev.at_ms,
        "kind": ev.kind,
        "item_id": ev.item_id.map(|i| i.to_string()),
        "source": ev.source,
        "app_name": ev.app_name.as_deref().or(ev.source.as_deref()),
        "device": ev.device,
        "actor_name": ev.actor_name,
        "detail": ev.detail,
    })
}

/// RAII lease registering a live trigger listener in `trigger_listeners` under the reserved
/// `auto_` prefix and verifying `(listener_id, seq)` ownership on renewal and drop.
struct TriggerListenerLease<'a> {
    store: &'a ShelfStore,
    listener_id: String,
    seq: i64,
    name: String,
    actions: Vec<String>,
    ttl_secs: u64,
}

impl<'a> TriggerListenerLease<'a> {
    fn acquire(
        store: &'a ShelfStore,
        name: &str,
        actions: &[String],
        ttl_secs: u64,
        clock: &dyn shelf_core::Clock,
    ) -> Option<Self> {
        use std::io::Write;
        match store.register_auto_trigger_listener(
            name,
            actions,
            ttl_secs,
            Some(std::process::id()),
            clock,
        ) {
            Ok(RegisterListenerOutcome::Registered(rec)) => Some(Self {
                store,
                listener_id: rec.listener_id,
                seq: rec.seq,
                name: rec.name,
                actions: rec.actions,
                ttl_secs,
            }),
            Ok(RegisterListenerOutcome::CapacityFull) => {
                drop(writeln!(
                    std::io::stderr().lock(),
                    "shelf: warning: trigger listener registry is full; waiting without registering"
                ));
                None
            }
            Ok(RegisterListenerOutcome::InvalidInput(msg)) => {
                drop(writeln!(
                    std::io::stderr().lock(),
                    "shelf: warning: could not register trigger listener: {msg}"
                ));
                None
            }
            Err(err) => {
                drop(writeln!(
                    std::io::stderr().lock(),
                    "shelf: warning: failed to register trigger listener: {err}"
                ));
                None
            }
        }
    }

    fn renew(&mut self, clock: &dyn shelf_core::Clock) {
        use std::io::Write;
        match self.store.heartbeat_trigger_listener_owned(
            &self.listener_id,
            self.seq,
            self.ttl_secs,
            clock,
        ) {
            Ok(true) => {}
            Ok(false) => {
                // Lease expired across sleep/clock-jump or disappeared; re-acquire cleanly.
                match self.store.register_auto_trigger_listener(
                    &self.name,
                    &self.actions,
                    self.ttl_secs,
                    Some(std::process::id()),
                    clock,
                ) {
                    Ok(RegisterListenerOutcome::Registered(rec)) => {
                        self.listener_id = rec.listener_id;
                        self.seq = rec.seq;
                    }
                    Ok(RegisterListenerOutcome::CapacityFull) => {
                        drop(writeln!(
                            std::io::stderr().lock(),
                            "shelf: warning: trigger listener registry is full during renewal"
                        ));
                    }
                    Ok(RegisterListenerOutcome::InvalidInput(msg)) => {
                        drop(writeln!(
                            std::io::stderr().lock(),
                            "shelf: warning: could not re-acquire trigger listener: {msg}"
                        ));
                    }
                    Err(err) => {
                        drop(writeln!(
                            std::io::stderr().lock(),
                            "shelf: warning: failed to re-acquire trigger listener: {err}"
                        ));
                    }
                }
            }
            Err(err) => {
                drop(writeln!(
                    std::io::stderr().lock(),
                    "shelf: warning: failed to renew trigger listener lease: {err}"
                ));
            }
        }
    }
}

impl Drop for TriggerListenerLease<'_> {
    fn drop(&mut self) {
        drop(
            self.store
                .unregister_trigger_listener_owned(&self.listener_id, self.seq),
        );
    }
}

/// Returns `Some(actions)` only when the filter can be represented honestly in the listener
/// registry (`Some(vec![])` for an omitted filter, `Some(vec![action])` for an exact valid action
/// token, `None` when an explicit filter is blank/unrepresentable and auto-registration must be
/// skipped).
fn representable_listener_actions(raw: Option<&str>) -> Option<Vec<String>> {
    let Some(s) = raw else {
        return Some(Vec::new());
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    shelf_store::validate_listener_actions(&[trimmed.to_owned()]).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmitStatus {
    Sent,
    PipeClosed,
    Cancelled,
}

/// Bounded asynchronous stdout line writer so a stalled/unread pipe can never block SIGINT/SIGTERM
/// cancellation or prevent `TriggerListenerLease::drop` from cleaning up SQLite on exit.
struct LiveStdoutWriter {
    tx: Option<std::sync::mpsc::SyncSender<String>>,
    pipe_closed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl LiveStdoutWriter {
    #[expect(
        clippy::disallowed_methods,
        reason = "home(thread): bounded live-stream stdout writer avoids blocking SIGINT on a full pipe"
    )]
    fn spawn() -> Option<Self> {
        use std::io::Write;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let (tx, rx) = std::sync::mpsc::sync_channel::<String>(4);
        let pipe_closed = Arc::new(AtomicBool::new(false));
        let closed_worker = Arc::clone(&pipe_closed);
        let handle = std::thread::Builder::new()
            .name("shelf-stdout".into())
            .spawn(move || {
                while let Ok(line) = rx.recv() {
                    let mut out = std::io::stdout().lock();
                    if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
                        closed_worker.store(true, Ordering::Release);
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self {
            tx: Some(tx),
            pipe_closed,
            handle: Some(handle),
        })
    }

    fn send_line(
        &self,
        mut line: String,
        cancel_rx: Option<&std::sync::mpsc::Receiver<()>>,
    ) -> EmitStatus {
        use std::sync::atomic::Ordering;
        use std::sync::mpsc::TrySendError;

        let Some(ref tx) = self.tx else {
            return EmitStatus::PipeClosed;
        };
        loop {
            if self.pipe_closed.load(Ordering::Acquire) {
                return EmitStatus::PipeClosed;
            }
            if let Some(rx) = cancel_rx {
                match rx.try_recv() {
                    Ok(()) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        return EmitStatus::Cancelled;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                }
            }
            match tx.try_send(line) {
                Ok(()) => return EmitStatus::Sent,
                Err(TrySendError::Disconnected(_)) => return EmitStatus::PipeClosed,
                Err(TrySendError::Full(unsent)) => {
                    line = unsent;
                    let step = std::time::Duration::from_millis(50);
                    if let Some(rx) = cancel_rx {
                        match rx.recv_timeout(step) {
                            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                return EmitStatus::Cancelled;
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        }
                    } else {
                        std::thread::park_timeout(step);
                    }
                }
            }
        }
    }

    fn finish(mut self, cancelled: bool) {
        drop(self.tx.take());
        // On normal exit, wait so every queued line reaches stdout before returning.
        // On SIGINT/SIGTERM cancellation, do not block on an unread pipe; let the process exit
        // immediately after `TriggerListenerLease::drop` has removed the SQLite row.
        if !cancelled && let Some(handle) = self.handle.take() {
            drop(handle.join());
        }
    }
}

/// Drains all durable events strictly after `*last_seq` in 64-row batches until caught up,
/// re-checking `PRAGMA data_version` so concurrent commits during draining are never stranded.
/// Returns `(latest_data_version, stopped_early)`.
fn drain_durable_events<F>(
    store: &ShelfStore,
    last_seq: &mut i64,
    mut on_event: F,
) -> Result<(i64, bool), CmdError>
where
    F: FnMut(shelf_store::DurableEvent) -> bool,
{
    const BATCH: usize = 64;
    let mut dv = store.data_version().unwrap_or(0);
    loop {
        let before_dv = dv;
        loop {
            let batch = store.events_after(*last_seq, BATCH)?;
            let batch_len = batch.len();
            for ev in batch {
                if ev.seq > *last_seq {
                    *last_seq = ev.seq;
                }
                if !on_event(ev) {
                    return Ok((before_dv, true));
                }
            }
            if batch_len < BATCH {
                break;
            }
        }
        let after_dv = store.data_version().unwrap_or(before_dv);
        dv = after_dv;
        if after_dv == before_dv {
            return Ok((after_dv, false));
        }
    }
}

#[cfg(unix)]
struct InterruptWatcherGuard {
    stop_tx: Option<tokio::sync::oneshot::Sender<()>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl Drop for InterruptWatcherGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take()
            && tx.send(()).is_err()
        {}
        if let Some(handle) = self.handle.take() {
            drop(handle.join());
        }
    }
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "home(thread): dedicated SIGINT/SIGTERM watcher joined cleanly on drop"
)]
fn spawn_interrupt_watcher() -> Option<(std::sync::mpsc::Receiver<()>, InterruptWatcherGuard)> {
    let (cancel_tx, cancel_rx) = std::sync::mpsc::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let handle = std::thread::Builder::new()
        .name("shelf-signal".into())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .max_blocking_threads(1)
                .enable_io()
                .build()
            else {
                return;
            };
            rt.block_on(async move {
                use tokio::signal::unix::{SignalKind, signal};
                let Ok(mut sigint) = signal(SignalKind::interrupt()) else {
                    return;
                };
                let Ok(mut sigterm) = signal(SignalKind::terminate()) else {
                    return;
                };
                tokio::select! {
                    _ = sigint.recv() => {
                        if cancel_tx.send(()).is_err() {}
                    }
                    _ = sigterm.recv() => {
                        if cancel_tx.send(()).is_err() {}
                    }
                    _ = stop_rx => {}
                }
            });
        })
        .ok()?;
    Some((
        cancel_rx,
        InterruptWatcherGuard {
            stop_tx: Some(stop_tx),
            handle: Some(handle),
        },
    ))
}

#[cfg(not(unix))]
struct InterruptWatcherGuard;

#[cfg(not(unix))]
fn spawn_interrupt_watcher() -> Option<(std::sync::mpsc::Receiver<()>, InterruptWatcherGuard)> {
    None
}

const LEASE_RENEW_INTERVAL: std::time::Duration = std::time::Duration::from_secs(20);
const POLL_RECONNECT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

fn parse_event_filters(args: &Args) -> Result<(Option<String>, Option<String>), CmdError> {
    let kind_filter = match args.text("kind").map(|s| s.trim().to_ascii_lowercase()) {
        Some(k) if !k.is_empty() => {
            if !is_valid_event_kind(&k) {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!(
                        "invalid --kind {k:?}; expected one of stored, trigger, copied, copied_again, pasted, copied_out, agent_read, erased"
                    ),
                ));
            }
            Some(k)
        }
        _ => None,
    };
    let source_filter = args
        .text("source")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    Ok((kind_filter, source_filter))
}

fn event_matches_filters(
    kind: &str,
    source: Option<&str>,
    want_kind: Option<&str>,
    want_source: Option<&str>,
) -> bool {
    if let Some(k) = want_kind
        && !kind.eq_ignore_ascii_case(k)
    {
        return false;
    }
    if let Some(s) = want_source
        && source.is_none_or(|ev_s| !ev_s.eq_ignore_ascii_case(s))
    {
        return false;
    }
    true
}

/// Waits for the first matching event strictly after `spec.after_seq`.
///
/// Checks durable SQLite history first, then subscribes to warm `shelf.sock` push frames for
/// `< 10 ms` wakeups (also registering the live waiter in `Shelf.app`), and falls back seamlessly
/// to `PRAGMA data_version` polling via `cancel_rx.recv_timeout(WAIT_POLL_INTERVAL)` when closed.
#[expect(
    clippy::disallowed_methods,
    reason = "home(time): bounded wait deadline for shelf_wait / shelf wait"
)]
pub fn wait_for_event(
    store: &ShelfStore,
    data_dir: &Path,
    spec: &WaitSpec,
    cancel_rx: Option<&std::sync::mpsc::Receiver<()>>,
    mut on_progress: impl FnMut(u64),
) -> Result<serde_json::Value, CmdError> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(spec.timeout_sec);
    let mut last_seq = spec.after_seq;
    let boot_epoch = store.boot_epoch();

    // 1. Check durable events already committed strictly after `after_seq`.
    let mut initial_match: Option<serde_json::Value> = None;
    let _ = drain_durable_events(store, &mut last_seq, |ev| {
        if durable_event_matches(store, spec, &ev) {
            initial_match = Some(serde_json::json!({
                "timed_out": false,
                "cursor_seq": ev.seq,
                "boot_epoch": boot_epoch,
                "transport": "durable",
                "event": durable_event_json(&ev, boot_epoch),
            }));
            return false;
        }
        true
    })?;
    if let Some(payload) = initial_match {
        return Ok(payload);
    }

    // Register a short-lived trigger listener lease only when the registry can accurately
    // represent every filter on this wait (no device filter, no unrepresentable gesture).
    let mut lease = if spec
        .kind
        .as_deref()
        .is_none_or(|k| k.eq_ignore_ascii_case(EVENT_KIND_TRIGGER))
        && spec.device.is_none()
    {
        representable_listener_actions(spec.gesture.as_deref()).and_then(|actions| {
            let name = spec
                .agent
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("agent");
            TriggerListenerLease::acquire(
                store,
                name,
                &actions,
                AUTO_WAIT_LISTENER_TTL_SECS,
                &shelf_core::SystemClock,
            )
        })
    } else {
        None
    };

    // 2. Prefer warm `shelf.sock` push subscription when available.
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    if !remaining.is_zero() {
        let sub_req = SubscribeRequest {
            after_seq: Some(last_seq),
            boot_epoch: None,
            kind: spec.kind.clone(),
            source: spec.gesture.clone(),
            device: spec.device.clone(),
            agent: spec.agent.clone(),
            label: spec.label.clone(),
            internal: false,
        };
        let mut matched: Option<serde_json::Value> = None;
        let outcome = subscribe_events_cancellable(
            data_dir,
            &sub_req,
            remaining,
            cancel_rx,
            |elapsed| {
                if let Some(ref mut l) = lease {
                    l.renew(&shelf_core::SystemClock);
                }
                on_progress(elapsed);
            },
            |frame| match frame {
                PushFrame::Ready { .. } => true,
                PushFrame::Lagged {
                    earliest_seq,
                    boot_epoch: srv_epoch,
                } => {
                    matched = Some(serde_json::json!({
                        "timed_out": false,
                        "lagged": true,
                        "earliest_seq": earliest_seq,
                        "cursor_seq": last_seq,
                        "boot_epoch": srv_epoch,
                        "transport": "push",
                        "event": null,
                    }));
                    false
                }
                PushFrame::Item(ev) => {
                    if ev.seq > last_seq {
                        last_seq = ev.seq;
                        if push_event_matches(store, spec, &ev) {
                            matched = Some(serde_json::json!({
                                "timed_out": false,
                                "cursor_seq": ev.seq,
                                "boot_epoch": ev.boot_epoch,
                                "transport": "push",
                                "event": push_event_json(&ev),
                            }));
                            return false;
                        }
                    }
                    true
                }
            },
        );
        if let Some(payload) = matched {
            return Ok(payload);
        }
        if outcome == SubscribeOutcome::TimedOut {
            return Ok(serde_json::json!({
                "timed_out": true,
                "cursor_seq": last_seq,
                "boot_epoch": boot_epoch,
                "transport": "push",
                "event": null,
            }));
        }
        if outcome == SubscribeOutcome::Stopped {
            return Ok(serde_json::json!({
                "timed_out": true,
                "cancelled": true,
                "cursor_seq": last_seq,
                "boot_epoch": boot_epoch,
                "transport": "push",
                "event": null,
            }));
        }
    }

    // 3. Fallback: SQLite `PRAGMA data_version` polling when `Shelf.app` is closed.
    // Drain unconditionally first so commits between socket disconnect and polling start are
    // never missed.
    let mut poll_match: Option<serde_json::Value> = None;
    let (mut last_data_version, _) = drain_durable_events(store, &mut last_seq, |ev| {
        if durable_event_matches(store, spec, &ev) {
            poll_match = Some(serde_json::json!({
                "timed_out": false,
                "cursor_seq": ev.seq,
                "boot_epoch": boot_epoch,
                "transport": "poll",
                "event": durable_event_json(&ev, boot_epoch),
            }));
            return false;
        }
        true
    })?;
    if let Some(payload) = poll_match {
        return Ok(payload);
    }

    let mut next_progress = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let current_dv = store.data_version().unwrap_or(last_data_version);
        if current_dv != last_data_version {
            let (updated_dv, _) = drain_durable_events(store, &mut last_seq, |ev| {
                if durable_event_matches(store, spec, &ev) {
                    poll_match = Some(serde_json::json!({
                        "timed_out": false,
                        "cursor_seq": ev.seq,
                        "boot_epoch": boot_epoch,
                        "transport": "poll",
                        "event": durable_event_json(&ev, boot_epoch),
                    }));
                    return false;
                }
                true
            })?;
            last_data_version = updated_dv;
            if let Some(payload) = poll_match {
                return Ok(payload);
            }
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return Ok(serde_json::json!({
                "timed_out": true,
                "cursor_seq": last_seq,
                "boot_epoch": boot_epoch,
                "transport": "poll",
                "event": null,
            }));
        }
        if now >= next_progress {
            if let Some(ref mut l) = lease {
                l.renew(&shelf_core::SystemClock);
            }
            let elapsed = spec
                .timeout_sec
                .saturating_sub(deadline.saturating_duration_since(now).as_secs());
            on_progress(elapsed);
            next_progress = now + std::time::Duration::from_secs(15);
        }
        let step = WAIT_POLL_INTERVAL.min(deadline.saturating_duration_since(now));
        if let Some(rx) = cancel_rx {
            match rx.recv_timeout(step) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Ok(serde_json::json!({
                        "timed_out": true,
                        "cancelled": true,
                        "cursor_seq": last_seq,
                        "boot_epoch": boot_epoch,
                        "transport": "poll",
                        "event": null,
                    }));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        } else {
            std::thread::park_timeout(step);
        }
    }
}

fn wait_cmd(ops: &mut ShelfOps<'_>, args: &Args, asked_by: Surface) -> Result<Reply, CmdError> {
    ops.store
        .check_agent_client_allowed(&ops.agent_name)
        .map_err(|why| CmdError::new(WireErrorCode::PolicyDenied, why))?;
    let policy = ops.store.load_agent_policy()?;
    if !policy.allow_read {
        return Err(CmdError::new(
            WireErrorCode::PolicyDenied,
            "agents may not read clips (Shelf settings)",
        ));
    }
    let default_after = ops.store.latest_event_seq()?;
    let mut spec = WaitSpec::from_args(args, default_after);
    spec.agent = Some(ops.agent_name.clone());
    spec.label = Some("claimed".to_owned());
    if asked_by == Surface::Cli {
        use std::io::Write;
        // Print starting cursor to stderr immediately so harness kills can resume without losing events.
        drop(writeln!(
            std::io::stderr().lock(),
            "shelf: cursor_seq={}",
            spec.after_seq
        ));
    }
    let watcher = if asked_by == Surface::Cli {
        spawn_interrupt_watcher()
    } else {
        None
    };
    let cancel_rx = watcher.as_ref().map(|(rx, _)| rx);
    let result = wait_for_event(ops.store, &ops.data_dir, &spec, cancel_rx, |_| {})?;
    let timed_out = result["timed_out"].as_bool().unwrap_or(true);
    let cursor = result["cursor_seq"].as_i64().unwrap_or(spec.after_seq);
    let text = if timed_out {
        format!("timed_out cursor_seq={cursor}\n")
    } else if result["lagged"].as_bool() == Some(true) {
        format!(
            "lagged earliest_seq={}\n",
            result["earliest_seq"].as_i64().unwrap_or(0)
        )
    } else {
        format!(
            "event seq={cursor} kind={}\n",
            result["event"]["kind"].as_str().unwrap_or("-")
        )
    };
    let mut reply = Reply {
        json: result,
        text,
        body: None,
        notes: Vec::new(),
        exit_code: 0,
    };
    if timed_out {
        reply.notes.push("wait timed out".to_owned());
    }
    Ok(reply)
}

fn follow_events_cmd(ops: &mut ShelfOps<'_>, args: &Args) -> Result<Reply, CmdError> {
    let watcher = spawn_interrupt_watcher();
    let cancel_rx = watcher.as_ref().map(|(rx, _)| rx);
    follow_events_with_cancel(
        ops,
        args,
        cancel_rx,
        LEASE_RENEW_INTERVAL,
        POLL_RECONNECT_INTERVAL,
    )
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(time): bounded or forever follow loop for shelf events --follow"
)]
fn follow_events_with_cancel(
    ops: &mut ShelfOps<'_>,
    args: &Args,
    cancel_rx: Option<&std::sync::mpsc::Receiver<()>>,
    renew_interval: std::time::Duration,
    reconnect_interval: std::time::Duration,
) -> Result<Reply, CmdError> {
    use std::io::{ErrorKind, Write};
    let forever = args.switch("forever");
    if forever && args.count("timeout-sec").is_some() {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "--forever cannot be combined with --timeout-sec",
        ));
    }
    let (kind_filter, source_filter) = parse_event_filters(args)?;
    let start_seq = match args.count("after-seq") {
        Some(n) => i64::try_from(n).map_err(|_| {
            CmdError::new(
                WireErrorCode::InvalidArgument,
                "--after-seq exceeds supported range",
            )
        })?,
        None => ops.store.latest_event_seq()?,
    };
    // Print starting cursor to stderr immediately so harness kills can resume without losing events.
    drop(writeln!(
        std::io::stderr().lock(),
        "shelf: cursor_seq={start_seq}"
    ));
    let timeout_sec = args
        .count("timeout-sec")
        .unwrap_or(DEFAULT_WAIT_SECS)
        .min(MAX_WAIT_SECS);
    let stream_live = !args.switch("json");
    let mut boot_epoch = ops.store.boot_epoch();
    let deadline =
        (!forever).then(|| std::time::Instant::now() + std::time::Duration::from_secs(timeout_sec));
    let mut last_seq = start_seq;
    let mut collected = Vec::new();
    let mut emitted_count: usize = 0;
    let mut pipe_closed = false;
    let mut cancelled = false;
    let live_writer = stream_live.then(LiveStdoutWriter::spawn).flatten();
    let mut emit_row = |row: serde_json::Value| -> EmitStatus {
        if stream_live {
            if let Some(ref writer) = live_writer {
                match writer.send_line(row.to_string(), cancel_rx) {
                    EmitStatus::Sent => {}
                    other => return other,
                }
            } else {
                let mut out = std::io::stdout().lock();
                if let Err(e) = writeln!(out, "{row}").and_then(|()| out.flush())
                    && e.kind() == ErrorKind::BrokenPipe
                {
                    return EmitStatus::PipeClosed;
                }
            }
        }
        emitted_count += 1;
        if !forever {
            collected.push(row);
        }
        EmitStatus::Sent
    };

    let (_, _) = drain_durable_events(ops.store, &mut last_seq, |ev| {
        if event_matches_filters(
            &ev.kind,
            ev.source.as_deref(),
            kind_filter.as_deref(),
            source_filter.as_deref(),
        ) {
            match emit_row(durable_event_json(&ev, boot_epoch)) {
                EmitStatus::Sent => {}
                EmitStatus::PipeClosed => {
                    pipe_closed = true;
                    return false;
                }
                EmitStatus::Cancelled => {
                    cancelled = true;
                    return false;
                }
            }
        }
        true
    })?;

    let mut lease = if !pipe_closed
        && !cancelled
        && kind_filter
            .as_deref()
            .is_none_or(|k| k.eq_ignore_ascii_case(EVENT_KIND_TRIGGER))
    {
        representable_listener_actions(source_filter.as_deref()).and_then(|actions| {
            TriggerListenerLease::acquire(
                ops.store,
                &ops.agent_name,
                &actions,
                AUTO_WAIT_LISTENER_TTL_SECS,
                ops.clock,
            )
        })
    } else {
        None
    };

    // Hoisted outside the outer reconnect loop so repeated 5s reconnects never defer renewal.
    let mut next_renew = std::time::Instant::now() + renew_interval;

    while !pipe_closed && !cancelled {
        let now = std::time::Instant::now();
        if now >= next_renew {
            if let Some(ref mut l) = lease {
                l.renew(ops.clock);
            }
            next_renew = now + renew_interval;
        }
        let remaining = match deadline {
            Some(dl) => dl.saturating_duration_since(now),
            None => std::time::Duration::from_secs(3_600),
        };
        if remaining.is_zero() {
            break;
        }
        let sub_req = SubscribeRequest {
            after_seq: Some(last_seq),
            boot_epoch: None,
            kind: kind_filter.clone(),
            source: source_filter.clone(),
            device: None,
            agent: Some(ops.agent_name.clone()),
            label: Some("follow".to_owned()),
            internal: false,
        };
        let mut lagged_reset: Option<(i64, u64)> = None;
        let push_outcome = subscribe_events_cancellable(
            &ops.data_dir,
            &sub_req,
            remaining,
            cancel_rx,
            |_| {
                let tick_now = std::time::Instant::now();
                if tick_now >= next_renew {
                    if let Some(ref mut l) = lease {
                        l.renew(ops.clock);
                    }
                    next_renew = tick_now + renew_interval;
                }
            },
            |frame| match frame {
                PushFrame::Ready { .. } => true,
                PushFrame::Lagged {
                    earliest_seq,
                    boot_epoch: srv_epoch,
                } => {
                    lagged_reset = Some((earliest_seq, srv_epoch));
                    match emit_row(serde_json::json!({
                        "event": "lagged",
                        "earliest_seq": earliest_seq,
                        "boot_epoch": srv_epoch,
                    })) {
                        EmitStatus::Sent => {}
                        EmitStatus::PipeClosed => pipe_closed = true,
                        EmitStatus::Cancelled => cancelled = true,
                    }
                    false
                }
                PushFrame::Item(ev) => {
                    if ev.seq > last_seq {
                        last_seq = ev.seq;
                        if event_matches_filters(
                            &ev.kind,
                            ev.source.as_deref(),
                            kind_filter.as_deref(),
                            source_filter.as_deref(),
                        ) {
                            match emit_row(push_event_json(&ev)) {
                                EmitStatus::Sent => {}
                                EmitStatus::PipeClosed => {
                                    pipe_closed = true;
                                    return false;
                                }
                                EmitStatus::Cancelled => {
                                    cancelled = true;
                                    return false;
                                }
                            }
                        }
                    }
                    true
                }
            },
        );
        if pipe_closed || cancelled {
            break;
        }
        // Handle `PushFrame::Lagged` BEFORE `SubscribeOutcome::Stopped`, because returning `false`
        // from the frame callback causes `subscribe_events_cancellable` to report `Stopped`.
        if let Some((earliest_seq, srv_epoch)) = lagged_reset {
            if !forever {
                break;
            }
            if srv_epoch != boot_epoch {
                boot_epoch = srv_epoch;
                last_seq = ops
                    .store
                    .earliest_event_seq()?
                    .unwrap_or(0)
                    .saturating_sub(1);
            } else if earliest_seq > 0 {
                last_seq = earliest_seq.saturating_sub(1);
            } else {
                last_seq = ops
                    .store
                    .earliest_event_seq()?
                    .unwrap_or(0)
                    .saturating_sub(1);
            }
            let (_, _) = drain_durable_events(ops.store, &mut last_seq, |ev| {
                if event_matches_filters(
                    &ev.kind,
                    ev.source.as_deref(),
                    kind_filter.as_deref(),
                    source_filter.as_deref(),
                ) {
                    match emit_row(durable_event_json(&ev, boot_epoch)) {
                        EmitStatus::Sent => {}
                        EmitStatus::PipeClosed => {
                            pipe_closed = true;
                            return false;
                        }
                        EmitStatus::Cancelled => {
                            cancelled = true;
                            return false;
                        }
                    }
                }
                true
            })?;
            continue;
        }
        if matches!(push_outcome, SubscribeOutcome::Stopped) {
            cancelled = true;
            break;
        }
        if matches!(push_outcome, SubscribeOutcome::TimedOut) {
            if forever {
                let tick_now = std::time::Instant::now();
                if tick_now >= next_renew {
                    if let Some(ref mut l) = lease {
                        l.renew(ops.clock);
                    }
                    next_renew = tick_now + renew_interval;
                }
                continue;
            }
            break;
        }
        if matches!(
            push_outcome,
            SubscribeOutcome::Unavailable | SubscribeOutcome::Disconnected
        ) {
            // Drain unconditionally right on entry so commits between disconnect and polling
            // start are never missed.
            let (mut last_data_version, _) =
                drain_durable_events(ops.store, &mut last_seq, |ev| {
                    if event_matches_filters(
                        &ev.kind,
                        ev.source.as_deref(),
                        kind_filter.as_deref(),
                        source_filter.as_deref(),
                    ) {
                        match emit_row(durable_event_json(&ev, boot_epoch)) {
                            EmitStatus::Sent => {}
                            EmitStatus::PipeClosed => {
                                pipe_closed = true;
                                return false;
                            }
                            EmitStatus::Cancelled => {
                                cancelled = true;
                                return false;
                            }
                        }
                    }
                    true
                })?;
            if pipe_closed || cancelled {
                break;
            }
            let next_reconnect = std::time::Instant::now() + reconnect_interval;
            loop {
                let current_dv = ops.store.data_version().unwrap_or(last_data_version);
                if current_dv != last_data_version {
                    let (updated_dv, _) = drain_durable_events(ops.store, &mut last_seq, |ev| {
                        if event_matches_filters(
                            &ev.kind,
                            ev.source.as_deref(),
                            kind_filter.as_deref(),
                            source_filter.as_deref(),
                        ) {
                            match emit_row(durable_event_json(&ev, boot_epoch)) {
                                EmitStatus::Sent => {}
                                EmitStatus::PipeClosed => {
                                    pipe_closed = true;
                                    return false;
                                }
                                EmitStatus::Cancelled => {
                                    cancelled = true;
                                    return false;
                                }
                            }
                        }
                        true
                    })?;
                    last_data_version = updated_dv;
                }
                if pipe_closed || cancelled {
                    break;
                }
                let now = std::time::Instant::now();
                if let Some(dl) = deadline
                    && now >= dl
                {
                    break;
                }
                if now >= next_renew {
                    if let Some(ref mut l) = lease {
                        l.renew(ops.clock);
                    }
                    next_renew = now + renew_interval;
                }
                if forever && now >= next_reconnect {
                    break;
                }
                let step = match deadline {
                    Some(dl) => WAIT_POLL_INTERVAL.min(dl.saturating_duration_since(now)),
                    None => WAIT_POLL_INTERVAL,
                };
                if let Some(rx) = cancel_rx {
                    match rx.recv_timeout(step) {
                        Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            cancelled = true;
                            break;
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    }
                } else {
                    std::thread::park_timeout(step);
                }
            }
            if !forever {
                break;
            }
        }
    }

    drop(lease);
    if let Some(writer) = live_writer {
        writer.finish(cancelled);
    }

    let payload = serde_json::json!({
        "cursor_seq": last_seq,
        "boot_epoch": boot_epoch,
        "timed_out": emitted_count == 0,
        "events": collected,
    });
    Ok(Reply {
        json: payload,
        text: String::new(),
        body: None,
        notes: vec![format!("cursor_seq={last_seq}")],
        exit_code: 0,
    })
}

/// Manages the persistent `trigger_listeners` registry (`shelf listeners list|register|unregister`).
pub fn run_listeners_command(
    store: &ShelfStore,
    raw: &[String],
    explicit_agent: Option<&str>,
    json: bool,
) -> Result<u8, CmdError> {
    use std::io::{ErrorKind, Write};
    let bad = |msg: String| CmdError::new(WireErrorCode::InvalidArgument, msg);
    let write_out = |text: &str| -> Result<u8, CmdError> {
        let mut out = std::io::stdout().lock();
        match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
            Err(e) if e.kind() != ErrorKind::BrokenPipe => {
                Err(CmdError::new(WireErrorCode::Internal, e.to_string()))
            }
            _ => Ok(0),
        }
    };
    let subcmd = raw.first().map(String::as_str).unwrap_or("list");
    let rest = if raw.is_empty() { &[][..] } else { &raw[1..] };
    let json = json || rest.iter().any(|a| a == "--json");
    let clock = &shelf_core::SystemClock;

    match subcmd {
        "list" => {
            let mut action: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => {}
                    "--action" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| bad("--action requires a value".to_owned()))?;
                        action = Some(val.trim().to_ascii_lowercase());
                    }
                    other => {
                        return Err(bad(format!(
                            "unknown flag for `shelf listeners list`: {other}"
                        )));
                    }
                }
                i += 1;
            }
            let listeners = store.list_active_trigger_listeners(action.as_deref(), clock)?;
            if json {
                let val = serde_json::json!({
                    "count": listeners.len(),
                    "listeners": listeners,
                });
                write_out(&format!("{val:#}\n"))
            } else if listeners.is_empty() {
                write_out("no active trigger listeners\n")
            } else {
                let mut buf = String::new();
                for l in &listeners {
                    let acts = if l.actions.is_empty() {
                        "*".to_owned()
                    } else {
                        l.actions.join(",")
                    };
                    buf.push_str(&format!(
                        "{}\t{}\t{}\t{}\n",
                        l.listener_id,
                        one_line(&l.name),
                        acts,
                        l.expires_at_ms
                    ));
                }
                write_out(&buf)
            }
        }
        "register" => {
            let mut name: Option<String> = None;
            let mut listener_id: Option<String> = None;
            let mut actions: Vec<String> = Vec::new();
            let mut ttl_secs: u64 = 0;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => {}
                    "--name" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| bad("--name requires a value".to_owned()))?;
                        name = Some(val.clone());
                    }
                    "--id" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| bad("--id requires a value".to_owned()))?;
                        listener_id = Some(val.clone());
                    }
                    "--action" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| bad("--action requires a value".to_owned()))?;
                        for part in val.split(',') {
                            let trimmed = part.trim();
                            if trimmed.is_empty() {
                                return Err(bad(
                                    "--action must not be empty or contain empty items".to_owned(),
                                ));
                            }
                            actions.push(trimmed.to_owned());
                        }
                    }
                    "--ttl-secs" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| bad("--ttl-secs requires an integer".to_owned()))?;
                        ttl_secs = val
                            .parse::<u64>()
                            .map_err(|_| bad(format!("invalid --ttl-secs: {val}")))?;
                    }
                    other => {
                        return Err(bad(format!(
                            "unknown flag for `shelf listeners register`: {other}"
                        )));
                    }
                }
                i += 1;
            }
            let effective_name = name
                .or_else(|| explicit_agent.map(ToOwned::to_owned))
                .ok_or_else(|| {
                    bad("usage: shelf listeners register --name NAME [--id ID] [--action ACTION] [--ttl-secs SECS]".to_owned())
                })?;
            match store.register_trigger_listener(
                listener_id.as_deref(),
                &effective_name,
                &actions,
                ttl_secs,
                Some(std::process::id()),
                clock,
            )? {
                RegisterListenerOutcome::Registered(rec) => {
                    if json {
                        let val = serde_json::to_value(&rec)
                            .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))?;
                        write_out(&format!("{val:#}\n"))
                    } else {
                        let acts = if rec.actions.is_empty() {
                            "*".to_owned()
                        } else {
                            rec.actions.join(",")
                        };
                        write_out(&format!(
                            "{}\t{}\t{}\n",
                            rec.listener_id,
                            one_line(&rec.name),
                            acts
                        ))
                    }
                }
                RegisterListenerOutcome::CapacityFull => Err(CmdError::new(
                    WireErrorCode::Internal,
                    "trigger listener registry is full",
                )),
                RegisterListenerOutcome::InvalidInput(msg) => Err(bad(msg)),
            }
        }
        "unregister" => {
            let mut explicit_id: Option<String> = None;
            let mut explicit_name: Option<String> = None;
            let mut targets = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => {}
                    "--id" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| bad("--id requires a value".to_owned()))?;
                        explicit_id = Some(val.clone());
                    }
                    "--name" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| bad("--name requires a value".to_owned()))?;
                        explicit_name = Some(val.clone());
                    }
                    other if other.starts_with("--") => {
                        return Err(bad(format!(
                            "unknown flag for `shelf listeners unregister`: {other}"
                        )));
                    }
                    other => targets.push(other),
                }
                i += 1;
            }
            let selector_count = usize::from(explicit_id.is_some())
                + usize::from(explicit_name.is_some())
                + usize::from(!targets.is_empty());
            if selector_count == 0 {
                return Err(bad(
                    "usage: shelf listeners unregister [--id ID | --name NAME | ID_OR_NAME]"
                        .to_owned(),
                ));
            }
            if selector_count > 1 || targets.len() > 1 {
                return Err(bad(
                    "pass exactly one of --id ID, --name NAME, or positional ID_OR_NAME".to_owned(),
                ));
            }
            let removed = if let Some(ref id) = explicit_id {
                let n = usize::from(store.unregister_trigger_listener_by_id(id)?);
                if n == 0 {
                    return Err(CmdError::new(
                        WireErrorCode::NotFound,
                        format!("no active trigger listener has id {id:?}"),
                    ));
                }
                n
            } else if let Some(ref name) = explicit_name {
                let n = store.unregister_trigger_listener_by_name(name)?;
                if n == 0 {
                    return Err(CmdError::new(
                        WireErrorCode::NotFound,
                        format!("no active trigger listener has name {name:?}"),
                    ));
                }
                n
            } else {
                let target = targets[0];
                match store.unregister_trigger_listener_unambiguous(target)? {
                    UnregisterListenerOutcome::Removed(n) => n,
                    UnregisterListenerOutcome::NotFound => {
                        return Err(CmdError::new(
                            WireErrorCode::NotFound,
                            format!("no active trigger listener matches {target:?}"),
                        ));
                    }
                    UnregisterListenerOutcome::Ambiguous(rows) => {
                        let ids: Vec<String> = rows.into_iter().map(|r| r.listener_id).collect();
                        return Err(bad(format!(
                            "multiple trigger listeners share that name; pass --id <ID> or --name <NAME>: {}",
                            ids.join(", ")
                        )));
                    }
                }
            };
            if json {
                let val = serde_json::json!({ "removed": removed });
                write_out(&format!("{val:#}\n"))
            } else {
                write_out(&format!("removed {removed}\n"))
            }
        }
        other => Err(bad(format!(
            "unknown listeners subcommand {other:?}; use list, register, or unregister"
        ))),
    }
}

/// Opens a fresh read-only-intent `ShelfStore` handle for a background `shelf_wait` thread.
pub fn open_wait_store(
    data_dir: &Path,
    device_id: shelf_protocol::DeviceId,
) -> Result<ShelfStore, CmdError> {
    Ok(ShelfStore::open(
        &StoreConfig::new(data_dir.to_path_buf()),
        device_id,
    )?)
}

/// Matches an event kind string safely (for tests and CLI validation).
/// Excludes local-only `search_miss`, which is never exposed over durable or push events.
#[must_use]
pub fn is_valid_event_kind(kind: &str) -> bool {
    matches!(
        kind,
        "stored"
            | "trigger"
            | "copied"
            | "copied_again"
            | "pasted"
            | "copied_out"
            | "agent_read"
            | "erased"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_kind_filter_rejects_local_only_search_miss() {
        assert!(!is_valid_event_kind("search_miss"));
        for valid in [
            "stored",
            "trigger",
            "copied",
            "copied_again",
            "pasted",
            "copied_out",
            "agent_read",
            "erased",
        ] {
            assert!(is_valid_event_kind(valid), "expected {valid} to be valid");
        }
    }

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

    fn run_cli_args(ops: &mut ShelfOps<'_>, words: &[&str]) -> Result<Reply, CmdError> {
        let owned: Vec<String> = words.iter().map(|s| (*s).to_owned()).collect();
        let crate::args::Invocation::Run { command, args, .. } = crate::args::parse_cli(&owned)?
        else {
            panic!("expected Run invocation for {words:?}");
        };
        run(ops, command, &args, Surface::Cli)
    }

    fn tiny_png() -> Vec<u8> {
        let mut png = vec![0u8; 24];
        png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        png[16..20].copy_from_slice(&16u32.to_be_bytes());
        png[20..24].copy_from_slice(&16u32.to_be_bytes());
        png
    }

    #[test]
    fn also_html_from_md_preserves_markdown_escapes_html_and_rejects_invalid_inputs() {
        let mut bench = crate::ops::tests::Bench::new();
        let mut ops = bench.ops("codex");
        let md = "# Heading\n\n<script>bad()</script> [ok](https://example.com) [nope](data:text/html,x)";
        let put = run_cli_args(&mut ops, &["put", "--also-html-from-md", md]).unwrap();
        let id = put.json["item"]["id"].as_str().unwrap().to_owned();

        let plain = ops.read(&id, Some("text/plain")).unwrap();
        assert_eq!(String::from_utf8(plain.bytes).unwrap(), md);
        let html = ops.read(&id, Some("text/html")).unwrap();
        let html_str = String::from_utf8(html.bytes).unwrap();
        assert!(html_str.contains("<h1>Heading</h1>"));
        assert!(html_str.contains("&lt;script&gt;bad()&lt;/script&gt;"));
        assert!(html_str.contains("<a href=\"https://example.com\">ok</a>"));
        assert!(!html_str.contains("href=\"data:"));

        // Duplicate public.html rejected cleanly.
        let dup_err = run_cli_args(
            &mut ops,
            &[
                "put",
                "--also-html-from-md",
                "--also",
                "text/html=<p>manual</p>",
                "# dup",
            ],
        )
        .unwrap_err();
        assert_eq!(dup_err.code, WireErrorCode::InvalidArgument);
        assert!(dup_err.message.contains("public.html"));

        // Binary PNG rejected cleanly.
        let png_path = ops.data_dir.join("sample.png");
        shelf_store::durable::write_atomic(&png_path, &tiny_png()).unwrap();
        let bin_err = run_cli_args(
            &mut ops,
            &[
                "put",
                "--also-html-from-md",
                "--file",
                png_path.to_str().unwrap(),
            ],
        )
        .unwrap_err();
        assert_eq!(bin_err.code, WireErrorCode::InvalidArgument);
    }

    #[test]
    fn warm_socket_put_routes_also_and_also_html_from_md() {
        use crate::ipc::IpcListener;
        let dir = tempfile::tempdir().unwrap();
        let (ev_tx, _ev_rx) = std::sync::mpsc::channel();
        let (q_tx, q_rx) = std::sync::mpsc::channel();
        let _listener = IpcListener::bind(dir.path())
            .unwrap()
            .spawn_with_queries(
                move |ev| drop(ev_tx.send(ev)),
                move |query| {
                    drop(q_tx.send(query));
                    let item_id = ItemId::from_unix_ms(1_766_586_000_000, [7; 10]);
                    let payload = serde_json::json!({
                        "item": {
                            "id": item_id.to_string(),
                            "short_id": "019b51691d40",
                            "kind": "text",
                            "created_at_ms": 1_766_586_000_000u64,
                            "updated_at_ms": 1_766_586_000_000u64,
                            "preview_text": "# Hello",
                            "is_saved": false,
                            "details": {"type": "text"},
                            "representations": []
                        },
                        "deduplicated": false,
                        "copied_to_clipboard": false,
                        "listener_notified": true
                    });
                    SocketReply::Ok {
                        payload_json: payload.to_string(),
                    }
                },
            )
            .unwrap();

        let words: Vec<String> = [
            "put",
            "--also",
            "application/json={\"k\":1}",
            "--also-html-from-md",
            "# Hello",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let crate::args::Invocation::Run { command, args, .. } =
            crate::args::parse_cli(&words).unwrap()
        else {
            panic!("expected Run");
        };
        let reply = try_socket_query(dir.path(), command, &args, Some("codex"), 1_766_586_000_000)
            .expect("expected warm socket fast path to handle --also and --also-html-from-md")
            .unwrap();
        assert_eq!(reply.exit_code, 0);

        let SocketQuery::Put { reps, .. } = q_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap()
        else {
            panic!("expected SocketQuery::Put");
        };
        let decoded: Vec<(String, String)> = reps
            .into_iter()
            .map(|r| {
                let (u, b) = r.into_raw().unwrap();
                (u, String::from_utf8(b).unwrap())
            })
            .collect();
        assert!(
            decoded
                .iter()
                .any(|(u, b)| u == "public.utf8-plain-text" && b == "# Hello")
        );
        assert!(
            decoded
                .iter()
                .any(|(u, b)| u == "public.json" && b == "{\"k\":1}")
        );
        assert!(
            decoded
                .iter()
                .any(|(u, b)| u == "public.html" && b == "<h1>Hello</h1>")
        );

        // --handful must skip try_socket_put because it requires store lookup.
        let handful_words: Vec<String> = ["put", "--handful", "019b51691d40:log"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let crate::args::Invocation::Run { command, args, .. } =
            crate::args::parse_cli(&handful_words).unwrap()
        else {
            panic!("expected Run");
        };
        assert!(
            try_socket_query(dir.path(), command, &args, Some("codex"), 1_766_586_000_000)
                .is_none()
        );
    }

    #[test]
    fn handful_creation_validation_expansion_and_resilience() {
        let mut bench = crate::ops::tests::Bench::new();
        let mut ops = bench.ops("codex");
        let log_id = run_cli_args(&mut ops, &["put", "error: boom"])
            .unwrap()
            .json["item"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let gone_id = run_cli_args(&mut ops, &["put", "will be erased"])
            .unwrap()
            .json["item"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let png_path = ops.data_dir.join("shot.png");
        shelf_store::durable::write_atomic(&png_path, &tiny_png()).unwrap();
        let img_id = run_cli_args(&mut ops, &["put", "--file", png_path.to_str().unwrap()])
            .unwrap()
            .json["item"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        // Duplicate member rejected.
        let dup_err = run_cli_args(
            &mut ops,
            &[
                "put",
                "--handful",
                &format!("{log_id}:log"),
                "--handful",
                &format!("{log_id}:other"),
            ],
        )
        .unwrap_err();
        assert_eq!(dup_err.code, WireErrorCode::InvalidArgument);

        // Conflicting text flag rejected.
        let conflict_err =
            run_cli_args(&mut ops, &["put", "--handful", &log_id, "extra"]).unwrap_err();
        assert_eq!(conflict_err.code, WireErrorCode::InvalidArgument);

        // Create bundle.
        let bundle_id = run_cli_args(
            &mut ops,
            &[
                "put",
                "--handful",
                &format!("{log_id}:log"),
                "--handful",
                &format!("{gone_id}:note"),
                "--handful",
                &format!("{img_id}:screenshot"),
                "--title",
                "Crash report",
            ],
        )
        .unwrap()
        .json["item"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        // Nested handful rejected.
        let nest_err = run_cli_args(&mut ops, &["put", "--handful", &bundle_id]).unwrap_err();
        assert_eq!(nest_err.code, WireErrorCode::InvalidArgument);
        assert!(nest_err.message.contains("nest"));

        // Erase one member and confirm expansion still succeeds with status="missing".
        ops.delete(&gone_id, true).unwrap();

        // --meta lists members without spilling image bytes.
        let meta = run_cli_args(&mut ops, &["get", "--meta", &bundle_id]).unwrap();
        let meta_members = meta.json["handful_members"].as_array().unwrap();
        assert_eq!(meta_members.len(), 3);
        assert_eq!(meta_members[0]["status"], "ok");
        assert!(meta_members[0].get("text").is_none());
        assert_eq!(meta_members[1]["status"], "missing");
        assert_eq!(meta_members[2]["status"], "ok");
        assert!(meta_members[2].get("path").is_none());

        // Normal get expands text inline, marks erased member missing, and spills screenshot.
        let got = run_cli_args(&mut ops, &["get", &bundle_id]).unwrap();
        let members = got.json["handful_members"].as_array().unwrap();
        assert_eq!(members.len(), 3);
        assert_eq!(members[0]["role"], "log");
        assert_eq!(members[0]["status"], "ok");
        assert_eq!(members[0]["text"], "error: boom");
        assert_eq!(members[1]["role"], "note");
        assert_eq!(members[1]["status"], "missing");
        assert_eq!(members[2]["role"], "screenshot");
        assert_eq!(members[2]["status"], "ok");
        assert_eq!(members[2]["spilled"], true);
        let spilled_path = members[2]["path"].as_str().unwrap();
        assert_eq!(std::fs::read(spilled_path).unwrap(), tiny_png());
        let body = got.body.unwrap();
        assert!(body.contains("Handful: Crash report (3 items)"));
        assert!(body.contains("error: boom"));
        assert!(body.contains("(missing or erased)"));
    }

    #[test]
    fn mirror_cli_shows_sets_notifies_and_disables() {
        use crate::ipc::IpcListener;
        let dir = tempfile::tempdir().unwrap();
        let mirror_dir = dir.path().join("latest-mirror");
        let (ev_tx, ev_rx) = std::sync::mpsc::channel();
        let _listener = IpcListener::bind(dir.path())
            .unwrap()
            .spawn(move |ev| drop(ev_tx.send(ev)))
            .unwrap();
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            shelf_protocol::DeviceId::new("mac-test"),
        )
        .unwrap();

        let parse_mirror = |words: &[&str]| {
            let owned: Vec<String> = words.iter().map(|s| (*s).to_owned()).collect();
            let crate::args::Invocation::Run { args, .. } = crate::args::parse_cli(&owned).unwrap()
            else {
                panic!("expected Run");
            };
            args
        };

        // Initially off.
        let initial = mirror(&mut store, dir.path(), &parse_mirror(&["mirror"])).unwrap();
        assert_eq!(initial.text, "off\n");
        assert_eq!(initial.json["enabled"], false);

        // Enable mirror dir and verify desktop live notification.
        let set_reply = mirror(
            &mut store,
            dir.path(),
            &parse_mirror(&["mirror", mirror_dir.to_str().unwrap()]),
        )
        .unwrap();
        assert_eq!(set_reply.json["enabled"], true);
        assert_eq!(set_reply.json["listener_notified"], true);
        assert_eq!(
            ev_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
            ShelfNotifyEvent::MirrorConfigChanged
        );
        assert!(store.mirror_latest_dir().is_some());

        // Reject combining DIR and --off.
        let bad = mirror(
            &mut store,
            dir.path(),
            &parse_mirror(&["mirror", mirror_dir.to_str().unwrap(), "--off"]),
        )
        .unwrap_err();
        assert_eq!(bad.code, WireErrorCode::InvalidArgument);

        // Disable mirror and verify second live notification.
        let off_reply =
            mirror(&mut store, dir.path(), &parse_mirror(&["mirror", "--off"])).unwrap();
        assert_eq!(off_reply.text, "off\n");
        assert_eq!(off_reply.json["enabled"], false);
        assert_eq!(
            ev_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
            ShelfNotifyEvent::MirrorConfigChanged
        );
        assert!(store.mirror_latest_dir().is_none());
    }

    #[test]
    fn rejects_forged_internal_utis_via_type_and_also() {
        let mut bench = crate::ops::tests::Bench::new();
        let mut ops = bench.ops("codex");
        for reserved in [HANDFUL_UTI, SHELF_INTERNAL_UTI, SOURCE_URL_UTI] {
            let type_err = run_cli_args(&mut ops, &["put", "--type", reserved, "{}"]).unwrap_err();
            assert_eq!(type_err.code, WireErrorCode::InvalidArgument, "{reserved}");
            assert!(
                type_err.message.contains("reserved internal type"),
                "{}",
                type_err.message
            );

            let also_arg = format!("{reserved}={{}}");
            let also_err = run_cli_args(&mut ops, &["put", "--also", &also_arg, "hi"]).unwrap_err();
            assert_eq!(also_err.code, WireErrorCode::InvalidArgument, "{reserved}");
            assert!(
                also_err.message.contains("reserved internal type"),
                "{}",
                also_err.message
            );
        }
    }

    #[test]
    fn warm_socket_put_skips_stdin_and_get_meta_skips_handful() {
        use crate::ipc::IpcListener;
        let dir = tempfile::tempdir().unwrap();
        let (ev_tx, _ev_rx) = std::sync::mpsc::channel();
        let bundle_id = ItemId::from_unix_ms(1_766_586_000_000, [9; 10]);
        let _listener = IpcListener::bind(dir.path())
            .unwrap()
            .spawn_with_queries(
                move |ev| drop(ev_tx.send(ev)),
                move |query| match query {
                    SocketQuery::Get { .. } => {
                        let payload = serde_json::json!({
                            "id": bundle_id.to_string(),
                            "short_id": "019b51691d40",
                            "kind": "text",
                            "created_at_ms": 1_766_586_000_000u64,
                            "updated_at_ms": 1_766_586_000_000u64,
                            "preview_text": "Handful (1 items)",
                            "is_saved": false,
                            "details": {"type": "text"},
                            "representations": [
                                {"uti": "public.utf8-plain-text", "mime": "text/plain", "byte_size": 17},
                                {"uti": HANDFUL_UTI, "mime": "application/vnd.fairlycertain.shelf-handful+json", "byte_size": 42}
                            ]
                        });
                        SocketReply::Ok {
                            payload_json: payload.to_string(),
                        }
                    }
                    _ => SocketReply::Err {
                        code: 1,
                        message: "unexpected query".to_owned(),
                    },
                },
            )
            .unwrap();

        // --stdin must skip try_socket_put cleanly.
        let stdin_words: Vec<String> = ["put", "--stdin", "conflicting"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let crate::args::Invocation::Run { command, args, .. } =
            crate::args::parse_cli(&stdin_words).unwrap()
        else {
            panic!("expected Run");
        };
        assert!(
            try_socket_query(dir.path(), command, &args, Some("codex"), 1_766_586_000_000)
                .is_none()
        );

        // get --meta on a Handful full UUID must fall back to SQLite for handful_members.
        let id_str = bundle_id.to_string();
        let get_words: Vec<String> = ["get", "--meta", &id_str]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let crate::args::Invocation::Run { command, args, .. } =
            crate::args::parse_cli(&get_words).unwrap()
        else {
            panic!("expected Run");
        };
        assert!(
            try_socket_query(dir.path(), command, &args, Some("codex"), 1_766_586_000_000)
                .is_none()
        );
    }

    #[test]
    fn wait_for_event_registers_and_unregisters_listener_lease_automatically() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let wait_store = open_wait_store(&data_dir, shelf_protocol::DeviceId::new("box")).unwrap();
        let observer = open_wait_store(&data_dir, shelf_protocol::DeviceId::new("obs")).unwrap();
        let clock = shelf_core::SystemClock;
        let start_seq = wait_store.latest_event_seq().unwrap();
        let (cancel_tx, cancel_rx) = std::sync::mpsc::channel();
        let wait_dir = data_dir;

        #[expect(
            clippy::disallowed_methods,
            reason = "home(process): test joins wait_for_event thread"
        )]
        let handle = std::thread::spawn(move || {
            let spec = WaitSpec {
                after_seq: start_seq,
                kind: Some("trigger".to_owned()),
                gesture: Some("ask_agent".to_owned()),
                device: None,
                agent: Some("Codex Waiter".to_owned()),
                label: Some("claimed".to_owned()),
                timeout_sec: 10,
            };
            wait_for_event(&wait_store, &wait_dir, &spec, Some(&cancel_rx), |_| {})
        });

        let mut seen = Vec::new();
        for _ in 0..80 {
            seen = observer
                .list_active_trigger_listeners(Some("ask_agent"), &clock)
                .unwrap();
            if !seen.is_empty() {
                break;
            }
            std::thread::park_timeout(std::time::Duration::from_millis(25));
        }
        assert_eq!(
            seen.len(),
            1,
            "wait_for_event must register its listener lease"
        );
        assert_eq!(seen[0].name, "Codex Waiter");
        assert_eq!(seen[0].actions, vec!["ask_agent"]);
        assert!(
            observer
                .list_active_trigger_listeners(Some("translate"), &clock)
                .unwrap()
                .is_empty()
        );

        cancel_tx.send(()).unwrap();
        let res = handle.join().unwrap().unwrap();
        assert_eq!(res["timed_out"], true);
        assert_eq!(res["cancelled"], true);
        assert!(
            observer
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .is_empty(),
            "wait_for_event must unregister its listener lease on return"
        );
    }

    #[test]
    fn events_flags_validate_forever_and_kind() {
        let mut bench = crate::ops::tests::Bench::new();
        let mut ops = bench.ops("codex");

        let no_follow = run_cli_args(&mut ops, &["events", "--forever"]).unwrap_err();
        assert_eq!(no_follow.code, WireErrorCode::InvalidArgument);

        let with_clear = run_cli_args(&mut ops, &["events", "--clear", "--forever"]).unwrap_err();
        assert_eq!(with_clear.code, WireErrorCode::InvalidArgument);

        let with_timeout = run_cli_args(
            &mut ops,
            &["events", "--follow", "--forever", "--timeout-sec", "10"],
        )
        .unwrap_err();
        assert_eq!(with_timeout.code, WireErrorCode::InvalidArgument);

        let bad_kind = run_cli_args(&mut ops, &["events", "--kind", "search_miss"]).unwrap_err();
        assert_eq!(bad_kind.code, WireErrorCode::InvalidArgument);

        // Non-follow filtering by --kind and --source works.
        ops.trigger("ask_agent", None, None).unwrap();
        ops.trigger("summarise", None, None).unwrap();
        let filtered = run_cli_args(
            &mut ops,
            &["events", "--kind", "trigger", "--source", "ask_agent"],
        )
        .unwrap();
        let rows = filtered.json.as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["source"], "ask_agent");
    }

    #[test]
    fn events_clear_rejects_filter_and_stream_flags_without_deleting_events() {
        let mut bench = crate::ops::tests::Bench::new();
        let mut ops = bench.ops("codex");
        ops.trigger("ask_agent", None, None).unwrap();
        ops.trigger("translate", None, None).unwrap();
        let before = ops.store.latest_event_seq().unwrap();
        assert!(before >= 2);

        let bad_combos: &[&[&str]] = &[
            &["events", "--clear", "--source", "ask_agent"],
            &["events", "--clear", "--kind", "trigger"],
            &["events", "--clear", "--limit", "5"],
            &["events", "--clear", "--follow"],
            &["events", "--clear", "--forever"],
            &["events", "--clear", "--after-seq", "0"],
            &["events", "--clear", "--timeout-sec", "5"],
        ];
        for words in bad_combos {
            let err = run_cli_args(&mut ops, words).unwrap_err();
            assert_eq!(
                err.code,
                WireErrorCode::InvalidArgument,
                "expected InvalidArgument for {words:?}"
            );
        }
        assert_eq!(
            ops.store.recent_durable_events(10).unwrap().len(),
            2,
            "events must remain intact after rejected --clear"
        );
    }

    #[test]
    fn events_filter_applies_before_limit() {
        let mut bench = crate::ops::tests::Bench::new();
        let mut ops = bench.ops("codex");
        let first = ops.trigger("ask_agent", None, None).unwrap();
        ops.trigger("translate", None, None).unwrap();

        let latest = run_cli_args(
            &mut ops,
            &["events", "--source", "ask_agent", "--limit", "1"],
        )
        .unwrap();
        let rows = latest.json.as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["source"], "ask_agent");
        assert_eq!(rows[0]["seq"], first.seq);

        let after = run_cli_args(
            &mut ops,
            &[
                "events",
                "--after-seq",
                "0",
                "--source",
                "ask_agent",
                "--limit",
                "1",
            ],
        )
        .unwrap();
        let after_rows = after.json.as_array().unwrap();
        assert_eq!(after_rows.len(), 1);
        assert_eq!(after_rows[0]["source"], "ask_agent");
        assert_eq!(after_rows[0]["seq"], first.seq);
    }

    #[test]
    fn lease_renew_recovers_after_expiry_and_updates_seq() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_wait_store(dir.path(), shelf_protocol::DeviceId::new("box")).unwrap();
        let clock = shelf_core::FakeClock::new(1_766_800_000_000);

        let mut lease = TriggerListenerLease::acquire(
            &store,
            "Recovery Agent",
            &["ask_agent".to_owned()],
            20,
            &clock,
        )
        .unwrap();
        let old_id = lease.listener_id.clone();
        let old_seq = lease.seq;

        // Advance past expiry so heartbeat returns false and renew must re-acquire.
        clock.advance(25_000);
        assert!(
            store
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .is_empty()
        );
        lease.renew(&clock);

        let active = store.list_active_trigger_listeners(None, &clock).unwrap();
        assert_eq!(active.len(), 1);
        assert_ne!(active[0].listener_id, old_id);
        assert_ne!(active[0].seq, old_seq);
        assert_eq!(lease.listener_id, active[0].listener_id);
        assert_eq!(lease.seq, active[0].seq);
        assert_eq!(active[0].name, "Recovery Agent");
        assert_eq!(active[0].actions, vec!["ask_agent"]);

        drop(lease);
        assert!(
            store
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn follow_events_renews_lease_across_short_reconnect_cycles() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let observer = open_wait_store(&data_dir, shelf_protocol::DeviceId::new("obs")).unwrap();
        let (cancel_tx, cancel_rx) = std::sync::mpsc::channel();
        let thread_dir = data_dir;

        #[expect(
            clippy::disallowed_methods,
            reason = "home(process): test joins follow_events_with_cancel thread"
        )]
        let handle = std::thread::spawn(move || {
            let mut store =
                open_wait_store(&thread_dir, shelf_protocol::DeviceId::new("follow")).unwrap();
            let fake = shelf_platform::FakePlatform::new();
            let mut ops = ShelfOps {
                store: &mut store,
                clipboard: &fake,
                injector: &fake,
                clock: &shelf_core::SystemClock,
                data_dir: thread_dir,
                device_id: shelf_protocol::DeviceId::new("follow"),
                agent_name: "Forever Renewer".to_owned(),
                explicit_agent: true,
            };
            let words: Vec<String> = ["events", "--follow", "--kind", "trigger", "--forever"]
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            let crate::args::Invocation::Run { args, .. } = crate::args::parse_cli(&words).unwrap()
            else {
                panic!("expected Run");
            };
            follow_events_with_cancel(
                &mut ops,
                &args,
                Some(&cancel_rx),
                std::time::Duration::from_millis(45),
                std::time::Duration::from_millis(20),
            )
        });

        let clock = shelf_core::SystemClock;
        let mut initial_hb = None;
        for _ in 0..80 {
            let list = observer
                .list_active_trigger_listeners(None, &clock)
                .unwrap();
            if let Some(first) = list.first() {
                initial_hb = Some(first.heartbeat_at_ms);
                break;
            }
            std::thread::park_timeout(std::time::Duration::from_millis(15));
        }
        let first_hb = initial_hb.expect("follow lease should register");

        // Wait across multiple 20ms reconnect cycles; renewal at 45ms must still fire and advance heartbeat_at_ms.
        let mut renewed_hb = first_hb;
        for _ in 0..80 {
            std::thread::park_timeout(std::time::Duration::from_millis(20));
            let list = observer
                .list_active_trigger_listeners(None, &clock)
                .unwrap();
            if let Some(first) = list.first()
                && first.heartbeat_at_ms > first_hb
            {
                renewed_hb = first.heartbeat_at_ms;
                break;
            }
        }
        cancel_tx.send(()).unwrap();
        let reply = handle.join().unwrap().unwrap();
        assert_eq!(reply.exit_code, 0);
        assert!(
            renewed_hb > first_hb,
            "expected heartbeat_at_ms to advance across reconnect cycles ({first_hb} -> {renewed_hb})"
        );
        assert!(
            observer
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .is_empty(),
            "follow lease must be removed on clean cancellation"
        );
    }

    #[test]
    fn drain_durable_events_handles_burst_over_64_without_stranding() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_wait_store(dir.path(), shelf_protocol::DeviceId::new("box")).unwrap();
        let clock = shelf_core::FakeClock::new(1_766_800_000_000);
        let start_seq = store.latest_event_seq().unwrap();

        for i in 0..70u64 {
            store
                .record_kind_event(
                    shelf_core::Clock::now_unix_ms(&clock) + i,
                    None,
                    shelf_store::EVENT_KIND_PASTED,
                    Some("notes"),
                    None,
                )
                .unwrap();
        }
        let trigger = store
            .record_trigger_event("ask_agent", None, Some("phone"), &clock)
            .unwrap();

        let spec = WaitSpec {
            after_seq: start_seq,
            kind: Some("trigger".to_owned()),
            gesture: Some("ask_agent".to_owned()),
            device: None,
            agent: Some("Burst Tester".to_owned()),
            label: None,
            timeout_sec: 1,
        };
        let res = wait_for_event(&store, dir.path(), &spec, None, |_| {}).unwrap();
        assert_eq!(res["timed_out"], false);
        assert_eq!(res["cursor_seq"], trigger.seq);
        assert_eq!(res["event"]["source"], "ask_agent");
    }

    #[test]
    fn wait_for_event_drains_commit_made_before_poll_starts_after_disconnect() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let store = open_wait_store(&data_dir, shelf_protocol::DeviceId::new("box")).unwrap();
        let start_seq = store.latest_event_seq().unwrap();

        // Bind a raw Unix socket that accepts one subscription, writes a trigger straight to
        // SQLite, and immediately closes the socket WITHOUT sending a push frame.
        let sock_path = data_dir.join("shelf.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
        let writer_dir = data_dir.clone();
        #[expect(
            clippy::disallowed_methods,
            reason = "home(process): mock IPC thread for disconnect-race test"
        )]
        let mock_ipc = std::thread::spawn(move || {
            use std::io::BufRead;
            let (stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(stream);
            let mut line = String::new();
            drop(reader.read_line(&mut line));
            let writer_store =
                open_wait_store(&writer_dir, shelf_protocol::DeviceId::new("writer")).unwrap();
            writer_store
                .record_trigger_event("ask_agent", None, Some("phone"), &shelf_core::SystemClock)
                .unwrap()
                .seq
        });

        let spec = WaitSpec {
            after_seq: start_seq,
            kind: Some("trigger".to_owned()),
            gesture: Some("ask_agent".to_owned()),
            device: None,
            agent: Some("Race Tester".to_owned()),
            label: None,
            timeout_sec: 1,
        };
        let res = wait_for_event(&store, &data_dir, &spec, None, |_| {}).unwrap();
        let expected_seq = mock_ipc.join().unwrap();
        assert_eq!(res["timed_out"], false);
        assert_eq!(res["transport"], "poll");
        assert_eq!(res["cursor_seq"], expected_seq);
    }

    #[test]
    fn unrepresentable_filters_skip_auto_registration_and_empty_action_errors() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let observer = open_wait_store(&data_dir, shelf_protocol::DeviceId::new("obs")).unwrap();
        let clock = shelf_core::SystemClock;

        // 1. wait with --device must NOT register a listener lease.
        let wait_store = open_wait_store(&data_dir, shelf_protocol::DeviceId::new("w1")).unwrap();
        let (tx1, rx1) = std::sync::mpsc::channel();
        let d1 = data_dir.clone();
        #[expect(clippy::disallowed_methods, reason = "home(process): test thread")]
        let h1 = std::thread::spawn(move || {
            let spec = WaitSpec {
                after_seq: wait_store.latest_event_seq().unwrap(),
                kind: Some("trigger".to_owned()),
                gesture: None,
                device: Some("impossible_device".to_owned()),
                agent: Some("Device Waiter".to_owned()),
                label: None,
                timeout_sec: 5,
            };
            wait_for_event(&wait_store, &d1, &spec, Some(&rx1), |_| {})
        });
        std::thread::park_timeout(std::time::Duration::from_millis(80));
        assert!(
            observer
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .is_empty(),
            "wait --device must not advertise a listener lease"
        );
        tx1.send(()).unwrap();
        assert_eq!(h1.join().unwrap().unwrap()["cancelled"], true);

        // 2. events --follow --kind trigger --source foo.bar must NOT register a wildcard lease.
        let (tx2, rx2) = std::sync::mpsc::channel();
        let d2 = data_dir;
        #[expect(clippy::disallowed_methods, reason = "home(process): test thread")]
        let h2 = std::thread::spawn(move || {
            let mut store = open_wait_store(&d2, shelf_protocol::DeviceId::new("f1")).unwrap();
            let fake = shelf_platform::FakePlatform::new();
            let mut ops = ShelfOps {
                store: &mut store,
                clipboard: &fake,
                injector: &fake,
                clock: &shelf_core::SystemClock,
                data_dir: d2,
                device_id: shelf_protocol::DeviceId::new("f1"),
                agent_name: "Dot Filter Follow".to_owned(),
                explicit_agent: true,
            };
            let words: Vec<String> = [
                "events", "--follow", "--kind", "trigger", "--source", "foo.bar",
            ]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
            let crate::args::Invocation::Run { args, .. } = crate::args::parse_cli(&words).unwrap()
            else {
                panic!("expected Run");
            };
            follow_events_with_cancel(
                &mut ops,
                &args,
                Some(&rx2),
                LEASE_RENEW_INTERVAL,
                POLL_RECONNECT_INTERVAL,
            )
        });
        std::thread::park_timeout(std::time::Duration::from_millis(80));
        assert!(
            observer
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .is_empty(),
            "unrepresentable --source foo.bar must not register a wildcard listener"
        );
        tx2.send(()).unwrap();
        assert_eq!(h2.join().unwrap().unwrap().exit_code, 0);

        // 3. listeners register --name B --action ',' must return InvalidArgument.
        let err = run_listeners_command(
            &observer,
            &[
                "register".to_owned(),
                "--name".to_owned(),
                "B".to_owned(),
                "--action".to_owned(),
                ",".to_owned(),
            ],
            None,
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, WireErrorCode::InvalidArgument);
        let err_empty = run_listeners_command(
            &observer,
            &[
                "register".to_owned(),
                "--name".to_owned(),
                "B".to_owned(),
                "--action".to_owned(),
                "".to_owned(),
            ],
            None,
            false,
        )
        .unwrap_err();
        assert_eq!(err_empty.code, WireErrorCode::InvalidArgument);
    }

    #[test]
    fn listeners_json_flag_after_subcommand_and_unregister_selectors() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_wait_store(dir.path(), shelf_protocol::DeviceId::new("box")).unwrap();
        let clock = shelf_core::SystemClock;

        // `register ... --json` and `list --json` succeed cleanly.
        assert_eq!(
            run_listeners_command(
                &store,
                &[
                    "register".to_owned(),
                    "--name".to_owned(),
                    "Dup".to_owned(),
                    "--json".to_owned(),
                ],
                None,
                false,
            )
            .unwrap(),
            0
        );
        assert_eq!(
            run_listeners_command(
                &store,
                &[
                    "register".to_owned(),
                    "--name".to_owned(),
                    "dup".to_owned(),
                    "--json".to_owned(),
                ],
                None,
                true,
            )
            .unwrap(),
            0
        );
        assert_eq!(
            run_listeners_command(
                &store,
                &["list".to_owned(), "--json".to_owned()],
                None,
                false
            )
            .unwrap(),
            0
        );

        let both = store.list_active_trigger_listeners(None, &clock).unwrap();
        assert_eq!(both.len(), 2);

        // Positional unregister rejects ambiguity.
        let ambig = run_listeners_command(
            &store,
            &["unregister".to_owned(), "Dup".to_owned()],
            None,
            false,
        )
        .unwrap_err();
        assert_eq!(ambig.code, WireErrorCode::InvalidArgument);
        assert_eq!(
            store
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .len(),
            2
        );

        // --id deletes strictly one matching row.
        assert_eq!(
            run_listeners_command(
                &store,
                &[
                    "unregister".to_owned(),
                    "--id".to_owned(),
                    both[0].listener_id.clone(),
                ],
                None,
                false,
            )
            .unwrap(),
            0
        );
        assert_eq!(
            store
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .len(),
            1
        );

        // --name deletes remaining row(s) by name.
        assert_eq!(
            run_listeners_command(
                &store,
                &[
                    "unregister".to_owned(),
                    "--name".to_owned(),
                    "dup".to_owned(),
                ],
                None,
                false,
            )
            .unwrap(),
            0
        );
        assert!(
            store
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(unix)]
    #[test]
    fn sigint_cleans_up_follow_lease_in_child_process() {
        const HELPER_ENV: &str = "SHELF_TEST_SIGINT_FOLLOW_DIR";
        if let Ok(raw_dir) = std::env::var(HELPER_ENV) {
            let data_dir = std::path::PathBuf::from(raw_dir);
            let mut store =
                open_wait_store(&data_dir, shelf_protocol::DeviceId::new("sig-child")).unwrap();
            let fake = shelf_platform::FakePlatform::new();
            let mut ops = ShelfOps {
                store: &mut store,
                clipboard: &fake,
                injector: &fake,
                clock: &shelf_core::SystemClock,
                data_dir,
                device_id: shelf_protocol::DeviceId::new("sig-child"),
                agent_name: "SigChild".to_owned(),
                explicit_agent: true,
            };
            let words: Vec<String> = ["events", "--follow", "--kind", "trigger", "--forever"]
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            let crate::args::Invocation::Run { args, .. } = crate::args::parse_cli(&words).unwrap()
            else {
                panic!("expected Run");
            };
            let reply = follow_events_cmd(&mut ops, &args).unwrap();
            assert_eq!(reply.exit_code, 0);
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let observer = open_wait_store(dir.path(), shelf_protocol::DeviceId::new("obs")).unwrap();
        let clock = shelf_core::SystemClock;

        #[expect(
            clippy::disallowed_methods,
            reason = "home(process): spawns self test binary to verify real SIGINT lease cleanup"
        )]
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "commands::tests::sigint_cleans_up_follow_lease_in_child_process",
            ])
            .env(HELPER_ENV, dir.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();

        let mut registered = false;
        for _ in 0..100 {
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
        assert!(registered, "child follow process must register its lease");

        let pid = rustix::process::Pid::from_raw(child.id() as i32).unwrap();
        rustix::process::kill_process(pid, rustix::process::Signal::INT).unwrap();
        let status = child.wait().unwrap();
        assert!(
            status.success(),
            "child must exit cleanly on SIGINT, got {status}"
        );
        assert!(
            observer
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .is_empty(),
            "child must remove its trigger listener lease on SIGINT"
        );
    }

    #[test]
    fn wait_filters_match_exact_action_and_reject_whitespace_wildcard() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_wait_store(dir.path(), shelf_protocol::DeviceId::new("box")).unwrap();
        let clock = shelf_core::FakeClock::new(1_766_900_000_000);

        // Explicit whitespace-only filter must NOT advertise a wildcard listener.
        assert_eq!(representable_listener_actions(Some("   ")), None);
        assert_eq!(representable_listener_actions(Some("")), None);
        assert_eq!(representable_listener_actions(None), Some(Vec::new()));

        // WaitSpec::from_args normalises whitespace-only gesture to None.
        let words: Vec<String> = ["wait", "--kind", "trigger", "--gesture", "   "]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let crate::args::Invocation::Run { args, .. } = crate::args::parse_cli(&words).unwrap()
        else {
            panic!("expected Run");
        };
        let parsed_spec = WaitSpec::from_args(&args, 0);
        assert!(parsed_spec.gesture.is_none());

        // Exact action matching: `ask_agent` must NOT match `ask_agent_test`.
        let ev_prefix = store
            .record_trigger_event("ask_agent_test", None, Some("phone"), &clock)
            .unwrap();
        let ev_exact = store
            .record_trigger_event("ask_agent", None, Some("phone"), &clock)
            .unwrap();
        let spec = WaitSpec {
            after_seq: 0,
            kind: Some("trigger".to_owned()),
            gesture: Some("ask_agent".to_owned()),
            device: None,
            agent: Some("Codex".to_owned()),
            label: None,
            timeout_sec: 1,
        };
        assert!(!durable_event_matches(&store, &spec, &ev_prefix));
        assert!(durable_event_matches(&store, &spec, &ev_exact));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "home(thread): test spawns fake IPC server and cancel trigger, both joined cleanly"
    )]
    fn forever_recovers_from_ipc_lagged_frame_without_exiting() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let sock_path = crate::ipc::socket_path(dir.path());
        let listener = UnixListener::bind(&sock_path).unwrap();
        let clock = shelf_core::SystemClock;

        let mut store = open_wait_store(dir.path(), shelf_protocol::DeviceId::new("box")).unwrap();
        let ev1 = store
            .record_trigger_event("ask_agent", None, Some("phone"), &clock)
            .unwrap();

        let (seen_second_tx, seen_second_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            // Connection 1: send Lagged frame and close.
            let (mut s1, _) = listener.accept().unwrap();
            let mut r1 = BufReader::new(s1.try_clone().unwrap());
            let mut line = String::new();
            let _ = r1.read_line(&mut line).unwrap();
            let frame = serde_json::json!({
                "event": "lagged",
                "earliest_seq": ev1.seq,
                "boot_epoch": 999_999u64,
            });
            writeln!(s1, ">{frame}").unwrap();
            s1.flush().unwrap();
            drop(s1);

            // Connection 2: proves `--forever` stayed alive and reconnected after Lagged!
            let (mut s2, _) = listener.accept().unwrap();
            let mut r2 = BufReader::new(s2.try_clone().unwrap());
            line.clear();
            let _ = r2.read_line(&mut line).unwrap();
            let ready = serde_json::json!({
                "event": "ready",
                "current_seq": ev1.seq,
                "boot_epoch": 999_999u64,
            });
            writeln!(s2, ">{ready}").unwrap();
            s2.flush().unwrap();
            seen_second_tx.send(()).unwrap();
            std::thread::park_timeout(std::time::Duration::from_secs(2));
        });

        let (cancel_tx, cancel_rx) = std::sync::mpsc::channel();
        let cancel_handle = std::thread::spawn(move || {
            seen_second_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("--forever must reconnect after Lagged instead of exiting");
            cancel_tx.send(()).unwrap();
        });

        let fake = shelf_platform::FakePlatform::new();
        let mut ops = ShelfOps {
            store: &mut store,
            clipboard: &fake,
            injector: &fake,
            clock: &clock,
            data_dir: dir.path().to_path_buf(),
            device_id: shelf_protocol::DeviceId::new("box"),
            agent_name: "LagTester".to_owned(),
            explicit_agent: true,
        };
        let words: Vec<String> = ["events", "--follow", "--kind", "trigger", "--forever"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let crate::args::Invocation::Run { args, .. } = crate::args::parse_cli(&words).unwrap()
        else {
            panic!("expected Run");
        };
        let reply = follow_events_with_cancel(
            &mut ops,
            &args,
            Some(&cancel_rx),
            LEASE_RENEW_INTERVAL,
            POLL_RECONNECT_INTERVAL,
        )
        .unwrap();
        assert_eq!(reply.exit_code, 0);
        cancel_handle.join().unwrap();
        server.join().unwrap();
    }
}
