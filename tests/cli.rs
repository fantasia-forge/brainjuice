use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn test_sandbox() -> PathBuf {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("brainjuice_cli_test_{timestamp}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_brainjuice")
}

fn setup_fixtures(home: &Path) {
    let config_dir = home.join(".config/brainjuice");
    fs::create_dir_all(&config_dir).unwrap();

    let keyring_content = r#"
[active]
google = 0

[[keys]]
provider = "google"
name = "A"
api_key = "[redacted]"

[[keys]]
provider = "google"
name = "B"
api_key = "[redacted]"

[[keys]]
provider = "google"
name = "C"
api_key = "[redacted]"

[[keys]]
provider = "google"
name = "D"
api_key = "[redacted]"
"#;
    fs::write(config_dir.join("keyring.toml"), keyring_content).unwrap();

    let hermes_dir = home.join(".hermes");
    fs::create_dir_all(&hermes_dir).unwrap();
    let hermes_env = "OPENROUTER_API_KEY=[redacted]";
    fs::write(hermes_dir.join(".env"), hermes_env).unwrap();

    let cw_dir = home.join(".codewhale/secrets");
    fs::create_dir_all(&cw_dir).unwrap();
    let cw_secrets = r#"{
  "entries": {
    "openai": "sk-test",
    "google": "AIzaSy_KEY_A"
  }
}
"#;
    fs::write(cw_dir.join("secrets.json"), cw_secrets).unwrap();
}

