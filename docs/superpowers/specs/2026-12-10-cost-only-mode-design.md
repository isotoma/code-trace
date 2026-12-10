# Cost-only mode (default) with opt-in turn content

## Why

code-trace's main value for most users is cost tracking. Sending full turn
content (prompts, replies, tool inputs/outputs) to Langfuse carries a standing
risk of leaking confidential data. Make the default send only what cost
tracking needs, plus tags and metadata; full content becomes an explicit
opt-in.

## Goals

- Default: each turn emits a trace + generation with model, token usage,
  tags, user, session and turn number — and **no conversation content**.
- One setting restores today's full-content behaviour.
- A test that fails if any content ever reaches a cost-only batch.

## Non-goals / anti-goals

- No change to full-content mode output (it stays byte-for-byte today's shape).
- No change to pause / purge / git-repo gate / masking semantics.
- Anti-goal: any content, or a fingerprint of content (hash), appearing in a
  cost-only batch.

## Setting

`CODE_TRACE_INCLUDE_CONTENT`, read from env or `~/.config/code-trace/config`
like every other setting. Default `false`; only `true` (case-insensitive,
trimmed) enables content — anything else means cost-only, so a typo fails
safe.

## Approaches considered

- **A. Mode switch inside `build_ingestion_batch` (chosen).** One builder,
  branches on the setting; content is never read into the batch in cost-only
  mode. Backed by a leak test. Small, single place to look.
- **B. Separate cost-only builder.** Strongest structural guarantee, but the
  trace shape lives in two places and drifts (e.g. new usage fields).
- **C. Build full batch then strip.** Least code, weakest guarantee — any
  field the stripper misses leaks. Rejected for a privacy feature.

## Cost-only batch shape

**trace-create** — same as today except:
- no `input` / `output`
- metadata: `source`, `session_id`, `turn_number`,
  `user_text: {"orig_len": N}`; **no** `transcript_path` (it embeds the
  project directory name; nothing in Langfuse uses it — purge works from
  local state).
- `tags`, `userId`, `sessionId`, `name`, `timestamp` unchanged.

**generation-create** — same as today except:
- no `input` / `output`
- metadata: `assistant_text: {"orig_len": N}`, `tool_count`.
- `model`, `usageDetails` (incl. `current_context_size`) unchanged.

**span-create (tool calls)** — none emitted.

`orig_len` is the raw (pre-mask, pre-truncate) byte length. No `sha256`,
`truncated`, `kept_len`, or `redacted` fields; masking is skipped entirely in
cost-only mode since there is no content to mask.

## Other changes

- `code-trace status` prints the mode, e.g. `content: cost-only (set
  CODE_TRACE_INCLUDE_CONTENT=true to send turn content)` / `content: full`.
- README: document the setting in the config table, explain the default and
  that masking only applies in full-content mode.
- Existing tests/harness that assert on content set
  `CODE_TRACE_INCLUDE_CONTENT=true` (e.g. `harness/run-scenarios.sh`,
  emit.rs masking tests, integration tests).
- Minor version bump at release — default behaviour changes for existing
  users, who must opt back in to keep content. Call this out in release notes.

## Tests

- `include_content()` parsing: unset → false, `true`/`TRUE` → true,
  `false`/garbage → false.
- **Leak test:** build a cost-only batch from a turn with distinctive marker
  strings in the prompt, reply, a structured tool input and a tool result;
  serialise the whole batch; assert no marker appears, no `sha256` key, no
  `span-create` events, and no `transcript_path`.
- Cost-only batch still carries model, usageDetails, tags, userId,
  `orig_len` values, and `tool_count`.
- Full mode (`=true`) produces today's output (existing tests, now opted in).

## Left to the builder

- How to structure the branch inside `build_ingestion_batch` (e.g. a
  `ContentMode` enum vs bool), as long as content isn't read into the batch
  in cost-only mode.
- Where `include_content()` lives (`langfuse.rs` alongside the other setting
  readers is the natural fit).
