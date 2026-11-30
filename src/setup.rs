//! `code-trace setup` — configures the host agent so it invokes the binary.
//!
//! Logic that used to live in `install.sh` as an embedded `python3` program
//! moves here, so it is written in Rust, unit-tested, and needs no interpreter
//! on the target machine. The shell installer shrinks to a bootstrap that
//! downloads the binary and calls these subcommands.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// True if a hook command invokes the code-trace binary in any form: the bare
/// `code-trace`, an absolute/relative path such as `~/.claude/hooks/code-trace`
/// or `/usr/local/bin/code-trace`, and any of these with trailing arguments.
pub fn is_code_trace_command(cmd: &str) -> bool {
    match cmd.split_whitespace().next() {
        Some(first) => {
            Path::new(first).file_name().and_then(|s| s.to_str()) == Some("code-trace")
        }
        None => false,
    }
}

/// Register (or migrate) the canonical code-trace Stop hook in a Claude Code
/// settings document.
///
/// Idempotent and self-healing: any pre-existing Stop hook that invokes
/// code-trace — bare, by absolute path, or the legacy `~/.claude/hooks`
/// layout — is stripped and replaced with the canonical PATH-based
/// `code-trace` command, collapsing duplicates to a single entry. Unrelated
/// settings and unrelated Stop hooks are preserved. A non-object document (or
/// non-object `hooks` / non-array `Stop`) is reset to a well-formed shape.
pub fn register_stop_hook(mut settings: Value) -> Value {
    // A non-object document (e.g. a JSON array or scalar) is discarded.
    if !settings.is_object() {
        settings = json!({});
    }
    let obj = settings.as_object_mut().expect("settings is an object");

    // `hooks` must be an object; reset it otherwise.
    if !obj.get("hooks").is_some_and(Value::is_object) {
        obj.insert("hooks".to_string(), json!({}));
    }
    let hooks = obj["hooks"].as_object_mut().expect("hooks is an object");

    // `hooks.Stop` must be an array; reset it otherwise.
    if !hooks.get("Stop").is_some_and(Value::is_array) {
        hooks.insert("Stop".to_string(), json!([]));
    }
    let stop = hooks["Stop"].as_array_mut().expect("Stop is an array");

    // Strip every existing code-trace hook from all matcher entries (migration
    // + dedup). A non-string or missing command is left alone.
    for entry in stop.iter_mut() {
        if let Some(inner) = entry.get_mut("hooks").and_then(Value::as_array_mut) {
            inner.retain(|h| match h.get("command").and_then(Value::as_str) {
                Some(cmd) => !is_code_trace_command(cmd),
                None => true,
            });
        }
    }

    // Add the canonical hook to the first matcher-style entry, or create one.
    let canonical = json!({"type": "command", "command": "code-trace"});
    let appended = stop.iter_mut().any(|entry| {
        match entry.get_mut("hooks").and_then(Value::as_array_mut) {
            Some(inner) => {
                inner.push(canonical.clone());
                true
            }
            None => false,
        }
    });
    if !appended {
        stop.push(json!({"hooks": [canonical]}));
    }

    settings
}

/// Register (or migrate) the canonical code-trace SessionStart hook, which runs
/// `code-trace --on-start` to print the tracing-status reminder Claude Code
/// injects as session context.
///
/// Mirrors [`register_stop_hook`] — idempotent, self-healing, and preserving of
/// unrelated hooks. Unlike Stop, the SessionStart matcher is meaningful, and the
/// reminder must fire for *every* session-start source (startup, resume, clear,
/// compact, fork). So the canonical hook goes in its own group under an empty
/// (match-all) matcher rather than being merged into a foreign matcher group.
pub fn register_session_start_hook(mut settings: Value) -> Value {
    if !settings.is_object() {
        settings = json!({});
    }
    let obj = settings.as_object_mut().expect("settings is an object");

    if !obj.get("hooks").is_some_and(Value::is_object) {
        obj.insert("hooks".to_string(), json!({}));
    }
    let hooks = obj["hooks"].as_object_mut().expect("hooks is an object");

    if !hooks.get("SessionStart").is_some_and(Value::is_array) {
        hooks.insert("SessionStart".to_string(), json!([]));
    }
    let ss = hooks["SessionStart"]
        .as_array_mut()
        .expect("SessionStart is an array");

    // Strip every existing code-trace hook from all groups (migration + dedup).
    for entry in ss.iter_mut() {
        if let Some(inner) = entry.get_mut("hooks").and_then(Value::as_array_mut) {
            inner.retain(|h| match h.get("command").and_then(Value::as_str) {
                Some(cmd) => !is_code_trace_command(cmd),
                None => true,
            });
        }
    }
    // Drop any group left with no hooks — this removes our own prior canonical
    // group so re-running does not accumulate empty match-all entries.
    ss.retain(|entry| {
        entry
            .get("hooks")
            .and_then(Value::as_array)
            .is_none_or(|inner| !inner.is_empty())
    });

    ss.push(json!({
        "matcher": "",
        "hooks": [{"type": "command", "command": "code-trace --on-start"}],
    }));

    settings
}

