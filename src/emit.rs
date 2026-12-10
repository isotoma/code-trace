use crate::log;
use crate::mask;
use crate::source::Source;
use crate::transcript;
use crate::turns::Turn;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

const MAX_CHARS: usize = 20_000;

/// Mask secrets when enabled, otherwise pass through. Returns the text and the
/// number of redactions applied.
fn mask_text(s: &str, enabled: bool) -> (String, usize) {
    if enabled {
        mask::mask_str(s)
    } else {
        (s.to_string(), 0)
    }
}

/// Record a redaction count on a `*_meta` object (no-op when nothing was
/// redacted, so unaffected content carries no extra field).
fn note_redactions(meta: &mut Value, redacted: usize) {
    if redacted > 0 {
        meta["redacted"] = json!(redacted);
    }
}

fn truncate(s: &str) -> (String, Value) {
    let orig_len = s.len();
    if orig_len <= MAX_CHARS {
        return (
            s.to_string(),
            json!({"truncated": false, "orig_len": orig_len}),
        );
    }
    let head: String = s.chars().take(MAX_CHARS).collect();
    let mut hasher = Sha256::new();
    hasher.update(s.as_bytes());
    (
        head.clone(),
        json!({
            "truncated": true,
            "orig_len": orig_len,
            "kept_len": head.len(),
            "sha256": format!("{:x}", hasher.finalize()),
        }),
    )
}

fn tool_calls_from_assistants(assistant_msgs: &[Value]) -> Vec<Value> {
    let mut calls = Vec::new();
    for am in assistant_msgs {
        for tu in transcript::iter_tool_uses(transcript::get_content(am)) {
            let id = tu
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let name = tu
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            let input = tu.get("input").cloned().unwrap_or(json!({}));
            calls.push(json!({
                "id": id,
                "name": name,
                "input": input,
            }));
        }
    }
    calls
}

/// What a batch is allowed to carry. `CostOnly` (the default operating mode)
/// sends model, token usage, tags and metadata but no conversation content, so
/// cost tracking works without any risk of leaking confidential material.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentMode {
    CostOnly,
    Full,
}

