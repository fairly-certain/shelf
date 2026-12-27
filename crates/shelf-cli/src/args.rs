//! The one table of Shelf commands, and the one parser behind it.
//!
//! CLI flags, `--help`, MCP input schemas and MCP argument checking all come from [`COMMANDS`].
//! MCP exposes exactly 5 orthogonal tools (`shelf_find`, `shelf_get`, `shelf_put`, `shelf_wait`,
//! `shelf_copy`), while the CLI keeps all backward-compatible aliases and human-only commands.
//! Anything not in the table is an error with a suggestion, never a guess.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;

use serde_json::{Map, Value, json};
use shelf_core::WireErrorCode;
use shelf_protocol::ContentKind;
use shelf_store::default_data_dir;

use crate::ops::CmdError;

/// Most clips one `list` or `search` returns on the CLI.
const MAX_LIMIT: u64 = 200;
/// Most clips one `find` / `shelf_find` returns.
const MAX_FIND_LIMIT: u64 = 50;
/// Hard ceiling for `shelf_wait` / `shelf wait` so calls stay under 60s tool timeouts.
pub const MAX_WAIT_SECS: u64 = 55;
/// Default inline text budget for `shelf_get` before spilling to `<data-dir>/exports/`.
pub const DEFAULT_GET_MAX_BYTES: u64 = 8_192;
/// Hard cap for `shelf_get`'s caller-supplied `max_bytes`.
pub const MAX_GET_BYTES: u64 = 65_536;

/// What a parameter accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accepts {
    /// Present or absent (`true` / `false` over MCP).
    Switch,
    /// Free text.
    Text,
    /// Whole number within the bounds.
    Count { min: u64, max: u64 },
    /// One of the six clip kinds.
    Kind,
    /// One of a fixed set of lowercase string options.
    Choice(&'static [&'static str]),
    /// Additional representations: `"TYPE=LITERAL"`, `"TYPE=@PATH"`, or `{type, text?, path?}` on MCP.
    Also,
    /// Non-empty string items (repeatable flag on CLI, array of strings on MCP).
    Strings,
}

/// Where a parameter exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    Both,
    Cli,
    Mcp,
}

/// One flag (`--name`) and MCP argument (`name`).
#[derive(Debug, Clone, Copy)]
pub struct Param {
    pub name: &'static str,
    pub accepts: Accepts,
    pub surface: Surface,
    pub required: bool,
    pub repeatable: bool,
    pub help: &'static str,
}

