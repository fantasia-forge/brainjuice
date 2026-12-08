use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db::{CalibrationModel, Db, ProviderEvent};
use crate::metabolic::{self, MetabolicRegime};
use crate::providers::{ProviderSnapshot, QuotaWindow, SnapshotSource, WindowStatus};
use crate::telemetry::{self, FallbackInfo};

const PROVIDER: &str = "agy";
const ACCOUNT_NAME: &str = "google-one";
const USAGE_TIMEOUT: Duration = Duration::from_secs(10);
const CACHE_TTL_SECS: i64 = 60;
const FALLBACK_TTL_SECS: i64 = 300;
const FIVE_HOURS_SECS: i64 = 5 * 60 * 60;
const WEEKLY_SECS: i64 = 7 * 24 * 60 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelClass {
    Pro,
    Thinking,
    Flash,
    ThirdParty,
}

impl ModelClass {
    pub fn as_str(&self) -> &'static str {
        match self {
            ModelClass::Pro => "pro",
            ModelClass::Thinking => "thinking",
            ModelClass::Flash => "flash",
            ModelClass::ThirdParty => "third_party",
        }
    }

    pub fn is_third_party(&self) -> bool {
        matches!(self, ModelClass::ThirdParty)
    }

    pub fn default_5h_cap_tokens(&self) -> f64 {
        match self {
            ModelClass::Pro => 2_000_000.0,
            ModelClass::Thinking => 1_500_000.0,
            ModelClass::Flash => 6_000_000.0,
            ModelClass::ThirdParty => 1_500_000.0,
        }
    }

    pub fn default_weekly_cap_tokens(&self) -> f64 {
        self.default_5h_cap_tokens() * 10.0
    }
}

