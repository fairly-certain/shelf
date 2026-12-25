# Shelf Handover Primitive Plan (v3 — Final Refined Blueprint)

25 December 2026. Extends [frontier-plan.md](frontier-plan.md) into a disciplined, bitter-lesson-hardened build plan for turning Shelf into a **provenance-rich, multi-format, cross-machine human-and-agent handover primitive**.

Synthesised from **28 completed research and codebase audits**: 10 Gemini Helium codebase/internal-study/web audits and 18 OpenCode Go DeepSeek V4.1 Flash domain, UX, distributed-systems, adversarial, and HCI studies.

---

## 1. Thesis, Guardrails & Live Codebase Baseline

**Core thesis:** Splitting the **live clipboard register** (`⌘V`) from an **append-only, provenance-carrying ledger** (`shelf put` without `--copy`) turns copy-and-paste into the highest-signal handover bus between people, machines, and agents. `⌘C` is an explicit gesture of human intent, avoiding the noise and privacy failure of screen-recording "second brains", while external agents unlock classic HCI ideas (Citrine, Entity Quick Click, Pick-and-Drop object shadows, CopyCat exemplars, Archy before-image safety) without bloating Shelf.

**Hard bitter-lesson & frontier guardrails:**
1. **The clipboard is the filter:** Never silently drop captured clips (including Hex dictation, ~64% of recent clips). OS `concealed` markers are the **one** hard capture exclusion. Any noise reduction happens in display/filtering, never silent ingestion loss.
2. **Observation inside Shelf; intelligence outside:** Shelf records exact immutable facts, moves typed bytes, and pushes a thin cursor-based event stream. Triggers, rules, extraction, and reasoning live strictly outside `Shelf.app`.
3. **Earn complexity through usage:** Ship the durable **Core Track (P0–P3)** first. Keep speculative or coordination-heavy subsystems in a **Gated Experiments Track (E1–E5)** that only ships once a 1-day proof or weekly usage threshold earns it.
4. **Refused (tar pits):** Embedded trigger/workflow engines, paste-time LLM promises (freeze macOS targets up to 70s), mutating/sanitising captured originals in place, permanent folder/tag trees, agent mailboxes/boards, silent remote clipboard overwrites ("sync every live clipboard"), heuristic taint persisted permanently as truth, and claiming `AgentPolicy` on a shared local UID is a security sandbox.

**Live codebase baseline (`main` @ `43b15ed`, verified 25 Dec 2026):**
- `args.rs` + `mcp.rs`: unified CLI/MCP parser currently exposing **9 MCP tools / 41 params (6,395 B compact, ~1,600 tokens)** with 11 duplicated filter params across `list` and `search`; speaks stateless MCP `2026-07-28` + legacy handshakes and splits clip bodies into a second content block, but `serve_stdio` is single-threaded synchronous and filtered CLI queries drop to cold SQLite.
- `schema.rs` (v7): already has local-only `item_context`, `clip_events`, `inline_blobs` (`<= 4096 B`), and `erase_in_tx` (`PRAGMA secure_delete = ON`, FTS5 `secure-delete`, `tombstones`, `pending_erase`).
- `filters.rs` + `ui/`: already has typed `FilterState`, `SourceBit::{Web, Agents, OtherDevice}`, `scope_bar`, and `preview.rs::context_passport`. Known UI bugs: `model.rs:256` strips `"Agent · "`, `card.rs:178` hides `remote_machine()` behind `micro_fact`, `stack.rs:304` omits `remote_machine()`, and `query.rs:302` parses `from:me` as `app:me`.
- `shelf-platform`: macOS writes multiple UTIs, but Linux `mime.rs` (`formats_to_read`/`mime_for_uti`) drops unknown custom UTIs/MIMEs, `ops.rs::is_textual` spills custom JSON to `.bin`, and `ingest.rs` hashes representations in arrival order without UTI names.
- `ipc.rs`: shares `MAX_CLIENTS = 32` and `CLIENT_DEADLINE = 1s` across all connections with no outbound push path from `Worker`.
- `perf/budget.json` & `scripts/check-perf-guards.py`: zero-slack ceilings (`1710 KiB` `MemIndex` heap, `17 KiB` / `0` flushes on text capture, no `WITHOUT ROWID` on text/event tables, `FilterState` only, `.max_blocking_threads(...)` within 10 lines of `tokio::runtime::Builder`).

---

## 2. Core Track (Ship First — Durable Under 10x Stronger Models)