/// How a command treats words that are not flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Words {
    /// None allowed.
    None,
    /// Exactly one, stored under this parameter.
    One(&'static str),
    /// All of them joined with spaces. A leading single dash is part of the word (`-draft`).
    Joined(&'static str),
    /// Handed on untouched to a command with its own parser.
    Raw(&'static str),
}

/// One `shelf` subcommand, and the `shelf_<name>` MCP tool when `tool` is set.
#[derive(Debug, Clone, Copy)]
pub struct Command {
    pub name: &'static str,
    pub words: Words,
    pub about: &'static str,
    /// `None` keeps the command off MCP.
    pub tool: Option<Tool>,
    pub params: &'static [Param],
}

/// How a command is offered over MCP. Clients use these annotations to decide whether to ask the
/// user first, so each describes the worst the tool can do.
#[derive(Debug, Clone, Copy)]
pub struct Tool {
    pub about: &'static str,
    /// Changes no clip and not the clipboard.
    pub reads_only: bool,
    /// Can take something away: a clip, or what was on the clipboard.
    pub destroys: bool,
    /// Asking again with the same arguments has no additional effect.
    pub repeatable: bool,
}

const fn param(
    name: &'static str,
    accepts: Accepts,
    surface: Surface,
    help: &'static str,
) -> Param {
    Param {
        name,
        accepts,
        surface,
        required: false,
        repeatable: false,
        help,
    }
}

const fn required(mut p: Param) -> Param {
    p.required = true;
    p
}

const fn repeatable(mut p: Param) -> Param {
    p.repeatable = true;
    p
}

const ID: Param = param(
    "id",
    Accepts::Text,
    Surface::Both,
    "clip ID, unique prefix, or latest (reads only)",
);
const COPY_ID: Param = required(param(
    "id",
    Accepts::Text,
    Surface::Both,
    "clip ID or prefix (no latest)",
));
const KIND: Param = param(
    "kind",
    Accepts::Kind,
    Surface::Both,
    "only text, code, link, image, file or colour",
);
const KIND_CLI: Param = param(
    "kind",
    Accepts::Kind,
    Surface::Cli,
    "only text, code, link, image, file or colour",
);
const APP: Param = param(
    "app",
    Accepts::Text,
    Surface::Both,
    "only from apps whose name contains this",
);
const APP_CLI: Param = param(
    "app",
    Accepts::Text,
    Surface::Cli,
    "only from apps whose name contains this",
);
const SITE: Param = param(
    "site",
    Accepts::Text,
    Surface::Both,
    "only copied from this website, such as github.com",
);
const SITE_CLI: Param = param(
    "site",
    Accepts::Text,
    Surface::Cli,
    "only copied from this website, such as github.com",
);
const LANG: Param = param(
    "lang",
    Accepts::Text,
    Surface::Both,
    "only code in this language, such as rust, python or ts",
);
const LANG_CLI: Param = param(
    "lang",
    Accepts::Text,
    Surface::Cli,
    "only code in this language, such as rust, python or ts",
);
const DEVICE: Param = param(
    "device",
    Accepts::Text,
    Surface::Both,
    "only from devices whose name or ID contains this",
);
const DEVICE_CLI: Param = param(
    "device",
    Accepts::Text,
    Surface::Cli,
    "only from devices whose name or ID contains this",
);
const FROM_AGENT: Param = param(
    "from-agent",
    Accepts::Switch,
    Surface::Both,
    "only clips added by an agent",
);
const FROM_AGENT_CLI: Param = param(
    "from-agent",
    Accepts::Switch,
    Surface::Cli,
    "only clips added by an agent",
);
const HAS_PAGE: Param = param(
    "has-page",
    Accepts::Switch,
    Surface::Both,
    "only clips copied from a web page",
);
const HAS_PAGE_CLI: Param = param(
    "has-page",
    Accepts::Switch,
    Surface::Cli,
    "only clips copied from a web page",
);
const AWAY: Param = param(
    "away",
    Accepts::Switch,
    Surface::Both,
    "only clips whose full content lives on another device",
);
const AWAY_CLI: Param = param(
    "away",
    Accepts::Switch,
    Surface::Cli,
    "only clips whose full content lives on another device",
);
const SAVED: Param = param("saved", Accepts::Switch, Surface::Both, "only saved clips");
const SAVED_CLI: Param = param("saved", Accepts::Switch, Surface::Cli, "only saved clips");
const ALL_HISTORY_CLI: Param = param(
    "all-history",
    Accepts::Switch,
    Surface::Cli,
    "include clips older than 24h",
);
const LIMIT: Param = param(
    "limit",
    Accepts::Count {
        min: 1,
        max: MAX_LIMIT,
    },
    Surface::Cli,
    "how many (1-200, default 20)",
);
const OFFSET: Param = param(
    "offset",
    Accepts::Count {
        min: 0,
        max: u32::MAX as u64,
    },
    Surface::Cli,
    "skip this many",
);
const TYPE: Param = param(
    "type",
    Accepts::Text,
    Surface::Both,
    "MIME type or UTI, e.g. text/html or image/png",
);
const COPY_AS_OPTIONS: &[&str] = &["plain", "html", "raw"];

/// Every command, in `--help` order. Exactly 5 carry `tool: Some(...)`.
pub const COMMANDS: &[Command] = &[
    Command {
        name: "find",
        words: Words::Joined("query"),
        about: "Find clips (default: recent 24h + saved on MCP); TSV rows with cursor pagination",
        tool: Some(Tool {
            about: "Find clips as TSV rows (id, age, kind*, source, preview). Empty=count 0.",
            reads_only: true,
            destroys: false,
            repeatable: true,
        }),
        params: &[
            param(
                "query",
                Accepts::Text,
                Surface::Both,
                "text + tokens: from:me from:agent device: kind: lang: site: app: saved all-history after: before: -word \"phrase\"",
            ),
            param(
                "limit",
                Accepts::Count {
                    min: 1,
                    max: MAX_FIND_LIMIT,
                },
                Surface::Both,
                "1-50, default 10",
            ),
            param(
                "cursor",
                Accepts::Text,
                Surface::Both,
                "next_cursor from prior call",
            ),
            KIND_CLI,
            LANG_CLI,
            APP_CLI,
            SITE_CLI,
            DEVICE_CLI,
            SAVED_CLI,
            FROM_AGENT_CLI,
            HAS_PAGE_CLI,
            AWAY_CLI,
            ALL_HISTORY_CLI,
            param(
                "meaning",
                Accepts::Switch,
                Surface::Cli,
                "also search local embeddings via sense.sock",
            ),
            param(
                "min-score",
                Accepts::Text,
                Surface::Cli,
                "minimum cosine score for --meaning (-1.0 to 1.0, default 0.25)",
            ),
        ],
    },
    Command {
        name: "get",
        words: Words::One("id"),
        about: "Read a clip (or provenance/staleness with --meta); large text and binaries spill to exports/",
        tool: Some(Tool {
            about: "Read clip with provenance header. meta=true gives provenance/reps/staleness. Large/binary spills via resource_link.",
            reads_only: true,
            destroys: false,
            repeatable: true,
        }),
        params: &[
            param(
                "id",
                Accepts::Text,
                Surface::Cli,
                "clip ID, unique prefix, or latest",
            ),
            required(param(
                "id",
                Accepts::Text,
                Surface::Mcp,
                "clip ID, prefix, or latest",
            )),
            TYPE,
            param(
                "meta",
                Accepts::Switch,
                Surface::Both,
                "return provenance, reps, staleness",
            ),
            param(
                "offset",
                Accepts::Count {
                    min: 0,
                    max: u32::MAX as u64,
                },
                Surface::Both,
                "0-based line offset",
            ),
            param(
                "limit",
                Accepts::Count {
                    min: 1,
                    max: 10_000,
                },
                Surface::Both,
                "max lines",
            ),
            param(
                "max_bytes",
                Accepts::Count {
                    min: 256,
                    max: MAX_GET_BYTES,
                },
                Surface::Mcp,
                "default 8192, max 65536",
            ),
            param(
                "max-bytes",
                Accepts::Count {
                    min: 256,
                    max: MAX_GET_BYTES,
                },
                Surface::Cli,
                "inline byte limit (default 8192, max 65536)",
            ),
            param(
                "raw",
                Accepts::Switch,
                Surface::Cli,
                "write exact bytes to stdout (non-TTY only)",
            ),
            param(
                "out",
                Accepts::Text,
                Surface::Cli,
                "write exact bytes to this file",
            ),
            param(
                "force",
                Accepts::Switch,
                Surface::Cli,
                "let --out replace an existing file",
            ),
        ],
    },
    Command {
        name: "put",
        words: Words::One("text"),
        about: "Add a clip and print its ID (reads stdin only with - or --stdin)",
        tool: Some(Tool {
            about: "Add a clip (never touches clipboard). Pass text, base64, or path.",
            reads_only: false,
            destroys: false,
            repeatable: false,
        }),
        params: &[
            param("text", Accepts::Text, Surface::Both, "plain text content"),
            param(
                "file",
                Accepts::Text,
                Surface::Cli,
                "file path; its name becomes the title",
            ),
            param(
                "stdin",
                Accepts::Switch,
                Surface::Cli,
                "read clip bytes from stdin (same as `-`)",
            ),
            param("path", Accepts::Text, Surface::Mcp, "absolute file path"),
            param(
                "base64",
                Accepts::Text,
                Surface::Mcp,
                "base64 bytes; requires type",
            ),
            TYPE,
            repeatable(param(
                "also",
                Accepts::Also,
                Surface::Cli,
                "extra rep as TYPE=LITERAL or TYPE=@PATH (repeatable)",
            )),
            param(
                "also",
                Accepts::Also,
                Surface::Mcp,
                "TYPE=LITERAL, TYPE=@PATH, or {type,text?,path?}",
            ),
            param(
                "also-html-from-md",
                Accepts::Switch,
                Surface::Cli,
                "render Markdown text as clean public.html alongside plain text",
            ),
            param(
                "also_html_from_md",
                Accepts::Switch,
                Surface::Mcp,
                "attach HTML from markdown",
            ),
            repeatable(param(
                "handful",
                Accepts::Strings,
                Surface::Cli,
                "bundle existing clip ID[:ROLE] refs (repeatable or comma-separated)",
            )),
            param(
                "handful",
                Accepts::Strings,
                Surface::Mcp,
                "bundle clip ID[:role] refs",
            ),
            param(
                "in-reply-to",
                Accepts::Text,
                Surface::Cli,
                "parent clip UUID when replying",
            ),
            param(
                "in_reply_to",
                Accepts::Text,
                Surface::Mcp,
                "parent clip UUID when replying",
            ),
            param("title", Accepts::Text, Surface::Both, "short label"),
            param("save", Accepts::Switch, Surface::Both, "mark as saved"),
            param(
                "idempotency-key",
                Accepts::Text,
                Surface::Cli,
                "dedup key for retries",
            ),
            param(
                "idempotency_key",
                Accepts::Text,
                Surface::Mcp,
                "dedup key for retries",
            ),
            param(
                "copy",
                Accepts::Switch,
                Surface::Cli,
                "also replace the live clipboard",
            ),
        ],
    },
    Command {
        name: "wait",
        words: Words::None,
        about: "Wait for the next local clip event (timeout exits 0 with timed_out=true)",
        tool: Some(Tool {
            about: "Wait for next event after after_seq. Timeout: isError=false, timed_out=true.",
            reads_only: true,
            destroys: false,
            repeatable: false,
        }),
        params: &[
            param(
                "after-seq",
                Accepts::Count {
                    min: 0,
                    max: i64::MAX as u64,
                },
                Surface::Cli,
                "events after seq",
            ),
            param(
                "after_seq",
                Accepts::Count {
                    min: 0,
                    max: i64::MAX as u64,
                },
                Surface::Mcp,
                "events after seq",
            ),
            param(
                "kind",
                Accepts::Text,
                Surface::Both,
                "stored, trigger, copied, copied_again, pasted, copied_out, erased",
            ),
            param(
                "gesture",
                Accepts::Text,
                Surface::Both,
                "trigger/gesture label filter",
            ),
            param(
                "device",
                Accepts::Text,
                Surface::Both,
                "origin device substring filter",
            ),
            param(
                "timeout-sec",
                Accepts::Count {
                    min: 0,
                    max: MAX_WAIT_SECS,
                },
                Surface::Cli,
                "seconds to wait (default 45, max 55)",
            ),
            param(
                "timeout_sec",
                Accepts::Count {
                    min: 0,
                    max: MAX_WAIT_SECS,
                },
                Surface::Mcp,
                "default 45, max 55",
            ),
        ],
    },
    Command {
        name: "copy",
        words: Words::One("id"),
        about: "Put an existing clip on the live clipboard (rejects latest)",
        tool: Some(Tool {
            about: "Replace live clipboard with a clip ID (rejects latest).",
            reads_only: false,
            destroys: true,
            repeatable: false,
        }),
        params: &[
            COPY_ID,
            param(
                "as",
                Accepts::Choice(COPY_AS_OPTIONS),
                Surface::Both,
                "plain, html, raw (default: all)",
            ),
            param(
                "plain",
                Accepts::Switch,
                Surface::Cli,
                "text only (alias for --as plain)",
            ),
        ],
    },
    Command {
        name: "latest",
        words: Words::None,
        about: "Show the newest clip",
        tool: None,
        params: &[
            KIND,
            param(
                "live",
                Accepts::Switch,
                Surface::Cli,
                "capture the clipboard first",
            ),
        ],
    },
    Command {
        name: "list",
        words: Words::None,
        about: "Recent clips, newest first, one per line",
        tool: None,
        params: &[
            KIND,
            LANG,
            APP,
            SITE,
            DEVICE,
            SAVED,
            FROM_AGENT,
            HAS_PAGE,
            AWAY,
            ALL_HISTORY_CLI,
            LIMIT,
            OFFSET,
            param(
                "cursor",
                Accepts::Text,
                Surface::Cli,
                "next_cursor from prior call",
            ),
        ],
    },
    Command {
        name: "search",
        words: Words::Joined("query"),
        about: "Find clips by word or filter (lang:, device:, from:me, from:agent, has:page, is:away, after:/before:)",
        tool: None,
        params: &[
            param(
                "query",
                Accepts::Text,
                Surface::Cli,
                "words and filters: -word, \"a phrase\", lang:, app:, site:, device:, from:me, from:agent, has:page, is:saved, is:away, after:/before:",
            ),
            KIND,
            LANG,
            APP,
            SITE,
            DEVICE,
            SAVED,
            FROM_AGENT,
            HAS_PAGE,
            AWAY,
            ALL_HISTORY_CLI,
            LIMIT,
            OFFSET,
            param(
                "cursor",
                Accepts::Text,
                Surface::Cli,
                "next_cursor from prior call",
            ),
        ],
    },
    Command {
        name: "save",
        words: Words::One("id"),
        about: "Mark a clip as saved (rejects latest)",
        tool: None,
        params: &[COPY_ID],
    },
    Command {
        name: "unsave",
        words: Words::One("id"),
        about: "Remove the saved mark (rejects latest)",
        tool: None,
        params: &[COPY_ID],
    },
    Command {
        name: "delete",
        words: Words::One("id"),
        about: "Delete a clip for good at once, here and on paired devices",
        tool: None,
        params: &[required(param(
            "id",
            Accepts::Text,
            Surface::Cli,
            "clip ID as a list prints it",
        ))],
    },
    Command {
        name: "capture",
        words: Words::None,
        about: "Store what is on the clipboard now",
        tool: None,
        params: &[],
    },
    Command {
        name: "status",
        words: Words::None,
        about: "Where the data is, how many clips, and what agents may do",
        tool: None,
        params: &[param(
            "timings",
            Accepts::Switch,
            Surface::Cli,
            "how long opening, stepping and pasting took in the app",
        )],
    },
    Command {
        name: "why",
        words: Words::One("id"),
        about: "Show where a clip came from, where it was pasted, and whether its files changed",
        tool: None,
        params: &[required(ID)],
    },
    Command {
        name: "back",
        words: Words::Joined("target"),
        about: "Find the source URL for a clip or snippet and optionally open it at the text fragment",
        tool: None,
        params: &[
            param(
                "target",
                Accepts::Text,
                Surface::Cli,
                "clip ID, prefix, search query, or - for stdin",
            ),
            param(
                "open",
                Accepts::Switch,
                Surface::Cli,
                "open the URL in the default browser (http/https only)",
            ),
        ],
    },
    Command {
        name: "where",
        words: Words::One("id"),
        about: "Show where a clip landed (pastes, copies out) and where it was captured",
        tool: None,
        params: &[
            required(ID),
            param(
                "limit",
                Accepts::Count { min: 1, max: 500 },
                Surface::Cli,
                "how many events (default 50, max 500)",
            ),
        ],
    },
    Command {
        name: "trigger",
        words: Words::None,
        about: "Append a neutral trigger event for external watchers (no in-app execution)",
        tool: None,
        params: &[
            required(param(
                "source",
                Accepts::Text,
                Surface::Cli,
                "trigger label such as popclip, service, shortcut, or card",
            )),
            param(
                "item",
                Accepts::Text,
                Surface::Cli,
                "optional clip ID associated with this trigger",
            ),
            param(
                "detail",
                Accepts::Text,
                Surface::Cli,
                "optional short detail label",
            ),
        ],
    },
    Command {
        name: "events",
        words: Words::None,
        about: "Local clip lifecycle events, newest first, --follow to stream, or --clear to wipe",
        tool: None,
        params: &[
            param(
                "limit",
                Accepts::Count { min: 1, max: 500 },
                Surface::Cli,
                "how many (default 50)",
            ),
            param(
                "after-seq",
                Accepts::Count {
                    min: 0,
                    max: i64::MAX as u64,
                },
                Surface::Cli,
                "only events strictly after this seq",
            ),
            param(
                "follow",
                Accepts::Switch,
                Surface::Cli,
                "stream new events as JSON lines until timeout or interrupt",
            ),
            param(
                "timeout-sec",
                Accepts::Count {
                    min: 0,
                    max: MAX_WAIT_SECS,
                },
                Surface::Cli,
                "stop --follow after this many seconds (default 45, max 55)",
            ),
            param(
                "kind",
                Accepts::Text,
                Surface::Cli,
                "only events of this kind (e.g. stored, trigger)",
            ),
            param(
                "source",
                Accepts::Text,
                Surface::Cli,
                "only events matching this source/action label",
            ),
            param(
                "forever",
                Accepts::Switch,
                Surface::Cli,
                "with --follow, stream until interrupted or broken pipe",
            ),
            param(
                "clear",
                Accepts::Switch,
                Surface::Cli,
                "erase all local clip events",
            ),
        ],
    },
    Command {
        name: "listeners",
        words: Words::Raw(
            "list [--action ACTION] | register --name NAME [--id ID] [--action ACTION] [--ttl-secs SECS] | unregister [--id ID | --name NAME | ID_OR_NAME]",
        ),
        about: "List, register, or unregister active trigger listeners",
        tool: None,
        params: &[],
    },
    Command {
        name: "undo-copy",
        words: Words::None,
        about: "Restore the clipboard before the last Shelf copy if unchanged since",
        tool: None,
        params: &[],
    },
    Command {
        name: "agents",
        words: Words::Raw("list | approve NAME | revoke NAME"),
        about: "List, approve, or revoke MCP agent client preferences",
        tool: None,
        params: &[],
    },
    Command {
        name: "audit",
        words: Words::None,
        about: "What agents read and wrote, newest first",
        tool: None,
        params: &[param(
            "limit",
            Accepts::Count { min: 1, max: 500 },
            Surface::Cli,
            "how many (default 50)",
        )],
    },
    Command {
        name: "toggle",
        words: Words::None,
        about: "Show or hide the running app",
        tool: None,
        params: &[param(
            "spawn",
            Accepts::Switch,
            Surface::Cli,
            "for a keyboard shortcut: also start the app, and count a held key once",
        )],
    },
    Command {
        name: "watch",
        words: Words::None,
        about: "Capture the clipboard until stopped, for machines without the app",
        tool: None,
        params: &[
            param(
                "interval-ms",
                Accepts::Count {
                    min: 25,
                    max: 60_000,
                },
                Surface::Cli,
                "how often to look (default 250)",
            ),
            param(
                "max-ticks",
                Accepts::Count {
                    min: 0,
                    max: u32::MAX as u64,
                },
                Surface::Cli,
                "stop after this many looks",
            ),
        ],
    },
    Command {
        name: "sync",
        words: Words::Raw(
            "status | ticket | pair | unpair | peers | now | fetch | serve | backfill",
        ),
        about: "Pair devices and sync clips between them",
        tool: None,
        params: &[],
    },
    Command {
        name: "inbox",
        words: Words::Raw("serve | token create|list|revoke | audit | handoff"),
        about: "HTTPS-ready phone inbox server, device tokens, audit log, and handoff offers (F7 Stage 2)",
        tool: None,
        params: &[],
    },
    Command {
        name: "mirror",
        words: Words::One("dir"),
        about: "Show, set, or turn off mirroring the latest clip to a directory",
        tool: None,
        params: &[
            param(
                "dir",
                Accepts::Text,
                Surface::Cli,
                "directory to mirror the latest clip into",
            ),
            param(
                "off",
                Accepts::Switch,
                Surface::Cli,
                "stop mirroring the latest clip",
            ),
        ],
    },
    Command {
        name: "mcp",
        words: Words::One("serve"),
        about: "`shelf mcp serve` runs the MCP server on stdin and stdout",
        tool: None,
        params: &[param("serve", Accepts::Text, Surface::Cli, "")],
    },
];

const MORE_HELP: &str = "\
Also --json, --agent, --data-dir and --fake-platform. See shelf --help for those and exit codes.
";

const GLOBAL_HELP: &str = "\
GLOBAL FLAGS (before or after the command)
  --json              everything Shelf knows, as JSON
  --agent NAME        who is asking, shown on the clip (or set SHELF_AGENT)
  --data-dir DIR      use another store (or set SHELF_DATA_DIR)
  --fake-platform     use a pretend clipboard that lasts for this one process
  -h, --help          help for shelf or for one command
  -V, --version

To test without touching real clips or the real clipboard, use both:
  shelf --data-dir \"$(mktemp -d)\" --fake-platform put hello

EXIT CODES
  0 done (including zero-match find, wait timeout, headless put --copy)
  1 other failure   2 wrong usage   3 not found   4 not allowed   5 no clipboard
";

const GLOBAL_FLAGS: &[&str] = &[
    "json",
    "agent",
    "data-dir",
    "fake-platform",
    "help",
    "version",
];

/// Checked arguments for one command.
#[derive(Debug, Default, Clone)]
pub struct Args(BTreeMap<&'static str, Value>);

impl Args {
    #[must_use]
    pub fn text(&self, name: &str) -> Option<&str> {
        self.0.get(name).and_then(Value::as_str)
    }

    #[must_use]
    pub fn any_text(&self, first: &str, second: &str) -> Option<&str> {
        self.text(first).or_else(|| self.text(second))
    }

    #[must_use]
    pub fn switch(&self, name: &str) -> bool {
        self.switch_or(name, false)
    }

    #[must_use]
    pub fn any_switch(&self, first: &str, second: &str) -> bool {
        self.switch(first) || self.switch(second)
    }

    #[must_use]
    pub fn switch_or(&self, name: &str, default: bool) -> bool {
        self.0.get(name).and_then(Value::as_bool).unwrap_or(default)
    }

    #[must_use]
    pub fn count(&self, name: &str) -> Option<u64> {
        self.0.get(name).and_then(Value::as_u64)
    }

    #[must_use]
    pub fn any_count(&self, first: &str, second: &str) -> Option<u64> {
        self.count(first).or_else(|| self.count(second))
    }

    #[must_use]
    pub fn list(&self, name: &str) -> &[Value] {
        self.0
            .get(name)
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice)
    }

    #[must_use]
    pub fn kind(&self) -> Option<ContentKind> {
        self.text("kind")
            .and_then(|k| ContentKind::from_str(k).ok())
    }
}

/// Settings that apply to every command.
#[derive(Debug, Clone)]
pub struct Globals {
    pub data_dir: PathBuf,
    /// `None` when neither `--agent` nor `SHELF_AGENT` was given.
    pub agent: Option<String>,
    pub fake_platform: bool,
    pub json: bool,
}

/// What a command line asks for.
#[derive(Debug)]
pub enum Invocation {
    /// Print this and do nothing else.
    Print(String),
    Run {
        command: &'static Command,
        args: Args,
        /// Words for a [`Words::Raw`] command.
        raw: Vec<String>,
        globals: Globals,
    },
}

fn usage(message: impl Into<String>) -> CmdError {
    CmdError::new(WireErrorCode::InvalidArgument, message)
}

/// Finds a command by its CLI name.
#[must_use]
pub fn command(name: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|c| c.name == name)
}

/// Finds the command behind an MCP tool name.
#[must_use]
pub fn tool(name: &str) -> Option<&'static Command> {
    command(name.strip_prefix("shelf_")?).filter(|c| c.tool.is_some())
}

