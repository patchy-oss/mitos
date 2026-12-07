# ACP & AI Change Review Backend Plan

This document specifies the headless, UI-agnostic backend architecture for integrating the **Agent Client Protocol (ACP v1)** and **AI Change Review** into Mitos.

---

## 1. Overview & Design Goals

- **UI-agnostic & headless**: All protocol transport, session state, reverse-request handling, AI attribution, and hunk review primitives live below `crates/term` (zero dependency on `tui` or Ratatui). Any future TUI/UX interacts exclusively through clean `Editor` APIs and `presentation::Inbox`.
- **Follows Mitos's existing architecture**: Mirrors Mitos's bidirectional protocol layout (`dap-types` → `dap` → `debugger` → `view::debugger` + `view::features::change_review`).
- **Harness-agnostic**: Works with any ACP-compatible agent (`agy acp`, Claude Code ACP, OpenCode, Gemini CLI, Codex ACP adapters, etc.) without harness-specific code paths.
- **Native diff & syntax reuse**: Projects AI change reviews through Mitos's existing `change_review` (`ReviewSource`, `ReviewDocument`, `restore_hunks`) so Tree-sitter syntax highlighting, word-level emphasis, and undoable hunk restoration require no duplicated diff machinery.

---

## 2. Locked-In Backend Decisions

1. **Wire types**: Hand-written minimal `crates/acp-types` (`serde` + `serde_json` only, with `Unknown(serde_json::Value)` fallbacks for forward compatibility, matching `crates/dap-types`).
2. **Dirty-buffer write policy on `fs/write_text_file`**: Apply the AI edit as a single undoable buffer `Transaction` on top of any existing unsaved edits (`ApplyToBuffer`), preserving the exact pre-write buffer `Rope` as `baseline` so both Mitos undo and AI hunk rejection remain lossless.
3. **Autosave on `fs/write_text_file`**: Automatically flush modified open buffers to disk after `fs/write_text_file` so subsequent shell commands or test runs by the agent see the edits on disk immediately, registering an expected-mtime token so `view::features::auto_reload` does not raise a false external-modification conflict.
4. **Shell / indirect edit capture**: Use a **Dirty-Delta VCS Snapshot** powered by Mitos's existing `vcs::DiffProviderRegistry` (supporting both Git via `gix` and Jujutsu) around agent turns and tool calls. This captures `sed`, `cargo fmt`, scripts, `mv`/`rm`, and commands run inside an agent's own sandbox without mutating `.git/index` or `.git/objects`.

---

## 3. Workspace Crate & Module Layout

```text
crates/acp-types/          Pure ACP v1 JSON-RPC 2.0 wire types (serde only)
crates/acp/                NDJSON stdio transport, process spawn, Client, fake agent fixture
crates/ai-review/          Pure Rope-based AI attribution ledger, hunk accept/reject, comment anchors
crates/workspace/          Add TrustQuery::Agent
crates/editor-config/      Add [acp] config schema (named agent profiles & policies)
crates/view/
  ├── src/acp/             AcpState, sessions, reverse-request handlers (fs/*, terminal/*, permissions)
  ├── src/features/
  │   ├── ai_review/       Editor coordination, auto_reload suppression, Dirty-Delta snapshotter
  │   └── change_review/   Add Request::AiChange to reuse ReviewSource + ReviewDocument + restore_hunks
  └── tests/acp.rs         Headless end-to-end tests using the fake ACP agent
```

---

## 4. Detailed Component Specifications

### Phase 1: Protocol Types & Transport (`crates/acp-types`, `crates/acp`)

#### `crates/acp-types`
Pure data model (`serde`, `serde_json`), mirroring `crates/dap-types`:
- **JSON-RPC 2.0 envelopes**: `RequestId` (string or integer), `JsonRpcRequest`, `JsonRpcResponse`, `JsonRpcNotification`, `JsonRpcError`.
- **Client → Agent**:
  - `initialize` (client info, `protocolVersion: 1`, `clientCapabilities`: `fs.readTextFile`, `fs.writeTextFile`, `terminal`)
  - `authenticate`
  - `session/new` (`cwd`, optional `mcpServers`) → returns `sessionId`, available modes, models, config options
  - `session/load`
  - `session/prompt` (structured prompt content blocks) → returns stop/completion reason
  - `session/cancel` (notification)
  - `session/set_mode`, `session/set_config_option`
