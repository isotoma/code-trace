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