/// Parses a command line, without the program name.
pub fn parse_cli(words: &[String]) -> Result<Invocation, CmdError> {
    let asks_for_help = words
        .iter()
        .take_while(|w| *w != "--")
        .any(|w| w == "--help" || w == "-h");

    let mut globals = Globals {
        data_dir: default_data_dir(),
        agent: std::env::var("SHELF_AGENT")
            .ok()
            .filter(|a| !a.trim().is_empty()),
        fake_platform: false,
        json: false,
    };
    let mut command: Option<&'static Command> = None;
    let mut args = Args::default();
    let mut raw = Vec::new();
    let mut plain = Vec::new();
    let mut only_words = false;

    let mut rest = words.iter();
    while let Some(word) = rest.next() {
        if only_words {
            plain.push(word.clone());
            continue;
        }
        let is_raw = command.is_some_and(|c| matches!(c.words, Words::Raw(_)));
        let prose = word
            .split('=')
            .next()
            .is_some_and(|name| name.contains(char::is_whitespace));
        let (flag, inline) = match word.strip_prefix("--").filter(|_| !prose) {
            Some("") => {
                only_words = true;
                continue;
            }
            Some(long) => match long.split_once('=') {
                Some((name, value)) => (Some(name), Some(value.to_owned())),
                None => (Some(long), None),
            },
            None if word == "-h" => (Some("help"), None),
            None if word == "-V" => (Some("version"), None),
            None => (None, None),
        };
        let mut value = |name: &str| match &inline {
            Some(v) => Ok(v.clone()),
            None => match rest.next() {
                Some(v) if v.starts_with("--") => Err(usage(format!(
                    "--{name} needs a value, not {v} (write --{name}={v} if you mean it)"
                ))),
                Some(v) => Ok(v.clone()),
                None => Err(usage(format!("--{name} needs a value"))),
            },
        };
        match flag {
            Some("help") => {}
            Some("version") if !is_raw => {
                return Ok(Invocation::Print(format!(
                    "shelf {}\n",
                    env!("CARGO_PKG_VERSION")
                )));
            }
            Some("data-dir") => globals.data_dir = PathBuf::from(value("data-dir")?),
            Some("agent") => globals.agent = Some(value("agent")?),
            Some("fake-platform") => globals.fake_platform = true,
            Some("json") if !is_raw => globals.json = true,
            _ if is_raw => raw.push(word.clone()),
            Some(name) => {
                if asks_for_help {
                    continue;
                }
                let Some(cmd) = command else {
                    return Err(unknown_flag(&format!("--{name}"), "shelf", &[]));
                };
                let Some(p) = param_named(cmd, name, Surface::Cli) else {
                    return Err(unknown_flag(
                        &format!("--{name}"),
                        &format!("shelf {}", cmd.name),
                        &names(cmd, Surface::Cli),
                    ));
                };
                let parsed = if p.accepts == Accepts::Switch {
                    if inline.is_some() {
                        return Err(usage(format!("--{name} does not take a value")));
                    }
                    Value::Bool(true)
                } else {
                    from_word(p, value(name)?)
                };
                if p.repeatable {
                    let item = checked(p, &parsed, "--")?;
                    match args.0.get_mut(p.name) {
                        Some(Value::Array(arr)) => arr.push(item),
                        _ => {
                            args.0.insert(p.name, Value::Array(vec![item]));
                        }
                    }
                } else {
                    if args.0.contains_key(p.name) {
                        return Err(usage(format!("--{name} was given twice")));
                    }
                    args.0.insert(p.name, checked(p, &parsed, "--")?);
                }
            }
            None => match command {
                None if word == "help" => {
                    let topic: Vec<String> = rest.cloned().chain(["--help".to_owned()]).collect();
                    return parse_cli(&topic);
                }
                None => {
                    let Some(found) = self::command(word) else {
                        if asks_for_help {
                            return Ok(Invocation::Print(help()));
                        }
                        let known: Vec<&str> = COMMANDS.iter().map(|c| c.name).collect();
                        return Err(match nearest(word, &known) {
                            Some(near) => usage(format!("no command {word}; did you mean {near}?")),
                            None => usage(format!("no command {word}; see shelf --help")),
                        });
                    };
                    command = Some(found);
                }
                Some(cmd) => {
                    let dash = word.len() > 1 && word.starts_with('-') && !prose;
                    if dash && !asks_for_help && !matches!(cmd.words, Words::Joined(_)) {
                        return Err(unknown_flag(
                            word,
                            &format!("shelf {}", cmd.name),
                            &names(cmd, Surface::Cli),
                        ));
                    }
                    plain.push(word.clone());
                }
            },
        }
    }

    let Some(cmd) = command.filter(|_| !asks_for_help) else {
        return Ok(Invocation::Print(command.map_or_else(help, command_help)));
    };
    if !plain.is_empty() {
        let (name, text) = match cmd.words {
            Words::None => {
                return Err(usage(format!(
                    "shelf {} takes no words, only flags; got {}",
                    cmd.name, plain[0]
                )));
            }
            Words::One(name) if plain.len() == 1 => (name, plain.remove(0)),
            Words::One(name) => {
                return Err(usage(format!(
                    "shelf {} takes one {name}; got {}. Quote it if it has spaces",
                    cmd.name,
                    plain.len()
                )));
            }
            Words::Joined(name) => (name, plain.join(" ")),
            Words::Raw(_) => {
                raw.extend(plain);
                ("", String::new())
            }
        };
        if !name.is_empty() && args.0.insert(name, Value::String(text)).is_some() {
            return Err(usage(format!("{name} was given twice")));
        }
    }
    require(cmd, &args, Surface::Cli, &format!("shelf {}", cmd.name))?;
    Ok(Invocation::Run {
        command: cmd,
        args,
        raw,
        globals,
    })
}