pub fn classify_model(model: &str) -> ModelClass {
    let m = model.to_ascii_lowercase();
    if m.contains("claude") || m.contains("opus") || m.contains("sonnet") || m.contains("gpt") {
        ModelClass::ThirdParty
    } else if m.contains("xhigh") || m.contains("thinking") {
        ModelClass::Thinking
    } else if m.contains("neon")
        || m.contains("argon")
        || m.contains("orchestrator")
        || m.contains("pro")
        || (m.contains("carbon") && m.contains("high"))
    {
        ModelClass::Pro
    } else if m.contains("hydrogen")
        || m.contains("carbon")
        || m.contains("flash")
        || m.contains("lite")
    {
        ModelClass::Flash
    } else {
        ModelClass::Pro
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ModelRecommendation {
    Keep(String),
    Downgrade {
        from: String,
        to: String,
        reason: String,
    },
    FallbackSuggested {
        provider: String,
        remaining_pct: f64,
        reason: String,
    },
}

pub fn recommend_model(
    requested: Option<&str>,
    remaining_pct: f64,
    fallback_threshold: f64,
    fallbacks: &[FallbackInfo],
) -> ModelRecommendation {
    let req = requested.unwrap_or("gemini-4-neon-high");
    let class = classify_model(req);

    if remaining_pct < fallback_threshold {
        if let Some(best) = fallbacks.first()
            && best.remaining_pct > remaining_pct
        {
            return ModelRecommendation::FallbackSuggested {
                provider: best.provider.clone(),
                remaining_pct: best.remaining_pct,
                reason: format!("agy remaining {remaining_pct:.0}% < {fallback_threshold:.0}%"),
            };
        }
        if req != "gemini-4-hydrogen-low" {
            return ModelRecommendation::Downgrade {
                from: req.to_string(),
                to: "gemini-4-hydrogen-low".to_string(),
                reason: format!("agy critical ({remaining_pct:.0}%) with no fallback"),
            };
        }
        return ModelRecommendation::Keep(req.to_string());
    }

    if remaining_pct <= 50.0 {
        let target = if remaining_pct < 25.0 {
            "gemini-4-hydrogen-medium"
        } else {
            "gemini-4-carbon-medium"
        };
        return match class {
            ModelClass::Pro | ModelClass::Thinking => ModelRecommendation::Downgrade {
                from: req.to_string(),
                to: target.to_string(),
                reason: format!("agy remaining {remaining_pct:.0}%"),
            },
            ModelClass::Flash | ModelClass::ThirdParty => {
                ModelRecommendation::Keep(req.to_string())
            }
        };
    }

    ModelRecommendation::Keep(req.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgyUsagePayload {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub command: Option<AgyCommand>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgyCommand {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub data: Option<AgyUsageData>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgyUsageData {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub groups: Vec<AgyQuotaGroup>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgyQuotaGroup {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub buckets: Vec<AgyQuotaBucket>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgyQuotaBucket {
    pub id: String,
    pub name: String,
    pub window: String,
    pub remaining_fraction: f64,
    #[serde(default)]
    pub reset_time: Option<String>,
}

pub fn agy_bin() -> String {
    std::env::var("BRAINJUICE_AGY_BIN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "agy".to_string())
}

pub fn fetch_usage() -> Result<AgyUsagePayload> {
    let bin = agy_bin();
    let mut child = Command::new(&bin)
        .args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to spawn '{bin} usage --json'"))?;

    let mut stdout_pipe = child.stdout.take().context("missing stdout pipe")?;
    let mut stderr_pipe = child.stderr.take().context("missing stderr pipe")?;

    let stdout_handle = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = stdout_pipe.read_to_string(&mut buf);
        buf
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = stderr_pipe.read_to_string(&mut buf);
        buf
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None => {
                if start.elapsed() >= USAGE_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!(
                        "'{bin} usage --json' timed out after {}s",
                        USAGE_TIMEOUT.as_secs()
                    );
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    };

    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();

    if !status.success() {
        bail!(
            "'{bin} usage --json' exited with {}: {}",
            status,
            stderr.trim()
        );
    }

    parse_usage_json(&stdout)
}

pub fn parse_usage_json(raw: &str) -> Result<AgyUsagePayload> {
    serde_json::from_str::<AgyUsagePayload>(raw.trim())
        .context("failed to parse agy usage --json output")
}

fn group_prefix(group_name: &str) -> &'static str {
    let lower = group_name.to_ascii_lowercase();
    if lower.contains("claude") || lower.contains("gpt") {
        "3p"
    } else if lower.contains("gemini") {
        "g"
    } else {
        "other"
    }
}

pub fn snapshot_from_payload(payload: &AgyUsagePayload) -> Result<ProviderSnapshot> {
    let groups = payload
        .command
        .as_ref()
        .and_then(|c| c.data.as_ref())
        .map(|d| d.groups.as_slice())
        .context("agy usage payload missing command.data.groups")?;

    let mut windows = Vec::new();
    for group in groups {
        let prefix = group_prefix(&group.name);
        for bucket in &group.buckets {
            let win_suffix = match bucket.window.as_str() {
                "weekly" => "w",
                other => other,
            };
            let name = format!("{prefix}{win_suffix}");
            let remaining_pct = (bucket.remaining_fraction * 100.0).clamp(0.0, 100.0);
            let status = if bucket.remaining_fraction <= 0.001 {
                WindowStatus::RateLimited
            } else {
                WindowStatus::Ok
            };
            let resets_at = bucket
                .reset_time
                .as_ref()
                .filter(|t| !t.is_empty() && !t.starts_with("1970-01-01"))
                .cloned();
            let compact_date_only = bucket.window == "weekly";

            windows.push(QuotaWindow {
                name,
                remaining_pct,
                used_raw: Some((1.0 - bucket.remaining_fraction).clamp(0.0, 1.0) * 100.0),
                max_raw: Some(100.0),
                unit: Some("pct".to_string()),
                status,
                resets_at,
                compact_date_only,
            });
        }
    }

    if windows.is_empty() {
        bail!("agy usage payload contained no quota buckets");
    }

    Ok(ProviderSnapshot {
        provider: PROVIDER.to_string(),
        account: ACCOUNT_NAME.to_string(),
        windows,
        account_status: None,
        source: SnapshotSource::AgyUsage,
    })
}

pub fn filter_snapshot_for_class(
    snapshot: &ProviderSnapshot,
    class: ModelClass,
) -> ProviderSnapshot {
    let wanted_prefix = if class.is_third_party() { "3p" } else { "g" };
    let filtered: Vec<QuotaWindow> = snapshot
        .windows
        .iter()
        .filter(|w| w.name.starts_with(wanted_prefix))
        .cloned()
        .collect();

    if filtered.is_empty() {
        snapshot.clone()
    } else {
        ProviderSnapshot {
            provider: snapshot.provider.clone(),
            account: snapshot.account.clone(),
            windows: filtered,
            account_status: snapshot.account_status.clone(),
            source: snapshot.source,
        }
    }
}

pub fn estimate_snapshot(db: &Db, model_class: ModelClass, now: i64) -> Result<ProviderSnapshot> {
    let mut windows = Vec::new();

    for (bucket_name, win_name, win_secs, default_cap) in [
        (
            if model_class.is_third_party() {
                "3p5h"
            } else {
                "g5h"
            },
            "5h",
            FIVE_HOURS_SECS,
            model_class.default_5h_cap_tokens(),
        ),
        (
            if model_class.is_third_party() {
                "3pw"
            } else {
                "gw"
            },
            "weekly",
            WEEKLY_SECS,
            model_class.default_weekly_cap_tokens(),
        ),
    ] {
        let cap = db
            .get_calibration(PROVIDER, model_class.as_str(), win_name)?
            .map(|c| c.estimated_cap_tokens)
            .unwrap_or(default_cap)
            .max(1.0);
        let (used_tokens, _) = db.sum_tokens_in_window(
            PROVIDER,
            Some(model_class.as_str()),
            now.saturating_sub(win_secs),
        )?;
        let remaining_pct = ((1.0 - (used_tokens as f64) / cap) * 100.0).clamp(0.0, 100.0);
        windows.push(QuotaWindow {
            name: bucket_name.to_string(),
            remaining_pct,
            used_raw: Some(used_tokens as f64),
            max_raw: Some(cap),
            unit: Some("tokens".to_string()),
            status: if remaining_pct <= 0.1 {
                WindowStatus::RateLimited
            } else {
                WindowStatus::Ok
            },
            resets_at: None,
            compact_date_only: win_name == "weekly",
        });
    }

    Ok(ProviderSnapshot {
        provider: PROVIDER.to_string(),
        account: ACCOUNT_NAME.to_string(),
        windows,
        account_status: None,
        source: SnapshotSource::Estimated,
    })
}

pub fn recalibrate_from_usage_delta(
    db: &Db,
    model_class: ModelClass,
    prev_snap: &ProviderSnapshot,
    new_snap: &ProviderSnapshot,
    prev_ts: i64,
    now: i64,
) -> Result<()> {
    let prefix = if model_class.is_third_party() {
        "3p"
    } else {
        "g"
    };

    for (bucket_suffix, win_name, win_secs, default_cap) in [
        (
            "5h",
            "5h",
            FIVE_HOURS_SECS,
            model_class.default_5h_cap_tokens(),
        ),
        (
            "w",
            "weekly",
            WEEKLY_SECS,
            model_class.default_weekly_cap_tokens(),
        ),
    ] {
        let bucket = format!("{prefix}{bucket_suffix}");
        let Some(prev_w) = prev_snap.windows.iter().find(|w| w.name == bucket) else {
            continue;
        };
        let Some(new_w) = new_snap.windows.iter().find(|w| w.name == bucket) else {
            continue;
        };

        let delta_pct = prev_w.remaining_pct - new_w.remaining_pct;
        if delta_pct < 0.5 {
            continue;
        }

        let (delta_tokens, _) =
            db.sum_tokens_in_window(PROVIDER, Some(model_class.as_str()), prev_ts)?;
        if delta_tokens <= 0 {
            continue;
        }

        let implied_cap =
            ((delta_tokens as f64) / (delta_pct / 100.0)).clamp(10_000.0, 500_000_000.0);
        let existing = db.get_calibration(PROVIDER, model_class.as_str(), win_name)?;
        let mut cal = existing.unwrap_or(CalibrationModel {
            provider: PROVIDER.to_string(),
            model_class: model_class.as_str().to_string(),
            window_name: win_name.to_string(),
            window_secs: win_secs,
            estimated_cap_tokens: default_cap,
            ewma_tokens_per_turn: 0.0,
            ewma_alpha: 0.3,
            last_saturation_ts: None,
            last_calibrated_at: now,
            samples: 0,
        });

        cal.estimated_cap_tokens = 0.3 * implied_cap + 0.7 * cal.estimated_cap_tokens;
        cal.last_calibrated_at = now;
        db.upsert_calibration(&cal)?;
    }

    Ok(())
}

pub fn calibrate_after_turn(
    db: &Db,
    model_class: ModelClass,
    observed_tokens: i64,
    saturated: bool,
    now: i64,
) -> Result<()> {
    for (win_name, win_secs, default_cap) in [
        ("5h", FIVE_HOURS_SECS, model_class.default_5h_cap_tokens()),
        (
            "weekly",
            WEEKLY_SECS,
            model_class.default_weekly_cap_tokens(),
        ),
    ] {
        let mut cal = db
            .get_calibration(PROVIDER, model_class.as_str(), win_name)?
            .unwrap_or(CalibrationModel {
                provider: PROVIDER.to_string(),
                model_class: model_class.as_str().to_string(),
                window_name: win_name.to_string(),
                window_secs: win_secs,
                estimated_cap_tokens: default_cap,
                ewma_tokens_per_turn: 0.0,
                ewma_alpha: 0.3,
                last_saturation_ts: None,
                last_calibrated_at: now,
                samples: 0,
            });

        if observed_tokens > 0 {
            let obs = observed_tokens as f64;
            cal.ewma_tokens_per_turn = if cal.samples == 0 || cal.ewma_tokens_per_turn <= 0.0 {
                obs
            } else {
                cal.ewma_alpha * obs + (1.0 - cal.ewma_alpha) * cal.ewma_tokens_per_turn
            };
            cal.samples += 1;
        }

        if saturated {
            let (window_tokens, _) = db.sum_tokens_in_window(
                PROVIDER,
                Some(model_class.as_str()),
                now.saturating_sub(win_secs),
            )?;
            if window_tokens > 0 {
                let floor = (window_tokens as f64)
                    .max(cal.ewma_tokens_per_turn)
                    .max(1_000.0);
                cal.estimated_cap_tokens = cal.estimated_cap_tokens.min(floor);
            }
            cal.last_saturation_ts = Some(now);
        }

        cal.last_calibrated_at = now;
        db.upsert_calibration(&cal)?;
    }

    Ok(())
}

/// Fetches a fresh snapshot (cache 60s -> live `agy usage --json` -> EWMA estimate fallback).
pub fn snapshot(db: &Db, model_hint: Option<&str>) -> Result<ProviderSnapshot> {
    let now = now_secs();
    let class = model_hint.map(classify_model).unwrap_or(ModelClass::Pro);

    if let Some(cached) = db.latest_snapshot(PROVIDER, CACHE_TTL_SECS, now)? {
        return Ok(filter_snapshot_for_class(&cached, class));
    }

    let previous_unbounded = db
        .latest_snapshot(PROVIDER, WEEKLY_SECS, now)
        .ok()
        .flatten();

    match fetch_usage().and_then(|p| snapshot_from_payload(&p)) {
        Ok(fresh) => {
            if let Some(prev) = previous_unbounded {
                let _ = recalibrate_from_usage_delta(
                    db,
                    class,
                    &prev,
                    &fresh,
                    now.saturating_sub(CACHE_TTL_SECS),
                    now,
                );
            }
            let _ = db.record_snapshot(&fresh, now);
            Ok(filter_snapshot_for_class(&fresh, class))
        }
        Err(_) => estimate_snapshot(db, class, now),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyRunAnalysis {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub thinking_tokens: Option<i64>,
    pub status_code: Option<u16>,
    pub reported_model: Option<String>,
    pub saturated: bool,
    pub fallback_detected: Option<String>,
    pub error_kind: Option<String>,
}

pub fn analyze_agy_output(
    requested_model: Option<&str>,
    exit_code: i32,
    stdout: &str,
    stderr: &str,
) -> AgyRunAnalysis {
    let mut input_tokens = None;
    let mut output_tokens = None;
    let mut thinking_tokens = None;
    let mut reported_model = None;
    let mut status_str: Option<String> = None;

    // Parse either single JSON object or NDJSON stream-json (scan from last line upward).
    for line in stdout.lines().rev() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            if let Some(usage) = val.get("usage") {
                input_tokens = usage
                    .get("input_tokens")
                    .and_then(Value::as_i64)
                    .or(input_tokens);
                output_tokens = usage
                    .get("output_tokens")
                    .and_then(Value::as_i64)
                    .or(output_tokens);
                thinking_tokens = usage
                    .get("thinking_tokens")
                    .and_then(Value::as_i64)
                    .or(thinking_tokens);
            }
            if reported_model.is_none() {
                reported_model = val
                    .get("model")
                    .or_else(|| val.get("model_name"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            if status_str.is_none() {
                status_str = val
                    .get("status")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            if input_tokens.is_some() || reported_model.is_some() {
                break;
            }
        }
    }

    let combined = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    let error_kind = if combined.contains("resource_exhausted") {
        Some("RESOURCE_EXHAUSTED".to_string())
    } else if combined.contains("max_token_budget_exceeded") {
        Some("MAX_TOKEN_BUDGET_EXCEEDED".to_string())
    } else if combined.contains("429") {
        Some("HTTP_429".to_string())
    } else if combined.contains("quota exceeded") || combined.contains("rate limit") {
        Some("RATE_LIMITED".to_string())
    } else if exit_code != 0 || status_str.as_deref() == Some("ERROR") {
        Some("CLI_ERROR".to_string())
    } else {
        None
    };

    let mut saturated = matches!(
        error_kind.as_deref(),
        Some("RESOURCE_EXHAUSTED" | "MAX_TOKEN_BUDGET_EXCEEDED" | "HTTP_429" | "RATE_LIMITED")
    );

    let fallback_detected = match (requested_model, &reported_model) {
        (Some(req), Some(rep)) if !req.eq_ignore_ascii_case(rep) => {
            saturated = true;
            Some(rep.clone())
        }
        _ => None,
    };

    let status_code = if matches!(
        error_kind.as_deref(),
        Some("RESOURCE_EXHAUSTED" | "HTTP_429" | "RATE_LIMITED")
    ) {
        Some(429)
    } else if exit_code == 0 {
        Some(200)
    } else {
        Some(500)
    };

    AgyRunAnalysis {
        input_tokens,
        output_tokens,
        thinking_tokens,
        status_code,
        reported_model,
        saturated,
        fallback_detected,
        error_kind,
    }
}

pub fn cmd_status(json: bool) -> Result<()> {
    let db = Db::open()?;
    let now = now_secs();
    let payload = fetch_usage()?;
    let snap = snapshot_from_payload(&payload)?;
    let _ = db.record_snapshot(&snap, now);

    if json {
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!("{}", render_status(&snap));
    }
    Ok(())
}

pub fn status_lines(db: &Db) -> Result<String> {
    let snap = snapshot(db, None)?;
    Ok(render_status(&snap))
}

pub fn report_json(db: &Db) -> Result<Value> {
    let now = now_secs();
    let snap = match fetch_usage() {
        Ok(payload) => {
            let s = snapshot_from_payload(&payload)?;
            let _ = db.record_snapshot(&s, now);
            s
        }
        Err(_) => snapshot(db, None)?,
    };

    let windows: Vec<Value> = snap
        .windows
        .iter()
        .map(|w| {
            serde_json::json!({
                "bucket": w.name,
                "remaining_pct": w.remaining_pct,
                "status": w.status.as_str(),
                "resets_at": w.resets_at,
            })
        })
        .collect();

    Ok(serde_json::json!({
        "provider": PROVIDER,
        "account": snap.account,
        "source": snap.source.as_str(),
        "binding_remaining_pct": snap.binding_remaining_pct(),
        "windows": windows,
    }))
}

fn render_status(snap: &ProviderSnapshot) -> String {
    let src = snap.source.as_str();
    let meters: Vec<String> = snap
        .windows
        .iter()
        .map(|w| {
            let reset = w
                .resets_at
                .as_deref()
                .map(|r| format!(" resets {}", crate::util::format_iso_utc(r)))
                .unwrap_or_default();
            format!(
                "{} {:.0}% {}{}",
                w.name,
                w.remaining_pct,
                w.status.as_str(),
                reset
            )
        })
        .collect();

    format!("[Google One / agy] source={src}\n  {}", meters.join(" · "))
}

pub fn default_weekly_cap_tokens(db: &Db) -> f64 {
    db.get_calibration(PROVIDER, ModelClass::Pro.as_str(), "weekly")
        .ok()
        .flatten()
        .map(|c| c.estimated_cap_tokens)
        .unwrap_or_else(|| ModelClass::Pro.default_weekly_cap_tokens())
}

pub fn other_group_fallback(db: &Db, class: ModelClass, now: i64) -> Option<FallbackInfo> {
    let snap = db
        .latest_snapshot(PROVIDER, CACHE_TTL_SECS, now)
        .ok()
        .flatten()?;
    let (prefix, label) = if class.is_third_party() {
        ("g", "gemini")
    } else {
        ("3p", "claude-3p")
    };

    let group_windows: Vec<&QuotaWindow> = snap
        .windows
        .iter()
        .filter(|w| w.name.starts_with(prefix))
        .collect();
    if group_windows.is_empty() {
        return None;
    }

    if group_windows
        .iter()
        .any(|w| w.status == WindowStatus::RateLimited)
    {
        return None;
    }

    let min_pct = group_windows
        .iter()
        .map(|w| w.remaining_pct)
        .fold(f64::INFINITY, f64::min)
        .clamp(0.0, 100.0);
    if min_pct <= 0.0 {
        return None;
    }

    Some(FallbackInfo {
        provider: label.to_string(),
        remaining_pct: min_pct,
    })
}

pub fn collect_fallbacks(db: &Db, class: ModelClass, now: i64) -> Vec<FallbackInfo> {
    let mut fallbacks = db
        .latest_fallbacks(PROVIDER, FALLBACK_TTL_SECS, now)
        .unwrap_or_default();
    if let Some(internal) = other_group_fallback(db, class, now) {
        fallbacks.push(internal);
    }
    fallbacks.sort_by(|a, b| {
        b.remaining_pct
            .partial_cmp(&a.remaining_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.provider.cmp(&b.provider))
    });
    fallbacks
}

pub fn cmd_wrapper(args: &[String]) -> Result<i32> {
    let mut auto_model = false;
    let mut force = false;
    let mut fallback_threshold = 10.0f64;
    let mut forwarded: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                forwarded.extend_from_slice(&args[i + 1..]);
                break;
            }
            "--auto-model" => auto_model = true,
            "--force" => force = true,
            "--fallback-threshold" => {
                i += 1;
                if i >= args.len() {
                    bail!("--fallback-threshold requires a percentage value");
                }
                fallback_threshold = args[i]
                    .parse::<f64>()
                    .with_context(|| format!("invalid --fallback-threshold '{}'", args[i]))?;
            }
            _ => forwarded.push(args[i].clone()),
        }
        i += 1;
    }

    let db = Db::open()?;
    let now = now_secs();
    let requested_model = extract_model_flag(&forwarded);
    let effective_req = requested_model.as_deref().unwrap_or("gemini-4-neon-high");
    let req_class = classify_model(effective_req);
    let snap = snapshot(&db, requested_model.as_deref())?;
    let fallbacks = collect_fallbacks(&db, req_class, now);

    let metabolic_state = metabolic::active_metabolic_state(
        &db,
        PROVIDER,
        Some(&snap),
        default_weekly_cap_tokens(&db),
        now,
    )?;

    if let Some(ref state) = metabolic_state {
        eprintln!(
            "{}",
            metabolic::format_metabolic_tag(state, now, &fallbacks)
        );
    } else {
        let line = telemetry::format_line(&snap, &fallbacks);
        eprintln!("{}", telemetry::format_tag(&line));
    }

    let mut effective_model = requested_model.clone();

    if let Some(ref state) = metabolic_state {
        match state.regime {
            MetabolicRegime::Survival => {
                if let Some(best) = fallbacks.first()
                    && best.remaining_pct > state.pct_remaining * 100.0
                {
                    eprintln!(
                        "[brainjuice] warning: consider fallback {}: {:.0}% (SURVIE)",
                        best.provider, best.remaining_pct
                    );
                }

                if matches!(req_class, ModelClass::Pro | ModelClass::Thinking) {
                    if auto_model {
                        let target = "gemini-4-hydrogen-low";
                        set_model_flag(&mut forwarded, target);
                        set_effort_flag(&mut forwarded, "low");
                        effective_model = Some(target.to_string());
                        eprintln!(
                            "[brainjuice] auto-model: {effective_req} -> {target} (effort=low, SURVIE)"
                        );
                    } else if force {
                        eprintln!(
                            "[brainjuice] warning: SURVIE override (--force) for {effective_req}"
                        );
                    } else {
                        bail!(
                            "refusing heavy model '{}' in SURVIE state ({:.0}% left); use --auto-model to downgrade or --force to override",
                            effective_req,
                            state.pct_remaining * 100.0
                        );
                    }
                } else if auto_model && req_class == ModelClass::Flash {
                    set_effort_flag(&mut forwarded, "low");
                }
            }
            MetabolicRegime::Econome => {
                if matches!(req_class, ModelClass::Pro | ModelClass::Thinking) {
                    let target = if state.pct_remaining < 0.25 {
                        "gemini-4-hydrogen-medium"
                    } else {
                        "gemini-4-carbon-medium"
                    };
                    if auto_model {
                        set_model_flag(&mut forwarded, target);
                        set_effort_flag(&mut forwarded, "medium");
                        effective_model = Some(target.to_string());
                        eprintln!(
                            "[brainjuice] auto-model: {effective_req} -> {target} (effort=medium, ECONOME)"
                        );
                    } else {
                        eprintln!("[brainjuice] recommend: {effective_req} -> {target} (ECONOME)");
                    }
                }
            }
            MetabolicRegime::Abundance => {}
        }
    } else {
        let recommendation = recommend_model(
            requested_model.as_deref(),
            snap.binding_remaining_pct(),
            fallback_threshold,
            &fallbacks,
        );

        match &recommendation {
            ModelRecommendation::Keep(_) => {}
            ModelRecommendation::Downgrade { from, to, reason } => {
                if auto_model {
                    set_model_flag(&mut forwarded, to);
                    effective_model = Some(to.clone());
                    eprintln!("[brainjuice] auto-model: {from} -> {to} ({reason})");
                } else {
                    eprintln!("[brainjuice] recommend: {from} -> {to} ({reason})");
                }
            }
            ModelRecommendation::FallbackSuggested {
                provider,
                remaining_pct,
                reason,
            } => {
                eprintln!(
                    "[brainjuice] warning: consider fallback {provider}:{remaining_pct:.0}% ({reason})"
                );
            }
        }
    }

    let capture_output = has_non_interactive_flag(&forwarded);
    let bin = agy_bin();
    let start = Instant::now();

    let (exit_code, stdout_str, stderr_str) = if capture_output {
        let output = Command::new(&bin)
            .args(&forwarded)
            .output()
            .with_context(|| format!("failed to execute '{bin}'"))?;
        let out = String::from_utf8_lossy(&output.stdout).to_string();
        let err = String::from_utf8_lossy(&output.stderr).to_string();
        if !out.is_empty() {
            print!("{out}");
        }
        if !err.is_empty() {
            eprint!("{err}");
        }
        (output.status.code().unwrap_or(1), out, err)
    } else {
        let status = Command::new(&bin)
            .args(&forwarded)
            .status()
            .with_context(|| format!("failed to execute '{bin}'"))?;
        (status.code().unwrap_or(1), String::new(), String::new())
    };

    let latency_ms = start.elapsed().as_millis() as i64;
    let analysis = analyze_agy_output(
        effective_model.as_deref(),
        exit_code,
        &stdout_str,
        &stderr_str,
    );
    let final_model = analysis.reported_model.clone().or(effective_model);
    let model_class = final_model
        .as_deref()
        .map(classify_model)
        .unwrap_or(ModelClass::Pro);

    let event = ProviderEvent {
        ts: now_secs(),
        provider: PROVIDER.to_string(),
        harness: "agy-wrapper".to_string(),
        session_id: None,
        model: final_model,
        model_class: Some(model_class.as_str().to_string()),
        input_tokens: analysis.input_tokens,
        output_tokens: analysis.output_tokens,
        thinking_tokens: analysis.thinking_tokens,
        latency_ms: Some(latency_ms),
        exit_code: Some(exit_code),
        status_code: analysis.status_code,
        saturated: analysis.saturated,
        fallback_detected: analysis.fallback_detected,
        error_kind: analysis.error_kind,
    };
    let _ = db.insert_provider_event(&event);

    let observed_tokens = analysis.input_tokens.unwrap_or(0)
        + analysis.output_tokens.unwrap_or(0)
        + analysis.thinking_tokens.unwrap_or(0);
    let _ = db.add_anchor_drift(PROVIDER, observed_tokens, now_secs());
    let _ = calibrate_after_turn(
        &db,
        model_class,
        observed_tokens,
        analysis.saturated,
        now_secs(),
    );

    Ok(exit_code)
}

fn has_non_interactive_flag(args: &[String]) -> bool {
    args.iter().any(|a| {
        matches!(
            a.as_str(),
            "-p" | "--print" | "--prompt" | "--output-format" | "--json"
        ) || a.starts_with("--output-format=")
    })
}

fn extract_model_flag(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--model" {
            return args.get(i + 1).cloned();
        }
        if let Some(val) = args[i].strip_prefix("--model=") {
            return Some(val.to_string());
        }
        i += 1;
    }
    None
}

fn set_model_flag(args: &mut Vec<String>, new_model: &str) {
    set_flag_value(args, "--model", new_model);
}

fn set_effort_flag(args: &mut Vec<String>, effort: &str) {
    set_flag_value(args, "--effort", effort);
}

fn set_flag_value(args: &mut Vec<String>, flag: &str, value: &str) {
    let prefix = format!("{flag}=");
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            if i + 1 < args.len() {
                args[i + 1] = value.to_string();
                return;
            }
        } else if args[i].starts_with(&prefix) {
            args[i] = format!("{prefix}{value}");
            return;
        }
        i += 1;
    }
    args.push(flag.to_string());
    args.push(value.to_string());
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AGY_USAGE_FIXTURE: &str = r#"{
        "conversation_id": "",
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {
                "groups": [
                    {
                        "name": "Gemini Models",
                        "buckets": [
                            {"id": "gemini-weekly", "name": "Weekly Limit Remaining", "window": "weekly", "remaining_fraction": 0.4936975, "reset_time": "2026-12-14T13:47:19Z"},
                            {"id": "gemini-5h", "name": "Five Hour Limit Remaining", "window": "5h", "remaining_fraction": 0.993298, "reset_time": "2026-12-08T23:37:55Z"}
                        ]
                    },
                    {
                        "name": "Claude and GPT models",
                        "buckets": [
                            {"id": "3p-weekly", "name": "Weekly Limit Remaining", "window": "weekly", "remaining_fraction": 1.0, "reset_time": "1970-01-01T00:00:00Z"},
                            {"id": "3p-5h", "name": "Five Hour Limit Remaining", "window": "5h", "remaining_fraction": 0.0, "reset_time": "1970-01-01T00:00:00Z"}
                        ]
                    }
                ]
            }
        }
    }"#;

    #[test]
    fn parses_real_agy_usage_fixture_and_suppresses_epoch_reset() {
        let payload = parse_usage_json(AGY_USAGE_FIXTURE).unwrap();
        let snap = snapshot_from_payload(&payload).unwrap();
        assert_eq!(snap.provider, "agy");
        assert_eq!(snap.source, SnapshotSource::AgyUsage);
        assert_eq!(snap.windows.len(), 4);

        assert_eq!(snap.windows[0].name, "gw");
        assert!((snap.windows[0].remaining_pct - 49.36975).abs() < 0.01);
        assert_eq!(
            snap.windows[0].resets_at.as_deref(),
            Some("2026-12-14T13:47:19Z")
        );
        assert!(snap.windows[0].compact_date_only);

        assert_eq!(snap.windows[1].name, "g5h");
        assert!((snap.windows[1].remaining_pct - 99.3298).abs() < 0.01);
        assert!(!snap.windows[1].compact_date_only);

        assert_eq!(snap.windows[2].name, "3pw");
        assert!(snap.windows[2].resets_at.is_none());

        assert_eq!(snap.windows[3].name, "3p5h");
        assert_eq!(snap.windows[3].status, WindowStatus::RateLimited);
        assert!(snap.windows[3].resets_at.is_none());

        let gem_only = filter_snapshot_for_class(&snap, ModelClass::Pro);
        assert_eq!(gem_only.windows.len(), 2);
        assert!((gem_only.binding_remaining_pct() - 49.36975).abs() < 0.01);
    }

    #[test]
    fn classifies_agy_models() {
        for slug in [
            "gemini-4-neon-low",
            "gemini-4-neon-medium",
            "gemini-4-neon-high",
            "gemini-4-carbon-high",
            "gemini-pro-orchestrator-neon",
            "gemini-pro-orchestrator-argon",
        ] {
            assert_eq!(classify_model(slug), ModelClass::Pro, "slug={slug}");
        }

        for slug in ["gemini-4-neon-xhigh", "gemini-4-hydrogen-xhigh"] {
            assert_eq!(classify_model(slug), ModelClass::Thinking, "slug={slug}");
        }

        for slug in [
            "gemini-4-carbon-low",
            "gemini-4-carbon-medium",
            "gemini-4-hydrogen-low",
            "gemini-4-hydrogen-medium",
            "gemini-4-hydrogen-high",
        ] {
            assert_eq!(classify_model(slug), ModelClass::Flash, "slug={slug}");
        }

        for slug in [
            "claude-opus-5-5-low",
            "claude-opus-5-5-medium",
            "claude-opus-5-5-high",
            "claude-sonnet-5-5-low",
            "claude-sonnet-5-5-medium",
            "claude-sonnet-5-5-high",
        ] {
            assert_eq!(classify_model(slug), ModelClass::ThirdParty, "slug={slug}");
        }
    }

    #[test]
    fn detects_internal_3p_and_gemini_group_fallbacks() {
        let db = Db::open_in_memory().unwrap();
        let now = 2_000_000;
        let payload = parse_usage_json(AGY_USAGE_FIXTURE).unwrap();
        let mut snap = snapshot_from_payload(&payload).unwrap();
        // Make 3p5h healthy so both 3p windows have 100%.
        snap.windows[3].remaining_pct = 100.0;
        snap.windows[3].status = WindowStatus::Ok;
        db.record_snapshot(&snap, now).unwrap();

        let fb_for_gemini = other_group_fallback(&db, ModelClass::Pro, now).unwrap();
        assert_eq!(fb_for_gemini.provider, "claude-3p");
        assert_eq!(fb_for_gemini.remaining_pct, 100.0);

        let fb_for_3p = other_group_fallback(&db, ModelClass::ThirdParty, now).unwrap();
        assert_eq!(fb_for_3p.provider, "gemini");
        assert!((fb_for_3p.remaining_pct - 49.36975).abs() < 0.01);

        // When 3p is rate-limited, no 3p fallback is returned.
        snap.windows[3].remaining_pct = 0.0;
        snap.windows[3].status = WindowStatus::RateLimited;
        db.record_snapshot(&snap, now + 10).unwrap();
        assert!(other_group_fallback(&db, ModelClass::Pro, now + 10).is_none());
    }

    #[test]
    fn sets_effort_flag_cleanly() {
        let mut args = vec!["-p".into(), "hi".into()];
        set_effort_flag(&mut args, "medium");
        assert_eq!(args, vec!["-p", "hi", "--effort", "medium"]);

        set_effort_flag(&mut args, "low");
        assert_eq!(args, vec!["-p", "hi", "--effort", "low"]);

        let mut eq_args = vec!["--effort=high".into(), "-p".into(), "hi".into()];
        set_effort_flag(&mut eq_args, "low");
        assert_eq!(eq_args, vec!["--effort=low", "-p", "hi"]);
    }

    #[test]
    fn recommends_downgrade_and_fallback_by_energy_level() {
        let fallbacks = vec![FallbackInfo {
            provider: "opencode".into(),
            remaining_pct: 75.0,
        }];

        assert_eq!(
            recommend_model(Some("gemini-4-neon-high"), 80.0, 10.0, &fallbacks),
            ModelRecommendation::Keep("gemini-4-neon-high".into())
        );

        assert_eq!(
            recommend_model(Some("gemini-4-neon-high"), 35.0, 10.0, &fallbacks),
            ModelRecommendation::Downgrade {
                from: "gemini-4-neon-high".into(),
                to: "gemini-4-carbon-medium".into(),
                reason: "agy remaining 35%".into(),
            }
        );

        assert_eq!(
            recommend_model(Some("gemini-4-neon-xhigh"), 20.0, 10.0, &fallbacks),
            ModelRecommendation::Downgrade {
                from: "gemini-4-neon-xhigh".into(),
                to: "gemini-4-hydrogen-medium".into(),
                reason: "agy remaining 20%".into(),
            }
        );

        assert_eq!(
            recommend_model(Some("gemini-4-neon-high"), 5.0, 10.0, &fallbacks),
            ModelRecommendation::FallbackSuggested {
                provider: "opencode".into(),
                remaining_pct: 75.0,
                reason: "agy remaining 5% < 10%".into(),
            }
        );

        assert_eq!(
            recommend_model(Some("gemini-4-neon-high"), 5.0, 10.0, &[]),
            ModelRecommendation::Downgrade {
                from: "gemini-4-neon-high".into(),
                to: "gemini-4-hydrogen-low".into(),
                reason: "agy critical (5%) with no fallback".into(),
            }
        );
    }

    #[test]
    fn calibrates_ewma_delta_and_saturation_cap_and_estimates_offline() {
        let db = Db::open_in_memory().unwrap();

        // Record two turns and verify EWMA convergence.
        calibrate_after_turn(&db, ModelClass::Pro, 10_000, false, 1000).unwrap();
        let cal1 = db.get_calibration("agy", "pro", "5h").unwrap().unwrap();
        assert_eq!(cal1.ewma_tokens_per_turn, 10_000.0);
        assert_eq!(cal1.samples, 1);

        calibrate_after_turn(&db, ModelClass::Pro, 20_000, false, 1060).unwrap();
        let cal2 = db.get_calibration("agy", "pro", "5h").unwrap().unwrap();
        // 0.3 * 20000 + 0.7 * 10000 = 13000
        assert!((cal2.ewma_tokens_per_turn - 13_000.0).abs() < 0.01);
        assert_eq!(cal2.samples, 2);

        // Log events totaling 50_000 tokens in window and test delta recalibration (5% drop => implied 1_000_000 cap).
        db.insert_provider_event(&ProviderEvent {
            ts: 1100,
            provider: "agy".into(),
            harness: "agy".into(),
            session_id: None,
            model: Some("gemini-4-neon-high".into()),
            model_class: Some("pro".into()),
            input_tokens: Some(40_000),
            output_tokens: Some(10_000),
            thinking_tokens: None,
            latency_ms: Some(100),
            exit_code: Some(0),
            status_code: Some(200),
            saturated: false,
            fallback_detected: None,
            error_kind: None,
        })
        .unwrap();

        let prev_snap = ProviderSnapshot {
            provider: "agy".into(),
            account: "google-one".into(),
            windows: vec![QuotaWindow {
                name: "g5h".into(),
                remaining_pct: 90.0,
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
        let new_snap = ProviderSnapshot {
            windows: vec![QuotaWindow {
                remaining_pct: 85.0,
                ..prev_snap.windows[0].clone()
            }],
            ..prev_snap.clone()
        };

        recalibrate_from_usage_delta(&db, ModelClass::Pro, &prev_snap, &new_snap, 1050, 1150)
            .unwrap();
        let cal3 = db.get_calibration("agy", "pro", "5h").unwrap().unwrap();
        // 0.3 * 1_000_000 + 0.7 * 2_000_000 = 1_700_000
        assert!((cal3.estimated_cap_tokens - 1_700_000.0).abs() < 1.0);

        // Offline estimation uses the calibrated cap and ~ prefix in telemetry.
        let est = estimate_snapshot(&db, ModelClass::Pro, 1200).unwrap();
        assert_eq!(est.source, SnapshotSource::Estimated);
        // 50_000 / 1_700_000 => ~97.06% remaining
        assert!(est.windows[0].remaining_pct > 96.0 && est.windows[0].remaining_pct < 98.0);
        let formatted = telemetry::format_line(&est, &[]);
        assert!(formatted.starts_with("agy:google-one energy=~"));

        // Saturation pulls cap down toward observed window consumption (50_000).
        calibrate_after_turn(&db, ModelClass::Pro, 5_000, true, 1250).unwrap();
        let cal4 = db.get_calibration("agy", "pro", "5h").unwrap().unwrap();
        assert_eq!(cal4.estimated_cap_tokens, 50_000.0);
        assert_eq!(cal4.last_saturation_ts, Some(1250));
    }

    #[test]
    fn detects_saturation_and_silent_model_downgrade() {
        let out = r#"{"status":"SUCCESS","model":"gemini-4-hydrogen-low","usage":{"input_tokens":120,"output_tokens":30,"thinking_tokens":0}}"#;
        let analysis = analyze_agy_output(Some("gemini-4-neon-high"), 0, out, "");
        assert_eq!(analysis.input_tokens, Some(120));
        assert_eq!(analysis.output_tokens, Some(30));
        assert!(analysis.saturated);
        assert_eq!(
            analysis.fallback_detected.as_deref(),
            Some("gemini-4-hydrogen-low")
        );

        let err_analysis = analyze_agy_output(
            Some("gemini-4-neon-high"),
            1,
            "",
            "Error 429 RESOURCE_EXHAUSTED",
        );
        assert!(err_analysis.saturated);
        assert_eq!(err_analysis.status_code, Some(429));
        assert_eq!(
            err_analysis.error_kind.as_deref(),
            Some("RESOURCE_EXHAUSTED")
        );
    }
}