### Phase P0: Empirical Trials & Baselines (1–2 days, zero production code)
1. **10-app double-`⌘C` + capture reliability matrix:** Test single, double, triple `⌘C`, held key, Hex dictation, sleep/wake, 50 rapid copies, and `wl-copy`+`OSC 52` dual writes through the **live capture thread** across top 10 macOS apps + Linux GNOME/XWayland.
   - **Pass / Kill:** `0` unexplained drops across sleep/wake and 50-copy bursts. Double-`⌘C` proceeds to E1 only if `>= 8/10` macOS apps detect cleanly with `0` false positives over 100 normal copies.
2. **CLI vs. MCP eval (in `same-again` with `SHELF_FAKE_PLATFORM=1`):** Benchmark 15 handover tasks + 25 realistic retrieval queries (code symbols, paths, URLs, screenshots) comparing: (a) current 9-tool MCP, (b) proposed 5-tool MCP (tool search on & off, `resource_link` spill vs inline), (c) CLI + compact skill (`<= 250` tokens), and (d) stock shell baseline. Measure model-visible prompt tokens, tool-output tokens, call count, and accuracy.

### Phase P1: Containment, OS Format Fidelity & Honest Provenance UI
**Scope:** `shelf-protocol`, `shelf-core`, `shelf-store` (schema v8), `shelf-platform`, `shelf-cli`, `shelf-desktop`.

1. **Deterministic containment (no heuristic taint theatre):**
   - Keep OS `concealed` markers as the **one** hard capture exclusion (never silently drop transient/Hex clips).
   - Close MCP file-path exposure: no free-form `out_path`, symlink-safe path checks on `shelf_put`, export strictly to `<data-dir>/exports/` (ID-named, no overwrite, auto-expiring).
   - Add per-client first-call approval + revocable client list (matching `@pasteapp/mcp`), narrow default agent read scope to a recent window (24h + explicitly shared/pegged clips, opt-in full history), and label `AgentPolicy` honestly as a user preference.
   - Compute secret / credential-URL checks as **read-time warnings** (never permanent monotonic DB locks that cannot be undone on false positives).
2. **Existing OS multi-format fidelity & versioned hashing:**
   - Preserve existing OS metadata currently dropped: `org.chromium.web-custom-data` (VS Code language), `org.nspasteboard.source`, indexed `source_url` on text clips, and multi-file `item_index`.
   - Build one bidirectional canonical UTI ↔ MIME table wired through `linux/mime.rs`, `ingest.rs`, `content.rs`, and `ops.rs::is_textual`. macOS writes UTIs only; Linux writes MIMEs only (including canonical `text/plain;charset=utf-8` + `text/plain`).
   - Enforce deterministic representation order (HTML/RTF -> UTF-8 plain -> images -> other -> internal marker last).
   - Split versioned `primary_digest` from representation-set hash (keeping old hashes read-compatible across peers) so identical text with different formats does not lose dedup or silently collide.
3. **Honest provenance & append-only occurrences (schema v8, zero new `SyncOpKind`):**
   - Replace `verified` with four honest attestation levels: `observed` (local OS peer PID / desktop capture), `harness_claimed` (env vars `T3CODE_THREAD_ID`, `CLAUDE_CODE_SESSION_ID`, `CODEX_THREAD_ID`, `AI_AGENT`), `self_declared` (`--agent`), `peer_asserted` (received over sync; never shown as locally observed).
   - Add optional `#[serde(default, skip_serializing_if = "Option::is_none")]` `actor` and sync-safe `provenance` (`repo`, `branch`, `commit_short`, `dirty`, `thread_id`, `in_reply_to`, `derived_from`, `file_name`, `source_ref` with SHA-256 / git blob OID) directly to `ClipItem` inside existing `InsertItem`, plus rowid-safe `ALTER TABLE items` columns. Keep `window_title` and private paths local-only in `item_context`.
   - **Never overwrite another actor's provenance on dedup:** record each `put` as an append-only occurrence row with its own actor, timestamp, and context while sharing content-addressed blobs.
   - Compute read-time staleness (`fresh | stale | missing | unverifiable`) via file SHA-256 or git blob OID (`<commit>:<path>`), not raw `HEAD` movement. Restrict `git status` / `dirty` checks to `shelf-cli` (zero subprocesses on desktop capture).