fn default_settings_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "~".to_string());
    PathBuf::from(home).join(".claude").join("settings.json")
}

fn default_config_path() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "~".to_string());
            PathBuf::from(home).join(".config")
        });
    base.join("code-trace").join("config")
}

/// True if the config text has an active (uncommented) `LANGFUSE_USER_ID`
/// setting. Uses the same parser the binary reads config with at runtime, so a
/// commented `# LANGFUSE_USER_ID=...` placeholder does not count.
pub fn config_has_user_id(contents: &str) -> bool {
    crate::config::parse_config_str(contents).contains_key("LANGFUSE_USER_ID")
}

/// What writing the config should do, given the current file contents (None if
/// the file is absent) and a resolved email (None to leave the id unset).
#[derive(Debug, PartialEq, Eq)]
enum WriteAction {
    /// An active LANGFUSE_USER_ID is already present; leave the file untouched.
    AlreadyConfigured,
    /// No file yet — create it from the template, with the email if given.
    Create(Option<String>),
    /// File exists without a user id and an email was given — append it.
    AppendEmail(String),
    /// File exists without a user id and no email was given — nothing to do.
    ExistsNoChange,
}

fn decide_write(existing: Option<&str>, email: Option<&str>) -> WriteAction {
    match existing {
        None => WriteAction::Create(email.map(str::to_string)),
        Some(contents) if config_has_user_id(contents) => WriteAction::AlreadyConfigured,
        Some(_) => match email {
            Some(e) => WriteAction::AppendEmail(e.to_string()),
            None => WriteAction::ExistsNoChange,
        },
    }
}

/// Full contents of a freshly created config file.
fn fresh_config(email: Option<&str>) -> String {
    let user_id_line = match email {
        Some(e) => format!("LANGFUSE_USER_ID={e}"),
        None => "# LANGFUSE_USER_ID=you@example.com".to_string(),
    };
    format!(
        "# code-trace configuration
# Set TRACE_TO_LANGFUSE=true and add your Langfuse keys to enable tracing.
TRACE_TO_LANGFUSE=false
LANGFUSE_PUBLIC_KEY=pk-lf-...
LANGFUSE_SECRET_KEY=sk-lf-...
# LANGFUSE_BASE_URL=https://cloud.langfuse.com
{user_id_line}
# CODE_TRACE_DEBUG=false
"
    )
}

/// `existing` with an active LANGFUSE_USER_ID line appended, inserting a
/// separating newline first if the file did not already end with one.
fn with_appended_user_id(existing: &str, email: &str) -> String {
    let mut out = existing.to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!("LANGFUSE_USER_ID={email}\n"));
    out
}

// The agent plugin/extension sources are baked into the binary, so plugin
// install works even under `curl | bash`, where there is no local checkout to
// copy from. The opencode plugin is an opencode v2 plugin *directory*: the
// server part (index.ts) plus the TUI part (tui.ts) that shows the tracing
// banner as a toast.
const OPENCODE_PLUGIN_SERVER: &str = include_str!("../plugin/opencode/index.ts");
const OPENCODE_PLUGIN_TUI: &str = include_str!("../plugin/opencode/tui.ts");
const PI_EXTENSION: &str = include_str!("../plugin/pi-agent/code-trace.ts");

/// The opencode config directory: `$OPENCODE_CONFIG_DIR` when set (opencode's
/// own override — the same one `ai-plugins/opencode/install.sh` honours),
/// else `$HOME/.config/opencode`. The plugin must be written wherever
/// opencode actually loads plugins from, so the installer resolves this
/// instead of assuming the default location. An empty value counts as unset,
/// matching install.sh's `${OPENCODE_CONFIG_DIR:-...}` defaulting.
fn opencode_config_dir(home: &Path) -> PathBuf {
    match std::env::var_os("OPENCODE_CONFIG_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => home.join(".config").join("opencode"),
    }
}

/// The opencode v2 plugin directory, auto-loaded by opencode at startup.
fn opencode_plugin_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("plugins").join("code-trace")
}

