# Shelf frontier plan

24 December 2026. Built from twelve parallel studies (code, live store by counts only, platforms, market, the history of copy and paste) and one hostile review that changed the order. Evidence: `../fairly-certain-internal/research/shelf/`. This plan covers what comes after phase 7 in [shelf-plan.md](shelf-plan.md) and replaces its phase 8.

## The idea

> **Copy and paste forgot that its two ends were related. Shelf remembers where a thing came from, where it put it, and who handed it to whom.**

A clipboard manager keeps a longer list. Shelf keeps the thread. It has to *feel* like a hand: instant, where you are looking, never wrong. Feel earns daily use. The thread is why it is still worth having when Apple ships a good clipboard history.

**This is a bet, and there is evidence against it.** 87% of clips with 30 days of follow-up were never touched again. On the other side, volume more than doubled: a median of 55 clips a day over the year, 127 a day over the last 30 days. A stronger agent may find most sources without us. What it can never recover is an observation nobody made: *this* paste came from *that* clip at that minute. So the record is cheap and safe to build. Every feature on top must beat an ordinary agent with a shell.

## Where Shelf is today

**Good bones.** Content-addressed blobs, SQLite with full-text search, a CLI that works with the app closed, clean crate boundaries, and a UI framework that typically draws a frame in under a millisecond of CPU.

**Not yet trustworthy.** All re-read in the code at `174b3c6`, 19:00 on the 24th, unless noted.

| Fault | Where | What happens |
|---|---|---|
| Blob sharing compares a hex string with a JSON number array | Both | No format over 64 KiB syncs. All 43,216 stored hashes are arrays, so the check cannot match |
| Missing content falls back to preview text | Both | Pastes a label such as `PNG · 2880×1800` as if it were the picture, with no warning |
| Selection is a position, not a clip | Both | A clip arriving while Shelf is open shifts the list, and Return pastes the neighbour. Star then delete removes the wrong clip. No undo |
| The front app's icon is re-encoded to learn its process ID | Mac | 130 to 250 ms of main-thread stall per open, copy and paste (measured twice, separately), and a 70 MB allocation |
| No background capture on GNOME | Linux | The service has no clipboard-watch thread. No local clip has been captured since the 18:56 restart |
| Several copied files paste as one | Both | Mac keeps the last, Linux the first |
| `shelf sync pair` has no human step, policy check or audit row | Both | A tricked agent can quietly send every future clip elsewhere. Proved on a throwaway store |
| Delete only hides | Both | Text stays in the row, index, log and blob, and reaches devices paired later. Proved |
| MCP `out_path` and `file_path` take any path | Both | A tricked agent could read or overwrite files through Shelf. Proved on a test folder. Fix before setting MCP up for every agent |
| The merge rule does not converge (study, not re-read) | Both | Two machines can disagree for ever about a clip |
| Imported history has no sync records | Both | Mac 23,140 clips, Linux 46 |
| Only 60 clips are reachable for any query | Both | The rest needs a lucky search word |
| A stuck app can freeze Shelf (study) | Mac | A provider that never answered blocked the reader for 120 s |

**The old plan's speed and memory figures do not hold.** Hidden footprint moved between 46 and 219 MB today, against a claimed 28. Searching for "the" takes 26 ms, against a claimed worst of 3.6. Hotkey to first frame is an estimated 150 to 290 ms. Most of the cause is a few lines of Shelf.

## The clipboard is the filter

**If it reached the pasteboard, it is a clip.** Dictation from Hex, an agent's output and text you selected are all the same kind of thing: same list, same order, same search, same sync. Shelf shows which app a clip came from and never uses that to hide, demote or drop it. The one exception is the standard marker that password managers set themselves.

So: no side lanes, no "looks dictated" rule, and no holding back text that looks like a key.

## What a year of use says

23,095 clips, read as counts.