/// Checks the arguments of an MCP tool call.
pub fn parse_tool(cmd: &'static Command, given: &Map<String, Value>) -> Result<Args, CmdError> {
    let mut args = Args::default();
    for (name, value) in given {
        let Some(p) = param_named(cmd, name, Surface::Mcp) else {
            return Err(unknown_flag(
                name,
                &format!("shelf_{}", cmd.name),
                &names(cmd, Surface::Mcp),
            ));
        };
        if !value.is_null() {
            args.0.insert(p.name, checked(p, value, "")?);
        }
    }
    require(cmd, &args, Surface::Mcp, &format!("shelf_{}", cmd.name))?;
    Ok(args)
}

fn require(cmd: &Command, args: &Args, surface: Surface, caller: &str) -> Result<(), CmdError> {
    match cmd.params.iter().find(|p| {
        p.required
            && (p.surface == Surface::Both || p.surface == surface)
            && !args.0.contains_key(p.name)
    }) {
        Some(p) => Err(usage(format!("{caller} needs {}: {}", p.name, p.help))),
        None => Ok(()),
    }
}

fn param_named(cmd: &'static Command, name: &str, surface: Surface) -> Option<&'static Param> {
    cmd.params
        .iter()
        .find(|p| p.name == name && (p.surface == Surface::Both || p.surface == surface))
}

fn names(cmd: &Command, surface: Surface) -> Vec<&'static str> {
    cmd.params
        .iter()
        .filter(|p| p.surface == Surface::Both || p.surface == surface)
        .map(|p| p.name)
        .collect()
}