/// The v1 single-file plugin this installer used to write. Removed on
/// install: opencode still loads it alongside the new directory, and the v1
/// export shape fails on opencode v2 with "Plugin must export a default
/// definition with an id and an effect or setup function".
fn opencode_legacy_plugin_path(config_dir: &Path) -> PathBuf {
    config_dir.join("plugins").join("code-trace.ts")
}

fn pi_extension_path(home: &Path) -> PathBuf {
    home.join(".pi/agent/extensions/code-trace.ts")
}

/// OpenCode is considered present if its config directory (or config file)
/// exists, or if an executable `opencode` is on `path` (a colon-separated
/// PATH string). The binary check matters on a fresh machine:
/// `~/.config/opencode` is only created when opencode first *runs*, but a
/// bootstrap that installs opencode and then code-trace still wants the
/// plugin wired up before that first run.
fn opencode_detected(config_dir: &Path, path: &str) -> bool {
    config_dir.is_dir()
        || config_dir.join("opencode.json").is_file()
        || binary_on_path(path, "opencode")
}

/// True if `name` resolves to an executable file in any entry of the
/// colon-separated `path` (an empty entry means the current directory, per
/// usual PATH semantics).
fn binary_on_path(path: &str, name: &str) -> bool {
    path.split(':').any(|dir| {
        let candidate = Path::new(dir).join(name);
        candidate.is_file() && is_executable(&candidate)
    })
}

/// True if `path` is a file with at least one execute bit set. On non-unix
/// platforms any file counts (there is no execute bit to check).
fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Pi is considered present if its agent directory exists under `home`.
fn pi_detected(home: &Path) -> bool {
    home.join(".pi/agent").is_dir()
}

/// Write `contents` to `target`, creating parent directories as needed.
fn install_plugin(target: &Path, contents: &str) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    std::fs::write(target, contents)
        .map_err(|e| format!("could not write {}: {e}", target.display()))
}

/// Read the settings file (treating a missing file as empty), register the
/// canonical hook, and write it back with 2-space indentation. Refuses to
/// overwrite a file whose existing contents are not valid JSON.
pub fn register_hook(settings_path: &Path) -> Result<(), String> {
    if let Some(parent) = settings_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }

    let settings = match std::fs::read_to_string(settings_path) {
        Ok(contents) => serde_json::from_str::<Value>(&contents)
            .map_err(|_| "Existing settings file is not valid JSON; refusing to overwrite.".to_string())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(format!("could not read {}: {e}", settings_path.display())),
    };

    let updated = register_session_start_hook(register_stop_hook(settings));
    let mut out = serde_json::to_string_pretty(&updated)
        .map_err(|e| format!("could not serialize settings: {e}"))?;
    out.push('\n');
    std::fs::write(settings_path, out)
        .map_err(|e| format!("could not write {}: {e}", settings_path.display()))?;
    Ok(())
}

/// Read a line from the controlling terminal: stdin when it is a TTY (e.g.
/// `bash install.sh`), else `/dev/tty` (so a piped `curl | bash` install can
/// still prompt), else None when no terminal exists. Because this runs in the
/// binary — a separate process from the installer — reading the terminal never
/// consumes the piped install script, unlike a shell `read` from stdin.
fn read_terminal_line() -> Option<String> {
    use std::io::{BufRead, IsTerminal};
    if std::io::stdin().is_terminal() {
        let mut s = String::new();
        std::io::stdin().lock().read_line(&mut s).ok()?;
        Some(s)
    } else if let Ok(tty) = std::fs::File::open("/dev/tty") {
        let mut s = String::new();
        std::io::BufReader::new(tty).read_line(&mut s).ok()?;
        Some(s)
    } else {
        None
    }
}

/// Prompt for an email to use as the Langfuse user id. None if no terminal is
/// available or the answer is blank. Whitespace is stripped entirely, matching
/// the previous shell prompt's `tr -d`.
fn prompt_email() -> Option<String> {
    use std::io::Write;
    eprintln!();
    eprintln!("Optionally attach your email to traces as the Langfuse user id");
    eprintln!("(enables Langfuse's per-user views). Leave blank to skip.");
    eprint!("Email [skip]: ");
    let _ = std::io::stderr().flush();

    let line = read_terminal_line()?;
    let stripped: String = line.split_whitespace().collect();
    if stripped.is_empty() {
        None
    } else {
        Some(stripped)
    }
}