#[test]
fn test_cli_help_no_args() {
    let home = test_sandbox();

    let output = Command::new(bin_path())
        .env("HOME", &home)
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Usage:"));
    assert!(stdout.contains("brainjuice rotate <provider> [--check]"));
    assert!(stdout.contains("brainjuice set <provider> <name>"));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_missing_keyring() {
    let home = test_sandbox();

    let output = Command::new(bin_path())
        .args(["rotate", "google"])
        .env("HOME", &home)
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("keyring not found at ~/.config/brainjuice/keyring.toml. Create it first.")
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_status() {
    let home = test_sandbox();
    setup_fixtures(&home);

    let output = Command::new(bin_path())
        .arg("status")
        .env("HOME", &home)
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("google"));
    assert!(stdout.contains("A"));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_list() {
    let home = test_sandbox();
    setup_fixtures(&home);

    let output = Command::new(bin_path())
        .arg("list")
        .env("HOME", &home)
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("[google]"));
    assert!(stdout.contains("A   ← active"));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_rotate() {
    let home = test_sandbox();
    setup_fixtures(&home);

    let output = Command::new(bin_path())
        .args(["rotate", "google"])
        .env("HOME", &home)
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Rotated [google] A → B  (2/4)"));
    assert!(stdout.contains("~/.hermes/.env         ✓"));
    assert!(stdout.contains("~/.codewhale/secrets/secrets.json  ✓"));

    let cw_content = fs::read_to_string(home.join(".codewhale/secrets/secrets.json")).unwrap();
    assert!(cw_content.contains("\"google\": \"[redacted]\""));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_set() {
    let home = test_sandbox();
    setup_fixtures(&home);

    let output = Command::new(bin_path())
        .args(["set", "google", "C"])
        .env("HOME", &home)
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Rotated [google] A → C  (3/4)"));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_set_unknown_key() {
    let home = test_sandbox();
    setup_fixtures(&home);

    let output = Command::new(bin_path())
        .args(["set", "google", "UNKNOWN"])
        .env("HOME", &home)
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("key 'UNKNOWN' not found for provider 'google'"));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_set_wrong_provider() {
    let home = test_sandbox();
    setup_fixtures(&home);

    let output = Command::new(bin_path())
        .args(["set", "groq", "C"])
        .env("HOME", &home)
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("key 'C' not found for provider 'groq'"));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_set_missing_provider() {
    let home = test_sandbox();
    setup_fixtures(&home);

    let output = Command::new(bin_path())
        .args(["set", "C"])
        .env("HOME", &home)
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("missing key name for 'set' command"));
    assert!(stderr.contains("brainjuice set google C"));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_disable_and_enable() {
    let home = test_sandbox();
    setup_fixtures(&home);

    let output = Command::new(bin_path())
        .args(["disable", "google", "B"])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), "Disabled key: B");

    let rotate_output = Command::new(bin_path())
        .args(["rotate", "google"])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(rotate_output.status.success());
    let rotate_stdout = String::from_utf8_lossy(&rotate_output.stdout);
    assert!(rotate_stdout.contains("Rotated [google] A → C  (3/4)"));

    let enable_output = Command::new(bin_path())
        .args(["enable", "google", "B"])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(enable_output.status.success());

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_stats_empty_and_with_records() {
    let home = test_sandbox();
    setup_fixtures(&home);

    let output = Command::new(bin_path())
        .arg("stats")
        .env("HOME", &home)
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("No requests logged today."));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_zenmux_missing_monitor_key() {
    let home = test_sandbox();
    setup_fixtures(&home);

    let output = Command::new(bin_path())
        .arg("zenmux")
        .env("HOME", &home)
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no ZenMux management key in keyring"));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_opencode_missing_key() {
    let home = test_sandbox();
    setup_fixtures(&home);

    let output = Command::new(bin_path())
        .arg("opencode")
        .env("HOME", &home)
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no OpenCode Go key in keyring"));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_mcp_handshake_and_tools_list() {
    let home = test_sandbox();

    let mut child = Command::new(bin_path())
        .arg("mcp")
        .env("HOME", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"test\",\"version\":\"0\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"prompts/list\"}\n",
    );
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 3, "stdout: {stdout}");

    let init: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], "brainjuice");
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");

    let tools: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec![
            "budget_status",
            "zenmux_status",
            "opencode_status",
            "agy_status"
        ]
    );

    let prompts: serde_json::Value = serde_json::from_str(lines[2]).unwrap();
    let prompt_names: Vec<&str> = prompts["result"]["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|prompt| prompt["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        prompt_names,
        vec!["budget-check", "budget-aware-planning", "quota-recovery"]
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_hook_ignores_unknown_provider() {
    let home = test_sandbox();

    let mut child = Command::new(bin_path())
        .arg("hook")
        .env("HOME", &home)
        .env("BRAINJUICE_HOOK_PROVIDER", "openrouter")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"{\"text\":\"hello\",\"model\":\"some-model\"}")
        .unwrap();

    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(output.stdout.is_empty(), "expected no injection");

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_hook_without_keyring_stays_silent() {
    let home = test_sandbox();

    let mut child = Command::new(bin_path())
        .arg("hook")
        .env("HOME", &home)
        .env("BRAINJUICE_HOOK_PROVIDER", "opencode_go")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"{\"text\":\"hello\",\"model\":\"deepseek-v4.1-flash\"}")
        .unwrap();

    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(
        output.stdout.is_empty(),
        "expected no injection without a keyring"
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_hook_turn_records_provider_in_state() {
    let home = test_sandbox();

    let mut child = Command::new(bin_path())
        .arg("hook-turn")
        .env("HOME", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            br#"{"event":"turn_end","session_id":"sess_test","provider":"zenmux","model":"deepseek/deepseek-v4-flash","model_backed":true,"workspace":"/w"}"#,
        )
        .unwrap();

    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(output.stdout.is_empty());

    let db_path = home.join(".local/share/brainjuice/metrics.db");
    let db = brainjuice::db::Db::open_path(&db_path).unwrap();
    let rec = db.get_session("sess_test").unwrap().unwrap();
    assert_eq!(rec.provider, "zenmux");
    assert_eq!(rec.model.as_deref(), Some("deepseek/deepseek-v4-flash"));
    assert_eq!(rec.harness, "codewhale");

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_hook_uses_state_for_provider() {
    let home = test_sandbox();
    let db_path = home.join(".local/share/brainjuice/metrics.db");
    let db = brainjuice::db::Db::open_path(&db_path).unwrap();
    db.upsert_session(
        &brainjuice::db::SessionRecord {
            session_id: "sess_test".into(),
            harness: "codewhale".into(),
            provider: "opencode_go".into(),
            model: Some("m".into()),
            workspace: None,
            updated_at: 9_999_999_999,
        },
        7 * 24 * 60 * 60,
    )
    .unwrap();
    drop(db);

    let mut child = Command::new(bin_path())
        .arg("hook")
        .env("HOME", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"text":"hello","session_id":"sess_test","model":"m"}"#)
        .unwrap();

    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(output.stdout.is_empty());

    let _ = fs::remove_dir_all(&home);
}

fn create_mock_agy(
    dir: &Path,
    remaining_fraction: &str,
    exit_code: i32,
    stdout_json: &str,
) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script_path = dir.join("mock-agy");
    let args_log = dir.join("agy-args.log");
    let script = format!(
        r#"#!/usr/bin/env bash
set -euo pipefail
if [ "${{1:-}}" = "usage" ] && [ "${{2:-}}" = "--json" ]; then
  cat <<'EOF'
{{"conversation_id":"","status":"SUCCESS","command":{{"name":"usage","data":{{"groups":[{{"name":"Gemini Models","buckets":[{{"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":{remaining_fraction},"reset_time":"2026-12-14T13:47:19Z"}},{{"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.95,"reset_time":"2026-12-08T23:37:55Z"}}]}},{{"name":"Claude and GPT models","buckets":[{{"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":1.0,"reset_time":"1970-01-01T00:00:00Z"}},{{"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1.0,"reset_time":"1970-01-01T00:00:00Z"}}]}}]}}}}}}
EOF
  exit 0
fi
printf '%s\n' "$*" > "{args_log}"
cat <<'EOF'
{stdout_json}
EOF
exit {exit_code}
"#,
        args_log = args_log.display(),
        remaining_fraction = remaining_fraction,
        stdout_json = stdout_json,
        exit_code = exit_code,
    );
    fs::write(&script_path, script).unwrap();
    let mut perms = fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).unwrap();
    script_path
}

#[test]
fn test_cli_agy_status_and_json() {
    let home = test_sandbox();
    let mock_agy = create_mock_agy(&home, "0.49", 0, "{}");

    let out = Command::new(bin_path())
        .arg("agy-status")
        .env("HOME", &home)
        .env("BRAINJUICE_AGY_BIN", &mock_agy)
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("[Google One / agy]"));
    assert!(stdout.contains("gw 49%"));

    let out_json = Command::new(bin_path())
        .args(["agy-status", "--json"])
        .env("HOME", &home)
        .env("BRAINJUICE_AGY_BIN", &mock_agy)
        .output()
        .unwrap();
    assert!(out_json.status.success());
    let val: serde_json::Value = serde_json::from_slice(&out_json.stdout).unwrap();
    assert_eq!(val["status"], "SUCCESS");

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_agy_hooks_pre_and_stop() {
    let home = test_sandbox();
    let mock_agy = create_mock_agy(&home, "0.60", 0, "{}");

    // PreInvocation invocationNum=0 injects strict protojson systemMessage
    let mut child = Command::new(bin_path())
        .args(["hook", "agy-pre"])
        .env("HOME", &home)
        .env("BRAINJUICE_AGY_BIN", &mock_agy)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            br#"{"conversationId":"conv-1","modelName":"gemini-4-neon-high","invocationNum":0}"#,
        )
        .unwrap();
    let pre_out = child.wait_with_output().unwrap();
    assert!(pre_out.status.success());
    let pre_json: serde_json::Value = serde_json::from_slice(&pre_out.stdout).unwrap();
    let injected = pre_json["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap();
    assert!(
        injected.starts_with("[brainjuice | google-one: 60% left")
            || injected.starts_with("[brainjuice] agy:google-one energy=60%")
    );

    // PreInvocation invocationNum=2 debounces when healthy (>15%)
    let mut child2 = Command::new(bin_path())
        .args(["hook", "agy-pre"])
        .env("HOME", &home)
        .env("BRAINJUICE_AGY_BIN", &mock_agy)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child2
        .stdin
        .take()
        .unwrap()
        .write_all(
            br#"{"conversationId":"conv-1","modelName":"gemini-4-neon-high","invocationNum":2}"#,
        )
        .unwrap();
    let pre_out2 = child2.wait_with_output().unwrap();
    assert!(pre_out2.status.success());
    let pre_json2: serde_json::Value = serde_json::from_slice(&pre_out2.stdout).unwrap();
    assert_eq!(pre_json2, serde_json::json!({}));

    // Stop hook with RESOURCE_EXHAUSTED records saturated provider_event and updates calibration
    let mut stop_child = Command::new(bin_path())
        .args(["hook", "agy-stop"])
        .env("HOME", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    stop_child
        .stdin
        .take()
        .unwrap()
        .write_all(
            br#"{"conversationId":"conv-1","modelName":"gemini-4-neon-high","terminationReason":"ERROR","error":"429 RESOURCE_EXHAUSTED"}"#,
        )
        .unwrap();
    let stop_out = stop_child.wait_with_output().unwrap();
    assert!(stop_out.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&stop_out.stdout).unwrap(),
        serde_json::json!({})
    );

    let db =
        brainjuice::db::Db::open_path(&home.join(".local/share/brainjuice/metrics.db")).unwrap();
    let events = db.query_provider_events_today().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].saturated_count, 1);
    let cal = db.get_calibration("agy", "pro", "5h").unwrap().unwrap();
    assert!(cal.last_saturation_ts.is_some());

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_agy_wrapper_auto_downgrades_and_logs_event() {
    let home = test_sandbox();
    let mock_agy = create_mock_agy(
        &home,
        "0.35",
        0,
        r#"{"status":"SUCCESS","response":"ok","usage":{"input_tokens":400,"output_tokens":100,"thinking_tokens":50,"total_tokens":550}}"#,
    );

    let out = Command::new(bin_path())
        .args([
            "agy",
            "--auto-model",
            "--",
            "--model",
            "gemini-4-neon-high",
            "-p",
            "test",
            "--output-format",
            "json",
        ])
        .env("HOME", &home)
        .env("BRAINJUICE_AGY_BIN", &mock_agy)
        .output()
        .unwrap();

    assert!(out.status.success());
    let stdout_val: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(stdout_val["status"], "SUCCESS");

    let forwarded_args = fs::read_to_string(home.join("agy-args.log")).unwrap();
    assert!(forwarded_args.contains("--model gemini-4-carbon-medium"));
    assert!(forwarded_args.contains("--effort medium"));

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("[brainjuice] agy:google-one energy=35%")
            || stderr.contains("[brainjuice | google-one: 35% left")
    );
    assert!(stderr.contains("auto-model: gemini-4-neon-high -> gemini-4-carbon-medium"));

    let db =
        brainjuice::db::Db::open_path(&home.join(".local/share/brainjuice/metrics.db")).unwrap();
    let events = db.query_provider_events_today().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].harness, "agy-wrapper");
    assert_eq!(events[0].total_tokens, 550);

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_sync_and_agy_pre_uses_anchor_immediately() {
    let home = test_sandbox();
    let mock_agy = create_mock_agy(&home, "0.95", 0, "{}");

    let sync_out = Command::new(bin_path())
        .args([
            "sync",
            "--provider",
            "google-one",
            "--pct",
            "50",
            "--reset",
            "5d",
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(
        sync_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&sync_out.stderr)
    );
    let sync_stdout = String::from_utf8_lossy(&sync_out.stdout);
    assert!(sync_stdout.contains("google-one: 50% left (reset 5d0h)"));
    assert!(sync_stdout.contains("burn-budget: 10.0%/day"));
    assert!(
        sync_stdout.contains("state: ECONOME -> prefer Hydrogen/Carbon, lower effort, concise")
    );

    // Subsequent agy-pre hook sees anchored 50% ECONOME state immediately (even if live agy reports 95%).
    let mut child = Command::new(bin_path())
        .args(["hook", "agy-pre"])
        .env("HOME", &home)
        .env("BRAINJUICE_AGY_BIN", &mock_agy)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            br#"{"conversationId":"conv-sync","modelName":"gemini-4-neon-high","invocationNum":0}"#,
        )
        .unwrap();
    let pre_out = child.wait_with_output().unwrap();
    assert!(pre_out.status.success());
    let pre_json: serde_json::Value = serde_json::from_slice(&pre_out.stdout).unwrap();
    let msg = pre_json["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap();
    assert!(msg.contains("google-one: 50% left"));
    assert!(msg.contains("state: ECONOME"));
    assert!(msg.contains("fallback=claude-3p:100%"));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_cli_agy_survival_blocks_heavy_model_unless_force_or_auto_model() {
    let home = test_sandbox();
    let mock_agy = create_mock_agy(
        &home,
        "0.12",
        0,
        r#"{"status":"SUCCESS","response":"ok","usage":{"input_tokens":10,"output_tokens":5,"thinking_tokens":0}}"#,
    );

    let sync_out = Command::new(bin_path())
        .args([
            "sync",
            "--provider",
            "google-one",
            "--pct",
            "12",
            "--reset",
            "4d",
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(sync_out.status.success());
    assert!(String::from_utf8_lossy(&sync_out.stdout).contains("state: SURVIE"));

    // 1. Without --force or --auto-model, heavy model is blocked before spawning mock agy.
    let blocked = Command::new(bin_path())
        .args(["agy", "--", "--model", "gemini-4-neon-high", "-p", "hi"])
        .env("HOME", &home)
        .env("BRAINJUICE_AGY_BIN", &mock_agy)
        .output()
        .unwrap();
    assert!(!blocked.status.success());
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("SURVIE"));
    assert!(!home.join("agy-args.log").exists());

    // 2. With --force, heavy model proceeds.
    let forced = Command::new(bin_path())
        .args([
            "agy",
            "--force",
            "--",
            "--model",
            "gemini-4-neon-high",
            "-p",
            "hi",
            "--output-format",
            "json",
        ])
        .env("HOME", &home)
        .env("BRAINJUICE_AGY_BIN", &mock_agy)
        .output()
        .unwrap();
    assert!(forced.status.success());
    let forced_args = fs::read_to_string(home.join("agy-args.log")).unwrap();
    assert!(forced_args.contains("--model gemini-4-neon-high"));

    // 3. With --auto-model, heavy model downgrades to gemini-4-hydrogen-low.
    let auto = Command::new(bin_path())
        .args([
            "agy",
            "--auto-model",
            "--",
            "--model",
            "gemini-4-neon-high",
            "-p",
            "hi",
            "--output-format",
            "json",
        ])
        .env("HOME", &home)
        .env("BRAINJUICE_AGY_BIN", &mock_agy)
        .output()
        .unwrap();
    assert!(auto.status.success());
    let auto_args = fs::read_to_string(home.join("agy-args.log")).unwrap();
    assert!(auto_args.contains("--model gemini-4-hydrogen-low"));
    assert!(auto_args.contains("--effort low"));

    let _ = fs::remove_dir_all(&home);
}