/// A command-line word as the JSON value MCP would have sent.
fn from_word(p: &Param, word: String) -> Value {
    match p.accepts {
        Accepts::Count { .. } => word.parse::<u64>().map_or(Value::String(word), Value::from),
        _ => Value::String(word),
    }
}

fn checked(p: &Param, value: &Value, dashes: &str) -> Result<Value, CmdError> {
    let name = p.name;
    match p.accepts {
        Accepts::Switch if value.is_boolean() => Ok(value.clone()),
        Accepts::Switch => Err(usage(format!("{dashes}{name} must be true or false"))),
        Accepts::Text if value.is_string() => Ok(value.clone()),
        Accepts::Text => Err(usage(format!("{dashes}{name} must be text"))),
        Accepts::Count { min, max } => value
            .as_u64()
            .filter(|n| (min..=max).contains(n))
            .map(Value::from)
            .ok_or_else(|| {
                usage(format!(
                    "{dashes}{name} must be a whole number from {min} to {max}"
                ))
            }),
        Accepts::Kind => value
            .as_str()
            .and_then(|k| ContentKind::from_str(k).ok())
            .map(|k| Value::from(k.as_str()))
            .ok_or_else(|| {
                usage(format!(
                    "{dashes}{name} must be text, code, link, image, file or colour"
                ))
            }),
        Accepts::Choice(options) => value
            .as_str()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| options.contains(&s.as_str()))
            .map(Value::from)
            .ok_or_else(|| {
                usage(format!(
                    "{dashes}{name} must be one of {}",
                    options.join(", ")
                ))
            }),
        Accepts::Also => {
            if dashes == "--" {
                value
                    .as_str()
                    .filter(|s| s.contains('='))
                    .map(|_| value.clone())
                    .ok_or_else(|| usage("--also must be TYPE=LITERAL or TYPE=@PATH".to_owned()))
            } else if let Some(arr) = value.as_array() {
                for entry in arr {
                    let ok = match entry {
                        Value::String(s) => s.contains('='),
                        Value::Object(obj) => obj
                            .get("type")
                            .and_then(Value::as_str)
                            .is_some_and(|t| !t.trim().is_empty()),
                        _ => false,
                    };
                    if !ok {
                        return Err(usage(
                            "each also entry must be \"TYPE=LITERAL\", \"TYPE=@PATH\", or {type, text?, path?}"
                                .to_owned(),
                        ));
                    }
                }
                Ok(value.clone())
            } else {
                Err(usage("also must be an array".to_owned()))
            }
        }
        Accepts::Strings => {
            if dashes == "--" {
                value
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|_| value.clone())
                    .ok_or_else(|| usage(format!("{dashes}{name} must not be empty")))
            } else if let Some(arr) = value.as_array() {
                if arr
                    .iter()
                    .all(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
                {
                    Ok(value.clone())
                } else {
                    Err(usage(format!("{name} entries must be non-empty strings")))
                }
            } else {
                Err(usage(format!("{name} must be an array of strings")))
            }
        }
    }
}

