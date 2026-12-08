use std::collections::HashSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::providers::{ProviderSnapshot, QuotaWindow, SnapshotSource, WindowStatus};
use crate::rotator::{Key, Keyring};
use crate::telemetry;
use crate::util::format_iso_utc;

const API_BASE: &str = "https://zenmux.ai/api/v1/management";
const MONITOR_PROVIDER: &str = "zenmux-monitor";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowRate {
    pub currency: String,
    pub base_usd_per_flow: f64,
    pub effective_usd_per_flow: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Balance {
    pub currency: String,
    pub total_credits: f64,
    pub top_up_credits: f64,
    pub bonus_credits: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub tier: String,
    pub amount_usd: f64,
    pub interval: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaWindowRaw {
    pub usage_percentage: f64,
    #[serde(default)]
    pub resets_at: Option<String>,
    #[serde(default)]
    pub remaining_resets: Option<u32>,
    pub max_flows: f64,
    pub used_flows: f64,
    pub remaining_flows: f64,
    pub used_value_usd: f64,
    pub max_value_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaMonth {
    pub max_flows: f64,
    pub max_value_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Subscription {
    pub plan: Plan,
    pub currency: String,
    pub base_usd_per_flow: f64,
    pub effective_usd_per_flow: f64,
    pub account_status: String,
    pub quota_5_hour: QuotaWindowRaw,
    pub quota_7_day: QuotaWindowRaw,
    pub quota_monthly: QuotaMonth,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageSummary {
    pub tokens: f64,
    pub requests: f64,
    pub starting_at: String,
    pub ending_at: String,
}

#[derive(Debug, Deserialize)]
struct UsageResponse {
    #[serde(default, rename = "tokensByModel")]
    tokens_by_model: Vec<UsagePoint>,
}

#[derive(Debug, Deserialize)]
struct UsagePoint {
    #[serde(rename = "bizTime")]
    biz_time: String,
    #[serde(default)]
    tokens: Option<String>,
    #[serde(default, rename = "requestCounts")]
    request_counts: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MonthEstimate {
    pub used_flows: f64,
    pub max_flows: f64,
    pub cost_usd: f64,
    pub cycle_start: String,
}

#[derive(Debug, Deserialize)]
struct CostData {
    #[serde(default)]
    analysis: CostAnalysis,
}

#[derive(Debug, Default, Deserialize)]
struct CostAnalysis {
    #[serde(default, rename = "costByModel")]
    cost_by_model: Vec<CostPoint>,
}

#[derive(Debug, Deserialize)]
struct CostPoint {
    #[serde(rename = "bizTime")]
    biz_time: String,
    #[serde(default, rename = "billAmount")]
    bill_amount: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Envelope<T> {
    #[serde(default)]
    success: bool,
    data: Option<T>,
}

fn get<T: for<'de> Deserialize<'de>>(endpoint: &str, api_key: &str) -> Result<T> {
    let url = format!("{API_BASE}/{endpoint}");
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(15))
        .build();

    let response = agent
        .get(&url)
        .set("Authorization", &format!("Bearer {api_key}"))
        .call();

    let body = match response {
        Ok(response) => response
            .into_string()
            .with_context(|| format!("failed to read ZenMux response from '{endpoint}'"))?,
        Err(ureq::Error::Status(code, response)) => {
            let body = response.into_string().unwrap_or_default();
            bail!(
                "ZenMux API '{endpoint}' returned HTTP {code}: {}",
                truncate(&body, 300)
            );
        }
        Err(ureq::Error::Transport(err)) => {
            bail!("ZenMux API '{endpoint}' transport error: {err}")
        }
    };

    let envelope: Envelope<T> = serde_json::from_str(&body)
        .with_context(|| format!("failed to parse ZenMux response from '{endpoint}'"))?;
    if !envelope.success {
        bail!(
            "ZenMux API '{endpoint}' reported failure: {}",
            truncate(&body, 300)
        );
    }
    envelope
        .data
        .with_context(|| format!("ZenMux API '{endpoint}' response has no data"))
}

fn truncate(value: &str, max: usize) -> String {
    let mut out: String = value.chars().take(max).collect();
    if value.chars().count() > max {
        out.push('…');
    }
    out
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn utc_today_days() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    (secs / 86_400) as i64
}

fn biz_time(y: i64, m: u32, d: u32) -> String {
    format!("{y:04}{m:02}{d:02}")
}

fn parse_iso_date(timestamp: &str) -> Option<(i64, u32, u32)> {
    let date = timestamp.split('T').next()?;
    let mut parts = date.split('-');
    let y = parts.next()?.parse().ok()?;
    let m = parts.next()?.parse().ok()?;
    let d = parts.next()?.parse().ok()?;
    Some((y, m, d))
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 30,
    }
}

fn previous_month(year: i64, month: u32, day: u32) -> (i64, u32, u32) {
    let (prev_y, prev_m) = if month == 1 {
        (year - 1, 12)
    } else {
        (year, month - 1)
    };
    (prev_y, prev_m, day.min(days_in_month(prev_y, prev_m)))
}

fn month_range(start: (i64, u32), end: (i64, u32)) -> Vec<(i64, u32)> {
    let mut months = Vec::new();
    let (mut year, mut month) = start;
    while (year, month) <= end && months.len() < 6 {
        months.push((year, month));
        if month == 12 {
            year += 1;
            month = 1;
        } else {
            month += 1;
        }
    }
    months
}

fn sum_cycle_cost(points: &[CostPoint], start_biz: &str) -> f64 {
    points
        .iter()
        .filter(|point| point.biz_time.as_str() >= start_biz)
        .filter_map(|point| point.bill_amount.as_deref())
        .filter_map(|amount| amount.parse::<f64>().ok())
        .sum()
}

fn fetch_month_estimate(
    api_key: &str,
    subscription: &Subscription,
    today: i64,
) -> Result<MonthEstimate> {
    if subscription.plan.interval != "month" {
        bail!(
            "unsupported ZenMux plan interval '{}'",
            subscription.plan.interval
        );
    }

    let (expires_y, expires_m, expires_d) = parse_iso_date(&subscription.plan.expires_at)
        .context("cannot parse ZenMux plan expiry date")?;
    let (start_y, start_m, start_d) = previous_month(expires_y, expires_m, expires_d);
    let cycle_start_biz = biz_time(start_y, start_m, start_d);

    let (today_y, today_m, _) = civil_from_days(today);
    let mut cost = 0.0;
    for (year, month) in month_range((start_y, start_m), (today_y, today_m)) {
        let endpoint = format!(
            "cost?type=cost&query_dimension=BIZ_MTH&query_time={year:04}{month:02}&bill_types=subscription"
        );
        let data: CostData = get(&endpoint, api_key)?;
        cost += sum_cycle_cost(&data.analysis.cost_by_model, &cycle_start_biz);
    }

    let rate = if subscription.base_usd_per_flow > 0.0 {
        subscription.base_usd_per_flow
    } else {
        subscription.effective_usd_per_flow
    };

    Ok(MonthEstimate {
        used_flows: if rate > 0.0 { cost / rate } else { 0.0 },
        max_flows: subscription.quota_monthly.max_flows,
        cost_usd: cost,
        cycle_start: format!("{start_y:04}-{start_m:02}-{start_d:02}"),
    })
}

fn summarize_usage(points: &[UsagePoint], days: &HashSet<String>) -> (f64, f64) {
    let mut tokens = 0.0;
    let mut requests = 0.0;
    for point in points {
        if !days.contains(&point.biz_time) {
            continue;
        }
        tokens += point
            .tokens
            .as_deref()
            .and_then(|value| value.parse::<f64>().ok())
            .unwrap_or(0.0);
        requests += point
            .request_counts
            .as_deref()
            .and_then(|value| value.parse::<f64>().ok())
            .unwrap_or(0.0);
    }
    (tokens, requests)
}

fn window_days(today: i64, count: i64) -> (HashSet<String>, Vec<(i64, u32)>) {
    let mut days = HashSet::new();
    let mut months: Vec<(i64, u32)> = Vec::new();
    for offset in 0..count {
        let (y, m, d) = civil_from_days(today - offset);
        days.insert(biz_time(y, m, d));
        if !months.contains(&(y, m)) {
            months.push((y, m));
        }
    }
    (days, months)
}

fn fetch_usage_7d(api_key: &str) -> Result<UsageSummary> {
    let today = utc_today_days();
    let (days, months) = window_days(today, 7);

    let mut tokens = 0.0;
    let mut requests = 0.0;
    for (y, m) in months {
        let endpoint = format!("usage?type=usage&query_dimension=BIZ_MTH&query_time={y:04}{m:02}");
        let usage: UsageResponse = get(&endpoint, api_key)?;
        let (tokens_part, requests_part) = summarize_usage(&usage.tokens_by_model, &days);
        tokens += tokens_part;
        requests += requests_part;
    }

    let (sy, sm, sd) = civil_from_days(today - 6);
    let (ey, em, ed) = civil_from_days(today);
    Ok(UsageSummary {
        tokens,
        requests,
        starting_at: format!("{sy:04}-{sm:02}-{sd:02}"),
        ending_at: format!("{ey:04}-{em:02}-{ed:02}"),
    })
}

fn fmt_tokens(value: f64) -> String {
    if value >= 1e9 {
        format!("{:.2}B", value / 1e9)
    } else if value >= 1e6 {
        format!("{:.2}M", value / 1e6)
    } else if value >= 1e3 {
        format!("{:.1}k", value / 1e3)
    } else {
        format!("{value:.0}")
    }
}

fn fmt_quota(label: &str, quota: &QuotaWindowRaw, with_resets: bool) -> String {
    let mut line = format!(
        "  {label:<14} {:>7.2} / {:.2} flows ({:.1}%)   ${:.2} / ${:.2}",
        quota.used_flows,
        quota.max_flows,
        quota.usage_percentage * 100.0,
        quota.used_value_usd,
        quota.max_value_usd,
    );
    if let Some(resets_at) = &quota.resets_at {
        line.push_str(&format!("   resets {}", format_iso_utc(resets_at)));
    }
    if with_resets && let Some(remaining) = quota.remaining_resets {
        line.push_str(&format!("   early resets left: {remaining}"));
    }
    line
}

fn render(
    flow: &FlowRate,
    balance: &Balance,
    sub: &Subscription,
    usage: Option<&UsageSummary>,
    month: Option<&MonthEstimate>,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "ZenMux  (plan {}, ${:.2}/{}, expires {})\n",
        sub.plan.tier,
        sub.plan.amount_usd,
        sub.plan.interval,
        format_iso_utc(&sub.plan.expires_at),
    ));
    out.push_str(&format!(
        "  {:<14} {}\n",
        "account status", sub.account_status
    ));
    out.push_str(&fmt_quota("quota 5h", &sub.quota_5_hour, true));
    out.push('\n');
    out.push_str(&fmt_quota("quota 7d", &sub.quota_7_day, false));
    out.push('\n');
    match month {
        Some(month) => out.push_str(&format!(
            "  {:<14} ~{:.0} / {:.0} flows ({:.1}%)  ${:.2} cycle-to-date (estimated, since {})\n",
            "quota month",
            month.used_flows,
            month.max_flows,
            if month.max_flows > 0.0 {
                month.used_flows / month.max_flows * 100.0
            } else {
                0.0
            },
            month.cost_usd,
            month.cycle_start,
        )),
        None => out.push_str(&format!(
            "  {:<14} max {:.0} flows / ${:.2}\n",
            "quota month", sub.quota_monthly.max_flows, sub.quota_monthly.max_value_usd,
        )),
    }
    out.push_str(&format!(
        "  {:<14} ${:.4}  (top-up ${:.4} + bonus ${:.4})\n",
        "PAYG balance", balance.total_credits, balance.top_up_credits, balance.bonus_credits,
    ));
    if let Some(usage) = usage {
        out.push_str(&format!(
            "  {:<14} {} tokens / {} requests  ({} → {})\n",
            "usage 7d",
            fmt_tokens(usage.tokens),
            usage.requests.round() as i64,
            usage.starting_at,
            usage.ending_at,
        ));
    }
    out.push_str(&format!(
        "  {:<14} ${:.5}/flow  (base ${:.5})",
        "flow rate", flow.effective_usd_per_flow, flow.base_usd_per_flow,
    ));
    out
}

struct AccountSnapshot {
    flow: FlowRate,
    balance: Balance,
    subscription: Subscription,
    usage: Option<UsageSummary>,
    month: Option<MonthEstimate>,
}

fn fetch_account(api_key: &str) -> Result<AccountSnapshot> {
    let flow = get("flow_rate", api_key)?;
    let balance = get("payg/balance", api_key)?;
    let subscription: Subscription = get("subscription/detail", api_key)?;

    let usage = match fetch_usage_7d(api_key) {
        Ok(usage) => Some(usage),
        Err(err) => {
            eprintln!("warning: ZenMux usage unavailable: {err}");
            None
        }
    };

    let month = match fetch_month_estimate(api_key, &subscription, utc_today_days()) {
        Ok(month) => Some(month),
        Err(err) => {
            eprintln!("warning: ZenMux monthly estimate unavailable: {err}");
            None
        }
    };

    Ok(AccountSnapshot {
        flow,
        balance,
        subscription,
        usage,
        month,
    })
}

fn monitor_key(keyring: &Keyring) -> Result<&Key> {
    keyring
        .keys
        .iter()
        .find(|key| key.provider == MONITOR_PROVIDER)
        .with_context(|| {
            format!(
                "no ZenMux management key in keyring (provider '{MONITOR_PROVIDER}'). \
                 Add a Management API Key entry with provider = \"{MONITOR_PROVIDER}\"."
            )
        })
}

pub fn cmd(json: bool) -> Result<()> {
    let keyring = Keyring::load()?;
    let api_key = monitor_key(&keyring)?.api_key.clone();
    let AccountSnapshot {
        flow,
        balance,
        subscription,
        usage,
        month,
    } = fetch_account(&api_key)?;

    if json {
        let value = serde_json::json!({
            "flow_rate": flow,
            "balance": balance,
            "subscription": subscription,
            "usage_7d": usage,
            "month_cycle": month,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!(
            "{}",
            render(
                &flow,
                &balance,
                &subscription,
                usage.as_ref(),
                month.as_ref()
            )
        );
    }

    Ok(())
}

pub fn status_lines() -> Result<String> {
    let keyring = Keyring::load()?;
    let api_key = monitor_key(&keyring)?.api_key.clone();
    let snapshot = fetch_account(&api_key)?;
    Ok(render_status(&keyring, &snapshot))
}

/// Structured read-only snapshot for the MCP server. Never includes API keys.
pub fn report_json() -> Result<serde_json::Value> {
    let keyring = Keyring::load()?;
    let api_key = monitor_key(&keyring)?.api_key.clone();
    let snapshot = fetch_account(&api_key)?;
    let active = keyring.active.get("zenmux").copied();
    let keys: Vec<serde_json::Value> = keyring
        .keys
        .iter()
        .enumerate()
        .filter(|(_, key)| key.provider == "zenmux")
        .map(|(index, key)| {
            serde_json::json!({
                "name": key.name,
                "active": Some(index) == active,
                "enabled": key.enabled,
            })
        })
        .collect();

    Ok(serde_json::json!({
        "provider": "zenmux",
        "keys": keys,
        "flow_rate": snapshot.flow,
        "balance": snapshot.balance,
        "subscription": snapshot.subscription,
        "usage_7d": snapshot.usage,
        "month_cycle": snapshot.month,
    }))
}

pub fn snapshot_from_subscription(
    key_name: &str,
    sub: &Subscription,
    month: Option<&MonthEstimate>,
) -> ProviderSnapshot {
    let window_from_raw = |name: &str, q: &QuotaWindowRaw, compact_date_only: bool| {
        let remaining_pct = ((1.0 - q.usage_percentage) * 100.0).clamp(0.0, 100.0);
        let status = if remaining_pct <= 0.05 {
            WindowStatus::RateLimited
        } else {
            WindowStatus::Ok
        };
        QuotaWindow {
            name: name.to_string(),
            remaining_pct,
            used_raw: Some(q.used_flows),
            max_raw: Some(q.max_flows),
            unit: Some("flows".to_string()),
            status,
            resets_at: q.resets_at.clone(),
            compact_date_only,
        }
    };

    let mut windows = vec![
        window_from_raw("5h", &sub.quota_5_hour, false),
        window_from_raw("7d", &sub.quota_7_day, true),
    ];

    if let Some(month) = month
        && month.max_flows > 0.0
    {
        let remaining_pct = ((1.0 - month.used_flows / month.max_flows) * 100.0).clamp(0.0, 100.0);
        windows.push(QuotaWindow {
            name: "m".to_string(),
            remaining_pct,
            used_raw: Some(month.used_flows),
            max_raw: Some(month.max_flows),
            unit: Some("flows".to_string()),
            status: if remaining_pct <= 0.05 {
                WindowStatus::RateLimited
            } else {
                WindowStatus::Ok
            },
            resets_at: Some(sub.plan.expires_at.clone()),
            compact_date_only: true,
        });
    }

    ProviderSnapshot {
        provider: "zenmux".to_string(),
        account: key_name.to_string(),
        windows,
        account_status: Some(sub.account_status.clone()),
        source: SnapshotSource::Api,
    }
}

pub fn snapshot() -> Result<ProviderSnapshot> {
    let keyring = Keyring::load()?;
    let api_key = monitor_key(&keyring)?.api_key.clone();
    let subscription: Subscription = get("subscription/detail", &api_key)?;
    let key_name = keyring
        .active_key_for_provider("zenmux")
        .map(|key| key.name.clone())
        .unwrap_or_else(|| "-".to_string());

    let month = fetch_month_estimate(&api_key, &subscription, utc_today_days()).ok();
    Ok(snapshot_from_subscription(
        &key_name,
        &subscription,
        month.as_ref(),
    ))
}

/// Standardized interoceptive telemetry line suitable for per-turn context injection.
pub fn budget_line() -> Result<String> {
    let snap = snapshot()?;
    Ok(telemetry::format_line(&snap, &[]))
}

fn render_status(keyring: &Keyring, snapshot: &AccountSnapshot) -> String {
    let active = keyring.active.get("zenmux").copied();
    let keys: Vec<String> = keyring
        .keys
        .iter()
        .enumerate()
        .filter(|(_, key)| key.provider == "zenmux")
        .map(|(index, key)| {
            if Some(index) == active {
                format!("{} (active)", key.name)
            } else {
                key.name.clone()
            }
        })
        .collect();

    let mut lines = vec![format!(
        "[ZenMux] keys: {}",
        if keys.is_empty() {
            "none".to_string()
        } else {
            keys.join(", ")
        }
    )];

    let sub = &snapshot.subscription;
    lines.push(format!(
        "  plan {} ${:.2}/{} · {} · expires {}",
        sub.plan.tier,
        sub.plan.amount_usd,
        sub.plan.interval,
        sub.account_status,
        format_iso_utc(&sub.plan.expires_at),
    ));

    let mut meters = format!("  5h {:.1}%", sub.quota_5_hour.usage_percentage * 100.0);
    if let Some(resets_at) = &sub.quota_5_hour.resets_at {
        meters.push_str(&format!(" (resets {})", format_iso_utc(resets_at)));
    }
    meters.push_str(&format!(
        " · 7d {:.1}%",
        sub.quota_7_day.usage_percentage * 100.0
    ));
    if let Some(resets_at) = &sub.quota_7_day.resets_at {
        meters.push_str(&format!(" (resets {})", format_iso_utc(resets_at)));
    }
    match &snapshot.month {
        Some(month) => meters.push_str(&format!(
            " · month ~{:.1}% (estimated since {})",
            if month.max_flows > 0.0 {
                month.used_flows / month.max_flows * 100.0
            } else {
                0.0
            },
            month.cycle_start,
        )),
        None => meters.push_str(&format!(
            " · month max {:.0} flows",
            sub.quota_monthly.max_flows
        )),
    }
    lines.push(meters);

    let mut tail = format!("  balance ${:.4}", snapshot.balance.total_credits);
    if let Some(usage) = &snapshot.usage {
        tail.push_str(&format!(
            " · usage 7d {} tokens / {} requests",
            fmt_tokens(usage.tokens),
            usage.requests.round() as i64,
        ));
    }
    tail.push_str(&format!(
        " · flow rate ${:.5}/flow",
        snapshot.flow.effective_usd_per_flow
    ));
    lines.push(tail);

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUBSCRIPTION_FIXTURE: &str = r#"{
        "plan": {
            "tier": "starter",
            "amount_usd": 20,
            "interval": "month",
            "expires_at": "2026-12-23T12:02:52.000Z"
        },
        "currency": "usd",
        "base_usd_per_flow": 0.03283,
        "effective_usd_per_flow": 0.03283,
        "account_status": "healthy",
        "quota_5_hour": {
            "usage_percentage": 0.5068,
            "resets_at": "2026-11-23T22:57:05.000Z",
            "max_flows": 50,
            "used_flows": 25.34,
            "remaining_flows": 24.66,
            "used_value_usd": 0.83,
            "max_value_usd": 1.64,
            "remaining_resets": 4
        },
        "quota_7_day": {
            "usage_percentage": 0.3751,
            "resets_at": "2026-11-30T12:07:49.000Z",
            "max_flows": 213,
            "used_flows": 79.9,
            "remaining_flows": 133.1,
            "used_value_usd": 2.62,
            "max_value_usd": 6.99
        },
        "quota_monthly": {
            "max_flows": 914,
            "max_value_usd": 30.01
        }
    }"#;

    fn sample() -> (FlowRate, Balance, Subscription) {
        (
            FlowRate {
                currency: "usd".into(),
                base_usd_per_flow: 0.03283,
                effective_usd_per_flow: 0.03283,
            },
            Balance {
                currency: "usd".into(),
                total_credits: -0.00290388,
                top_up_credits: 0.017855584,
                bonus_credits: 0.0,
            },
            serde_json::from_str(SUBSCRIPTION_FIXTURE).unwrap(),
        )
    }

    #[test]
    fn parses_subscription_payload() {
        let sub: Subscription = serde_json::from_str(SUBSCRIPTION_FIXTURE).unwrap();
        assert_eq!(sub.plan.tier, "starter");
        assert_eq!(sub.quota_5_hour.remaining_resets, Some(4));
        assert_eq!(sub.quota_7_day.remaining_resets, None);
        assert_eq!(sub.account_status, "healthy");
    }

    #[test]
    fn formats_iso_timestamps() {
        assert_eq!(
            format_iso_utc("2026-11-23T22:57:05.000Z"),
            "2026-11-23 22:57 UTC"
        );
        assert_eq!(format_iso_utc("not-a-timestamp"), "not-a-timestamp");
    }

    #[test]
    fn renders_summary() {
        let (flow, balance, sub) = sample();
        let usage = UsageSummary {
            tokens: 32_120_000.0,
            requests: 48.0,
            starting_at: "2026-11-17".into(),
            ending_at: "2026-11-23".into(),
        };
        let month = MonthEstimate {
            used_flows: 109.6,
            max_flows: 914.0,
            cost_usd: 3.60,
            cycle_start: "2026-11-23".into(),
        };
        let out = render(&flow, &balance, &sub, Some(&usage), Some(&month));

        assert!(out.contains("ZenMux  (plan starter, $20.00/month"));
        assert!(out.contains("expires 2026-12-23 12:02 UTC"));
        assert!(out.contains("account status healthy"));
        assert!(out.contains("25.34 / 50.00 flows (50.7%)"));
        assert!(out.contains("early resets left: 4"));
        assert!(out.contains("resets 2026-11-30 12:07 UTC"));
        assert!(out.contains("~110 / 914 flows (12.0%)"));
        assert!(out.contains("$3.60 cycle-to-date (estimated, since 2026-11-23)"));
        assert!(!out.contains("max 914 flows"));
        assert!(out.contains("PAYG balance   $-0.0029"));
        assert!(out.contains("32.12M tokens / 48 requests"));
        assert!(out.contains("(2026-11-17 → 2026-11-23)"));
        assert!(out.contains("flow rate      $0.03283/flow  (base $0.03283)"));
    }

    #[test]
    fn falls_back_to_monthly_limits_when_estimate_missing() {
        let (flow, balance, sub) = sample();
        let out = render(&flow, &balance, &sub, None, None);
        assert!(!out.contains("usage 7d"));
        assert!(!out.contains("estimated"));
        assert!(out.contains("max 914 flows / $30.01"));
    }

    #[test]
    fn renders_standardized_telemetry_line() {
        let (_, _, sub) = sample();
        let month = MonthEstimate {
            used_flows: 109.6,
            max_flows: 914.0,
            cost_usd: 3.60,
            cycle_start: "2026-11-23".into(),
        };
        let snap_with_month = snapshot_from_subscription("starter", &sub, Some(&month));
        assert_eq!(
            telemetry::format_line(&snap_with_month, &[]),
            "zenmux:starter energy=49% (5h:49%@11-23T22:57Z 7d:62%@11-30 m:88%@12-23)"
        );

        let snap_no_month = snapshot_from_subscription("starter", &sub, None);
        assert_eq!(
            telemetry::format_line(&snap_no_month, &[]),
            "zenmux:starter energy=49% (5h:49%@11-23T22:57Z 7d:62%@11-30)"
        );
    }

    #[test]
    fn marks_exhausted_quota_and_bad_status() {
        let (_, _, mut sub) = sample();
        sub.quota_5_hour.usage_percentage = 1.0;
        sub.quota_5_hour.used_flows = sub.quota_5_hour.max_flows;
        sub.account_status = "monitored".into();

        let snap = snapshot_from_subscription("starter", &sub, None);
        assert_eq!(
            telemetry::format_line(&snap, &[]),
            "zenmux:starter energy=0% (5h:0%RL@11-23T22:57Z 7d:62%@11-30) status=monitored"
        );
    }

    #[test]
    fn renders_compact_status() {
        let (flow, balance, sub) = sample();
        let usage = UsageSummary {
            tokens: 32_120_000.0,
            requests: 48.0,
            starting_at: "2026-11-17".into(),
            ending_at: "2026-11-23".into(),
        };
        let month = MonthEstimate {
            used_flows: 109.6,
            max_flows: 914.0,
            cost_usd: 3.60,
            cycle_start: "2026-11-23".into(),
        };
        let mut active = std::collections::HashMap::new();
        active.insert("zenmux".to_string(), 1);
        let keyring = Keyring {
            active,
            keys: vec![
                Key {
                    provider: "zenmux".into(),
                    name: "starter".into(),
                    api_key: "x".into(),
                    enabled: true,
                },
                Key {
                    provider: "zenmux".into(),
                    name: "payg".into(),
                    api_key: "y".into(),
                    enabled: true,
                },
            ],
        };
        let snapshot = AccountSnapshot {
            flow,
            balance,
            subscription: sub,
            usage: Some(usage),
            month: Some(month),
        };

        let out = render_status(&keyring, &snapshot);

        assert!(out.starts_with("[ZenMux] keys: starter, payg (active)"));
        assert!(out.contains("plan starter $20.00/month · healthy · expires 2026-12-23 12:02 UTC"));
        assert!(out.contains("5h 50.7% (resets 2026-11-23 22:57 UTC)"));
        assert!(out.contains("7d 37.5% (resets 2026-11-30 12:07 UTC)"));
        assert!(out.contains("month ~12.0% (estimated since 2026-11-23)"));
        assert!(out.contains("balance $-0.0029"));
        assert!(out.contains("usage 7d 32.12M tokens / 48 requests"));
        assert!(out.contains("flow rate $0.03283/flow"));
    }

    #[test]
    fn computes_previous_cycle_month() {
        assert_eq!(previous_month(2026, 12, 23), (2026, 11, 23));
        assert_eq!(previous_month(2026, 1, 31), (2025, 12, 31));
        assert_eq!(previous_month(2024, 3, 31), (2024, 2, 29));
        assert_eq!(previous_month(2025, 3, 31), (2025, 2, 28));
    }

    #[test]
    fn builds_month_range_for_cycle() {
        assert_eq!(
            month_range((2026, 11), (2026, 12)),
            vec![(2026, 11), (2026, 12)]
        );
        assert_eq!(month_range((2026, 12), (2026, 12)), vec![(2026, 12)]);
        assert!(month_range((2026, 12), (2026, 11)).is_empty());
    }

    #[test]
    fn parses_iso_date_prefix() {
        assert_eq!(
            parse_iso_date("2026-12-23T12:02:52.000Z"),
            Some((2026, 12, 23))
        );
        assert_eq!(parse_iso_date("not-a-date"), None);
    }

    #[test]
    fn sums_cycle_cost_only_after_cycle_start() {
        let points: Vec<CostPoint> = serde_json::from_str(
            r#"[
                {"bizTime":"20261123","billAmount":"3.5"},
                {"bizTime":"20261122","billAmount":"9.9"},
                {"bizTime":"20261123","billAmount":null}
            ]"#,
        )
        .unwrap();

        assert_eq!(sum_cycle_cost(&points, "20261123"), 3.5);
    }

    #[test]
    fn converts_epoch_days_to_civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_780), (2026, 11, 23));
    }

    #[test]
    fn builds_window_across_month_boundary() {
        let (days, months) = window_days(20_789, 7);
        assert_eq!(civil_from_days(20_789), (2026, 12, 2));
        assert!(days.contains("20261202"));
        assert!(days.contains("20261126"));
        assert!(!days.contains("20261125"));
        assert_eq!(days.len(), 7);
        assert_eq!(months, vec![(2026, 12), (2026, 11)]);
    }

    #[test]
    fn sums_only_days_in_window() {
        let points: Vec<UsagePoint> = serde_json::from_str(
            r#"[
                {"bizTime":"20261123","tokens":"1000000","requestCounts":"10"},
                {"bizTime":"20261117","tokens":"500000.5","requestCounts":"5"},
                {"bizTime":"20261116","tokens":"999","requestCounts":"9"},
                {"bizTime":"20261122","tokens":null,"requestCounts":null}
            ]"#,
        )
        .unwrap();
        let (days, _) = window_days(20_780, 7);

        let (tokens, requests) = summarize_usage(&points, &days);
        assert_eq!(tokens, 1_500_000.5);
        assert_eq!(requests, 15.0);
    }

    #[test]
    fn formats_token_counts_compactly() {
        assert_eq!(fmt_tokens(32_120_000.0), "32.12M");
        assert_eq!(fmt_tokens(1_500.0), "1.5k");
        assert_eq!(fmt_tokens(999.0), "999");
        assert_eq!(fmt_tokens(2_000_000_000.0), "2.00B");
    }

    #[test]
    fn truncates_long_error_bodies() {
        let body = "x".repeat(400);
        let out = truncate(&body, 10);
        assert_eq!(out.chars().count(), 11);
        assert!(out.ends_with('…'));
    }
}
