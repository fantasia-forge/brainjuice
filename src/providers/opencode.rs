use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::providers::{ProviderSnapshot, QuotaWindow, SnapshotSource, WindowStatus};
use crate::rotator::{Key, Keyring};
use crate::telemetry;
use crate::util::format_iso_utc;

const USAGE_URL: &str = "https://opencode.ai/inference/go/v1/usage";
const PROVIDER: &str = "opencode";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageResponse {
    pub usage: Meters,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meters {
    pub rolling: Meter,
    pub weekly: Meter,
    pub monthly: Meter,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meter {
    pub status: String,
    pub percent: f64,
    #[serde(rename = "resetsAt")]
    pub resets_at: String,
}

fn fetch_usage(api_key: &str) -> Result<UsageResponse> {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(15))
        .build();

    let response = agent
        .get(USAGE_URL)
        .set("Authorization", &format!("Bearer {api_key}"))
        .set(
            "User-Agent",
            concat!("brainjuice/", env!("CARGO_PKG_VERSION")),
        )
        .call();

    let body = match response {
        Ok(response) => response
            .into_string()
            .context("failed to read OpenCode usage response")?,
        Err(ureq::Error::Status(code, response)) => {
            let body = response.into_string().unwrap_or_default();
            bail!(
                "OpenCode Go usage endpoint returned HTTP {code}: {}",
                describe_error(&body)
            );
        }
        Err(ureq::Error::Transport(err)) => {
            bail!("OpenCode Go usage endpoint transport error: {err}")
        }
    };

    serde_json::from_str(&body).context("failed to parse OpenCode usage response")
}

fn describe_error(body: &str) -> String {
    #[derive(Deserialize)]
    struct ErrorEnvelope {
        error: Option<ErrorBody>,
    }

    #[derive(Deserialize)]
    struct ErrorBody {
        #[serde(rename = "type")]
        kind: Option<String>,
        message: Option<String>,
    }

    if let Ok(envelope) = serde_json::from_str::<ErrorEnvelope>(body)
        && let Some(error) = envelope.error
        && let Some(message) = error.message
    {
        return match error.kind {
            Some(kind) => format!("{kind}: {message}"),
            None => message,
        };
    }

    let mut out: String = body.chars().take(300).collect();
    if body.chars().count() > 300 {
        out.push('…');
    }
    out
}

fn render(key_name: &str, response: &UsageResponse) -> String {
    let mut lines = vec![format!("OpenCode Go  (key {key_name})")];
    for (label, meter) in [
        ("rolling 5h", &response.usage.rolling),
        ("weekly", &response.usage.weekly),
        ("monthly", &response.usage.monthly),
    ] {
        lines.push(format!(
            "  {label:<12} {:>3.0}%   {:<12} resets {}",
            meter.percent,
            meter.status,
            format_iso_utc(&meter.resets_at),
        ));
    }
    lines.join("\n")
}

fn lookup_key(keyring: &Keyring) -> Result<&Key> {
    keyring
        .active_key_for_provider(PROVIDER)
        .or_else(|| keyring.keys.iter().find(|key| key.provider == PROVIDER))
        .with_context(|| {
            format!(
                "no OpenCode Go key in keyring (provider '{PROVIDER}'). \
                 Add the Go personal API key as a keyring entry with provider = \"{PROVIDER}\"."
            )
        })
}

pub fn cmd(json: bool) -> Result<()> {
    let keyring = Keyring::load()?;
    let key = lookup_key(&keyring)?;

    let usage = fetch_usage(&key.api_key)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&usage)?);
    } else {
        println!("{}", render(&key.name, &usage));
    }

    Ok(())
}

pub fn status_lines() -> Result<String> {
    let keyring = Keyring::load()?;
    let key = lookup_key(&keyring)?;
    let usage = fetch_usage(&key.api_key)?;
    Ok(render_status(&keyring, &usage))
}

/// Structured read-only snapshot for the MCP server. Never includes API keys.
pub fn report_json() -> Result<serde_json::Value> {
    let keyring = Keyring::load()?;
    let api_key = lookup_key(&keyring)?.api_key.clone();
    let usage = fetch_usage(&api_key)?;
    let active = keyring.active.get(PROVIDER).copied();
    let keys: Vec<serde_json::Value> = keyring
        .keys
        .iter()
        .enumerate()
        .filter(|(_, key)| key.provider == PROVIDER)
        .map(|(index, key)| {
            serde_json::json!({
                "name": key.name,
                "active": Some(index) == active,
                "enabled": key.enabled,
            })
        })
        .collect();

    Ok(serde_json::json!({
        "provider": "opencode",
        "keys": keys,
        "usage": usage.usage,
    }))
}

fn render_status(keyring: &Keyring, response: &UsageResponse) -> String {
    let active = keyring.active.get(PROVIDER).copied();
    let keys: Vec<String> = keyring
        .keys
        .iter()
        .enumerate()
        .filter(|(_, key)| key.provider == PROVIDER)
        .map(|(index, key)| {
            if Some(index) == active {
                format!("{} (active)", key.name)
            } else {
                key.name.clone()
            }
        })
        .collect();

    let meters = [
        ("5h", &response.usage.rolling),
        ("week", &response.usage.weekly),
        ("month", &response.usage.monthly),
    ]
    .iter()
    .map(|(label, meter)| {
        format!(
            "{label} {:.0}% {} (resets {})",
            meter.percent,
            meter.status,
            format_iso_utc(&meter.resets_at),
        )
    })
    .collect::<Vec<_>>()
    .join(" · ");

    format!(
        "[OpenCode Go] keys: {}\n  {}",
        if keys.is_empty() {
            "none".to_string()
        } else {
            keys.join(", ")
        },
        meters,
    )
}

