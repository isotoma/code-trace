# Cost-only Mode Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make code-trace send only cost/usage, tags and metadata to Langfuse by default, with `CODE_TRACE_INCLUDE_CONTENT=true` restoring full turn content.

**Architecture:** `build_ingestion_batch` gains a `ContentMode` parameter (`CostOnly` | `Full`). `main.rs` resolves the mode once from `langfuse::include_content()` and passes it at all three call sites (Claude Code, OpenCode, Pi). In `CostOnly` the builder never reads content into the batch, skips masking, and emits no tool spans. Passing the mode (rather than reading env inside the builder) keeps unit tests free of env races.

**Tech Stack:** Rust, serde_json, cargo test (unit tests in `src/`, integration tests in `tests/` using `tests/support/` `TestEnv` + `FakeLangfuse`).

**Spec:** `docs/superpowers/specs/2026-12-10-cost-only-mode-design.md`

## Global Constraints

- Setting name: `CODE_TRACE_INCLUDE_CONTENT`. Content is on **only** when the trimmed, lowercased value is `true`; unset, empty, `false`, or anything else → cost-only.
- Read from env or `~/.config/code-trace/config` (main.rs already copies config-file keys into env; no new loading code).
- `Full` mode output must be unchanged from today (all existing emit tests pass unmodified apart from the added argument).
- `CostOnly` batch must contain no prompt/reply/tool content, no `sha256`, `truncated`, `kept_len`, `redacted`, no `transcript_path`, no `span-create` events.
- `orig_len` = raw byte length (`str::len()`) of the extracted text, before masking/truncation.
- Use `cargo` at `~/.cargo/bin/cargo` if not on PATH.

## Review Focus

1. **Setting supplied via the config file, not env** — `CODE_TRACE_INCLUDE_CONTENT=true` in `~/.config/code-trace/config` must enable content. Pinned by `config_file_enables_content` (Task 1).
2. **Default binary run sends no content end-to-end** — through the real binary + fake Langfuse, not just the builder. Pinned by `default_run_sends_no_content` (Task 1).
3. **Odd values (`" TRUE "`, `"yes"`, `"1"`)** — only `true` (trimmed, any case) enables; `yes`/`1` stay cost-only. Pinned in `include_content_defaults_false` (Task 1).
4. **Turn with only tool calls / empty assistant text** — cost-only still emits exactly trace + generation, `assistant_text.orig_len == 0`, `tool_count` correct. Pinned by `cost_only_tool_only_turn` (Task 1).
5. **Multi-byte text** — `orig_len` is bytes, matching the existing `truncate()` convention. Pinned by an assertion in `cost_only_keeps_usage_tags_and_lengths` (Task 1).

---

### Task 1: Cost-only batches, setting, and wiring

**Files:**
- Modify: `src/langfuse.rs` (add `include_content`, test alongside `require_git_repo_defaults_true_and_honors_false`)
- Modify: `src/emit.rs` (add `ContentMode`, branch in `build_ingestion_batch`, unit tests)
- Modify: `src/main.rs:185,246,307` (resolve mode once, pass at all three call sites)
- Modify: `tests/integration_test.rs` (existing four calls pass `ContentMode::Full`)
- Create: `tests/content_mode_test.rs` (binary-level tests)

**Interfaces:**
- Produces:
  - `pub fn langfuse::include_content() -> bool`
  - `#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum emit::ContentMode { CostOnly, Full }`
  - `pub fn emit::build_ingestion_batch(session_id: &str, turn_num: u32, turn: &Turn, transcript_path: &Path, tags: &[String], source: Source, user_id: Option<&str>, mode: ContentMode) -> Vec<Value>` (new last parameter)

- [ ] **Step 1: Write failing unit tests**

In `src/langfuse.rs` tests:

```rust
#[test]
fn include_content_defaults_false() {
    // Only this test touches CODE_TRACE_INCLUDE_CONTENT.
    std::env::remove_var("CODE_TRACE_INCLUDE_CONTENT");
    assert!(!include_content(), "unset -> cost-only");
    for (v, want) in [("true", true), (" TRUE ", true), ("false", false),
                      ("", false), ("yes", false), ("1", false)] {
        std::env::set_var("CODE_TRACE_INCLUDE_CONTENT", v);
        assert_eq!(include_content(), want, "value {v:?}");
    }
    std::env::remove_var("CODE_TRACE_INCLUDE_CONTENT");
}
```

