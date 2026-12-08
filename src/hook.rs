use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::db::{Db, ProviderEvent, SessionRecord};
use crate::metabolic;
use crate::providers::{agy, opencode, zenmux};
use crate::telemetry;

const CACHE_TTL_SECS: i64 = 60;
const FALLBACK_TTL_SECS: i64 = 300;
const SESSION_TTL_SECS: i64 = 7 * 24 * 60 * 60;
const AGY_CRITICAL_PCT: f64 = 15.0;

/// `message_submit` hook: append one interoceptive line to the submitted text.
///
/// The provider comes from `BRAINJUICE_HOOK_PROVIDER` or from SQLite session state,
/// which `brainjuice hook-turn` fills from the `turn_end` hook.
pub fn run() -> Result<()> {
    let payload = read_payload()?;
    let Some(text) = payload.get("text").and_then(Value::as_str) else {
        return Ok(());
    };
    if text.is_empty() {
        return Ok(());
    }

    let db = Db::open()?;
    let session_id = payload.get("session_id").and_then(Value::as_str);
    let Some(provider) = detect_provider(&db, session_id) else {
        return Ok(());
    };
    let Some(account) = account_for(&provider) else {
        return Ok(());
    };
    let Some(line) = budget_line(&db, account) else {
        return Ok(());
    };

    println!("{}", inject(text, &line));
    Ok(())
}

/// `turn_end` hook: record the provider Codewhale used for this session in SQLite.
pub fn record_turn() -> Result<()> {
    let payload = read_payload()?;

    let Some(session_id) = payload.get("session_id").and_then(Value::as_str) else {
        return Ok(());
    };
    let Some(provider) = payload.get("provider").and_then(Value::as_str) else {
        return Ok(());
    };
    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let workspace = payload
        .get("workspace")
        .and_then(Value::as_str)
        .map(str::to_string);
    let event = payload.get("event").and_then(Value::as_str);

    if event == Some("turn_end")
        && payload.get("model_backed").and_then(Value::as_bool) == Some(false)
    {
        return Ok(());
    }

    let db = Db::open()?;
    let _ = db.upsert_session(
        &SessionRecord {
            session_id: session_id.to_string(),
            harness: "codewhale".to_string(),
            provider: provider.to_string(),
            model,
            workspace,
            updated_at: now_secs(),
        },
        SESSION_TTL_SECS,
    );
    Ok(())
}

/// `PreInvocation` hook for `antigravity-cli` (`agy`). Fail-open: always prints valid JSON.
pub fn run_agy_pre() -> Result<()> {
    let payload = read_payload().unwrap_or(Value::Null);
    let out = match Db::open() {
        Ok(db) => build_agy_pre_response(&db, &payload).unwrap_or_else(|_| json!({})),
        Err(_) => json!({}),
    };
    println!("{}", serde_json::to_string(&out)?);
    Ok(())
}

/// `Stop` hook for `antigravity-cli` (`agy`). Fail-open: always prints `{}`.
pub fn run_agy_stop() -> Result<()> {
    let payload = read_payload().unwrap_or(Value::Null);
    if let Ok(db) = Db::open() {
        let _ = process_agy_stop(&db, &payload);
    }
    println!("{{}}");
    Ok(())
}

pub fn build_agy_pre_response(db: &Db, payload: &Value) -> Result<Value> {
    let now = now_secs();
    let conversation_id = payload
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let model_name = payload
        .get("modelName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let invocation_num = payload
        .get("invocationNum")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    if let Some(conv_id) = conversation_id {
        let workspace = payload
            .get("workspacePaths")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_str)
            .map(str::to_string);
        let _ = db.upsert_session(
            &SessionRecord {
                session_id: conv_id.to_string(),
                harness: "agy".to_string(),
                provider: "agy".to_string(),
                model: model_name.map(str::to_string),
                workspace,
                updated_at: now,
            },
            SESSION_TTL_SECS,
        );
    }

    let snap = agy::snapshot(db, model_name)?;
    let metabolic_state = metabolic::active_metabolic_state(
        db,
        "agy",
        Some(&snap),
        agy::default_weekly_cap_tokens(db),
        now,
    )?;
    let remaining = metabolic_state
        .as_ref()
        .map(|s| s.pct_remaining * 100.0)
        .unwrap_or_else(|| snap.binding_remaining_pct());

    // Debounce: only inject at start of turn or when energy drops into critical zone.
    if invocation_num > 0 && remaining > AGY_CRITICAL_PCT {
        return Ok(json!({}));
    }

    let class = model_name
        .map(agy::classify_model)
        .unwrap_or(agy::ModelClass::Pro);
    let fallbacks = agy::collect_fallbacks(db, class, now);
    let msg = match metabolic_state {
        Some(ref state) => metabolic::format_metabolic_tag(state, now, &fallbacks),
        None => telemetry::format_tag(&telemetry::format_line(&snap, &fallbacks)),
    };

    Ok(json!({
        "injectSteps": [{
            "systemMessage": {
                "systemMessage": msg
            }
        }],
        "terminationBehavior": ""
    }))
}