4. **UI provenance, `ActorScope`, and Reduce-Motion object shadow:**
   - **Fix `FilterState`:** add mutually exclusive `ActorScope { Any, Me, Agent }` compiled as AND predicates (`human_only` / `agent_only`), keeping `SourceMask` OR-union strictly for `Web` and `OtherDevice` (so `Me + Other device` = *my* copies on Linux, and `Agents + Other device` = remote agent clips). Fix `query.rs:302` so `from:me` does not parse as `app:me`, and keep `MemIndex` and SQLite in lockstep. Keep Hex visible by default with an optional counted per-app filter (`"N hidden · Show"`).
   - **Conditional 2-row card footer (verified for 148 px River cards = 116 px inner width):**
     - Row 1 (mandatory): `[icon] source [monochrome A glyph for Agent only] ★ age/⌘n` (source truncates; glyph, star, age never drop).
     - Row 2 (tertiary text, collapses completely when empty): `remote_machine  @peg  repo@branch  micro_fact`. Strict drop order: `micro_fact` -> `@branch` -> `repo` -> hide row 2. Remote machine and active peg never drop. Replace `"this Mac"` string matching with explicit `is_remote: bool`; add `remote_machine()` to `stack.rs:304`; fix `model.rs:256` stripping `"Agent · "`.
   - **Preview block (plain text, zero chip soup, "say it once"):**
     - Attestation wording: `observed on this machine`, `claimed by harness`, `self-declared`, or `reported by MacBook` (omitting "on MacBook" so machine appears once). Never encode trust with shields, colours, or "verified".
     - Sanitise bidi/C0 controls in remote device/repo/branch/peg names, isolate in LTR context, truncate by grapheme, expose full metadata in accessibility labels, and enforce `4.5:1` contrast (including fixing the star token).
     - **Object shadow (Reduce Motion / Reduce Transparency baseline):** quiet strip/preview cue showing live `⌘V` status (`On clipboard · from MacBook, 14:32` / `Concealed copy · not saved`), `Offers HTML + plain text` (never claiming a global format winner), one-click `Copy as plain`, and inline `Reveal characters` caution for bidi/invisible/`ESC[201~` control sequences (never mutating bytes).
   - **Replies stay flat in River time order:** one quiet `↳ <short_id>` link opening parent preview (replaces `repo@branch` on 148 px cards, no thread nesting or inbox).

- **Phase P1 testable outcomes:**
  - Linux agent `put` renders cleanly in both 148 px River and 220 px Strip with `remote_machine` preserved; `Me + Other device` returns human Linux copies and excludes agents.
  - Deduping identical text from two different agents preserves both occurrences; `HEAD` moving without changing file bytes reports `fresh`.
  - Symlink/out-of-dir MCP path test fails closed; `RUSTUP_TOOLCHAIN=ohm make check` passes `perf/budget.json` and `check-perf-guards.py` (with any intentional `ClipItem` budget update mirrored on macOS + Linux).

### Phase P2: Durable Push Event Seam, Explicit Trigger Ingress & `undo-copy`
**Scope:** `shelf-store`, `shelf-cli`, `shelf-desktop`.

1. **Transaction-sequenced push stream over `shelf.sock`:**
   - Assign monotonic `seq` **inside the SQLite commit transaction** (using `clip_events.seq` + store boot epoch) so broadcast order can never diverge from SQLite visibility.
   - Add a dedicated `MAX_SUBSCRIBERS = 16` pool in `ipc.rs` exempt from `MAX_CLIENTS = 32` and `CLIENT_DEADLINE = 1s`, with per-connection writer tasks fed via `try_send` (`50 ms` write-drop timeout; socket writes never run on the capture thread).
   - Broadcast wake hints (`b'>'` frame, metadata-only payload — no clip bodies or private `item_context`), replay from the durable SQLite log for `--after-seq`, and return `{"event":"lagged","earliest_seq":...}` without advancing the cursor when out of window.
2. **Write-side trigger ingress (strictly external execution):**
   - Ship `shelf trigger --source <label> --item <id>` (e.g. `popclip`, `service`, `shortcut`, `card`) which appends one neutral event with `event_id` and executes nothing inside Shelf.
   - Ship `shelf wait --after-seq` and `shelf events --follow` (push over `shelf.sock` when warm; SQLite `data_version` fallback when closed). CLI prints starting `seq` cursor to stderr immediately so harness kills can resume without losing events.
3. **Non-nagging agent visibility:**
   - Aggregate routine agent reads in the Agents detail view (`3 reads/1h`) and audit log (zero per-read toasts or modals).
   - Show one static status line / menu-bar glyph only while a live `shelf_wait` is active (`Codex (claimed) waiting · 0:12`), clearing within 1s on disconnect.