In `src/emit.rs` tests (reuse `turn_with_secrets`-style fixture; add a `marker_turn()` whose prompt, reply, structured tool input and tool result each contain a distinct marker: `"MARK_PROMPT_é"`, `"MARK_REPLY"`, `"MARK_TOOLIN"`, `"MARK_TOOLOUT"`, with a usage block `{"input_tokens":10,"output_tokens":20}` and one `tool_use` named `Bash`):

- `cost_only_leaks_no_content` — build with `ContentMode::CostOnly`; `let s = serde_json::to_string(&events).unwrap();` assert `!s.contains("MARK_")`, `!s.contains("sha256")`, `!s.contains("transcript_path")`, `!s.contains("redacted")`, `!s.contains("truncated")`; assert no event has `type == "span-create"`; assert `events.len() == 2`; assert `events[0]["body"].get("input").is_none()` and same for `output` on events 0 and 1.
- `cost_only_keeps_usage_tags_and_lengths` — same fixture, tags `["claude-code","repo:r"]`, user `Some("u@x")`: assert `events[0]["body"]["tags"] == json!(["claude-code","repo:r"])`, `userId == "u@x"`, `sessionId == "sess1"`, `metadata.turn_number == 1`, `metadata.source == "claude-code"`, `metadata.user_text == json!({"orig_len": <byte len of prompt text>})` (compute expected with `.len()` on the same string, which contains `é`, so bytes ≠ chars); `events[1]["body"]["model"] == "claude"`, `usageDetails.input == 10`, `usageDetails.output == 20`, `metadata.tool_count == 1`, `metadata.assistant_text == json!({"orig_len": "MARK_REPLY".len()})`.
- `cost_only_tool_only_turn` — assistant content is only a `tool_use` (no text): `events.len() == 2`, `events[1]["body"]["metadata"]["assistant_text"]["orig_len"] == 0`, `tool_count == 1`.
- `full_mode_still_sends_content` — `ContentMode::Full` on `marker_turn()`: `events.len() == 3`, `events[0]["body"]["input"]["content"]` contains `MARK_PROMPT`, `events[0]["body"]["metadata"]["transcript_path"] == "/tmp/t.jsonl"`.

- [ ] **Step 2: Run, verify they fail to compile/fail**

Run: `cargo test --lib include_content cost_only full_mode` (run each name separately if needed)
Expected: compile error — `include_content` / `ContentMode` not defined.

- [ ] **Step 3: Implement**

- `include_content()` in `src/langfuse.rs`, next to `require_git_repo`, same doc-comment style: `std::env::var(..).map(|v| v.trim().eq_ignore_ascii_case("true")).unwrap_or(false)`.
- `ContentMode` in `src/emit.rs` above `build_ingestion_batch`; add the `mode` parameter.
- In `CostOnly`: compute `orig_len` from the raw extracted user/assistant text; do not call `mask::enabled()`, `mask_text`, `truncate`, or `tool_calls_from_assistants`'s inputs into any event. `tool_count` = number of tool uses (count via `transcript::iter_tool_uses` or `tool_calls_from_assistants(..).len()`). Omit `input`/`output` keys entirely (not `null`), omit `transcript_path`, emit no spans. Usage/context-size logic is shared, unchanged.
- In `Full`: exactly today's code path.
- Update all existing `build_ingestion_batch` calls in `src/emit.rs` tests and `tests/integration_test.rs` to pass `ContentMode::Full` (they assert on content/spans).
- `src/main.rs`: before the `match` on `Input`, `let content_mode = if langfuse::include_content() { emit::ContentMode::Full } else { emit::ContentMode::CostOnly };` and pass it at all three call sites.

- [ ] **Step 4: Run unit tests, verify pass**

Run: `cargo test --lib`
Expected: all pass, including the five new tests.

- [ ] **Step 5: Write failing binary-level tests in `tests/content_mode_test.rs`**

Use `support::{stop_payload, write_transcript, FakeLangfuse, TestEnv}` with `.sync_send()`. Note `write_transcript`'s turn text — assert on the actual prompt text it writes (read `tests/support/mod.rs::turn_lines` for the exact string).