pub fn process_agy_stop(db: &Db, payload: &Value) -> Result<()> {
    let now = now_secs();
    let conversation_id = payload
        .get("conversationId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let model_name = payload
        .get("modelName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let termination_reason = payload
        .get("terminationReason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let error_text = payload.get("error").and_then(Value::as_str).unwrap_or("");
    let transcript_path = payload.get("transcriptPath").and_then(Value::as_str);

    let (input_tokens, output_tokens, thinking_tokens) = transcript_path
        .map(extract_tokens_from_transcript)
        .unwrap_or((None, None, None));

    let err_lower = error_text.to_ascii_lowercase();
    let error_kind = if termination_reason == "MAX_TOKEN_BUDGET_EXCEEDED" {
        Some("MAX_TOKEN_BUDGET_EXCEEDED".to_string())
    } else if err_lower.contains("resource_exhausted") {
        Some("RESOURCE_EXHAUSTED".to_string())
    } else if err_lower.contains("429") {
        Some("HTTP_429".to_string())
    } else if err_lower.contains("quota") || err_lower.contains("rate limit") {
        Some("RATE_LIMITED".to_string())
    } else if termination_reason == "ERROR" || !error_text.is_empty() {
        Some("STOP_ERROR".to_string())
    } else {
        None
    };

    let saturated = matches!(
        error_kind.as_deref(),
        Some("MAX_TOKEN_BUDGET_EXCEEDED" | "RESOURCE_EXHAUSTED" | "HTTP_429" | "RATE_LIMITED")
    );

    let status_code = if saturated {
        Some(429)
    } else if error_kind.is_some() {
        Some(500)
    } else {
        Some(200)
    };

    let class = model_name
        .as_deref()
        .map(agy::classify_model)
        .unwrap_or(agy::ModelClass::Pro);

    db.insert_provider_event(&ProviderEvent {
        ts: now,
        provider: "agy".to_string(),
        harness: "agy".to_string(),
        session_id: conversation_id,
        model: model_name,
        model_class: Some(class.as_str().to_string()),
        input_tokens,
        output_tokens,
        thinking_tokens,
        latency_ms: None,
        exit_code: None,
        status_code,
        saturated,
        fallback_detected: None,
        error_kind,
    })?;

    let observed_tokens =
        input_tokens.unwrap_or(0) + output_tokens.unwrap_or(0) + thinking_tokens.unwrap_or(0);
    let _ = db.add_anchor_drift("agy", observed_tokens, now);
    agy::calibrate_after_turn(db, class, observed_tokens, saturated, now)?;

    Ok(())
}

fn extract_tokens_from_transcript(path_str: &str) -> (Option<i64>, Option<i64>, Option<i64>) {
    let path = Path::new(path_str);
    let Ok(mut file) = std::fs::File::open(path) else {
        return (None, None, None);
    };
    let Ok(meta) = file.metadata() else {
        return (None, None, None);
    };
    let len = meta.len();
    let start = len.saturating_sub(65_536);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return (None, None, None);
    }
    let mut buf = String::new();
    if file.read_to_string(&mut buf).is_err() {
        return (None, None, None);
    }

    for line in buf.lines().rev() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed)
            && let Some(usage) = val.get("usage")
        {
            let inp = usage.get("input_tokens").and_then(Value::as_i64);
            let out = usage.get("output_tokens").and_then(Value::as_i64);
            let thk = usage.get("thinking_tokens").and_then(Value::as_i64);
            if inp.is_some() || out.is_some() || thk.is_some() {
                return (inp, out, thk);
            }
        }
    }

    (None, None, None)
}

fn read_payload() -> Result<Value> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("failed to read hook payload")?;
    Ok(serde_json::from_str(&input).unwrap_or(Value::Null))
}

fn inject(text: &str, line: &str) -> Value {
    json!({"text": format!("{text}\n\n{}", telemetry::format_tag(line))})
}

fn account_for(provider: &str) -> Option<&'static str> {
    match provider.to_ascii_lowercase().replace('-', "_").as_str() {
        "opencode" | "opencode_go" => Some("opencode"),
        "zenmux" => Some("zenmux"),
        _ => None,
    }
}

fn detect_provider(db: &Db, session_id: Option<&str>) -> Option<String> {
    if let Ok(provider) = std::env::var("BRAINJUICE_HOOK_PROVIDER")
        && !provider.trim().is_empty()
    {
        return Some(provider.trim().to_string());
    }

    let session_id = session_id?;
    db.get_session(session_id)
        .ok()
        .flatten()
        .map(|rec| rec.provider)
}