- **Agent → Client**:
  - Notification `session/update`: `AgentMessageChunk`, `AgentThoughtChunk`, `ToolCall`, `ToolCallUpdate`, `Plan`, `AvailableCommandsUpdate`, `CurrentModeUpdate`, plus `Unknown(serde_json::Value)` so agent-specific extensions never fail deserialization.
  - Reverse requests:
    - `session/request_permission`
    - `fs/read_text_file` (`sessionId`, `path`, optional 1-based `line` and `limit`)
    - `fs/write_text_file` (`sessionId`, `path`, `content`)
    - `terminal/create`, `terminal/output`, `terminal/wait_for_exit`, `terminal/kill`, `terminal/release`

#### `crates/acp`
Mirrors `crates/dap/src/transport.rs` and `crates/dap/src/registry.rs`:
- **Handle identity**: `slotmap::new_key_type! { pub struct AgentId; }`
- **NDJSON stdio `Transport`**:
  - Frames one JSON object per `\n` over `stdin` / `stdout` (unlike DAP/LSP's `Content-Length`).
  - Rejects embedded `\n` / `\r` in serialized outbound messages.
  - Drains `stderr` to `log::debug!`.
  - One cancellable owner task manages both IO directions; dropping `Transport` cancels both directions, resolves all outstanding `oneshot` waiters with `Error::StreamClosed`, and emits `ClientEvent::Closed`.
- **`Client`**: Typed async request methods, `reply(id, result)` for reverse requests, and `kill_on_drop` subprocess management.
- **Deterministic test fixture (`crates/acp/tests/support/agent.rs`)**: Mirrors `crates/dap/tests/support/adapter.rs` — an in-memory/duplex fake ACP agent with explicit step/reply gates (no `sleep`-based assertions) capable of streaming `session/update` notifications, invoking `fs/read_text_file` and `fs/write_text_file`, requesting permissions, and spawning terminals.

---

### Phase 2: Pure AI Attribution & Hunk Engine (`crates/ai-review`)

Depends only on `core`, `text-diff`, and `stdx` (no `view`, no Tokio, no filesystem I/O).

- **Data model (`AiReviewLedger`)**:
  - Per-file `AiFileRecord`:
    - `baseline: Option<Rope>`: exact text *before* the AI's first unreviewed edit (`None` if the file was created by AI). Preserved across sequential AI edits (`B → A1 → A2` always diffs `B → A2`).
    - `latest_ai: Rope`: most recent AI-produced snapshot.
    - `source_kind: AttributionKind`: `DirectFsWrite` vs `IndirectToolEdit { tool_call_id }`.
    - `provenance`: `AgentId`, `session_id`, `turn_id`, `tool_call_id`.
    - `comments: Vec<ReviewComment>`: `(id, line_range, body)` anchored to line coordinates.
- **Operations**:
  - `record_ai_write(path, before, after, provenance)`: sets `baseline` on first unreviewed touch and updates `latest_ai`.
  - `on_human_edit(path, change_set, new_text)`:
    - Maps comment anchors across `change_set`.
    - For edits **disjoint** from active AI hunks, rebases `baseline` with the matching edit so manual human edits are not misattributed to AI.
    - For edits **overlapping** an AI hunk, retains the original `baseline` and marks the overlap so the user can still accept the adjusted result or revert to pre-AI text.
  - `accept_hunk(path, current_text, hunk_idx)`: uses `text_diff::LineDiff` to splice that hunk's `after` lines into `baseline` (never touching Git). Removes the file from the pending ledger once `baseline == Some(current_text)`.
  - `reject_hunk_plan(path, current_text, hunk_idx)`: returns `(base_rope, vcs::Hunk)` ready for `view::features::change_review::restore_hunks`.
  - `accept_file`, `reject_file_plan`, and `take_formatted_feedback()` (formats anchored comments into a structured prompt payload to send back to the agent).

---

### Phase 3: Workspace Trust & Configuration (`crates/workspace`, `crates/editor-config`)

1. **`crates/workspace/src/trust.rs`**:
   - Add `TrustQuery::Agent` alongside `Lsp`, `Dap`, `LocalConfig`, `Git`.
   - Do **not** implicitly trust `TrustQuery::Agent` under `ImplicitTrustLevel::Servers`; launching an agent requires explicit workspace trust (or explicit user approval).
2. **`crates/editor-config`**:
   - Add `[acp]` configuration schema:
     - `default_agent: Option<String>`
     - `agents: HashMap<String, AgentConfig>` (`command`, `args`, `env`, `default_mode`, `advertise_fs: bool`, `advertise_terminal: bool`)
     - `write_policy`: `ApplyToBuffer` (default)
     - `auto_save_ai_writes: bool` (default `true`)
     - `allow_outside_workspace: bool` (default `false`)

Example configuration for `agy acp`:

```toml
[acp]
default-agent = "antigravity"
auto-save-ai-writes = true
allow-outside-workspace = false

[acp.agents.antigravity]
command = "agy"
args = ["acp"]
advertise-fs = true
advertise-terminal = true
```

---

### Phase 4: Headless ACP Coordinator (`crates/view/src/acp/`)

Mirrors `crates/view/src/debugger.rs` and `crates/view/src/debugger/reverse_requests.rs`:

1. **`AcpState` (owned by `Editor`)**:
   - `sessions: SlotMap<AgentId, AgentSession>` storing `Client`, negotiated capabilities, `acp_session_id`, active mode/models/commands, structured `Vec<TranscriptItem>`, active turn `TaskController`, and pending `ReverseRequests`.
   - `incoming: SelectAll<UnboundedReceiverStream<(AgentId, acp::ClientEvent)>>` polled inside `Editor::wait_event` (`EditorEvent::AcpEvent((AgentId, acp::ClientEvent))`).
   - Shutdown cleanly cancels pending reverse requests and permission prompts (replying with ACP's cancelled outcome) before dropping `Transport`.
2. **Reverse-request handlers**:
   - **`fs/read_text_file`**:
     - Validates absolute path and workspace boundary (`allow_outside_workspace`).
     - Reads directly from `doc.text()` (handling 1-based `line` and `limit`) when open in `Editor` so the agent always sees unsaved buffers; otherwise reads off-thread via `text-io`.
   - **`fs/write_text_file`**:
     - Validates absolute path and workspace boundary.
     - Captures `before: Option<Rope>` (open `Document` text or disk file).
     - For open buffers: computes a diff `Transaction` via `text_diff::compare_ropes` and applies it via `Editor::apply_document_changes` (preserving undo history, selections, and LSP `didChange` synchronization), then flushes to disk with an expected-mtime token so `auto_reload` suppresses self-inflicted conflict prompts.
     - For closed files: writes atomically off-thread.
     - Records the change in `AiReviewState` and refreshes open AI `ReviewDocument`s.
   - **`terminal/*` (`crates/view/src/acp/terminal.rs`)**:
     - Session-owned managed subprocess registry (`HashMap<TerminalId, ManagedTerminal>`) via `tokio::process::Command` with a bounded output ring buffer, exit-status tracking, and teardown on `terminal/release` or session stop.
   - **`session/request_permission`**:
     - Enqueues a typed `AcpPermissionRequest` in `presentation::Inbox`; any frontend resolves it via `editor.resolve_acp_permission(id, outcome)`.

---

### Phase 5: AI Review Coordinator & `change_review` Bridge (`crates/view/src/features/ai_review/`)

1. **Dirty-Delta VCS Snapshot (`snapshot.rs`)**:
   - **Pre-turn / pre-tool**: Query `diff_providers.for_each_file_status(ChangedFileScope::Repository(workspace), ...)` on a blocking worker. Snapshot only currently dirty/untracked files into `pre_dirty: HashMap<PathBuf, Rope>` and record the current VCS revision (`pre_head`). Clean tracked files require zero snapshot work because their baseline lives in `HEAD`.
   - **During the turn**: Direct `fs/write_text_file` calls record immediately; Mitos's `DocumentDidChange` hook records which files the human touched manually.
   - **Post-tool / post-turn**: Re-query `for_each_file_status(...)`. For each changed file not already recorded with matching content by `fs/write_text_file` (and not manually edited by the user during the window):
     - `before` = `pre_dirty.get(path)` if previously dirty, otherwise `DiffProviderRegistry::read_comparison(..., ComparisonKind::HeadToWorktree, ...)` (or `None` if newly created).
     - `after` = current disk text (or `None` if deleted).
     - Record in `AiReviewLedger` as `AttributionKind::IndirectToolEdit { tool_call_id }` and silently reload any unmodified open buffer without triggering an `auto_reload` prompt.
   - **Edge cases**: If `HEAD` / working-copy parent changed mid-turn (e.g., agent ran `git commit`, `git checkout`, or `jj new`), detect the `pre_head` mismatch explicitly and mark the indirect diff as baseline-shifted rather than computing bogus diffs against the new `HEAD`. Outside a VCS repo, open buffers remain fully snapshotted while closed files rely on `fs/write_text_file`.
2. **Human-edit hook**:
   - Register a `DocumentDidChange` hook in `Handlers` that ignores `ai_review`'s own internal `fs/write_text_file` and `restore_hunks` transactions and forwards human edits to `AiReviewLedger::on_human_edit`.
3. **`change_review` Bridge**:
   - Add `Request::AiChange(AiReviewRequest)` to `crates/view/src/features/change_review/document.rs`.
   - Build `ReviewSource::new(baseline, current, None, LanguageContext::capture(editor, path))` so AI reviews open as standard read-only `ReviewDocument`s with Tree-sitter highlighting, word emphasis, and native navigation.
   - Rejecting a hunk executes `change_review::restore_hunks` as a single undoable `Transaction` on the live buffer.
4. **UI-facing `Editor` API Surface**:
   - **Session control**: `start_acp_agent`, `stop_acp_agent`, `acp_new_session`, `acp_send_prompt`, `acp_cancel_turn`, `acp_set_mode`, `resolve_acp_permission`.
   - **Read-only queries**: `acp_sessions()`, `acp_transcript(id)`, `ai_review_files()`, `ai_review_summary()`, `ai_review_comments(path)`.
   - **Review & feedback actions**: `open_ai_review(path, action)`, `accept_ai_hunk`, `reject_ai_hunk`, `accept_ai_file`, `reject_ai_file`, `add_ai_comment`, `send_ai_feedback(session_id)`.

---

## 5. Verification Plan

### Unit Tests (`crates/acp`, `crates/ai-review`)
- `cargo test -p acp`: NDJSON partial-chunk framing, large payloads, embedded-newline rejection, and transport drop cancelling pending `oneshot` futures before emitting `ClientEvent::Closed`.
- `cargo test -p ai-review`: Multi-edit baseline preservation (`B → A1 → A2`), disjoint human-edit rebasing, overlapping human-edit handling, hunk-by-hunk acceptance shrinking until queue clearance, and comment anchor mapping across edits.

### Headless Integration Tests (`crates/view/tests/acp.rs`)
- `cargo test -p view --test acp`:
  - `initialize` → `session/new` → `session/prompt` → streaming `session/update` transcript using the fake ACP agent fixture.
  - `fs/read_text_file` returning unsaved buffer contents.
  - `fs/write_text_file` updating dirty and clean buffers, autosaving without triggering `auto_reload` conflict prompts, populating `AiReviewLedger`, opening a `ReviewDocument`, rejecting one hunk via `restore_hunks`, accepting the remaining hunk, and clearing the file.
  - Dirty-Delta VCS snapshot capturing an out-of-band shell modification while preserving pre-turn unstaged human changes.
  - `session/request_permission` delivery through `presentation::Inbox`, blocking until resolved, and clean auto-cancellation on session shutdown.
