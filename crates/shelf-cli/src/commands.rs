//! Runs a parsed command and says what happened, the same way for the CLI and MCP.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Serialize;
use serde_json::Value;
use shelf_core::page::site_filter;
use shelf_core::{AgentAction, ParsedQuery, WireErrorCode};
use shelf_protocol::{CodeMeta, ContentKind};

use crate::args::{Args, Command, Surface};
use crate::content::{representations, resolve_type, type_name};
use crate::files;
use crate::ipc::{SocketQuery, SocketReply, query_listener};
use crate::ops::{
    AppStatus, AuditRow, CmdError, ItemSummary, ListResult, Offer, ShelfOps, StatusResult,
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

/// Attempts a read-only fast path over `shelf.sock` so `shelf latest`, `shelf list`, and
/// `shelf search` skip opening SQLite when `Shelf.app` is warm. Returns `None` whenever the
/// socket is unavailable, the listener predates query RPC, or flags require local SQL parsing.
#[must_use]
pub fn try_socket_query(
    data_dir: &Path,
    command: &Command,
    args: &Args,
    agent: Option<&str>,
    now: u64,
) -> Option<Result<Reply, CmdError>> {
    let agent = agent.map(ToOwned::to_owned);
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
                && !args.switch("saved") =>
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
                && !args.switch("saved")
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
        SocketReply::Err { message, code } => {
            let wire_code = match code {
                2 => WireErrorCode::InvalidArgument,
                3 => WireErrorCode::NotFound,
                4 => WireErrorCode::PolicyDenied,
                5 => WireErrorCode::ClipboardUnavailable,
                _ => return None,
            };
            Some(Err(CmdError::new(wire_code, message)))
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
        "list" => find(ops, args, AgentAction::List, now),
        "search" => find(ops, args, AgentAction::Search, now),
        "get" if args.switch("meta") => {
            let item = ops.describe(id)?;
            let mut reply = Reply::new(&item, String::new())?;
            reply.body = Some(format!("{}\n", reply.json));
            Ok(reply)
        }
        "get" => get(ops, args, id),
        "put" => put(ops, args),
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
fn find(
    ops: &mut ShelfOps<'_>,
    args: &Args,
    action: AgentAction,
    now: u64,
) -> Result<Reply, CmdError> {
    let words = args.text("query").unwrap_or_default();
    let mut query = ops.store.parse_query(words, ops.clock)?;
    if let Some(slip) = mistyped_filter(words) {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            format!("{slip} is not a kind; use text, code, link, image, file or colour"),
        ));
    }
    query.kind = args.kind().or(query.kind);
    query.app = args.text("app").map(str::to_lowercase).or(query.app);
    let site = args.text("site").map(site_filter);
    query.site = site.filter(|site| !site.is_empty()).or(query.site);
    query.saved_only |= args.switch("saved");
    if action == AgentAction::Search && query == ParsedQuery::default() {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "search needs a word or a filter; list shows everything",
        ));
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

/// `type:imge` would otherwise be searched for as a word and quietly find nothing.
fn mistyped_filter(words: &str) -> Option<&str> {
    if words.contains('"') {
        return None;
    }
    words.split_whitespace().find(|word| {
        word.split_once(':').is_some_and(|(name, kind)| {
            matches!(name.to_ascii_lowercase().as_str(), "type" | "kind")
                && kind.parse::<ContentKind>().is_err()
        })
    })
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
    reply.body = got.text;
    Ok(reply)
}

fn put(ops: &mut ShelfOps<'_>, args: &Args) -> Result<Reply, CmdError> {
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
    put_bytes(
        ops,
        args,
        bytes,
        matches!(source, "file" | "path").then_some(path),
    )
}

/// Stores `bytes`, from a file when `path` is given. The CLI also calls this for stdin.
pub fn put_bytes(
    ops: &mut ShelfOps<'_>,
    args: &Args,
    bytes: Vec<u8>,
    path: Option<&Path>,
) -> Result<Reply, CmdError> {
    let file_name = path
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned());
    let declared = args.text("type").map(resolve_type).transpose()?;
    let done = ops.put(Offer {
        representations: representations(bytes, declared, file_name.as_deref())?,
        title: args.text("title").map(str::to_owned).or(file_name),
        save: args.switch("save"),
        copy: args.switch("copy"),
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
        let is_language = serde_json::from_value::<CodeMeta>(item.details.clone())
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