- **Dictation is now a big part of use.** About 64% of new clips in the last three weeks look like Hex. They are clips like any other. A fuller list makes fast stepping, search and scrolling past 60 matter more.
- **Recency is the ranker, for now.** Two learned models gained 0.3 to 0.4 points, which is noise. Frecency did worse, though true use counts did not survive the import.
- **There are two jobs.** 64% of re-use is within an hour and 15% is after a month. 37% of re-uses sit below the tenth clip, at a median position of 934.
- **Provenance is partly there already.** 10,398 clips (45%) carry a source address, 8,695 of them text. How many still open is unknown. Shelf uses it only when a clip has no text.

## Tar pits and the bitter lesson

**The rule.** Record what was observed, exactly and once. Everything clever is a cache with a version, thrown away when a better model arrives.

| Tar pit | Why it kills | Our line |
|---|---|---|
| Better clipboard history | Free in the OS. One rival, Deck, nearly matches our Mac feature list | Do it superbly because we live in it. Never call it the point |
| Second brain, record everything | Rewind, Supermemory's app and Mem all closed or announced it | Only what you copied or pasted |
| Smart paste, rewrite, summarise, form-fill | Whoever owns the model gives it away | Agents do it |
| Agent boards and mailboxes | Vendors are shipping them | Only the step that crosses a person's hands |
| Phone apps that watch the clipboard | Forbidden. Apple's promised extension is due autumn 2027, perhaps EU only | Shortcuts and a web page |
| Folders, tags, boards | Filing is the failure it claims to fix | Search and time |
| Plug-ins, rules engine, event bus | Architecture with no users | Pipes, exit codes, one socket |
| Links that update themselves | OLE, Publish and Subscribe and OpenDoc went this way | Show and wait. Never change what you wrote |
| **Ten phases for one user** | The rebuild becomes the hobby | A budget and a date per phase. A week with more engine commits than pastes is a warning |

Being the only user removes market risk. It does not remove maintenance, security risk or client confidentiality.

## This week