pub fn snapshot_from_response(key_name: &str, response: &UsageResponse) -> ProviderSnapshot {
    let to_window = |name: &str, meter: &Meter, compact_date_only: bool| QuotaWindow {
        name: name.to_string(),
        remaining_pct: (100.0 - meter.percent).clamp(0.0, 100.0),
        used_raw: Some(meter.percent),
        max_raw: Some(100.0),
        unit: Some("pct".to_string()),
        status: if meter.status == "ok" {
            WindowStatus::Ok
        } else {
            WindowStatus::RateLimited
        },
        resets_at: Some(meter.resets_at.clone()),
        compact_date_only,
    };

    ProviderSnapshot {
        provider: PROVIDER.to_string(),
        account: key_name.to_string(),
        windows: vec![
            to_window("5h", &response.usage.rolling, false),
            to_window("w", &response.usage.weekly, true),
            to_window("m", &response.usage.monthly, true),
        ],
        account_status: None,
        source: SnapshotSource::Api,
    }
}

pub fn snapshot() -> Result<ProviderSnapshot> {
    let keyring = Keyring::load()?;
    let key = lookup_key(&keyring)?;
    let usage = fetch_usage(&key.api_key)?;
    Ok(snapshot_from_response(&key.name, &usage))
}

/// Standardized interoceptive telemetry line suitable for per-turn context injection.
pub fn budget_line() -> Result<String> {
    let snap = snapshot()?;
    Ok(telemetry::format_line(&snap, &[]))
}

#[cfg(test)]
mod tests {
    use super::*;

    const USAGE_FIXTURE: &str = r#"{
        "usage": {
            "rolling": {"status": "ok", "percent": 0, "resetsAt": "2026-11-23T23:43:21.533Z"},
            "weekly": {"status": "ok", "percent": 67, "resetsAt": "2026-11-30T00:00:00.000Z"},
            "monthly": {"status": "rate-limited", "percent": 100, "resetsAt": "2026-12-15T18:03:10.000Z"}
        }
    }"#;

    #[test]
    fn parses_usage_payload() {
        let response: UsageResponse = serde_json::from_str(USAGE_FIXTURE).unwrap();
        assert_eq!(response.usage.rolling.percent, 0.0);
        assert_eq!(response.usage.weekly.status, "ok");
        assert_eq!(response.usage.monthly.status, "rate-limited");
        assert_eq!(response.usage.monthly.percent, 100.0);
    }

    #[test]
    fn renders_meters() {
        let response: UsageResponse = serde_json::from_str(USAGE_FIXTURE).unwrap();
        let out = render("main", &response);

        assert!(out.starts_with("OpenCode Go  (key main)"));
        assert!(out.contains("rolling 5h"));
        assert!(out.contains("0%"));
        assert!(out.contains("resets 2026-11-23 23:43 UTC"));
        assert!(out.contains("weekly"));
        assert!(out.contains("67%"));
        assert!(out.contains("monthly"));
        assert!(out.contains("100%"));
        assert!(out.contains("rate-limited"));
        assert!(out.contains("resets 2026-12-15 18:03 UTC"));
        assert!(!out.ends_with('\n'));
    }

    #[test]
    fn renders_standardized_telemetry_line() {
        let response: UsageResponse = serde_json::from_str(USAGE_FIXTURE).unwrap();
        let snap = snapshot_from_response("main", &response);
        assert_eq!(
            telemetry::format_line(&snap, &[]),
            "opencode:main energy=0% (5h:100%@11-23T23:43Z w:33%@11-30 m:0%RL@12-15)"
        );
    }

    #[test]
    fn renders_compact_status() {
        let mut active = std::collections::HashMap::new();
        active.insert(PROVIDER.to_string(), 0);
        let keyring = Keyring {
            active,
            keys: vec![Key {
                provider: PROVIDER.into(),
                name: "main".into(),
                api_key: "x".into(),
                enabled: true,
            }],
        };
        let response: UsageResponse = serde_json::from_str(USAGE_FIXTURE).unwrap();

        let out = render_status(&keyring, &response);

        assert!(out.starts_with("[OpenCode Go] keys: main (active)"));
        assert!(out.contains("5h 0% ok (resets 2026-11-23 23:43 UTC)"));
        assert!(out.contains("week 67% ok (resets 2026-11-30 00:00 UTC)"));
        assert!(out.contains("month 100% rate-limited (resets 2026-12-15 18:03 UTC)"));
    }

    #[test]
    fn describes_entitlement_errors() {
        let body = r#"{"type":"error","error":{"type":"EntitlementError","message":"OpenCode Go subscription required."}}"#;
        assert_eq!(
            describe_error(body),
            "EntitlementError: OpenCode Go subscription required."
        );
    }

    #[test]
    fn falls_back_to_raw_error_body() {
        assert_eq!(describe_error("plain text"), "plain text");
    }
}