/// Create or update the config file, attaching `explicit_email` as the Langfuse
/// user id — or, when none is given and `allow_prompt` is set, whatever the
/// interactive prompt returns. An already-configured user id is left untouched.
pub fn write_config(
    config_path: &Path,
    explicit_email: Option<&str>,
    allow_prompt: bool,
) -> Result<(), String> {
    let existing = match std::fs::read_to_string(config_path) {
        Ok(contents) => Some(contents),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("could not read {}: {e}", config_path.display())),
    };

    let already_configured = existing.as_deref().is_some_and(config_has_user_id);

    // Resolve the email: an explicit value wins; otherwise prompt only when a
    // user id is not already set and prompting is allowed.
    let email: Option<String> = if already_configured {
        None
    } else if let Some(e) = explicit_email {
        let stripped: String = e.split_whitespace().collect();
        (!stripped.is_empty()).then_some(stripped)
    } else if allow_prompt {
        prompt_email()
    } else {
        None
    };

    let display = config_path.display();
    match decide_write(existing.as_deref(), email.as_deref()) {
        WriteAction::AlreadyConfigured => {
            println!("LANGFUSE_USER_ID already configured in {display} — leaving as-is");
        }
        WriteAction::Create(email) => {
            if let Some(parent) = config_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
            }
            std::fs::write(config_path, fresh_config(email.as_deref()))
                .map_err(|e| format!("could not write {display}: {e}"))?;
            println!("Created config file: {display}");
            if let Some(e) = email {
                println!("Set LANGFUSE_USER_ID={e}");
            }
        }
        WriteAction::AppendEmail(e) => {
            let base = existing.unwrap_or_default();
            std::fs::write(config_path, with_appended_user_id(&base, &e))
                .map_err(|err| format!("could not write {display}: {err}"))?;
            println!("Set LANGFUSE_USER_ID={e} in {display}");
        }
        WriteAction::ExistsNoChange => {
            println!("Config file already exists: {display}");
        }
    }
    Ok(())
}

fn home_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "~".to_string()))
}

/// Install an agent plugin/extension when the agent is detected, or when
/// forced (e.g. `--install-opencode` prepares the plugin even before the agent
/// is ever launched). Detection alone is treated as consent: a non-interactive
/// `curl | bash` install previously prompted (and, with no tty, silently skipped),
/// leaving the plugin uninstalled on machines that did have the agent. Now a
/// detected agent installs without asking. Returns a process exit code
/// (0 = success/skipped).
fn install_if_detected(
    force: bool,
    detected: bool,
    target: &Path,
    contents: &str,
    detected_line: &str,
    installed_line: &str,
) -> i32 {
    if !force && !detected {
        return 0;
    }

    if detected {
        println!();
        println!("{detected_line}");
        println!("  {}", target.display());
    }

    match install_plugin(target, contents) {
        Ok(()) => {
            println!("{installed_line} {}", target.display());
            0
        }
        Err(msg) => {
            eprintln!("{msg}");
            1
        }
    }
}

/// Install the opencode plugin directory (server + TUI parts) and remove the
/// legacy v1 single-file plugin. Same detection/consent rules as
/// install_if_detected; returns a process exit code (0 = success/skipped).
fn install_opencode_plugin(force: bool, detected: bool, config_dir: &Path) -> i32 {
    if !force && !detected {
        return 0;
    }

    if detected {
        println!();
        println!("OpenCode detected — installing the code-trace plugin.");
        println!("  {}", opencode_plugin_dir(config_dir).display());
    }

    let dir = opencode_plugin_dir(config_dir);
    let mut failed = false;
    for (name, contents) in [
        ("index.ts", OPENCODE_PLUGIN_SERVER),
        ("tui.ts", OPENCODE_PLUGIN_TUI),
    ] {
        if let Err(msg) = install_plugin(&dir.join(name), contents) {
            eprintln!("{msg}");
            failed = true;
        }
    }

    // A leftover v1 plugin file fails to load on opencode v2 and its error
    // masks the ported plugin, so remove it even if the fresh install
    // failed partway.
    let legacy = opencode_legacy_plugin_path(config_dir);
    if legacy.is_file() {
        match std::fs::remove_file(&legacy) {
            Ok(()) => println!("Removed legacy OpenCode plugin {}", legacy.display()),
            Err(e) => {
                eprintln!("could not remove {}: {e}", legacy.display());
                failed = true;
            }
        }
    }

    if !failed {
        println!("Installed OpenCode plugin to {}", dir.display());
    }
    if failed {
        1
    } else {
        0
    }
}