/// Build a batch of ingestion events for one turn.
// Eight arguments (the pre-existing seven plus `mode`); a struct would churn
// every call site for no clarity gain.
#[allow(clippy::too_many_arguments)]
pub fn build_ingestion_batch(
    session_id: &str,
    turn_num: u32,
    turn: &Turn,
    transcript_path: &Path,
    tags: &[String],
    source: Source,
    user_id: Option<&str>,
    mode: ContentMode,
) -> Vec<Value> {
    let user_text_raw = transcript::extract_text(transcript::get_content(&turn.user_msg));
    let last_assistant = turn.assistant_msgs.last().unwrap();
    let assistant_text_raw = transcript::extract_text(transcript::get_content(last_assistant));

    // Full mode prepares masked, truncated content. Cost-only mode must never
    // read content into the batch — only its raw byte length is kept, so no
    // conversation text, hash, or truncation detail can reach Langfuse.
    let content = match mode {
        ContentMode::Full => {
            let masking = mask::enabled();
            let (user_text_masked, user_redacted) = mask_text(&user_text_raw, masking);
            let (user_text, mut user_text_meta) = truncate(&user_text_masked);
            note_redactions(&mut user_text_meta, user_redacted);
            let (assistant_text_masked, assistant_redacted) =
                mask_text(&assistant_text_raw, masking);
            let (assistant_text, mut assistant_text_meta) = truncate(&assistant_text_masked);
            note_redactions(&mut assistant_text_meta, assistant_redacted);
            Some((user_text, user_text_meta, assistant_text, assistant_text_meta))
        }
        ContentMode::CostOnly => None,
    };

    let (user_meta, assistant_meta) = match &content {
        Some((_, user_meta, _, assistant_meta)) => (user_meta.clone(), assistant_meta.clone()),
        None => (
            json!({"orig_len": user_text_raw.len()}),
            json!({"orig_len": assistant_text_raw.len()}),
        ),
    };

    let model = transcript::get_model(&turn.assistant_msgs[0]);
    let tool_calls = tool_calls_from_assistants(&turn.assistant_msgs);

    // A turn can hold several assistant messages (e.g. a tool-call loop before
    // the final answer); each carries its own per-call usage, so sum across
    // all of them rather than taking just the first.
    let total_usage = turn.assistant_msgs.iter().fold(
        None::<transcript::Usage>,
        |acc, m| match (acc, transcript::get_usage(m)) {
            (None, None) => None,
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (Some(a), Some(b)) => Some(a + b),
        },
    );

    let trace_id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().to_rfc3339();

    let mut events: Vec<Value> = Vec::new();

    // 1. trace-create
    let mut trace_metadata = serde_json::Map::new();
    trace_metadata.insert("source".to_string(), json!(source.as_str()));
    trace_metadata.insert("session_id".to_string(), json!(session_id));
    trace_metadata.insert("turn_number".to_string(), json!(turn_num));
    // Omitted in cost-only mode: the path embeds the project directory name and
    // nothing downstream needs it (purge works from local state).
    if content.is_some() {
        trace_metadata.insert(
            "transcript_path".to_string(),
            json!(transcript_path.to_string_lossy()),
        );
    }
    trace_metadata.insert("user_text".to_string(), user_meta);

    let mut trace_body = serde_json::Map::new();
    trace_body.insert("id".to_string(), json!(trace_id));
    trace_body.insert("timestamp".to_string(), json!(now));
    trace_body.insert(
        "name".to_string(),
        json!(format!("{} - Turn {turn_num}", source.trace_name_prefix())),
    );
    trace_body.insert("sessionId".to_string(), json!(session_id));
    if let Some((user_text, _, assistant_text, _)) = &content {
        trace_body.insert(
            "input".to_string(),
            json!({"role": "user", "content": user_text}),
        );
        trace_body.insert(
            "output".to_string(),
            json!({"role": "assistant", "content": assistant_text}),
        );
    }
    trace_body.insert("tags".to_string(), json!(tags));
    trace_body.insert("metadata".to_string(), Value::Object(trace_metadata));
    // Omitted entirely when unconfigured so Langfuse leaves the trace unassigned
    // rather than grouping every untagged run under an empty user.
    if let Some(uid) = user_id {
        trace_body.insert("userId".to_string(), json!(uid));
    }
    events.push(json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "type": "trace-create",
        "timestamp": now,
        "body": trace_body,
    }));

    // 2. generation-create for the LLM response
    let gen_id = uuid::Uuid::new_v4().to_string();
    let mut gen_body = serde_json::Map::new();
    gen_body.insert("id".to_string(), json!(gen_id));
    gen_body.insert("traceId".to_string(), json!(trace_id));
    gen_body.insert("name".to_string(), json!(format!("{} Response", source.trace_name_prefix())));
    gen_body.insert("startTime".to_string(), json!(now));
    gen_body.insert("endTime".to_string(), json!(now));
    gen_body.insert("model".to_string(), json!(model));
    if let Some((user_text, _, assistant_text, _)) = &content {
        gen_body.insert(
            "input".to_string(),
            json!({"role": "user", "content": user_text}),
        );
        gen_body.insert(
            "output".to_string(),
            json!({"role": "assistant", "content": assistant_text}),
        );
    }
    gen_body.insert(
        "metadata".to_string(),
        json!({
            "assistant_text": assistant_meta,
            "tool_count": tool_calls.len(),
        }),
    );
    log::debug(&format!(
        "turn {} model={} usage={}",
        turn_num,
        model,
        match &total_usage {
            Some(u) => format!("Some(in={} out={} cache_read={} cache_write={})",
                u.input_tokens, u.output_tokens, u.cache_read_input_tokens, u.cache_creation_input_tokens),
            None => "None".to_string(),
        }
    ));
    // Omitted entirely (not zero-filled) when the turn has no usage data at
    // all, so Langfuse never prices a generation at $0 for a source that
    // simply doesn't report usage.
    if let Some(usage) = total_usage {
        let mut details = serde_json::Map::new();
        details.insert("input".to_string(), json!(usage.input_tokens));
        details.insert("output".to_string(), json!(usage.output_tokens));
        details.insert(
            "cache_creation_input_tokens".to_string(),
            json!(usage.cache_creation_input_tokens),
        );
        details.insert(
            "cache_read_input_tokens".to_string(),
            json!(usage.cache_read_input_tokens),
        );
        // Mirror the OpenCode TUI "Context" panel: the last assistant step of
        // the turn with output > 0. Omitted (not zero) when no qualifying step
        // exists, so Langfuse never records a synthetic 0 context size. The
        // scan only runs at all because the turn has usage (`total_usage` is
        // Some); the guard itself reads one message and never synthesises 0.
        let context_size = turn
            .assistant_msgs
            .iter()
            .rev()
            .find_map(|m| {
                let usage = transcript::get_usage(m)?;
                // The ? above keeps the "absent ≠ zero" contract intact: if
                // get_context_size ever diverges from get_usage's guard, the
                // metric disappears rather than synthesising a 0.
                if usage.output_tokens > 0 {
                    transcript::get_context_size(m)
                } else {
                    None
                }
            });
        if let Some(cs) = context_size {
            details.insert("current_context_size".to_string(), json!(cs));
        }
        gen_body.insert("usageDetails".to_string(), Value::Object(details));
    }
    events.push(json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "type": "generation-create",
        "timestamp": now,
        "body": Value::Object(gen_body),
    }));

    // 3. span-create for each tool call (full-content mode only; tool calls are
    // dropped entirely in cost-only mode)
    if mode == ContentMode::Full {
        let masking = mask::enabled();
        for tc in &tool_calls {
        let tool_id_str = tc.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let tool_name = tc.get("name").and_then(|v| v.as_str()).unwrap_or("unknown");

        // Tool inputs are frequently structured JSON (e.g. Bash's
        // {"command": ...} or Write's {"content": ...}); mask string leaves
        // recursively so secrets in non-string inputs are not passed through raw.
        let mut input_val = tc.get("input").cloned().unwrap_or(json!({}));
        let input_redacted = if masking { mask::mask_value(&mut input_val) } else { 0 };
        let (input_display, input_meta) = if let Some(s) = input_val.as_str() {
            let (trunc, mut meta) = truncate(s);
            note_redactions(&mut meta, input_redacted);
            (json!(trunc), Some(meta))
        } else if input_redacted > 0 {
            (input_val.clone(), Some(json!({"redacted": input_redacted})))
        } else {
            (input_val.clone(), None)
        };

        let output_val = turn
            .tool_results_by_id
            .get(tool_id_str)
            .cloned();

        let (output_display, output_meta) = match output_val {
            Some(v) => {
                let s = if v.is_string() {
                    v.as_str().unwrap().to_string()
                } else {
                    serde_json::to_string(&v).unwrap_or_default()
                };
                let (s, output_redacted) = mask_text(&s, masking);
                let (trunc, mut meta) = truncate(&s);
                note_redactions(&mut meta, output_redacted);
                (Some(json!(trunc)), Some(meta))
            }
            None => (None, None),
        };

        events.push(json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "type": "span-create",
            "timestamp": now,
            "body": {
                "id": uuid::Uuid::new_v4().to_string(),
                "traceId": trace_id,
                "parentObservationId": gen_id,
                "name": format!("Tool: {tool_name}"),
                "startTime": now,
                "endTime": now,
                "input": input_display,
                "output": output_display,
                "metadata": {
                    "tool_name": tool_name,
                    "tool_id": tool_id_str,
                    "input_meta": input_meta,
                    "output_meta": output_meta,
                },
            }
        }));
        }
    }

    events
}