- `default_run_sends_no_content` — `TestEnv::with_langfuse(url).sync_send()`, one turn; `fake.events_for_session("sess")` non-empty; serialised events do not contain the prompt or reply text from `turn_lines`; no `span-create`; trace has `tags`.
- `env_true_sends_content` — same with `.with_env("CODE_TRACE_INCLUDE_CONTENT", "true")`; serialised events contain the prompt text.
- `config_file_enables_content` — no env var; write `CODE_TRACE_INCLUDE_CONTENT=true\n` to `env.home.path().join("config/code-trace/config")` (create dirs); events contain the prompt text.

- [ ] **Step 6: Run, verify the new binary tests pass and the full suite is green**

Run: `cargo test`
Expected: all pass (the binary tests should pass immediately given Step 3; if `default_run_sends_no_content` passes before wiring, double-check `main.rs` really reads the setting by confirming `env_true_sends_content` fails when the main.rs change is reverted).

- [ ] **Step 7: Commit**

```bash
git add src/langfuse.rs src/emit.rs src/main.rs tests/integration_test.rs tests/content_mode_test.rs
git commit -m "feat: cost-only mode by default; CODE_TRACE_INCLUDE_CONTENT=true sends turn content"
```

### Task 2: `status` reports the content mode

**Files:**
- Modify: `src/cli.rs:76-94` (`status`)
- Test: `tests/cli_test.rs` (next to `status_reports_counts`)

**Interfaces:**
- Consumes: `langfuse::include_content() -> bool` (Task 1)

- [ ] **Step 1: Write failing tests**

- `status_reports_cost_only_by_default` — `TestEnv::new()`, run `status`; output contains `content: cost-only (set CODE_TRACE_INCLUDE_CONTENT=true to send turn content)`.
- `status_reports_full_content_when_enabled` — `.with_env("CODE_TRACE_INCLUDE_CONTENT", "true")`; output contains `content: full`.

- [ ] **Step 2: Run, verify they fail**

Run: `cargo test --test cli_test status_reports`
Expected: the two new tests FAIL (line missing); `status_reports_counts` still passes.

- [ ] **Step 3: Implement** — print the `content:` line after the `tracing:` line, always (regardless of tracing state), with exactly the strings above.

- [ ] **Step 4: Run, verify pass**

Run: `cargo test --test cli_test`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/cli.rs tests/cli_test.rs
git commit -m "feat: show content mode in code-trace status"
```

### Task 3: Docs and harness

**Files:**
- Modify: `README.md` (config table ~line 155; "Privacy controls" section; "Secret masking" section ~line 196)
- Modify: `harness/run-scenarios.sh` (both settings blocks, ~lines 60-86)

- [ ] **Step 1: README**
  - Add table row: `CODE_TRACE_INCLUDE_CONTENT` | No | Send turn content (prompts, replies, tool calls) to Langfuse. Defaults to `false`: only model, token usage, tags and metadata are sent, so costs are tracked without conversation content. Set to `true` to include content.
  - Add a short "### Cost-only mode (default)" subsection at the top of "Privacy controls": what is sent (model, usage incl. context size, tags, userId, session, turn number, `source`, per-message `orig_len`, `tool_count`), what is not (prompt, reply, tool inputs/outputs/spans, hashes, transcript path), and how to opt in. Note: existing users upgrading must set `CODE_TRACE_INCLUDE_CONTENT=true` to keep content.
  - In "Secret masking": first sentence notes masking applies only when `CODE_TRACE_INCLUDE_CONTENT=true`.
  - Update the `status` line in the CLI block only if its description changes (it doesn't need to).

- [ ] **Step 2: Harness** — scenarios only count traces, so no change is required for correctness; leave both blocks as-is (cost-only exercises the default path). Confirm by grepping that no scenario asserts on `input`/`output`/`span-create`:

Run: `grep -nE 'span-create|"input"|"output"' harness/run-scenarios.sh`
Expected: no output.

- [ ] **Step 3: Full suite**

Run: `cargo test`
Expected: all pass.

- [ ] **Step 4: Commit**

```bash
git add README.md
git commit -m "docs: document cost-only default and CODE_TRACE_INCLUDE_CONTENT"
```

Release (minor bump, release note calling out the default change) follows the AGENTS.md "Releasing" steps and is out of scope for this plan.