fn unknown_flag(given: &str, caller: &str, known: &[&'static str]) -> CmdError {
    let dashes = if given.starts_with('-') { "--" } else { "" };
    let bare = given.trim_start_matches('-');
    let globals = if dashes.is_empty() { &[] } else { GLOBAL_FLAGS };
    let all: Vec<&str> = known.iter().chain(globals).copied().collect();
    let hint = if let Some(near) = nearest(bare, &all) {
        format!("did you mean {dashes}{near}?")
    } else if known.is_empty() {
        format!("see {caller} --help")
    } else {
        let list: Vec<String> = known.iter().map(|k| format!("{dashes}{k}")).collect();
        format!("it takes {}", list.join(", "))
    };
    usage(format!("{caller} has no {given}; {hint}"))
}

/// The closest known name, when it is close enough to be a slip of the fingers.
fn nearest<'a>(given: &str, known: &[&'a str]) -> Option<&'a str> {
    known
        .iter()
        .map(|k| (edits(given, k), *k))
        .filter(|(distance, k)| *distance <= 2 && *distance < k.len().min(given.len()))
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, k)| k)
}

/// Levenshtein distance.
fn edits(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let substitute = diagonal + usize::from(ca != *cb);
            diagonal = row[j + 1];
            row[j + 1] = substitute.min(diagonal + 1).min(row[j] + 1);
        }
    }
    row[b.len()]
}