4. **Before-Image Handback (`shelf undo-copy`):**
   - Before any Shelf live clipboard write (`shelf copy`), record `(before_item_id, after_item_id, os_generation)` in local-only `clip_events` plus a persistent write fence to suppress self-capture echo (never persisting concealed or transient before-images).
   - `shelf undo-copy` restores `before_item_id` **only if** the OS board generation still matches our write.

- **Phase P2 testable outcomes:**
  - `shelf wait --after-seq` wakes in `< 10 ms` p99 at `< 0.1%` idle CPU; stalled subscriber disconnects cleanly with `< 0.5 ms` impact on capture/UI.
  - 20 alternating human/agent copies + `shelf undo-copy` restore exact prior bytes with `0` self-capture echo loops.
  - `shelf trigger` works identically on macOS and Linux (including GNOME).

### Phase P3: 5-Tool MCP Consolidation & Context-Engineered Warm CLI
**Scope:** `crates/shelf-cli/src/args.rs`, `commands.rs`, `mcp.rs`, `ipc.rs`, `docs/agent-skill.md`.

1. **Consolidate MCP from 9 tools down to 5 orthogonal tools:**

| MCP Tool | Parameters | Spec Annotations (`openWorldHint: false` on all) | Contract & Context-Engineering Rule |
|---|---|---|---|
| `shelf_find` | `query`, `limit` (10, max 50), `cursor` | `readOnlyHint: true`, `destructiveHint: false`, `idempotentHint: true` | **3 params only** (replaces `latest`, `list`, `search` + 11 duplicated params). Reuses query parser (`from:me`, `from:agent`, `device:`, `kind:`, `lang:`, `site:`, `after:`/`before:`). Returns tab-separated 1-line rows (`~15–18 tok/clip`), `has_more`, opaque keyset `next_cursor`. Zero matches = `isError: false`, `count: 0`. |
| `shelf_get` | `id`, `type?`, `meta?`, `offset?`, `limit?`, `max_bytes?` | `readOnlyHint: true`, `destructiveHint: false`, `idempotentHint: true` | Absorbs `shelf_why` into Layer 2 (`meta: true` returns provenance + reps + staleness; CLI keeps `shelf why` alias). Always includes a 1-line provenance/staleness header + `SHORT_ID_DIGITS = 12`. Supports line range selection; spills `> 8–16 KiB` text or binaries via `resource_link` + `structuredContent` to `<data-dir>/exports/`. |
| `shelf_put` | `text \| base64 \| path`, `also?`, `in_reply_to?`, `title?`, `idempotency_key?` | `readOnlyHint: false`, `destructiveHint: false`, `idempotentHint: false` | **No `copy: true` on MCP** so `destructiveHint: false` is truthful. Auto-detects cwd repo/branch/commit and caller identity. |
| `shelf_wait` | `after_seq?`, `kind?`, `gesture?`, `device?`, `timeout_sec?` (45s default, 55s max) | `readOnlyHint: true`, `destructiveHint: false`, `idempotentHint: false` | Stays under Codex/Cursor 60s timeouts. Timeout returns **`isError: false, timed_out: true, cursor`** (never error!) so models resume cleanly. Emits `notifications/progress` every ~15s. Dispatched without blocking `serve_stdio` `ping`/reads. |
| `shelf_copy` | `id`, `as?` (`plain\|html\|raw`) | `readOnlyHint: false`, `destructiveHint: true`, `idempotentHint: false` | Dedicated destructive gate so MCP hosts prompt/audit live clipboard writes separately from safe `shelf_put`. |

2. **Cross-harness polish:**
   - Put defaults and bounds in **description text** (Codex strips JSON Schema `default`/`minimum`/`maximum`/`pattern`/`examples`).
   - Lead `INSTRUCTIONS` (`< 1,000 B`) with clear purpose so Claude Code Tool Search ranks Shelf accurately.
   - Extend `SocketQuery` with parsed filters so warm CLI `find` stays `< 5 ms` p99 instead of falling back to cold SQLite.
   - CLI ergonomics: zero-match `find`, `wait` timeout, and headless `put --copy` (`copied_live: false`) exit `0` with structured status (preventing agent retry loops); `put` reads stdin **only** with `-`/`--stdin` (never hangs on a PTY); `--raw` is the only binary stdout path; reject `latest` on writes; ambiguous prefixes print `(full_id, age, actor, preview)` per candidate.
   - Update [docs/agent-skill.md](docs/agent-skill.md) guided by P0 eval results.