pub struct LangfuseConfig {
    pub host: String,
    pub public_key: String,
    pub secret_key: String,
}

/// Fire-and-forget: fork the process. Parent returns immediately,
/// child sends the HTTP request via ureq and exits.
///
/// With CODE_TRACE_SYNC_SEND=1 the send happens inline instead, so process
/// exit guarantees delivery — tests rely on this for exact "nothing was
/// sent" assertions against a forked child they cannot wait on.
pub fn send_batch_fire_and_forget(config: &LangfuseConfig, events: Vec<Value>) {
    let url = format!("{}/api/public/ingestion", config.host);

    if std::env::var("CODE_TRACE_SYNC_SEND").as_deref() == Ok("1") {
        send_batch_blocking(config, &url, events);
        return;
    }

    // Fork: parent returns, child does the HTTP call
    #[cfg(unix)]
    {
        let pid = unsafe { libc::fork() };
        match pid {
            -1 => {
                log::error("fork() failed");
            }
            0 => {
                // Child process — detach from parent's session
                unsafe { libc::setsid() };
                send_batch_blocking(config, &url, events);
                std::process::exit(0);
            }
            _ => {
                // Parent — return immediately
            }
        }
    }

    #[cfg(not(unix))]
    {
        // Fallback: blocking send in the same process
        send_batch_blocking(config, &url, events);
    }
}

