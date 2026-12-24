# Using Shelf from Local Coding Agents

Shelf gives local agents (Claude Code, Codex, Antigravity, Amp, OpenCode, T3 Code) direct, token-safe access to clipboard history and the live OS pasteboard, even when `Shelf.app` is not open.

## CLI (`shelf`)

Every command outputs clean JSON and runs directly against SQLite WAL (`< 5 ms` warm queries):

```sh
# Capture the current OS clipboard and inspect metadata
shelf latest --live

# Instant FTS5 search with inline filters
shelf search "type:code rust" --limit 10
shelf search "type:image" --limit 5

# Export a copied screenshot to a local file so vision tools can read it
shelf get latest --out /tmp/latest-clip.png

# Hand off a generated snippet to Shelf AND place it onto the user's live clipboard
echo "SELECT count(*) FROM items;" | shelf put --copy --agent claude-code

# Promote an existing historical item back onto the live OS clipboard
shelf copy <item-id> --plain

# Run the headless clipboard capture daemon without the GUI
shelf watch

# Inspect store health and recent agent audit trail
shelf status
shelf audit --limit 20
```

## MCP Server (`shelf mcp serve`)

Configure any MCP client to launch `shelf mcp serve` over stdio (zero network ports):

- `shelf_latest` (`kind?`, `live?`)
- `shelf_list` (`limit?`, `offset?`, `kind?`, `app?`, `saved_only?`)
- `shelf_search` (`query`, `limit?`, `offset?`)
- `shelf_get` (`id`, `uti?`, `out_path?`, `meta_only?`) — inline text capped at `32 KiB`; pass `out_path` for images or large blobs
- `shelf_put` (`text?`, `file_path?`, `copy?`, `save?`, `title?`, `agent?`)
- `shelf_copy` (`id`, `plain?`)
- `shelf_save` (`id`, `saved?`)
- `shelf_delete` (`id`)
- `shelf_status`

## Safety Guardrails
- Password managers (`com.apple.Passwords`, `com.apple.keychainaccess`, 1Password, Bitwarden, KeePassXC) and concealed UTIs (`org.nspasteboard.ConcealedType`, `TransientType`) are never captured.
- Items marked `is_local_only` stay hidden from agent CLI/MCP reads.
- Agent writes carry `source_app = "agent.<name>"` provenance and stamp `dev.fairlycertain.shelf.internal` when writing to `NSPasteboard` so `shelf watch` / `Shelf.app` never duplicate them.