/// `shelf --help`.
#[must_use]
pub fn help() -> String {
    let mut out =
        String::from("shelf: your clipboard history, for people and agents\n\nCOMMANDS\n");
    for c in COMMANDS {
        out.push_str(&format!("  {:<10} {}\n", c.name, c.about));
    }
    out.push_str("\nshelf COMMAND --help lists a command's flags.\n\n");
    out.push_str(GLOBAL_HELP);
    out
}

fn command_help(cmd: &'static Command) -> String {
    let words = match cmd.words {
        Words::None => String::new(),
        Words::One("serve") => " serve".to_owned(),
        Words::One(name)
            if cmd
                .params
                .iter()
                .any(|p| p.name == name && p.required && p.surface != Surface::Mcp) =>
        {
            format!(" {}", name.to_uppercase())
        }
        Words::One(name) | Words::Joined(name) => format!(" [{}]", name.to_uppercase()),
        Words::Raw(list) => format!(" <{list}>"),
    };
    let mut out = format!("shelf {}{words} [FLAGS]\n\n{}.\n", cmd.name, cmd.about);
    let flags: Vec<&Param> = cmd
        .params
        .iter()
        .filter(|p| p.surface != Surface::Mcp && p.name != "serve")
        .collect();
    if !flags.is_empty() {
        out.push_str("\nFLAGS\n");
    }
    for p in flags {
        let shown = match p.accepts {
            Accepts::Switch => format!("--{}", p.name),
            Accepts::Count { .. } => format!("--{} N", p.name),
            Accepts::Also => "--also TYPE=VAL".to_owned(),
            Accepts::Strings => format!("--{} ID[:ROLE]", p.name),
            Accepts::Text | Accepts::Kind | Accepts::Choice(_) => {
                format!("--{} {}", p.name, p.name.to_uppercase())
            }
        };
        out.push_str(&format!("  {shown:<20} {}\n", p.help));
    }
    out.push('\n');
    out.push_str(MORE_HELP);
    out
}

/// MCP `tools/list` entries, in table order (no JSON Schema default/min/max/pattern/examples,
/// since Codex strips them; bounds and defaults live in descriptions).
#[must_use]
pub fn tool_definitions() -> Vec<Value> {
    COMMANDS
        .iter()
        .filter_map(|c| c.tool.map(|tool| (c, tool)))
        .map(|(c, tool)| {
            let mut properties = Map::new();
            let mut needed = Vec::new();
            for p in c.params.iter().filter(|p| p.surface != Surface::Cli) {
                properties.insert(p.name.to_owned(), schema(p));
                if p.required {
                    needed.push(p.name);
                }
            }
            let mut input = json!({
                "type": "object",
                "properties": properties,
                "additionalProperties": false
            });
            if !needed.is_empty() {
                input["required"] = json!(needed);
            }
            json!({
                "name": format!("shelf_{}", c.name),
                "description": tool.about,
                "inputSchema": input,
                "annotations": {
                    "readOnlyHint": tool.reads_only,
                    "destructiveHint": tool.destroys,
                    "idempotentHint": tool.repeatable,
                    "openWorldHint": false
                }
            })
        })
        .collect()
}