fn send_batch_blocking(config: &LangfuseConfig, url: &str, events: Vec<Value>) {
    use base64::Engine;

    let body = json!({
        "batch": events,
        "metadata": {}
    });

    let credentials = base64::engine::general_purpose::STANDARD
        .encode(format!("{}:{}", config.public_key, config.secret_key));

    match ureq::post(url)
        .header("Authorization", &format!("Basic {credentials}"))
        .send_json(&body)
    {
        Ok(resp) => {
            let status = resp.status().as_u16();
            if (200..300).contains(&status) {
                log::debug(&format!("Langfuse API: {status}"));
            } else {
                let text = resp.into_body().read_to_string().unwrap_or_default();
                log::error(&format!("Langfuse API error: {status} {text}"));
            }
        }
        Err(e) => {
            log::error(&format!("Langfuse HTTP request failed: {e}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turns::Turn;
    use serde_json::json;
    use std::collections::HashMap;

    fn make_simple_turn() -> Turn {
        Turn {
            user_msg: json!({"type":"user","message":{"role":"user","content":"Hello"}}),
            assistant_msgs: vec![json!({"type":"assistant","message":{"id":"m1","role":"assistant","model":"claude-sonnet-4-20250514","content":[{"type":"text","text":"Hi there"}]}})],
            tool_results_by_id: HashMap::new(),
        }
    }

    #[test]
    fn builds_trace_and_generation_events() {
        use crate::source::Source;
        let turn = make_simple_turn();
        let events = build_ingestion_batch("sess1", 1, &turn, Path::new("/tmp/t.jsonl"), &["claude-code".to_string()], Source::ClaudeCode, None, ContentMode::Full);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["type"], "trace-create");
        assert_eq!(events[1]["type"], "generation-create");
    }

    #[test]
    fn trace_event_has_tags() {
        use crate::source::Source;
        let turn = make_simple_turn();
        let tags = vec!["claude-code".to_string(), "repo:myrepo".to_string()];
        let events = build_ingestion_batch("sess1", 1, &turn, Path::new("/tmp/t.jsonl"), &tags, Source::ClaudeCode, None, ContentMode::Full);
        let trace_tags = events[0]["body"]["tags"].as_array().unwrap();
        assert_eq!(trace_tags.len(), 2);
        assert_eq!(trace_tags[0], "claude-code");
        assert_eq!(trace_tags[1], "repo:myrepo");
    }

    #[test]
    fn builds_tool_spans() {
        use crate::source::Source;
        let mut tool_results = HashMap::new();
        tool_results.insert("tu_1".to_string(), json!("file1.txt\nfile2.txt"));
        let turn = Turn {
            user_msg: json!({"type":"user","message":{"role":"user","content":"list files"}}),
            assistant_msgs: vec![json!({"type":"assistant","message":{"id":"m1","role":"assistant","model":"claude","content":[
                {"type":"text","text":"Let me check"},
                {"type":"tool_use","id":"tu_1","name":"Bash","input":{"command":"ls"}}
            ]}})],
            tool_results_by_id: tool_results,
        };
        let events = build_ingestion_batch("sess1", 1, &turn, Path::new("/tmp/t.jsonl"), &["claude-code".to_string()], Source::ClaudeCode, None, ContentMode::Full);
        assert_eq!(events.len(), 3);
        assert_eq!(events[2]["type"], "span-create");
        assert_eq!(events[2]["body"]["name"], "Tool: Bash");
    }

    #[test]
    fn opencode_source_uses_correct_trace_name() {
        use crate::source::Source;
        let turn = make_simple_turn();
        let events = build_ingestion_batch("sess1", 1, &turn, Path::new("/tmp/t.jsonl"), &["opencode".to_string()], Source::Opencode, None, ContentMode::Full);
        assert_eq!(events[0]["body"]["name"], "OpenCode - Turn 1");
        assert_eq!(events[0]["body"]["metadata"]["source"], "opencode");
    }

    #[test]
    fn generation_event_has_no_usage_details_without_usage_block() {
        use crate::source::Source;
        let turn = make_simple_turn();
        let events = build_ingestion_batch("sess1", 1, &turn, Path::new("/tmp/t.jsonl"), &["claude-code".to_string()], Source::ClaudeCode, None, ContentMode::Full);
        assert!(events[1]["body"].get("usageDetails").is_none());
    }

    #[test]
    fn generation_event_carries_usage_details() {
        use crate::source::Source;
        let turn = Turn {
            user_msg: json!({"type":"user","message":{"role":"user","content":"Hello"}}),
            assistant_msgs: vec![json!({
                "type":"assistant",
                "message":{
                    "id":"m1",
                    "role":"assistant",
                    "model":"claude-sonnet-4-20250514",
                    "content":[{"type":"text","text":"Hi there"}],
                    "usage":{
                        "input_tokens":10,
                        "output_tokens":20,
                        "cache_creation_input_tokens":5,
                        "cache_read_input_tokens":3,
                    },
                }
            })],
            tool_results_by_id: HashMap::new(),
        };
        let events = build_ingestion_batch("sess1", 1, &turn, Path::new("/tmp/t.jsonl"), &["claude-code".to_string()], Source::ClaudeCode, None, ContentMode::Full);
        let usage = &events[1]["body"]["usageDetails"];
        assert_eq!(usage["input"], 10);
        assert_eq!(usage["output"], 20);
        assert_eq!(usage["cache_creation_input_tokens"], 5);
        assert_eq!(usage["cache_read_input_tokens"], 3);
        let mut keys: Vec<&str> = usage.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["cache_creation_input_tokens", "cache_read_input_tokens", "current_context_size", "input", "output"]);
        // current_context_size = 4-field Anthropic sum (no reasoning_tokens in this
        // fixture): input 10 + output 20 + cache_read 3 + cache_creation 5 = 38.
        assert_eq!(usage["current_context_size"], 38);
    }

    #[test]
    fn generation_event_sums_usage_across_assistant_messages() {
        use crate::source::Source;
        let turn = Turn {
            user_msg: json!({"type":"user","message":{"role":"user","content":"Do something"}}),
            assistant_msgs: vec![
                json!({
                    "type":"assistant",
                    "message":{
                        "id":"m1",
                        "role":"assistant",
                        "model":"claude",
                        "content":[{"type":"tool_use","id":"tu_1","name":"Bash","input":{"command":"ls"}}],
                        "usage":{"input_tokens":10,"output_tokens":5},
                    }
                }),
                json!({
                    "type":"assistant",
                    "message":{
                        "id":"m2",
                        "role":"assistant",
                        "model":"claude",
                        "content":[{"type":"text","text":"Done"}],
                        "usage":{"input_tokens":15,"output_tokens":8},
                    }
                }),
            ],
            tool_results_by_id: HashMap::new(),
        };
        let events = build_ingestion_batch("sess1", 1, &turn, Path::new("/tmp/t.jsonl"), &["claude-code".to_string()], Source::ClaudeCode, None, ContentMode::Full);
        let usage = &events[1]["body"]["usageDetails"];
        assert_eq!(usage["input"], 25);
        assert_eq!(usage["output"], 13);
    }

    #[test]
    fn current_context_size_uses_last_assistant_not_sum() {
        use crate::source::Source;
        let turn = Turn {
            user_msg: json!({"type":"user","message":{"role":"user","content":"Do something"}}),
            assistant_msgs: vec![
                json!({
                    "type":"assistant",
                    "message":{
                        "id":"m1",
                        "role":"assistant",
                        "model":"claude",
                        "content":[{"type":"tool_use","id":"tu_1","name":"Bash","input":{"command":"ls"}}],
                        "usage":{"input_tokens":10,"output_tokens":5,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"reasoning_tokens":0},
                    }
                }),
                json!({
                    "type":"assistant",
                    "message":{
                        "id":"m2",
                        "role":"assistant",
                        "model":"claude",
                        "content":[{"type":"text","text":"Done"}],
                        "usage":{"input_tokens":40,"output_tokens":8,"cache_creation_input_tokens":2,"cache_read_input_tokens":1,"reasoning_tokens":3},
                    }
                }),
            ],
            tool_results_by_id: HashMap::new(),
        };
        let events = build_ingestion_batch("sess1", 1, &turn, Path::new("/tmp/t.jsonl"), &["claude-code".to_string()], Source::ClaudeCode, None, ContentMode::Full);
        let usage = &events[1]["body"]["usageDetails"];
        // Input is summed across both assistant messages (AC3.1 unchanged).
        assert_eq!(usage["input"], 50);
        // current_context_size mirrors the OpenCode Context panel: the last
        // assistant step's own context size (40+8+1+2+3), NOT the sum (AC1.2).
        assert_eq!(usage["current_context_size"], 54);
        // Exactly the standard keys — msg B's reasoning_tokens (3) must not leak
        // into the emitted usageDetails.
        let mut keys: Vec<&str> = usage.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["cache_creation_input_tokens", "cache_read_input_tokens", "current_context_size", "input", "output"]);
    }

    #[test]
    fn current_context_size_omitted_when_no_output() {
        use crate::source::Source;
        let turn = Turn {
            user_msg: json!({"type":"user","message":{"role":"user","content":"Hello"}}),
            assistant_msgs: vec![json!({
                "type":"assistant",
                "message":{
                    "id":"m1",
                    "role":"assistant",
                    "model":"claude",
                    "content":[{"type":"text","text":"Done"}],
                    "usage":{"input_tokens":5,"output_tokens":0},
                }
            })],
            tool_results_by_id: HashMap::new(),
        };
        let events = build_ingestion_batch("sess1", 1, &turn, Path::new("/tmp/t.jsonl"), &["claude-code".to_string()], Source::ClaudeCode, None, ContentMode::Full);
        let usage = &events[1]["body"]["usageDetails"];
        // usageDetails still exists (summed input) but carries no current_context_size (AC4.2).
        assert_eq!(usage["input"], 5);
        assert!(usage.get("current_context_size").is_none());
        // Exactly the four standard keys, nothing leaked.
        let mut keys: Vec<&str> = usage.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["cache_creation_input_tokens", "cache_read_input_tokens", "input", "output"]);
    }

    #[test]
    fn current_context_size_falls_back_to_earlier_step() {
        use crate::source::Source;
        let turn = Turn {
            user_msg: json!({"type":"user","message":{"role":"user","content":"Do something"}}),
            assistant_msgs: vec![
                json!({
                    "type":"assistant",
                    "message":{
                        "id":"m1",
                        "role":"assistant",
                        "model":"claude",
                        "content":[{"type":"tool_use","id":"tu_1","name":"Bash","input":{"command":"ls"}}],
                        "usage":{"input_tokens":10,"output_tokens":4,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},
                    }
                }),
                json!({
                    "type":"assistant",
                    "message":{
                        "id":"m2",
                        "role":"assistant",
                        "model":"claude",
                        "content":[{"type":"text","text":"Done"}],
                    }
                }),
            ],
            tool_results_by_id: HashMap::new(),
        };
        let events = build_ingestion_batch("sess1", 1, &turn, Path::new("/tmp/t.jsonl"), &["claude-code".to_string()], Source::ClaudeCode, None, ContentMode::Full);
        let usage = &events[1]["body"]["usageDetails"];
        // Reverse scan skips msg B (no usage block) and falls back to msg A
        // (10+4+0+0 = 14), even though msg B is chronologically last (AC2.2).
        assert_eq!(usage["current_context_size"], 14);
    }

    #[test]
    fn trace_event_carries_user_id_when_set() {
        use crate::source::Source;
        let turn = make_simple_turn();
        let events = build_ingestion_batch("sess1", 1, &turn, Path::new("/tmp/t.jsonl"), &["claude-code".to_string()], Source::ClaudeCode, Some("doug@example.com"), ContentMode::Full);
        assert_eq!(events[0]["body"]["userId"], "doug@example.com");
    }

    #[test]
    fn trace_event_omits_user_id_when_unset() {
        use crate::source::Source;
        let turn = make_simple_turn();
        let events = build_ingestion_batch("sess1", 1, &turn, Path::new("/tmp/t.jsonl"), &["claude-code".to_string()], Source::ClaudeCode, None, ContentMode::Full);
        assert!(events[0]["body"].get("userId").is_none());
    }

    // A turn whose prompt, reply, tool input and tool result each carry a
    // distinctive marker, so a leak test can search the whole serialised batch.
    fn marker_turn() -> Turn {
        let mut tool_results = HashMap::new();
        tool_results.insert("tu_1".to_string(), json!("MARK_TOOLOUT"));
        Turn {
            user_msg: json!({"type":"user","message":{"role":"user","content":"MARK_PROMPT_é"}}),
            assistant_msgs: vec![json!({"type":"assistant","message":{
                "id":"m1","role":"assistant","model":"claude","content":[
                    {"type":"text","text":"MARK_REPLY"},
                    {"type":"tool_use","id":"tu_1","name":"Bash",
                     "input":{"command":"MARK_TOOLIN"}}
                ],
                "usage":{"input_tokens":10,"output_tokens":20}
            }})],
            tool_results_by_id: tool_results,
        }
    }

    #[test]
    fn cost_only_leaks_no_content() {
        use crate::source::Source;
        let turn = marker_turn();
        let events = build_ingestion_batch(
            "sess1", 1, &turn, Path::new("/tmp/t.jsonl"),
            &["claude-code".to_string()], Source::ClaudeCode, None,
            ContentMode::CostOnly,
        );

        let serialised = serde_json::to_string(&events).unwrap();
        for needle in ["MARK_", "sha256", "transcript_path", "redacted", "truncated"] {
            assert!(
                !serialised.contains(needle),
                "cost-only batch leaked {needle:?}: {serialised}"
            );
        }
        assert!(
            !events.iter().any(|e| e["type"] == "span-create"),
            "cost-only mode must emit no tool spans"
        );
        assert_eq!(events.len(), 2);
        assert!(events[0]["body"].get("input").is_none());
        assert!(events[0]["body"].get("output").is_none());
        assert!(events[1]["body"].get("input").is_none());
        assert!(events[1]["body"].get("output").is_none());
    }

    #[test]
    fn cost_only_keeps_usage_tags_and_lengths() {
        use crate::source::Source;
        let turn = marker_turn();
        let prompt = "MARK_PROMPT_é"; // 14 bytes, 13 chars
        let events = build_ingestion_batch(
            "sess1", 1, &turn, Path::new("/tmp/t.jsonl"),
            &["claude-code".to_string(), "repo:r".to_string()],
            Source::ClaudeCode, Some("u@x"), ContentMode::CostOnly,
        );

        let trace = &events[0]["body"];
        assert_eq!(trace["tags"], json!(["claude-code", "repo:r"]));
        assert_eq!(trace["userId"], "u@x");
        assert_eq!(trace["sessionId"], "sess1");
        assert_eq!(trace["metadata"]["turn_number"], 1);
        assert_eq!(trace["metadata"]["source"], "claude-code");
        assert_eq!(
            trace["metadata"]["user_text"],
            json!({"orig_len": prompt.len()}),
            "orig_len is bytes, not chars"
        );

        let gen = &events[1]["body"];
        assert_eq!(gen["model"], "claude");
        assert_eq!(gen["usageDetails"]["input"], 10);
        assert_eq!(gen["usageDetails"]["output"], 20);
        assert_eq!(gen["metadata"]["tool_count"], 1);
        assert_eq!(gen["metadata"]["assistant_text"], json!({"orig_len": "MARK_REPLY".len()}));
    }

    #[test]
    fn cost_only_tool_only_turn() {
        use crate::source::Source;
        let turn = Turn {
            user_msg: json!({"type":"user","message":{"role":"user","content":"do it"}}),
            assistant_msgs: vec![json!({"type":"assistant","message":{
                "id":"m1","role":"assistant","model":"claude","content":[
                    {"type":"tool_use","id":"tu_1","name":"Bash","input":{"command":"ls"}}
                ],
                "usage":{"input_tokens":1,"output_tokens":2}
            }})],
            tool_results_by_id: HashMap::new(),
        };
        let events = build_ingestion_batch(
            "sess1", 1, &turn, Path::new("/tmp/t.jsonl"),
            &["claude-code".to_string()], Source::ClaudeCode, None,
            ContentMode::CostOnly,
        );
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["body"]["metadata"]["assistant_text"]["orig_len"], 0);
        assert_eq!(events[1]["body"]["metadata"]["tool_count"], 1);
    }

    #[test]
    fn full_mode_still_sends_content() {
        use crate::source::Source;
        let turn = marker_turn();
        let events = build_ingestion_batch(
            "sess1", 1, &turn, Path::new("/tmp/t.jsonl"),
            &["claude-code".to_string()], Source::ClaudeCode, None,
            ContentMode::Full,
        );
        assert_eq!(events.len(), 3);
        assert!(events[0]["body"]["input"]["content"]
            .as_str()
            .unwrap()
            .contains("MARK_PROMPT"));
        assert_eq!(events[0]["body"]["metadata"]["transcript_path"], "/tmp/t.jsonl");
    }

    #[test]
    fn truncates_long_text() {
        let long = "x".repeat(30_000);
        let (truncated, meta) = truncate(&long);
        assert_eq!(truncated.len(), MAX_CHARS);
        assert_eq!(meta["truncated"], true);
        assert_eq!(meta["orig_len"], 30_000);
    }

    #[test]
    fn mask_text_passthrough_when_disabled() {
        // Pure helper, no env: masking off returns the input verbatim.
        let (out, n) = mask_text("token ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", false);
        assert!(out.contains("ghp_"));
        assert_eq!(n, 0);
    }

    // A turn whose prompt, tool input, and tool result each contain a secret.
    fn turn_with_secrets() -> Turn {
        let ghp = format!("ghp_{}", "a".repeat(36));
        let mut tool_results = HashMap::new();
        tool_results.insert(
            "tu_1".to_string(),
            json!("AWS key AKIAIOSFODNN7EXAMPLE in output"),
        );
        Turn {
            user_msg: json!({"type":"user","message":{"role":"user","content":
                format!("here is my token {ghp}")}}),
            assistant_msgs: vec![json!({"type":"assistant","message":{
                "id":"m1","role":"assistant","model":"claude","content":[
                    {"type":"text","text":"ok"},
                    {"type":"tool_use","id":"tu_1","name":"Bash",
                     "input":{"command": format!("export TOKEN={ghp}")}}
                ]}})],
            tool_results_by_id: tool_results,
        }
    }

    #[test]
    fn masks_secrets_in_prompt_tool_input_and_output() {
        use crate::source::Source;
        let _guard = crate::mask::ENV_LOCK.lock().unwrap();
        std::env::remove_var("CODE_TRACE_MASK_SECRETS"); // default = on
        let turn = turn_with_secrets();
        let events = build_ingestion_batch(
            "sess1", 1, &turn, Path::new("/tmp/t.jsonl"),
            &["claude-code".to_string()], Source::ClaudeCode, None,
            ContentMode::Full,
        );

        // Prompt (trace input) redacted, count recorded in metadata.
        let trace_in = events[0]["body"]["input"]["content"].as_str().unwrap();
        assert!(trace_in.contains("[REDACTED:github-token]"));
        assert!(!trace_in.contains("ghp_"));
        assert_eq!(events[0]["body"]["metadata"]["user_text"]["redacted"], 1);

        // Tool span: structured input and string output both redacted.
        let span = &events[2]["body"];
        assert_eq!(span["input"]["command"], format!("export TOKEN=[REDACTED:github-token]"));
        assert!(span["output"].as_str().unwrap().contains("[REDACTED:aws-key]"));
        assert_eq!(span["metadata"]["input_meta"]["redacted"], 1);
        assert_eq!(span["metadata"]["output_meta"]["redacted"], 1);
    }

    #[test]
    fn no_masking_when_disabled() {
        use crate::source::Source;
        let _guard = crate::mask::ENV_LOCK.lock().unwrap();
        std::env::set_var("CODE_TRACE_MASK_SECRETS", "false");
        let turn = turn_with_secrets();
        let events = build_ingestion_batch(
            "sess1", 1, &turn, Path::new("/tmp/t.jsonl"),
            &["claude-code".to_string()], Source::ClaudeCode, None,
            ContentMode::Full,
        );
        std::env::remove_var("CODE_TRACE_MASK_SECRETS");

        let trace_in = events[0]["body"]["input"]["content"].as_str().unwrap();
        assert!(trace_in.contains("ghp_"), "secret should pass through when disabled");
        assert!(events[0]["body"]["metadata"]["user_text"].get("redacted").is_none());
        let span = &events[2]["body"];
        assert!(span["input"]["command"].as_str().unwrap().contains("ghp_"));
    }
}