### F0. Fix what is wrong
Sync stays on throughout. Its faults are fixed in place.
- Select by clip, not position. Hold Return until its own query answers. Undo for delete.
- ⌘C copies the selected clip without pasting it, and right-click offers Paste, Copy, Star and Delete.
- A clip copied from a web page says which page: site name and icon on the card, full address in the preview, and one click back to it. `site:` narrows a search. The icon comes from the site itself, once, never from a third party.
- Never paste a preview as content. Never paste after failed focus checks. Several files in, several files out.
- Ask for the process ID only. Newest-first search, no needless counts, load past 60. Clipboard reads off the main thread.
- Large items sync, or say plainly that they have not: see [Large items on the other machine](#large-items-on-the-other-machine).
- Delete erases on both machines: row, index, log, blob, thumbnail.
- Pairing needs a click in the app.
- Linux hears a copy with Shelf hidden, without bringing back the `wl-paste` focus loop fixed in `174b3c6`. Rune's X11 watcher is the first thing to try, since the app already runs under XWayland on GNOME.
- **MCP and CLI set up for every agent** on both machines (Claude Code, Codex, OpenCode, Gemini, Amp, T3 Code), with one short skill. Before that: MCP writes exports only to Shelf's own folder, `put` accepts binary, `get --out` will not overwrite.

**Passes when**, by script in a release build: a native Wayland copy raises the count with Shelf hidden; three files in, three out; a 40 MB picture and a 500 MB file arrive byte-identical after a click, and each of the five states below is shown correctly; each agent can read the latest clip and put one back; a planted string is in no file under Shelf's folders after delete; no callback after the first frame exceeds 8 ms over 200 opens.

### Large items on the other machine
Small things arrive by themselves. Large things show up greyed out, and you click if you want them.

**What goes across by itself:** all text, and anything up to 1 MB. Of about 23,150 clips, 300 are larger, so a greyed item is the exception. Everything larger, and every copied file, sends its name, type, size and thumbnail only.

| State | What you see | Click or Return |
|---|---|---|
| **Here** | The clip, as normal | Pastes |
| **On the other machine** | The real thumbnail, dimmed. Name at full strength. `On MacBook, 42 MB` | Fetches it |
| **Coming** | The thumbnail fills with colour as bytes arrive. `18 of 42 MB` | Cancels. Closing Shelf does not |
| **Other machine is off** | Dimmed. `MacBook is offline` | Fetches when it is back, if you ask |
| **Gone** | Thumbnail and name stay, greyed. `No longer on MacBook` | Offers to remove it |

- **Copied files need their own path.** The clipboard holds only the file's location, which means nothing on the other machine. On click, Shelf asks the first machine whether the file is still there and unchanged, then streams it. If it was moved, deleted or edited since, it says so. It never sends a different version silently.
- **Return on a greyed item:** if it lands within half a second, it pastes. If not, Shelf stays open with progress and a second Return pastes. It never pastes late into whatever you moved on to.
- **Never a label in place of the thing.** No bytes means no paste.
- **Ask by clip, never by path,** so a paired machine can only fetch what you actually copied.

**To build:** compare blob hashes in one format. Replace the single 12 MiB reply with chunks that resume and are checked against the hash. Replace "no answer in time" with four real answers: have it, gone, changed, offline. Today those all look the same. Record each copied file's size and modified time at the moment of copying, so "changed" can be told from "unchanged".

### Five crude trials, a day each at most
They decide the rest of the plan, so they come before the engine.

| Trial | Question | Kill it if |
|---|---|---|
| **`shelf back`** on 20 old sentences | Does it beat an agent with browser history and `shelf find`? | The agent matches it. Keep the record, drop the feature |
| **Paste receipts for every ⌘V** | Shelf re-offers each copy lazily, so the OS says when anything reads it. No key logging. Does it see real pastes? | Under 95 of 100 right, or one paste fails |
| **Caret probe** on your ten most-used apps | Can the panel open where you type? | Under seven of ten. Place it elsewhere |
| **Phone pull** by Shortcut and one endpoint | Can the desk ask a locked iPhone for its clipboard? | Under 18 of 20 |
| **Meaning search** by script over the real store, this Mac only | Does it find what words miss, on your clips? | No better than prefix search on 20 real hunts |

Then **one delusional idea every Friday**, from the list below. Keep, kill or repeat.

## In every phase: climb, polish, design

No phase is done until all three pass.

### Climb: one number at a time
Performance is a loop that never closes. For each area: measure, change one thing, compare old and new builds in alternation, keep it only if the gain is larger than the noise and nothing else got worse. Write down every attempt, including the ones thrown away. A kept gain becomes the new ceiling.

| Area | The number | Today | Aim, p99 |
|---|---|---|---|
| Open | Hotkey to correct frame, pictures included | first frame 150 to 290 ms (estimate) | 20 ms |
| Step | Arrow key to highlight | 250 ms fade on every move | next frame |
| Search | Keystroke to results | up to 26 ms and a thread hop | same frame |
| Scroll | Dropped frames through all 23,000 | cannot scroll past 60 | none |
| Paste | Return to key sent | 300 to 530 ms (estimate) | 10 ms |
| Capture | Copy to searchable, once noticed | not measured | 10 ms |
| Sync | Copy here to visible there | under 2 s (one run) | 1 s |
| Fetch | Click to first byte, then speed | not measured | 100 ms, then 80% of what the link can do |
| CLI and MCP | One call | 14 ms and 7 ms | 5 ms and 1 ms |
| Memory | Hidden, after an hour of use | 46 to 219 MB | 45 MB |
| Idle | Wake-ups a second while hidden | about 45 | 5 |
| Disk | Flushes per copy | one per format | one |

- **Measure the real path.** Stamp hotkey, frame shown, Return and key sent inside the app. Durations only, never content. `shelf status --timings` shows them. The old tests passed while the app stalled for 200 ms, because they timed parts.
- **A fixed made-up history** of 25,000 clips in the shape of the real one, plus a second set the loop never tunes against.
- **`make climb`** runs an area and prints old against new. `make check` fails on more work done (rows read, bytes allocated, flushes, frames), because those do not vary with a busy machine. Times are judged on a quiet one, on both Mac and Linux.
- **Right before fast.** Every search is compared with a plain full scan, and every paste with the bytes copied.
- **Move on** after two attempts in a row that beat nothing, and take the area furthest from its aim.

### Polish: what a machine can catch, then what it cannot
**Automatic, on every change.** Render every scene and fail on a broken rule:
- *Scenes:* light and dark; 900, 1,440 and 3,440 points wide; text at 100, 150 and 200%; Arabic; a 100-character token; no thumbnail; nothing found; no permission; all five large-item states; 1, 60 and 25,000 clips.
- *Rules:* contrast at least 4.5 to 1. No clipped line, overlap or control off the edge. Text size and Increase Contrast change the picture. The selected clip is announced. Everything works from the keyboard. Nothing moves when results change except the results.
- *Motion:* Rune's `motion-audit`, with Shelf's own scenarios. No unplanned fade, jump or pop.

To make this possible, attach the keyboard in headless runs. It is about ten lines, and today no agent can test a key press.

**By eye, once a week.** Ten minutes of real use on both machines, writing down everything that feels slow, odd or cheap. Fix the worst five before adding anything. For each visual change, look at before and after side by side without being told which is which.

### Design: the layout rules
From the review of all 12 current scenes.

| Rule | What breaks it now |
|---|---|
| **What you copied is the loudest thing.** The app name is a detail | The app name is the boldest text on every card |
| **Say it once** | A link shows its host three times. An agent clip is marked four ways |
| **One left edge** | Insets of 10, 11, 12 and 14 in the same card |
| **Space groups things:** at least twice as much between groups as inside one | Tinted headers, borders and pills do the grouping |
| **Room goes to content** | 35 to 40% of a typical card is empty. Five clips fill 1,360 points |
| **Width follows content.** Text wraps, pictures keep their shape | Every card is the same box. A last line is cut in half |
| **Hint at what is hidden:** the next item peeks past the edge, cut text fades | A hard cut, and nothing says there are 23,000 more |
| **One job per view** | Eight filters, a legend and Settings share the search row |
| **A preview is bigger than the thing** | Preview is barely larger than its card |
| **Plain words** | "50.2 MB SQLite DB", "IPC: Active" |

- **A small set of tokens** for type, space, colour and radius, in `theme.rs`, with a check that fails on a stray value. Somewhere's desktop app has one to copy.
- **Provenance and filters (from the 28-agent review in [handover-primitive-plan.md](handover-primitive-plan.md)):**
  - Cards down to 148 px River width use a **conditional 2-row footer** (row 2 collapses completely when empty, no pills or fills). Row 1 (mandatory): icon + source + monochrome `A` glyph for agents only + star + age/⌘n. Row 2 (tertiary): remote machine, active `@peg`, `repo@branch`, `micro_fact` (dropping `micro_fact`, then `@branch`, then `repo`; remote machine and active peg never drop). Replace `"this Mac"` string checks with explicit `is_remote: bool` and show remote machine in Stack too.
  - Preview owns full plain-text attestation (`observed on this machine`, `claimed by harness`, `self-declared`, `reported by <machine>` — never trust shields, colours, or "verified"), sanitised LTR-isolated remote names, 4.5:1 contrast (including the star glyph), an **object shadow** showing live `⌘V` status (`Offers HTML + plain text`, `Copy as plain`, `Concealed copy · not saved`), and inline `Reveal characters` caution for bidi/invisible/`ESC[201~` without mutating bytes.
  - Filters split mutually exclusive **`ActorScope { Any, Me, Agent }`** (AND predicates) from OR-union **`SourceMask`** (`Web`, `OtherDevice`), so `Me + Other device` returns your own copies on Linux. Keep Hex visible by default ("the clipboard is the filter") with an optional counted per-app toggle (`"N hidden · Show"`). Replies stay flat in River time order with one quiet `↳ <short_id>` link.
- **A design round before F3 is built.** At least three layouts of the stack and the river, drawn in Rune with realistic clips, light and dark, on both machines. You choose by using them. The mocks are the starting point, not the answer.
- **Until then,** the strip gets only fixes that carry over: tokens, contrast, one left edge, instant selection and the large-item states.

## Then

### F1. Start the record
- One event per copy, repeat copy, paste through Shelf, search, give-up and agent read: item, time, source, target, position shown, what was on screen. Kept in its own file, on this machine, erased by one command.
- **Append-only occurrences on dedup:** share content-addressed blobs, but record each `put` as its own occurrence so a second actor putting identical text never overwrites the first actor's provenance.
- **Transaction-sequenced push seam:** assign monotonic `seq` inside the SQLite commit transaction (`clip_events.seq` + store boot epoch) so `shelf.sock` broadcasts wake hints in exact commit order to a dedicated bounded subscriber pool (per-connection writer tasks with `try_send`, never blocking capture or hitting the 1 s RPC deadline).
- **Before-image handback (`shelf undo-copy`):** record `(before_item_id, after_item_id, os_generation)` locally before live writes and restore the prior clipboard safely via the write fence if untouched (never persisting concealed or transient before-images).
- Never text around a selection, keystrokes, screenshots or window titles by default.
- `after:` and `before:` in search. "Yes, like that" runs in shadow from day one.

**Passes when** 50 scripted actions give 50 correct rows, push `wait` wakes in `< 10 ms` at `< 0.1%` idle CPU, and 20 alternating human/agent copies restore cleanly with `shelf undo-copy` and zero echo loops. **Thread at risk if** under a quarter of copies have a recorded landing after two weeks.

### F2. The engine, and sync that agrees
- **Facts:** each copy as it happened, item structure intact, including "too large" and "timed out". Preserve existing OS metadata currently dropped (`org.chromium.web-custom-data`, `org.nspasteboard.source`, indexed `source_url` on text clips, multi-file `item_index`).
- **Format fidelity & versioned hashing:** one canonical bidirectional UTI/MIME table (macOS writes UTIs only; Linux writes MIMEs including `text/plain;charset=utf-8`), deterministic representation order (HTML/RTF -> UTF-8 plain -> images -> other -> internal marker last), and versioned `primary_digest` vs representation-set hash (keeping older peer hashes read-compatible).
- **State:** one clock per field: copied, starred, title, deleted, expires. Merges in any order. Syncing this record *is* the protocol, so old history moves with no migration and any machine can relay. Optional sync-safe `actor` (`observed | harness_claimed | self_declared | peer_asserted`) and `provenance` travel inside `InsertItem` (no new `SyncOpKind`, automatic `PRAGMA secure_delete = ON` erasure; never `WITHOUT ROWID` for text/peg tables).
- **Cache:** kind, preview, thumbnail, text, vectors, keyed by content, maker and version.
- One writer, one change stream, nothing polls. Re-import from the Paste backup to recover multi-file grouping.
- The *live* clipboard stays with Plugged In, which already carries it. Shelf carries history.

**Passes when** three simulated devices always converge, and the Mac and Linux hold the same set of clips, imported history included. **Stop and patch if** the store grows over 20%, the recent list passes 1 ms, or convergence needs special cases.

### F3. The form, drawn once
The strip is the wrong shape for the common job. The candidates are one object at two sizes, and both have working mocks.
- **Stack:** hold ⌘⇧, tap B to step back, let go to paste. The clip you are on opens to its real self and is the only light in the panel.
- **River:** a zoomable timeline. Search does not shuffle it. What does not match closes to slivers and what does stays where it was in time.
- Build it always drawn: rendered while hidden, thumbnails ready, search in memory on the same frame as the keystroke (first 60 hits in 0.005 ms, prototype).
- Reduce Motion and Reduce Transparency are on on this Mac, so the still, opaque version is the main design.

The re-use data puts 59 to 63% in the last ten, which leans towards the river first. The caret probe and two weeks of F1 decide. On Linux, plan for no caret position and no hold gesture.

**Passes when** open, step, search, scroll and paste meet their aims over 200 real opens, the polish rules are clean, you picked the layout by using it, and the river beats a plain list on ten find-that-thing tasks. Then delete the strip.

### F4. Hand it over
Detailed core-vs-experiments breakdown in [handover-primitive-plan.md](handover-primitive-plan.md). Build the durable core first, and gate speculative handover features behind real weekly use.

**Five orthogonal MCP tools (down from nine, backed by one parser in `args.rs` and MCP `2026-07-28`), plus warm CLI over `shelf.sock`:**
- **`shelf_find(query, limit, cursor)`:** 3 params only (replaces `latest`, `list`, `search` and 11 duplicated filter params). Reuses query syntax (`from:me`, `from:agent`, `device:`, `kind:`, `lang:`, `site:`, `after:`/`before:`), returns tab-separated 1-line rows (`~15–18` tokens/clip), `has_more`, and opaque keyset `next_cursor`. Zero matches is a normal `0` / `isError: false` result.
- **`shelf_get(id, type?, meta?, offset?, limit?, max_bytes?)`:** absorbs `why` into Layer 2 (`meta: true` returns provenance, representations, and staleness; CLI keeps `shelf why`). Always prints a 1-line provenance/staleness header with 12-char short IDs, supports line ranges, and spills binary or `> 8–16 KiB` text strictly inside `<data-dir>/exports/` via MCP `resource_link` + `structuredContent`.
- **`shelf_put`:** no `copy: true` on MCP so `destructiveHint: false` is truthful. CLI keeps `--copy` (returning exit `0` + `copied_live: false` when headless to stop duplicate retry loops) and reads stdin only with `-` / `--stdin` (never hangs on a PTY).
- **`shelf_wait`:** cursor-based (`--after-seq`), push-backed over `shelf.sock`. MCP defaults to 45s (hard max 55s, under Codex/Cursor 60s timeouts), returns `isError: false, timed_out: true, cursor` so models resume instead of restarting, emits `notifications/progress` every ~15s, and runs without blocking `serve_stdio` `ping`/reads.
- **`shelf_copy`:** separate `destructiveHint: true` gate so MCP hosts prompt/audit live-clipboard replacement cleanly, with `--as plain|html|raw`.
- **Cross-harness hygiene:** spec-exact annotations (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint: false`), bounds/defaults repeated in descriptions (Codex strips schema bounds), purpose-first `INSTRUCTIONS` (`< 1,000 B`) for Claude Code Tool Search, warm `SocketQuery` filter support (`< 5 ms` p99 CLI), and one updated skill (`docs/agent-skill.md`).
- **Containment & honest policy:** keep OS `concealed` as the one hard capture exclusion; close arbitrary MCP file paths; add per-client first-call approval + revocation; default agent reads to a 24h window (+ explicitly shared clips, opt-in full history); keep secret/credential-URL checks as read-time warnings (never permanent heuristic DB taint locks); label `AgentPolicy` a user preference, not a same-UID OS sandbox.
- **Strictly external triggers:** add write-side `shelf trigger --source <label> --item <id>` (appends one neutral event, executes nothing inside Shelf). External subscribers watch `shelf wait` / `shelf events --follow` and reply via `shelf put --in-reply-to <id>`. Routine agent reads aggregate quietly (`3 reads/1h` + audit log); only live `shelf_wait` shows a static menu-bar line.
- **Content-fingerprint staleness:** `why` / `get --meta` compute `fresh | stale | missing | unverifiable` at read time via file SHA-256 or git blob OID (`<commit>:<path>`), not raw `HEAD` movement (`git status` stays in CLI, never desktop capture).
- **Gated handover extensions (only after Core Track + weekly proof):**
  - **`shelf_ask`** (optional 6th MCP tool): never steals focus, no default button, previews exact outgoing bytes + destination + attestation, requires ~600 ms hold or deliberate chord (never Return/Space) bound to single-use `(ask_id, option_id, content_hash, nonce)`.
  - **`lend`** over SSH (`trusted_device` vs `limited_lend` + optional `OSC 52` / Ghostty & Kitty `OSC 5522` fallback) and `ask --pick` wait until weekly use proves them.

**Passes when** eager `tools/list` is `<= 750–900` tokens, warm filtered CLI reads stay `< 5 ms` p99, 100 concurrent writes pass with zero errors, and a week's hand tally shows `wait` / `trigger` / `put` saved real handovers. Otherwise keep the lean CLI + push seam and drop unused MCP/prompt layers.

### F5. Pull the thread
Only what won its trial: **`back`**, then **`where`** ("where Shelf put it", unless receipts work), then **the other end moved**, which tells you and touches nothing.
**The bare sentence** (an agent's page, with a thread on every sentence it carried in) needs a check first: in ten agent reports, did half the sentences pass through Shelf? If not, drop it.

**Passes when** you pull a thread three times in a week, unprompted. Otherwise Shelf stays a very fast clipboard and that is fine.

### F6. Eyes and memory
A helper that wakes, works and exits. It costs about 510 MB and 0.7 s while running, and nothing after. Pictures first, because an unread picture never shows up as a failed search. Meaning search if its trial won: comparing against every clip takes 0.09 ms, so no vector database.
**Models audition on your own failures.** You search, give up, then copy the same thing again: a labelled miss, free. A new model installs only if it wins on yours. Needs 50 logged misses.

### F7. The phone
Whatever the pull trial earned. Native apps only if weekly use names what is missing. Adopt Apple's extension when it ships.

## The delusional shelf

One each Friday. Ninety-four are in study 11.

| Idea | The moment | Crude version |
|---|---|---|
| **The interrupted hand** | Forty minutes after the doorbell, the thing you were carrying is waiting, with where it was going | Open once on return if the last copy was never pasted |
| **Paste before it exists** | The build is still running. You paste its version into the note and the gap fills when it lands | `shelf promise version -- make release` |
| **Paste is a question** | You paste "from anywhere" and every device offers what you last touched | `shelf get --any-device` |
| **Copy what is behind it** | You copy one red line. A person gets the line. An agent gets the command, commit, input and log | A shell hook |
| **Yes, like that** | You carry two rows by hand. The other twenty-six appear in pencil | Shadow mode, from F1 |
| **Let go** | You hold out a clip. It is in her hand and no longer in yours | `shelf hand mac`, between your own machines |
| **Un-paste** | The address is wrong in eleven places. Pull, and all eleven line up | Needs working receipts |
| **Rewind the hand** | Turn to Tuesday at three and hold everything you were holding | The river, filtered to an hour |
| **The shelf as files** | `~/Shelf/latest.png`. Every agent already knows how to read it | A folder of hard links, opt-in |
| **Shelf as an input method** | Puts text in any app with no clipboard and no fake keys, and knows where the caret is | A stub that types one word into Safari, Slack and Terminal |
| **The secret handle** | Paste a key into a browser and it works. Paste it into an agent and it gets a one-use reference | One key, one agent, one host, through `sw-broker` |
| **The margin** | You write on the printout. Hold it up and each note lands on its paragraph | A code in the footer and an agent |
| **Double-copy gesture (E1)** | Press ⌘C twice to quietly stage help from an external agent without opening a chat | `Worker::keep` + 20–30 ms adaptive 700 ms burst probe (`120–500 ms` primary-digest window); gated on P0 `>= 8/10` apps |
| **Static polymorphic `--also` (E2)** | One clip hands clean HTML to Slack, Markdown to terminal, and structured context to an agent | `--also TYPE=@PATH`, `dev.fairlycertain.shelf.context` conforming to `public.data` only; custom JSON gated on `>= 2` weekly producers |
| **Ephemeral workbench pegs & handoff offers (E3)** | Agents pass `@latest-bench` across machines without folders or silent reconnect overwrites | Owner-versioned TTL aliases + collapsed-by-default peg strip + target-owned `offered\|armed\|written` handoffs; gated on `>= 5`/week use |
| **Exemplar Ledger (E5)** | CopyCat / Citrine without a built-in learner: agents fetch your past formatting transforms as few-shot pairs | `shelf examples --for <id> [--intent "..."]` returning up to 3 before/after derived pairs |
| **Handful (E5)** | Hand over a 4-artefact bug report (log, screenshot, diff, command) across Mac and Linux in one call | Immutable ordered manifest of `ItemId`s + roles resolved by one `get` |
| **Thread-in-Text (E5)** | Opt-in Xanadu transclusion without app cooperation | `shelf trace <id>` mints a visible `[sh:7KQ2]` handle (never invisible Unicode) that auto-links `derived_from` on re-copy |

## Joining the suite

The seam is the system clipboard, pipes and four rules: keep markers when relaying, take and give raw bytes, name content by hash, the host pulls and a sandbox never pushes. Nothing depends on anything.

- **Plugged In** appears to drop the "concealed" marker when forwarding, so a password can land in Shelf on the far side as plain text. Read in code, not reproduced. Worth fixing whatever happens to Shelf.
- **Rune:** its native Linux clipboard and `copy_secret`.
- **Somewhere:** pipe files to `shelf put`, once F0 lands binary input.
- **Same Again:** test whether agents use Shelf well. The audit log helps but is not proof, since agents name themselves.
- **Refused:** a shared identity or transport crate, Plugged In depending on Shelf, pushes into Shelf, `shelf://` item links.
- **Cut:** client lanes. On one account they do not stop an agent with a shell. The real boundary is a separate account or machine, which is Somewhere's job.

## Stop rules, 1 March 2027

Judged one at a time. Each stream stops alone.

| Stream | Keep if, per week |
|---|---|
| Sync | 5 or more clips pasted on a different machine from the one they were copied on |
| Hand-over | 5 or more where an agent used what you gave it |
| Thread | 3 or more pulled unprompted |
| Archive | Pastes of clips over 30 days old beat today's 1.3 a day |

## What's Next

F0 is done and installed on both machines (25 December 2026), with the climb baselines, picture check, and hill-climb performance work merged on `main` (`43b15ed`). The 28-agent handover and UX review is integrated here and detailed phase-by-phase in [handover-primitive-plan.md](handover-primitive-plan.md).

Next order of work (durable core first, speculative experiments gated behind proof/usage):
1. **P0 empirical trials + design round:** 10-app double-`⌘C` + sleep/wake capture reliability test, `same-again` 5-tool MCP vs 9-tool MCP vs CLI+skill eval, and the remaining frontier trials.
2. **Core P1 (F1/F2 foundation):** containment (MCP export path lock, per-client approval, 24h default agent window), existing OS format fidelity & canonical UTI/MIME table, honest provenance (`observed | harness_claimed | self_declared | peer_asserted`), append-only occurrences, content-fingerprint staleness, `ActorScope`, and 148 px 2-row card footer + object shadow.
3. **Core P2 (F1/F4 push seam):** transaction-sequenced `shelf.sock` push subscriptions, `shelf trigger`, `shelf wait`, `shelf undo-copy`, and aggregated agent visibility.
4. **Core P3 (F4 surface):** 5-tool MCP consolidation, warm filtered `SocketQuery` RPC, PTY-safe CLI, and updated `docs/agent-skill.md`.
5. **Gated Experiments (E1–E5):** double-copy, polymorphic `context+json`, `@peg` + remote handoff offers, `shelf_ask`, and Friday 1-day proofs only as each earns its gate.

Known gaps from F0:

- On GNOME, Return copies and leaves the paste to the person. The way to press the keys there is the RemoteDesktop portal, which asks once.
- Letters held for more than a second after the shortcut can still repeat into an X11 app behind the shelf.
- A history first opened by a build between `4df0a40` and `683f10e` calls itself step 6 without having all of it, and will not open. Neither real one was.
