//! Default operating mode sends cost/usage, tags and metadata but no turn
//! content; CODE_TRACE_INCLUDE_CONTENT=true restores full content.

mod support;

use support::{stop_payload, write_transcript, FakeLangfuse, TestEnv};

/// The exact text `write_transcript` writes for turn 1.
const PROMPT: &str = "question 1";
const REPLY: &str = "answer 1";

fn serialised_events(fake: &FakeLangfuse, session: &str) -> String {
    serde_json::to_string(&fake.events_for_session(session)).unwrap()
}

#[test]
fn default_run_sends_no_content() {
    let fake = FakeLangfuse::start();
    let env = TestEnv::with_langfuse(fake.url()).sync_send();
    let transcript = write_transcript(env.home.path(), "t.jsonl", 1);

    let (code, _, _) = env.run(&[], Some(&stop_payload("sess", &transcript)));
    assert_eq!(code, 0);

    let events = fake.events_for_session("sess");
    assert!(!events.is_empty(), "default run must still trace");

    let all = serialised_events(&fake, "sess");
    assert!(!all.contains(PROMPT), "cost-only leaked the prompt: {all}");
    assert!(!all.contains(REPLY), "cost-only leaked the reply: {all}");
    assert!(
        !events.iter().any(|e| e["type"] == "span-create"),
        "cost-only mode must emit no tool spans"
    );

    // Cost tracking data survives: a generation with usage and a trace with tags.
    let trace = events.iter().find(|e| e["type"] == "trace-create").unwrap();
    assert!(!trace["body"]["tags"].as_array().unwrap().is_empty());
    let gen = events
        .iter()
        .find(|e| e["type"] == "generation-create")
        .unwrap();
    assert_eq!(gen["body"]["model"], "claude-sonnet-4-20250514");
}

#[test]
fn default_run_sends_no_tool_or_long_text_fingerprints() {
    let fake = FakeLangfuse::start();
    let env = TestEnv::with_langfuse(fake.url()).sync_send();
    let path = env.home.path().join("tools.jsonl");
    let long = "L".repeat(21_000); // over MAX_CHARS, so full mode would hash it
    let lines = [
        serde_json::json!({"type":"user","message":{"role":"user","content":"MARK_PROMPT_X"}}),
        serde_json::json!({"type":"assistant","message":{"id":"msg_1","role":"assistant","model":"claude-sonnet-4-20250514","content":[{"type":"text","text":long},{"type":"tool_use","id":"tu_1","name":"Bash","input":{"command":"MARK_TOOLIN"}}],"usage":{"input_tokens":5,"output_tokens":6}}}),
        serde_json::json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu_1","content":"MARK_TOOLOUT"}]}}),
        serde_json::json!({"type":"assistant","message":{"id":"msg_2","role":"assistant","model":"claude-sonnet-4-20250514","content":[{"type":"text","text":"MARK_REPLY_X"}]}}),
    ];
    std::fs::write(
        &path,
        lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
    )
    .unwrap();

    let (code, _, _) = env.run(&[], Some(&stop_payload("sess", &path)));
    assert_eq!(code, 0);

    let all = serialised_events(&fake, "sess");
    for needle in ["MARK_", "sha256", "truncated", "transcript_path"] {
        assert!(!all.contains(needle), "cost-only leaked {needle:?}: {all}");
    }
}

/// OpenCode pipes messages on stdin; the source normalizer must not let content
/// through in cost-only mode.
fn opencode_payload() -> String {
    serde_json::json!({
        "source": "opencode",
        "sessionId": "oc-sess",
        "cwd": "/tmp",
        "messages": [
            {"info": {"id": "m1", "role": "user"}, "parts": [{"type": "text", "text": "OC_MARK_PROMPT"}]},
            {"info": {"id": "m2", "role": "assistant", "providerID": "anthropic",
                      "modelID": "claude-sonnet-4-20250514",
                      "tokens": {"input": 12, "output": 34, "reasoning": 6, "cache": {"read": 0, "write": 0}}},
             "parts": [{"type": "text", "text": "OC_MARK_REPLY"},
                       {"type": "tool_use", "id": "tu_1", "name": "Bash", "input": {"command": "OC_MARK_TOOLIN"}}]},
            {"info": {"id": "m3", "role": "assistant"},
             "parts": [{"type": "tool_result", "tool_use_id": "tu_1", "content": "OC_MARK_TOOLOUT"}]}
        ]
    })
    .to_string()
}

#[test]
fn default_opencode_sends_no_content() {
    let fake = FakeLangfuse::start();
    let env = TestEnv::with_langfuse(fake.url()).sync_send();

    let (code, _, _) = env.run(&[], Some(&opencode_payload()));
    assert_eq!(code, 0);

    let all = serialised_events(&fake, "oc-sess");
    assert!(!all.is_empty(), "opencode run must still trace");
    assert!(!all.contains("OC_MARK_"), "cost-only leaked opencode content: {all}");
    assert!(!all.contains("transcript_path"), "cost-only leaked transcript_path: {all}");
}

#[test]
fn default_pi_sends_no_content() {
    let fake = FakeLangfuse::start();
    let env = TestEnv::with_langfuse(fake.url()).sync_send();
    let payload = serde_json::json!({
        "source": "pi-agent",
        "sessionId": "pi-sess",
        "cwd": "/tmp",
        "messages": [
            {"role": "user", "content": "PI_MARK_PROMPT"},
            {"role": "assistant", "model": "claude-sonnet-4-5", "content": [
                {"type": "text", "text": "PI_MARK_REPLY"},
                {"type": "toolCall", "id": "tc1", "name": "bash", "arguments": {"command": "PI_MARK_TOOLIN"}}
            ]},
            {"role": "toolResult", "toolCallId": "tc1", "toolName": "bash",
             "content": [{"type": "text", "text": "PI_MARK_TOOLOUT"}], "isError": false}
        ]
    })
    .to_string();

    let (code, _, _) = env.run(&[], Some(&payload));
    assert_eq!(code, 0);

    let all = serialised_events(&fake, "pi-sess");
    assert!(!all.is_empty(), "pi run must still trace");
    assert!(!all.contains("PI_MARK_"), "cost-only leaked pi content: {all}");
}

#[test]
fn env_true_sends_content() {
    let fake = FakeLangfuse::start();
    let env = TestEnv::with_langfuse(fake.url())
        .sync_send()
        .with_env("CODE_TRACE_INCLUDE_CONTENT", "true");
    let transcript = write_transcript(env.home.path(), "t.jsonl", 1);

    let (code, _, _) = env.run(&[], Some(&stop_payload("sess", &transcript)));
    assert_eq!(code, 0);

    let all = serialised_events(&fake, "sess");
    assert!(all.contains(PROMPT), "full mode must send the prompt: {all}");
    assert!(all.contains(REPLY), "full mode must send the reply: {all}");
}

#[test]
fn config_file_enables_content() {
    let fake = FakeLangfuse::start();
    let env = TestEnv::with_langfuse(fake.url()).sync_send();
    let transcript = write_transcript(env.home.path(), "t.jsonl", 1);

    let dir = env.home.path().join("config/code-trace");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config"), "CODE_TRACE_INCLUDE_CONTENT=true\n").unwrap();

    let (code, _, _) = env.run(&[], Some(&stop_payload("sess", &transcript)));
    assert_eq!(code, 0);

    let all = serialised_events(&fake, "sess");
    assert!(
        all.contains(PROMPT),
        "config-file setting must enable content: {all}"
    );
}
