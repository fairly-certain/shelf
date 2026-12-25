//! The one table of Shelf commands, and the one parser behind it.
//!
//! CLI flags, `--help`, MCP input schemas and MCP argument checking all come from [`COMMANDS`], so
//! `shelf search --kind image` and `shelf_search {"kind": "image"}` cannot drift apart. Anything
//! not in the table is an error with a suggestion, never a guess.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;

use serde_json::{Map, Value, json};
use shelf_core::WireErrorCode;
use shelf_protocol::ContentKind;
use shelf_store::default_data_dir;

use crate::ops::CmdError;

/// Most clips one list or search returns.
const MAX_LIMIT: u64 = 200;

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

/// How a command is offered over MCP. Clients use the three answers to decide whether to ask the
/// user first, so each describes the worst the tool can do.
#[derive(Debug, Clone, Copy)]
pub struct Tool {
    pub about: &'static str,
    /// Changes no clip and not the clipboard. Audit rows and the files `get` answers with, in
    /// Shelf's own folder, do not count.
    pub reads_only: bool,
    /// Can take something away: a clip, or what was on the clipboard.
    pub destroys: bool,
    /// Asking again in the same words changes nothing more. Not so for a tool that changes a clip
    /// and takes `latest`, which may be another clip by then.
    pub repeatable: bool,
}

const fn reads(about: &'static str) -> Option<Tool> {
    Some(Tool {
        about,
        reads_only: true,
        destroys: false,
        repeatable: true,
    })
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
        help,
    }
}

const fn required(mut p: Param) -> Param {
    p.required = true;
    p
}

const ID: Param = param(
    "id",
    Accepts::Text,
    Surface::Both,
    "clip ID, a unique start of one, or latest",
);
const KIND: Param = param(
    "kind",
    Accepts::Kind,
    Surface::Both,
    "only text, code, link, image, file or colour",
);
const APP: Param = param(
    "app",
    Accepts::Text,
    Surface::Both,
    "only from apps whose name contains this",
);
const SITE: Param = param(
    "site",
    Accepts::Text,
    Surface::Both,
    "only copied from this website, such as github.com",
);
const LANG: Param = param(
    "lang",
    Accepts::Text,
    Surface::Both,
    "only code in this language, such as rust, python or ts",
);
const DEVICE: Param = param(
    "device",
    Accepts::Text,
    Surface::Both,
    "only from devices whose name or ID contains this",
);
const FROM_AGENT: Param = param(
    "from-agent",
    Accepts::Switch,
    Surface::Both,
    "only clips added by an agent",
);
const HAS_PAGE: Param = param(
    "has-page",
    Accepts::Switch,
    Surface::Both,
    "only clips copied from a web page",
);
const AWAY: Param = param(
    "away",
    Accepts::Switch,
    Surface::Both,
    "only clips whose full content lives on another device",
);
const SAVED: Param = param("saved", Accepts::Switch, Surface::Both, "only saved clips");
const ALL_HISTORY: Param = param(
    "all-history",
    Accepts::Switch,
    Surface::Both,
    "include clips older than 24h (agent default reads recent 24h + saved)",
);
const LIMIT: Param = param(
    "limit",
    Accepts::Count {
        min: 1,
        max: MAX_LIMIT,
    },
    Surface::Both,
    "how many (default 20)",
);
const OFFSET: Param = param(
    "offset",
    Accepts::Count {
        min: 0,
        max: u32::MAX as u64,
    },
    Surface::Both,
    "skip this many",
);
const TYPE: Param = param(
    "type",
    Accepts::Text,
    Surface::Both,
    "format, such as text/html or image/png",
);