fn schema(p: &Param) -> Value {
    match p.accepts {
        Accepts::Switch => json!({ "type": "boolean", "description": p.help }),
        Accepts::Text => json!({ "type": "string", "description": p.help }),
        Accepts::Count { .. } => json!({ "type": "integer", "description": p.help }),
        Accepts::Kind => {
            json!({ "type": "string", "enum": ["text", "code", "link", "image", "file", "colour"], "description": p.help })
        }
        Accepts::Choice(options) => {
            json!({ "type": "string", "enum": options, "description": p.help })
        }
        Accepts::Also => json!({ "type": "array", "description": p.help }),
        Accepts::Strings => {
            json!({ "type": "array", "items": { "type": "string" }, "description": p.help })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cli(line: &[&str]) -> Result<Invocation, CmdError> {
        let words: Vec<String> = line.iter().map(|w| (*w).to_owned()).collect();
        parse_cli(&words)
    }

    fn error(line: &[&str]) -> String {
        let err = cli(line).unwrap_err();
        assert_eq!(err.code, WireErrorCode::InvalidArgument);
        err.message
    }

    #[test]
    fn mcp_exposes_exactly_five_orthogonal_tools_without_stripped_schema_keywords() {
        let defs = tool_definitions();
        let names: Vec<&str> = defs.iter().map(|d| d["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "shelf_find",
                "shelf_get",
                "shelf_put",
                "shelf_wait",
                "shelf_copy"
            ]
        );
        let find_props = defs[0]["inputSchema"]["properties"].as_object().unwrap();
        assert_eq!(find_props.len(), 3);
        assert!(find_props.contains_key("query"));
        assert!(find_props.contains_key("limit"));
        assert!(find_props.contains_key("cursor"));
        assert!(find_props.get("meaning").is_none());
        assert!(find_props.get("min-score").is_none());

        // shelf_put must never offer `copy` on MCP so destructiveHint=false stays truthful.
        assert!(defs[2]["inputSchema"]["properties"].get("copy").is_none());
        assert_eq!(
            defs[2]["inputSchema"]["properties"]["handful"]["items"]["type"],
            "string"
        );
        assert_eq!(defs[2]["annotations"]["destructiveHint"], false);
        assert_eq!(defs[4]["annotations"]["destructiveHint"], true);

        let raw = serde_json::to_string(&defs).unwrap();
        for forbidden in [
            "\"minimum\"",
            "\"maximum\"",
            "\"default\"",
            "\"examples\"",
            "\"pattern\"",
        ] {
            assert!(!raw.contains(forbidden), "unexpected {forbidden} in {raw}");
        }
        assert!(
            raw.len() <= 3_800,
            "tools/list too big: {} bytes (max 3800)",
            raw.len()
        );
        assert!(tool("shelf_latest").is_none());
        assert!(tool("shelf_list").is_none());
        assert!(tool("shelf_search").is_none());
        assert!(tool("shelf_save").is_none());
        assert!(tool("shelf_delete").is_none());
        assert!(tool("shelf_status").is_none());
    }

    #[test]
    fn mistakes_are_errors_with_a_suggestion() {
        assert!(error(&["search", "hello", "--knd", "text"]).contains("did you mean --kind?"));
        assert!(error(&["serach", "x"]).contains("did you mean search?"));
        assert!(error(&["list", "--limit", "500"]).contains("from 1 to 200"));
        assert!(error(&["find", "--limit", "51"]).contains("from 1 to 50"));
        let find_tool = tool("shelf_find").unwrap();
        let mcp_err = parse_tool(
            find_tool,
            json!({"query": "x", "meaning": true}).as_object().unwrap(),
        )
        .unwrap_err();
        assert!(mcp_err.message.contains("has no meaning"));
        let Ok(Invocation::Run { args, .. }) =
            cli(&["find", "--meaning", "--min-score", "0.4", "invoice"])
        else {
            panic!("did not parse find --meaning --min-score");
        };
        assert!(args.switch("meaning"));
        assert_eq!(args.text("min-score"), Some("0.4"));
        assert_eq!(args.text("query"), Some("invoice"));
        assert!(error(&["wait", "--timeout-sec", "60"]).contains("from 0 to 55"));
        assert!(error(&["list", "--limit", "ten"]).contains("whole number"));
        assert!(error(&["list", "--kind", "imge"]).contains("must be text, code"));
        assert!(error(&["put", "--title", "--copy"]).contains("needs a value"));
        assert!(error(&["put", "hello", "world"]).contains("Quote it"));
        assert!(error(&["copy"]).contains("needs id"));
        assert!(error(&["capture", "now"]).contains("takes no words"));
        assert!(error(&["--jsn", "list"]).contains("did you mean --json?"));
    }

    #[test]
    fn help_never_becomes_the_action() {
        for c in COMMANDS {
            for line in [
                &[c.name, "--help"][..],
                &[c.name, "-h"],
                &["help", c.name],
                &["--data-dir", "/x", c.name, "--bogus", "--help"],
            ] {
                let Ok(Invocation::Print(text)) = cli(line) else {
                    panic!("{line:?} did not print help");
                };
                assert!(text.starts_with(&format!("shelf {}", c.name)), "{line:?}");
            }
        }
        assert!(matches!(
            cli(&["sync", "pair", "t", "--help"]),
            Ok(Invocation::Print(_))
        ));
        assert!(
            matches!(cli(&["--version"]), Ok(Invocation::Print(v)) if v.starts_with("shelf 0."))
        );
    }

    #[test]
    fn flags_and_tool_arguments_parse_cleanly() {
        let Ok(Invocation::Run { args, .. }) = cli(&["put", "--- a/x\n+++ b/x"]) else {
            panic!("did not parse");
        };
        assert_eq!(args.text("text"), Some("--- a/x\n+++ b/x"));

        let Ok(Invocation::Run { args, .. }) = cli(&[
            "put",
            "hello",
            "--also",
            "text/html=<b>hello</b>",
            "--also",
            "application/json=@/tmp/meta.json",
        ]) else {
            panic!("did not parse repeatable --also");
        };
        assert_eq!(args.list("also").len(), 2);

        let get = tool("shelf_get").unwrap();
        for (given, expect) in [
            (json!({"idd": "x"}), "did you mean id?"),
            (
                json!({"id": "abcdef123456", "out_path": "/tmp/x"}),
                "it takes id, type, meta",
            ),
            (
                json!({"id": "abcdef123456", "meta": "yes"}),
                "true or false",
            ),
        ] {
            let err = parse_tool(get, given.as_object().unwrap()).unwrap_err();
            assert!(err.message.contains(expect), "{}", err.message);
        }

        let put = tool("shelf_put").unwrap();
        let parsed = parse_tool(
            put,
            json!({
                "text": "hello",
                "also": [
                    "text/html=<b>hello</b>",
                    {"type": "text/markdown", "text": "**hello**"}
                ],
                "also_html_from_md": true,
                "idempotency_key": "req-1"
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(parsed.list("also").len(), 2);
        assert!(parsed.switch("also_html_from_md"));
        assert_eq!(parsed.text("idempotency_key"), Some("req-1"));

        let Ok(Invocation::Run { args, .. }) = cli(&["put", "--also-html-from-md", "# heading"])
        else {
            panic!("did not parse --also-html-from-md");
        };
        assert!(args.switch("also-html-from-md"));
        assert_eq!(args.text("text"), Some("# heading"));

        let Ok(Invocation::Run { args, .. }) = cli(&[
            "put",
            "--handful",
            "01a2b2:log",
            "--handful",
            "01a2b3:screenshot",
            "--title",
            "Crash",
        ]) else {
            panic!("did not parse --handful");
        };
        assert_eq!(args.list("handful").len(), 2);
        assert_eq!(args.text("title"), Some("Crash"));

        let parsed_handful = parse_tool(
            put,
            json!({
                "handful": ["01a2b2:log", "01a2b3"],
                "title": "Bundle"
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(parsed_handful.list("handful").len(), 2);

        let Ok(Invocation::Run { command, args, .. }) = cli(&["mirror"]) else {
            panic!("did not parse mirror status");
        };
        assert_eq!(command.name, "mirror");
        assert!(args.text("dir").is_none());
        assert!(!args.switch("off"));

        let Ok(Invocation::Run { args, .. }) = cli(&["mirror", "~/shelf-latest"]) else {
            panic!("did not parse mirror dir");
        };
        assert_eq!(args.text("dir"), Some("~/shelf-latest"));

        let Ok(Invocation::Run { args, .. }) = cli(&["mirror", "--off"]) else {
            panic!("did not parse mirror --off");
        };
        assert!(args.switch("off"));
    }
}