- **Phase P3 testable outcomes:**
  - Eager `tools/list` measures `<= 750–900` tokens (`o200k_base`); 20-clip `shelf_find` measures `<= 400` tokens; 100 concurrent processes produce `0` SQLite busy/constraint errors; T3 Code MCP gateway end-to-end suite passes on macOS and Linux.

---

## 3. Gated Experiments Track (Build Only After Core Track + Proof/Demand)

Each experiment is strictly isolated, optional, and behind an explicit gate:

| ID | Experiment | Trigger / Entry Gate | Concrete Design Guardrails | Kill Criterion |
|---|---|---|---|---|
| **E1** | **Double-Copy Gesture (`double_copy`)** | P0 proves `>= 8/10` macOS apps clean with `0` false positives | Lives in `Worker::keep` with 20–30 ms adaptive 700 ms burst probe (`0` idle cost), 120–500 ms window on primary-payload digest, excludes concealed/transient/Hex/dual-write jitter, never delays first `copy`. Non-activating 1.2 s HUD (`2nd copy · event N`). GNOME marked unsupported until proven. | `< 3` deliberate uses/week or `>= 5%` false triggers -> remove detector, keep `shelf trigger` + `shelf wait`. |
| **E2** | **Polymorphic `--also` & Optional `context+json`** | Ship `--also TYPE=@PATH` / `TYPE=LITERAL` for standard OS types first; gate custom `context+json` & clean-HTML/TSV renderers behind `>= 2` real weekly producers | Declare `dev.fairlycertain.shelf.context` with `UTTypeConformsTo: [public.data]` **only** (never `public.json`/`public.text`). Put sidecar last before internal marker; reject duplicate canonical types, empty payloads, and context-only clips; tag `captured` vs `derived`; keep `context.command` inert display text. | `< 2` weekly multi-format producers -> keep `--also` for standard OS types, drop custom context schema. |
| **E3** | **Ephemeral Pegs (`@peg`) & Remote Handoff Offers** | Real two-machine / agent usage hits `>= 5` cross-machine handovers/week | Start with simple owner-versioned TTL aliases (NOT raw wall-clock HLC LWW, which starves under clock skew) + click-to-fetch notification; `erase` cascades atomically to pegs/replies/offers. Collapsible peg strip stays collapsed by default (never auto-expands or shifts River on expiry). Remote handoff is target-owned (`offered \| armed \| written \| superseded \| expired`, never silent reconnect overwrite), plus SSH/OSC 5522 fallback. | `< 5` uses/week -> strip `@peg` UI (remember 0 pinned clips in 23k Paste history). |
| **E4** | **Human-in-the-Loop `shelf_ask`** | P2 `wait` proves weekly human-in-the-loop handover demand | 6th MCP tool (`about`, `question`, up to 4 immutable `ItemId` options, MCP `accept \| decline \| cancel`). Arrival never steals focus; no default button; release requires ~600 ms hold or deliberate chord (never Return/Space), bound to single-use `(ask_id, option_id, content_hash, nonce)`; copying while open only stages a candidate. | Dismissed more often than answered over 2 weeks -> drop `shelf_ask`, keep `shelf_wait`. |
| **E5** | **Friday 1-Day Delusional Proofs** | Any Friday after P3 ships | (1) **Exemplar Ledger:** `shelf examples --for <id> [--intent "..."]` returns up to 3 before/after derived clip pairs for agent few-shot transfer. (2) **Handful:** immutable ordered multi-clip manifest (`ItemId`s + roles) for 4-artefact bug handovers in one `get`. (3) **Thread-in-Text:** opt-in `shelf trace <id>` mints a visible `[sh:7KQ2]` handle (never invisible Unicode) that auto-links `derived_from` on re-copy. | Each has a 1-day proof and 2-week kill rule (zero gain or `< 2` uses/week -> delete). |

---

## What's Next

1. Branch `feat/handover-primitive` from `main` (`43b15ed`) or work directly through small phase commits.
2. Run **Phase P0** (10-app double-`⌘C` + sleep/wake capture check, and `same-again` 5-tool MCP vs 9-tool MCP vs CLI+skill eval).
3. Start **Phase P1** (`feat(phase-p1): containment, OS format fidelity, honest provenance, and ActorScope UI`).