fn budget_line(db: &Db, account: &str) -> Option<String> {
    let now = now_secs();
    let snapshot = match db
        .latest_snapshot(account, CACHE_TTL_SECS, now)
        .ok()
        .flatten()
    {
        Some(cached) => cached,
        None => {
            let fresh = match account {
                "opencode" => opencode::snapshot().ok(),
                "zenmux" => zenmux::snapshot().ok(),
                _ => None,
            }?;
            let _ = db.record_snapshot(&fresh, now);
            fresh
        }
    };

    let fallbacks = db
        .latest_fallbacks(account, FALLBACK_TTL_SECS, now)
        .unwrap_or_default();
    Some(telemetry::format_line(&snapshot, &fallbacks))
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{ProviderSnapshot, QuotaWindow, SnapshotSource, WindowStatus};

    #[test]
    fn maps_provider_ids_to_accounts() {
        assert_eq!(account_for("opencode_go"), Some("opencode"));
        assert_eq!(account_for("opencode-go"), Some("opencode"));
        assert_eq!(account_for("OpenCode"), Some("opencode"));
        assert_eq!(account_for("zenmux"), Some("zenmux"));
        assert_eq!(account_for("openrouter"), None);
        assert_eq!(account_for("opencode_zen"), None);
    }

    #[test]
    fn reads_provider_from_sqlite_session() {
        let db = Db::open_in_memory().unwrap();
        db.upsert_session(
            &SessionRecord {
                session_id: "sess_abc".into(),
                harness: "codewhale".into(),
                provider: "zenmux".into(),
                model: Some("m".into()),
                workspace: None,
                updated_at: 100,
            },
            1000,
        )
        .unwrap();

        assert_eq!(
            detect_provider(&db, Some("sess_abc")),
            Some("zenmux".to_string())
        );
        assert_eq!(detect_provider(&db, Some("sess_other")), None);
    }

    #[test]
    fn appends_telemetry_line_to_text() {
        let value = inject(
            "fix the bug",
            "opencode:main energy=0% (5h:100%@11-23T23:43Z w:33%@11-30 m:0%RL@12-15)",
        );
        assert_eq!(
            value["text"],
            "fix the bug\n\n[brainjuice] opencode:main energy=0% (5h:100%@11-23T23:43Z w:33%@11-30 m:0%RL@12-15)"
        );
    }

    #[test]
    fn agy_pre_hook_debounces_by_invocation_and_critical_threshold() {
        let db = Db::open_in_memory().unwrap();
        let healthy = ProviderSnapshot {
            provider: "agy".into(),
            account: "google-one".into(),
            windows: vec![QuotaWindow {
                name: "g5h".into(),
                remaining_pct: 80.0,
                used_raw: None,
                max_raw: None,
                unit: None,
                status: WindowStatus::Ok,
                resets_at: None,
                compact_date_only: false,
            }],
            account_status: None,
            source: SnapshotSource::AgyUsage,
        };
        let now = now_secs();
        db.record_snapshot(&healthy, now).unwrap();

        let resp0 = build_agy_pre_response(
            &db,
            &json!({"conversationId": "c1", "modelName": "gemini-4-neon-high", "invocationNum": 0}),
        )
        .unwrap();
        let sys_msg = resp0["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(sys_msg.starts_with("[brainjuice] agy:google-one energy=80%"));

        let resp2 = build_agy_pre_response(
            &db,
            &json!({"conversationId": "c1", "modelName": "gemini-4-neon-high", "invocationNum": 2}),
        )
        .unwrap();
        assert_eq!(resp2, json!({}));

        // Below 15% critical threshold, even invocationNum > 0 injects warning.
        let critical = ProviderSnapshot {
            windows: vec![QuotaWindow {
                remaining_pct: 10.0,
                ..healthy.windows[0].clone()
            }],
            ..healthy
        };
        db.record_snapshot(&critical, now + 1).unwrap();
        let resp_crit = build_agy_pre_response(
            &db,
            &json!({"conversationId": "c1", "modelName": "gemini-4-neon-high", "invocationNum": 3}),
        )
        .unwrap();
        let crit_msg = resp_crit["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(crit_msg.contains("energy=10%"));
    }

    #[test]
    fn agy_stop_hook_records_saturation_and_calibrates() {
        let db = Db::open_in_memory().unwrap();
        process_agy_stop(
            &db,
            &json!({
                "conversationId": "c1",
                "modelName": "gemini-4-neon-high",
                "terminationReason": "ERROR",
                "error": "429 RESOURCE_EXHAUSTED"
            }),
        )
        .unwrap();

        let cal = db.get_calibration("agy", "pro", "5h").unwrap().unwrap();
        assert!(cal.last_saturation_ts.is_some());
        let events = db.query_provider_events_today().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].provider, "agy");
        assert_eq!(events[0].saturated_count, 1);
    }
}