/// `code-trace setup` entry point. `args` is everything after `setup`.
pub fn run(args: &[String]) -> i32 {
    let mut register = false;
    let mut write = false;
    let mut no_prompt = false;
    let mut install_opencode = false;
    let mut offer_opencode = false;
    let mut install_pi = false;
    let mut offer_pi = false;
    let mut settings_path: Option<PathBuf> = None;
    let mut config_path: Option<PathBuf> = None;
    let mut user_email: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--register-hook" => register = true,
            "--write-config" => write = true,
            "--no-prompt" => no_prompt = true,
            "--install-opencode" => install_opencode = true,
            "--offer-opencode" => offer_opencode = true,
            "--install-pi" => install_pi = true,
            "--offer-pi" => offer_pi = true,
            "--settings-file" => {
                i += 1;
                match args.get(i) {
                    Some(p) => settings_path = Some(PathBuf::from(p)),
                    None => {
                        eprintln!("setup: --settings-file requires a path");
                        return 2;
                    }
                }
            }
            "--config-file" => {
                i += 1;
                match args.get(i) {
                    Some(p) => config_path = Some(PathBuf::from(p)),
                    None => {
                        eprintln!("setup: --config-file requires a path");
                        return 2;
                    }
                }
            }
            "--user-email" => {
                i += 1;
                match args.get(i) {
                    Some(e) => user_email = Some(e.clone()),
                    None => {
                        eprintln!("setup: --user-email requires a value");
                        return 2;
                    }
                }
            }
            other => {
                eprintln!("setup: unknown argument '{other}'");
                return 2;
            }
        }
        i += 1;
    }

    let any_action =
        register || write || install_opencode || offer_opencode || install_pi || offer_pi;
    if !any_action {
        eprintln!(
            "setup: nothing to do (expected one of --register-hook, --write-config, \
             --install-opencode, --offer-opencode, --install-pi, --offer-pi)"
        );
        return 2;
    }

    let mut code = 0;
    let home = home_dir();

    if register {
        let path = settings_path.unwrap_or_else(default_settings_path);
        match register_hook(&path) {
            Ok(()) => println!("Registered code-trace Stop hook in {}", path.display()),
            Err(msg) => {
                eprintln!("{msg}");
                code = 1;
            }
        }
    }

    if install_opencode || offer_opencode {
        let path = std::env::var("PATH").unwrap_or_default();
        let config_dir = opencode_config_dir(&home);
        code |= install_opencode_plugin(
            install_opencode,
            opencode_detected(&config_dir, &path),
            &config_dir,
        );
    }

    if install_pi || offer_pi {
        code |= install_if_detected(
            install_pi,
            pi_detected(&home),
            &pi_extension_path(&home),
            PI_EXTENSION,
            "Pi Agent detected — installing the code-trace extension.",
            "Installed Pi Agent extension to",
        );
    }

    if write {
        let path = config_path.unwrap_or_else(default_config_path);
        if let Err(msg) = write_config(&path, user_email.as_deref(), !no_prompt) {
            eprintln!("{msg}");
            code = 1;
        }
    }

    code
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialises tests that set `OPENCODE_CONFIG_DIR` (the only env var the
    /// setup code reads), so no sibling test resolves a path through it.
    static ENV_OVERRIDE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    use serde_json::json;

    /// Commands of every code-trace Stop hook in the document, in order.
    fn code_trace_commands(settings: &Value) -> Vec<String> {
        event_code_trace_commands(settings, "Stop")
    }

    /// Commands of every code-trace hook under `hooks/<event>`, in order.
    fn event_code_trace_commands(settings: &Value, event: &str) -> Vec<String> {
        let mut cmds = Vec::new();
        if let Some(entries) = settings
            .pointer(&format!("/hooks/{event}"))
            .and_then(|v| v.as_array())
        {
            for entry in entries {
                if let Some(hooks) = entry.get("hooks").and_then(|v| v.as_array()) {
                    for h in hooks {
                        if let Some(cmd) = h.get("command").and_then(|c| c.as_str()) {
                            if is_code_trace_command(cmd) {
                                cmds.push(cmd.to_string());
                            }
                        }
                    }
                }
            }
        }
        cmds
    }

    #[test]
    fn session_start_hook_is_registered_with_match_all_matcher() {
        // Regression: setup previously registered only the Stop hook, so the
        // SessionStart tracing reminder never fired on real installs.
        let out = register_session_start_hook(register_stop_hook(json!({})));
        assert_eq!(
            event_code_trace_commands(&out, "SessionStart"),
            vec!["code-trace --on-start"]
        );
        // Must match every session-start source (startup/resume/clear/...).
        let group = out.pointer("/hooks/SessionStart/0").unwrap();
        assert_eq!(group["matcher"], "");
    }

    #[test]
    fn session_start_registration_is_idempotent() {
        let once = register_session_start_hook(json!({}));
        let twice = register_session_start_hook(once);
        assert_eq!(
            event_code_trace_commands(&twice, "SessionStart"),
            vec!["code-trace --on-start"]
        );
        // No accumulation of empty leftover groups.
        assert_eq!(twice.pointer("/hooks/SessionStart").unwrap().as_array().unwrap().len(), 1);
    }

    #[test]
    fn session_start_migrates_legacy_and_preserves_unrelated() {
        let input = json!({
            "hooks": {"SessionStart": [
                {"matcher": "startup", "hooks": [{"type": "command", "command": "~/.claude/hooks/code-trace --on-start"}]},
                {"matcher": "", "hooks": [{"type": "command", "command": "some-other-tool"}]}
            ]}
        });
        let out = register_session_start_hook(input);
        // Legacy code-trace hook collapsed to a single canonical entry.
        assert_eq!(
            event_code_trace_commands(&out, "SessionStart"),
            vec!["code-trace --on-start"]
        );
        // Unrelated hook preserved.
        let ss = out.pointer("/hooks/SessionStart").unwrap().as_array().unwrap();
        let has_other = ss.iter().any(|e| {
            e.get("hooks").and_then(|v| v.as_array()).is_some_and(|hs| {
                hs.iter()
                    .any(|h| h.get("command").and_then(|c| c.as_str()) == Some("some-other-tool"))
            })
        });
        assert!(has_other, "unrelated SessionStart hook must be preserved");
    }

    #[test]
    fn recognises_bare_command() {
        assert!(is_code_trace_command("code-trace"));
    }

    #[test]
    fn recognises_absolute_path_with_args() {
        assert!(is_code_trace_command("/opt/bin/code-trace --verbose"));
    }

    #[test]
    fn recognises_legacy_home_hooks_path() {
        assert!(is_code_trace_command("~/.claude/hooks/code-trace"));
    }

    #[test]
    fn rejects_unrelated_command() {
        assert!(!is_code_trace_command("some-other-tool"));
    }

    #[test]
    fn rejects_empty_and_similar_names() {
        assert!(!is_code_trace_command(""));
        assert!(!is_code_trace_command("   "));
        assert!(!is_code_trace_command("code-tracer"));
    }

    #[test]
    fn fresh_document_gets_one_canonical_hook() {
        let out = register_stop_hook(json!({}));
        assert_eq!(code_trace_commands(&out), vec!["code-trace"]);
    }

    #[test]
    fn legacy_absolute_path_hook_is_migrated_and_settings_preserved() {
        let input = json!({
            "model": "opus",
            "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "~/.claude/hooks/code-trace"}]}]}
        });
        let out = register_stop_hook(input);
        assert_eq!(code_trace_commands(&out), vec!["code-trace"]);
        assert_eq!(out["model"], "opus");
    }

    #[test]
    fn existing_canonical_hook_stays_single() {
        let input = json!({
            "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "code-trace"}]}]}
        });
        let out = register_stop_hook(input);
        assert_eq!(code_trace_commands(&out), vec!["code-trace"]);
    }

    #[test]
    fn canonical_added_alongside_unrelated_stop_hook() {
        let input = json!({
            "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "some-other-tool"}]}]}
        });
        let out = register_stop_hook(input);
        assert_eq!(code_trace_commands(&out), vec!["code-trace"]);
        // Unrelated hook preserved.
        let stop = out.pointer("/hooks/Stop").unwrap().as_array().unwrap();
        let has_other = stop.iter().any(|e| {
            e.get("hooks").and_then(|v| v.as_array()).is_some_and(|hs| {
                hs.iter()
                    .any(|h| h.get("command").and_then(|c| c.as_str()) == Some("some-other-tool"))
            })
        });
        assert!(has_other, "unrelated Stop hook must be preserved");
    }

    #[test]
    fn running_twice_is_idempotent() {
        let once = register_stop_hook(json!({}));
        let twice = register_stop_hook(once);
        assert_eq!(code_trace_commands(&twice), vec!["code-trace"]);
    }

    #[test]
    fn legacy_hook_with_args_is_migrated_not_duplicated() {
        let input = json!({
            "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "/opt/bin/code-trace --verbose"}]}]}
        });
        let out = register_stop_hook(input);
        assert_eq!(code_trace_commands(&out), vec!["code-trace"]);
    }

    #[test]
    fn non_object_document_is_reset() {
        let out = register_stop_hook(json!([1, 2, 3]));
        assert_eq!(code_trace_commands(&out), vec!["code-trace"]);
    }

    #[test]
    fn non_object_hooks_is_reset() {
        let out = register_stop_hook(json!({"hooks": "nonsense"}));
        assert_eq!(code_trace_commands(&out), vec!["code-trace"]);
    }

    #[test]
    fn non_array_stop_is_reset() {
        let out = register_stop_hook(json!({"hooks": {"Stop": "nonsense"}}));
        assert_eq!(code_trace_commands(&out), vec!["code-trace"]);
    }

    // --- config writing ---

    #[test]
    fn active_user_id_is_detected() {
        assert!(config_has_user_id("LANGFUSE_USER_ID=me@example.com\n"));
        assert!(config_has_user_id("  LANGFUSE_USER_ID = me@example.com \n"));
    }

    #[test]
    fn commented_or_absent_user_id_is_not_detected() {
        assert!(!config_has_user_id("# LANGFUSE_USER_ID=you@example.com\n"));
        assert!(!config_has_user_id("TRACE_TO_LANGFUSE=true\nLANGFUSE_PUBLIC_KEY=pk\n"));
        assert!(!config_has_user_id(""));
    }

    #[test]
    fn decide_create_when_no_file() {
        assert_eq!(decide_write(None, None), WriteAction::Create(None));
        assert_eq!(
            decide_write(None, Some("me@example.com")),
            WriteAction::Create(Some("me@example.com".to_string()))
        );
    }

    #[test]
    fn decide_append_when_file_lacks_user_id() {
        assert_eq!(
            decide_write(Some("TRACE_TO_LANGFUSE=true\n"), Some("me@example.com")),
            WriteAction::AppendEmail("me@example.com".to_string())
        );
    }

    #[test]
    fn decide_noop_when_file_lacks_user_id_and_no_email() {
        assert_eq!(
            decide_write(Some("TRACE_TO_LANGFUSE=true\n"), None),
            WriteAction::ExistsNoChange
        );
    }

    #[test]
    fn decide_already_configured_wins_over_email() {
        assert_eq!(
            decide_write(Some("LANGFUSE_USER_ID=old@example.com\n"), Some("new@example.com")),
            WriteAction::AlreadyConfigured
        );
    }

    #[test]
    fn fresh_config_without_email_has_commented_placeholder() {
        let c = fresh_config(None);
        assert!(!config_has_user_id(&c), "placeholder must be commented");
        assert!(c.contains("# LANGFUSE_USER_ID=you@example.com"));
        assert!(c.contains("TRACE_TO_LANGFUSE=false"));
        assert!(c.contains("# CODE_TRACE_DEBUG=false"));
        assert!(c.ends_with('\n'));
    }

    #[test]
    fn fresh_config_with_email_sets_active_user_id() {
        let c = fresh_config(Some("me@example.com"));
        assert!(config_has_user_id(&c));
        assert_eq!(
            crate::config::parse_config_str(&c).get("LANGFUSE_USER_ID"),
            Some(&"me@example.com".to_string())
        );
    }

    #[test]
    fn append_user_id_adds_active_line() {
        let out = with_appended_user_id("TRACE_TO_LANGFUSE=true\n", "me@example.com");
        assert!(out.ends_with("LANGFUSE_USER_ID=me@example.com\n"));
        assert!(config_has_user_id(&out));
    }

    #[test]
    fn append_user_id_inserts_newline_when_file_has_no_trailing_newline() {
        // A hand-edited file without a trailing newline must not concatenate.
        let out = with_appended_user_id("TRACE_TO_LANGFUSE=true", "me@example.com");
        assert!(out.contains("TRACE_TO_LANGFUSE=true\nLANGFUSE_USER_ID=me@example.com\n"));
        assert!(config_has_user_id(&out));
    }

    // --- plugin install ---

    /// A unique empty temp directory for a test.
    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("code-trace-ut-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn embedded_plugin_sources_are_present() {
        assert!(!OPENCODE_PLUGIN_SERVER.is_empty());
        assert!(!OPENCODE_PLUGIN_TUI.is_empty());
        assert!(!PI_EXTENSION.is_empty());
        assert!(OPENCODE_PLUGIN_SERVER.contains("code-trace"));
        assert!(OPENCODE_PLUGIN_TUI.contains("code-trace"));
        assert!(PI_EXTENSION.contains("code-trace"));
    }

    #[test]
    fn plugin_paths_are_relative_to_the_config_dir() {
        assert_eq!(
            opencode_plugin_dir(Path::new("/home/x/.config/opencode")),
            Path::new("/home/x/.config/opencode/plugins/code-trace")
        );
        assert_eq!(
            opencode_legacy_plugin_path(Path::new("/home/x/.config/opencode")),
            Path::new("/home/x/.config/opencode/plugins/code-trace.ts")
        );
        assert_eq!(
            pi_extension_path(Path::new("/home/x")),
            Path::new("/home/x/.pi/agent/extensions/code-trace.ts")
        );
    }

    #[test]
    fn opencode_config_dir_honours_opencode_config_dir_env() {
        // opencode loads its config (and plugins) from $OPENCODE_CONFIG_DIR
        // when set — the same override ai-plugins' install.sh honours — so
        // the installer must write the plugin there too, or it lands where
        // opencode never looks. An empty value means unset, matching
        // install.sh's `${OPENCODE_CONFIG_DIR:-...}` defaulting.
        let _guard = ENV_OVERRIDE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = temp_home("oc-config-dir");
        let custom = home.join("custom-opencode-config");

        std::env::set_var("OPENCODE_CONFIG_DIR", &custom);
        let resolved = opencode_config_dir(&home);
        std::env::remove_var("OPENCODE_CONFIG_DIR");

        assert_eq!(resolved, custom);

        std::env::set_var("OPENCODE_CONFIG_DIR", "");
        let resolved = opencode_config_dir(&home);
        std::env::remove_var("OPENCODE_CONFIG_DIR");

        assert_eq!(
            resolved,
            home.join(".config/opencode"),
            "an empty override must fall back to the default location"
        );
    }

    #[test]
    fn opencode_detected_only_when_config_dir_exists() {
        let home = temp_home("oc-detect");
        let config_dir = home.join("absent-config-dir");
        assert!(!opencode_detected(&config_dir, ""));
        std::fs::create_dir_all(&config_dir).unwrap();
        assert!(opencode_detected(&config_dir, ""));
    }

    #[test]
    fn opencode_detected_when_binary_on_path_without_config_dir() {
        // A fresh bootstrap installs the opencode binary and code-trace before
        // opencode has ever run, so the config dir does not exist yet.
        // Detection must still succeed via the binary on PATH.
        let home = temp_home("oc-detect-path");
        let config_dir = home.join("absent-config-dir");
        let bin = home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("opencode");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&exe).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&exe, perms).unwrap();
        }

        assert!(
            !opencode_detected(&config_dir, ""),
            "empty PATH must not detect opencode"
        );
        assert!(
            opencode_detected(&config_dir, bin.to_str().unwrap()),
            "opencode binary on PATH must be detected without a config dir"
        );
    }

    #[test]
    fn opencode_not_detected_for_non_executable_file_on_path() {
        // A same-named file without the executable bit is not a runnable
        // opencode and must not count as detection.
        let home = temp_home("oc-detect-noexec");
        let config_dir = home.join("absent-config-dir");
        let bin = home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("opencode"), "not a program").unwrap();

        assert!(!opencode_detected(&config_dir, bin.to_str().unwrap()));
    }

    #[test]
    fn pi_detected_only_when_agent_dir_exists() {
        let home = temp_home("pi-detect");
        assert!(!pi_detected(&home));
        std::fs::create_dir_all(home.join(".pi/agent")).unwrap();
        assert!(pi_detected(&home));
    }

    #[test]
    fn install_plugin_creates_parents_and_writes_contents() {
        let home = temp_home("install");
        let target = home.join(".config/opencode/plugins/code-trace/index.ts");
        install_plugin(&target, "hello world").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "hello world");
    }

    #[test]
    fn install_opencode_plugin_writes_both_parts_and_removes_legacy_file() {
        let config_dir = temp_home("install-oc");
        // Simulate a v1-era install: the legacy single-file plugin exists.
        let legacy = opencode_legacy_plugin_path(&config_dir);
        install_plugin(&legacy, "// v1 plugin").unwrap();
        assert!(legacy.is_file());

        // force = true, so detection is not required.
        assert_eq!(install_opencode_plugin(true, false, &config_dir), 0);

        let dir = opencode_plugin_dir(&config_dir);
        assert!(dir.join("index.ts").is_file());
        assert!(dir.join("tui.ts").is_file());
        assert_eq!(
            std::fs::read_to_string(dir.join("index.ts")).unwrap(),
            OPENCODE_PLUGIN_SERVER
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("tui.ts")).unwrap(),
            OPENCODE_PLUGIN_TUI
        );
        // The v1 file must be gone or opencode v2 keeps reporting the load
        // error for it.
        assert!(!legacy.exists());
    }

    #[test]
    fn install_opencode_plugin_skips_when_not_detected_and_not_forced() {
        let config_dir = temp_home("install-oc-skip");
        assert_eq!(install_opencode_plugin(false, false, &config_dir), 0);
        assert!(!opencode_plugin_dir(&config_dir).join("index.ts").exists());
    }
}