/// Every command, in `--help` order.
pub const COMMANDS: &[Command] = &[
    Command {
        name: "latest",
        words: Words::None,
        about: "Show the newest clip",
        tool: Some(Tool {
            about: "Newest clip, as one line. live=true captures the clipboard first.",
            reads_only: false,
            destroys: false,
            repeatable: false,
        }),
        params: &[
            KIND,
            param(
                "live",
                Accepts::Switch,
                Surface::Both,
                "capture the clipboard first",
            ),
        ],
    },
    Command {
        name: "list",
        words: Words::None,
        about: "Recent clips, newest first, one per line",
        tool: reads(
            "Recent clips, newest first. One line each: ID, age, kind (* = saved), app, preview.",
        ),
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
            ALL_HISTORY,
            LIMIT,
            OFFSET,
        ],
    },
    Command {
        name: "search",
        words: Words::Joined("query"),
        about: "Find clips by word or filter (lang:, device:, from:agent, has:page, is:away, after:/before:)",
        tool: reads(
            "Find clips by word. Same lines as shelf_list. In query, -word excludes, \"a phrase\" is exact, lang:rust, device:mac, from:agent, has:page, is:away, is:saved, app:zed, and site:github.com filter, and after:/before: take a date (today, tuesday, 2026-12-01) or relative duration (15m, 1h, 7d, week, month).",
        ),
        params: &[
            param(
                "query",
                Accepts::Text,
                Surface::Both,
                "words and filters: -word, \"a phrase\", lang:, app:, site:, device:, from:agent, has:page, is:saved, is:away, after:/before: (date or 1h, 7d, week)",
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
            ALL_HISTORY,
            LIMIT,
            OFFSET,
        ],
    },
    Command {
        name: "get",
        words: Words::One("id"),
        about: "Read a clip (default: latest). Pictures and long text go to a file and its path is printed",
        tool: reads(
            "Read a clip (default latest). Text comes back inline. Pictures, other binary and text over 32 KiB are written to a file in Shelf's own folder, kept for a day, and the path returned.",
        ),
        params: &[
            ID,
            TYPE,
            param(
                "meta",
                Accepts::Switch,
                Surface::Both,
                "describe the clip as JSON, with the page it came from, instead of reading it",
            ),
            param(
                "raw",
                Accepts::Switch,
                Surface::Cli,
                "write the exact bytes to stdout",
            ),
            param(
                "out",
                Accepts::Text,
                Surface::Cli,
                "write the exact bytes to this file",
            ),
            param(
                "force",
                Accepts::Switch,
                Surface::Cli,
                "let --out replace a file",
            ),
        ],
    },
    Command {
        name: "put",
        words: Words::One("text"),
        about: "Add a clip from stdin, text or a file, and print its ID",
        tool: Some(Tool {
            about: "Add a clip and return its ID. Give exactly one of text, path or base64.",
            reads_only: false,
            destroys: true,
            repeatable: false,
        }),
        params: &[
            param("text", Accepts::Text, Surface::Both, "the text itself"),
            param(
                "file",
                Accepts::Text,
                Surface::Cli,
                "a file; its name becomes the title",
            ),
            param(
                "path",
                Accepts::Text,
                Surface::Mcp,
                "absolute path of a file you made, such as a screenshot. Hidden files and private folders are refused",
            ),
            param(
                "base64",
                Accepts::Text,
                Surface::Mcp,
                "file content; needs type",
            ),
            TYPE,
            param("title", Accepts::Text, Surface::Both, "short label"),
            param(
                "in-reply-to",
                Accepts::Text,
                Surface::Both,
                "parent clip ID when this clip replies to another",
            ),
            param("save", Accepts::Switch, Surface::Both, "mark as saved"),
            param(
                "copy",
                Accepts::Switch,
                Surface::Both,
                "also replace what is on the user's clipboard",
            ),
            param("agent", Accepts::Text, Surface::Mcp, "your name"),
        ],
    },
    Command {
        name: "copy",
        words: Words::One("id"),
        about: "Put an existing clip on the clipboard",
        tool: Some(Tool {
            about: "Put an existing clip on the user's clipboard, ready to paste.",
            reads_only: false,
            destroys: true,
            repeatable: false,
        }),
        params: &[
            required(ID),
            param("plain", Accepts::Switch, Surface::Both, "text only"),
        ],
    },
    Command {
        name: "save",
        words: Words::One("id"),
        about: "Mark a clip as saved",
        tool: Some(Tool {
            about: "Mark a clip as saved, or not with saved=false.",
            reads_only: false,
            destroys: false,
            repeatable: false,
        }),
        params: &[
            required(ID),
            param("saved", Accepts::Switch, Surface::Mcp, "default true"),
        ],
    },
    Command {
        name: "unsave",
        words: Words::One("id"),
        about: "Remove the saved mark",
        tool: None,
        params: &[required(ID)],
    },
    Command {
        name: "delete",
        words: Words::One("id"),
        about: "Delete a clip for good at once, here and on paired devices",
        tool: Some(Tool {
            about: "Delete a clip. It is gone from Shelf at once, and soon after for good, here and on paired devices.",
            reads_only: false,
            destroys: true,
            repeatable: true,
        }),
        params: &[required(param(
            "id",
            Accepts::Text,
            Surface::Both,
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
        tool: reads("Where the data is, how many clips, and what agents may do."),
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
        name: "events",
        words: Words::None,
        about: "Local clip lifecycle events, newest first, or --clear to wipe them",
        tool: None,
        params: &[
            param(
                "limit",
                Accepts::Count { min: 1, max: 500 },
                Surface::Cli,
                "how many (default 50)",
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
        words: Words::Raw("status | ticket | pair | unpair | peers | now | fetch | serve"),
        about: "Pair devices and sync clips between them",
        tool: None,
        params: &[],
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
  0 done   1 other failure   2 wrong usage   3 nothing found
  4 not allowed   5 no clipboard here (a put was still stored)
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
    pub fn switch(&self, name: &str) -> bool {
        self.switch_or(name, false)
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
    // Help wins over everything, including other mistakes, so asking about a command can never
    // run it.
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
        // `- a list item` and `--- a/file` are text, not flags.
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
                if args.0.contains_key(p.name) {
                    return Err(usage(format!("--{name} was given twice")));
                }
                args.0.insert(p.name, checked(p, &parsed, "--")?);
            }
            None => match command {
                None if word == "help" => {
                    // `shelf help put` reads as `shelf put --help`.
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
    require(cmd, &args, &format!("shelf {}", cmd.name))?;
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
    require(cmd, &args, &format!("shelf_{}", cmd.name))?;
    Ok(args)
}

fn require(cmd: &Command, args: &Args, caller: &str) -> Result<(), CmdError> {
    match cmd
        .params
        .iter()
        .find(|p| p.required && !args.0.contains_key(p.name))
    {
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
        out.push_str(&format!("  {:<8} {}\n", c.name, c.about));
    }
    out.push_str("\nshelf COMMAND --help lists a command's flags.\n\n");
    out.push_str(GLOBAL_HELP);
    out
}

fn command_help(cmd: &'static Command) -> String {
    let words = match cmd.words {
        Words::None => String::new(),
        Words::One("serve") => " serve".to_owned(),
        Words::One(name) if cmd.params.iter().any(|p| p.name == name && p.required) => {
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
            Accepts::Text | Accepts::Kind => format!("--{} {}", p.name, p.name.to_uppercase()),
        };
        out.push_str(&format!("  {shown:<18} {}\n", p.help));
    }
    out.push('\n');
    out.push_str(MORE_HELP);
    out
}

/// MCP `tools/list` entries, in table order.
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
                    // Everything stays between this user's own devices.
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
        Accepts::Count { min, max } if max == u64::from(u32::MAX) => {
            json!({ "type": "integer", "minimum": min, "description": p.help })
        }
        Accepts::Count { min, max } => {
            json!({ "type": "integer", "minimum": min, "maximum": max, "description": p.help })
        }
        Accepts::Kind => {
            json!({ "type": "string", "enum": ["text", "code", "link", "image", "file", "colour"] })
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
    fn mistakes_are_errors_with_a_suggestion() {
        assert!(error(&["search", "hello", "--knd", "text"]).contains("did you mean --kind?"));
        assert!(error(&["serach", "x"]).contains("did you mean search?"));
        assert!(error(&["list", "--limit", "500"]).contains("from 1 to 200"));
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
    fn flags_and_tool_arguments_parse_to_the_same_thing() {
        let Ok(Invocation::Run { args, .. }) = cli(&["put", "--- a/x\n+++ b/x"]) else {
            panic!("did not parse");
        };
        assert_eq!(args.text("text"), Some("--- a/x\n+++ b/x"));

        let Ok(Invocation::Run { command, args, .. }) = cli(&[
            "search",
            "red",
            "-draft",
            "--kind",
            "color",
            "--limit=5",
            "--saved",
        ]) else {
            panic!("did not parse");
        };
        let given = json!({"query": "red -draft", "kind": "color", "limit": 5, "saved": true});
        let from_mcp = parse_tool(command, given.as_object().unwrap()).unwrap();
        assert_eq!(args.0, from_mcp.0);
        assert_eq!(args.kind(), Some(ContentKind::Colour));

        let get = tool("shelf_get").unwrap();
        for (given, expect) in [
            (json!({"idd": "x"}), "did you mean id?"),
            (json!({"out_path": "/tmp/x"}), "it takes id, type, meta"),
            (json!({"meta": "yes"}), "true or false"),
        ] {
            let err = parse_tool(get, given.as_object().unwrap()).unwrap_err();
            assert!(err.message.contains(expect), "{}", err.message);
        }
    }
}
