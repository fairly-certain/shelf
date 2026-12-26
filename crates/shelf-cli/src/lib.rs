//! Agent-first CLI, headless clipboard watcher, local `0600` Unix-socket IPC, and stdio MCP server
//! for Shelf.

pub mod args;
pub mod back_where;
pub mod commands;
pub mod content;
pub mod events_cmd;
pub mod files;
pub mod inbox;
pub mod ipc;
pub mod mcp;
pub mod md_html;
pub mod meaning;
pub mod ops;
pub mod provenance;
pub mod sync_cmd;
pub mod watch;
