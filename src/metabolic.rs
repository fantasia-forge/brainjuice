use anyhow::{Result, bail};

use crate::db::{Db, QuotaAnchor};
use crate::providers::ProviderSnapshot;
use crate::telemetry::FallbackInfo;
use crate::util::parse_iso8601_utc_secs;

pub const WEEKLY_WINDOW_SECS: i64 = 7 * 24 * 60 * 60;

pub fn canonical_provider(input: &str) -> String {
    match input.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "google-one" | "agy" => "agy".to_string(),
        "opencode-go" | "opencode" => "opencode".to_string(),
        other => other.to_string(),
    }
}

pub fn display_provider(canonical: &str) -> &str {
    match canonical {
        "agy" => "google-one",
        other => other,
    }
}

/// Parses compact durations (`5d`, `12h`, `3d12h`, `1d2h30m`, `45m`) into seconds.
pub fn parse_compact_duration(input: &str) -> Result<i64> {
    let raw = input.trim().to_ascii_lowercase();
    if raw.is_empty() {
        bail!("duration cannot be empty");
    }

    let mut total_secs: i64 = 0;
    let mut num_buf = String::new();
    let mut saw_part = false;

    for ch in raw.chars() {
        if ch.is_ascii_digit() {
            num_buf.push(ch);
            continue;
        }

        if num_buf.is_empty() {
            bail!("invalid duration '{input}': expected digits before '{ch}'");
        }

        let value: i64 = num_buf
            .parse()
            .map_err(|_| anyhow::anyhow!("duration component overflow in '{input}'"))?;
        num_buf.clear();

        let mult = match ch {
            'd' => 86_400,
            'h' => 3_600,
            'm' => 60,
            's' => 1,
            _ => bail!("unknown duration unit '{ch}' in '{input}' (expected d, h, m, s)"),
        };

        total_secs = total_secs
            .checked_add(
                value
                    .checked_mul(mult)
                    .ok_or_else(|| anyhow::anyhow!("duration overflow in '{input}'"))?,
            )
            .ok_or_else(|| anyhow::anyhow!("duration overflow in '{input}'"))?;
        saw_part = true;
    }

    if !num_buf.is_empty() {
        bail!("trailing number without unit in '{input}' (expected d, h, m, s)");
    }
    if !saw_part || total_secs <= 0 {
        bail!("duration '{input}' must be greater than zero");
    }

    Ok(total_secs)
}

pub fn format_countdown(secs_left: i64) -> String {
    let s = secs_left.max(0);
    let days = s / 86_400;
    let hours = (s % 86_400) / 3_600;
    let mins = (s % 3_600) / 60;

    if days > 0 {
        format!("{days}d{hours}h")
    } else if hours > 0 {
        format!("{hours}h{mins}m")
    } else {
        format!("{mins}m")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetabolicRegime {
    Abundance,
    Econome,
    Survival,
}

impl MetabolicRegime {
    pub fn label(&self) -> &'static str {
        match self {
            MetabolicRegime::Abundance => "ABONDANCE",
            MetabolicRegime::Econome => "ECONOME",
            MetabolicRegime::Survival => "SURVIE",
        }
    }

    pub fn directive(&self) -> &'static str {
        match self {
            MetabolicRegime::Abundance => "Neon/Pro/high ok",
            MetabolicRegime::Econome => "prefer Hydrogen/Carbon, lower effort, concise",
            MetabolicRegime::Survival => "heavy models blocked (Hydrogen-low or --force)",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MetabolicState {
    pub provider: String,
    pub pct_remaining: f64,
    pub reset_at: i64,
    pub window_secs: i64,
    pub days_left: f64,
    pub time_left_ratio: f64,
    pub target_daily_burn_pct: f64,
    pub regime: MetabolicRegime,
    pub from_anchor: bool,
}

pub fn evaluate(
    provider: &str,
    pct_remaining: f64,
    reset_at: i64,
    window_secs: i64,
    now: i64,
    from_anchor: bool,
) -> MetabolicState {
    let pct = pct_remaining.clamp(0.0, 1.0);
    let secs_left = (reset_at - now).max(0);
    let days_left = (secs_left as f64) / 86_400.0;
    let win = window_secs.max(1);
    let time_left_ratio = ((secs_left as f64) / (win as f64)).clamp(0.0, 1.0);
    let target_daily_burn_pct = (pct * 100.0) / days_left.max(0.1);

    let regime = if pct <= 0.15 {
        MetabolicRegime::Survival
    } else if pct > 0.60 && pct >= time_left_ratio {
        MetabolicRegime::Abundance
    } else {
        MetabolicRegime::Econome
    };

    MetabolicState {
        provider: provider.to_string(),
        pct_remaining: pct,
        reset_at,
        window_secs: win,
        days_left,
        time_left_ratio,
        target_daily_burn_pct,
        regime,
        from_anchor,
    }
}

pub fn evaluate_anchor(anchor: &QuotaAnchor, weekly_cap_tokens: f64, now: i64) -> MetabolicState {
    let drift_fraction = if weekly_cap_tokens > 0.0 && anchor.drift_tokens > 0 {
        (anchor.drift_tokens as f64) / weekly_cap_tokens
    } else {
        0.0
    };
    let effective_pct = (anchor.pct_remaining - drift_fraction).clamp(0.0, 1.0);
    evaluate(
        &anchor.provider,
        effective_pct,
        anchor.reset_at,
        anchor.window_secs,
        now,
        true,
    )
}

pub fn format_metabolic_tag(
    state: &MetabolicState,
    now: i64,
    fallbacks: &[FallbackInfo],
) -> String {
    let display = display_provider(&state.provider);
    let pct_whole = state.pct_remaining * 100.0;
    let countdown = format_countdown(state.reset_at - now);
    let fb_suffix = if fallbacks.is_empty() {
        String::new()
    } else {
        let items: Vec<String> = fallbacks
            .iter()
            .map(|fb| format!("{}:{:.0}%", fb.provider, fb.remaining_pct.clamp(0.0, 100.0)))
            .collect();
        format!(" | fallback={}", items.join(","))
    };

    format!(
        "[brainjuice | {}: {:.0}% left (reset {}) | burn-budget: {:.1}%/day | state: {} -> {}{}]",
        display,
        pct_whole,
        countdown,
        state.target_daily_burn_pct,
        state.regime.label(),
        state.regime.directive(),
        fb_suffix
    )
}

pub fn active_metabolic_state(
    db: &Db,
    provider: &str,
    snapshot: Option<&ProviderSnapshot>,
    weekly_cap_tokens: f64,
    now: i64,
) -> Result<Option<MetabolicState>> {
    let canonical = canonical_provider(provider);

    if let Some(anchor) = db.get_anchor(&canonical)?
        && anchor.reset_at > now
    {
        return Ok(Some(evaluate_anchor(&anchor, weekly_cap_tokens, now)));
    }

    if let Some(snap) = snapshot {
        let weekly_window = snap
            .windows
            .iter()
            .find(|w| matches!(w.name.as_str(), "gw" | "7d" | "w" | "3pw" | "weekly"))
            .or_else(|| snap.windows.first());

        if let Some(win) = weekly_window
            && let Some(reset_str) = &win.resets_at
            && let Some(reset_at) = parse_iso8601_utc_secs(reset_str)
            && reset_at > now
        {
            return Ok(Some(evaluate(
                &canonical,
                win.remaining_pct / 100.0,
                reset_at,
                WEEKLY_WINDOW_SECS,
                now,
                false,
            )));
        }
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_compact_durations() {
        assert_eq!(parse_compact_duration("5d").unwrap(), 5 * 86_400);
        assert_eq!(parse_compact_duration("12h").unwrap(), 12 * 3_600);
        assert_eq!(
            parse_compact_duration("3d12h").unwrap(),
            3 * 86_400 + 12 * 3_600
        );
        assert_eq!(
            parse_compact_duration("1d2h30m").unwrap(),
            86_400 + 2 * 3_600 + 30 * 60
        );
        assert_eq!(parse_compact_duration("45m").unwrap(), 45 * 60);

        assert!(parse_compact_duration("").is_err());
        assert!(parse_compact_duration("0d").is_err());
        assert!(parse_compact_duration("5x").is_err());
        assert!(parse_compact_duration("12").is_err());
        assert!(parse_compact_duration("d").is_err());
    }

    #[test]
    fn computes_target_daily_burn_and_clamps_floor() {
        let now = 1_000_000;
        let state = evaluate("agy", 0.50, now + 5 * 86_400, WEEKLY_WINDOW_SECS, now, true);
        assert!((state.days_left - 5.0).abs() < 1e-6);
        assert!((state.target_daily_burn_pct - 10.0).abs() < 1e-6);

        // With 1h remaining (< 0.1d), floor of 0.1 days applies.
        let near_reset = evaluate("agy", 0.10, now + 3_600, WEEKLY_WINDOW_SECS, now, true);
        assert!((near_reset.target_daily_burn_pct - 100.0).abs() < 1e-6);
    }

    #[test]
    fn transitions_across_metabolic_regimes() {
        let now = 1_000_000;
        // 80% left with 5d/7d (71.4% time left) -> ABONDANCE
        let abund = evaluate("agy", 0.80, now + 5 * 86_400, WEEKLY_WINDOW_SECS, now, true);
        assert_eq!(abund.regime, MetabolicRegime::Abundance);

        // 65% left with 6d/7d (85.7% time left) -> pct < time_left_ratio -> ECONOME
        let tight = evaluate("agy", 0.65, now + 6 * 86_400, WEEKLY_WINDOW_SECS, now, true);
        assert_eq!(tight.regime, MetabolicRegime::Econome);

        // 50% left with 5d/7d -> ECONOME
        let mid = evaluate("agy", 0.50, now + 5 * 86_400, WEEKLY_WINDOW_SECS, now, true);
        assert_eq!(mid.regime, MetabolicRegime::Econome);

        // 55% left with 2d/7d -> pct <= 0.60 -> ECONOME
        let below_60 = evaluate("agy", 0.55, now + 2 * 86_400, WEEKLY_WINDOW_SECS, now, true);
        assert_eq!(below_60.regime, MetabolicRegime::Econome);

        // 15% and 10% -> SURVIE
        let surv_15 = evaluate("agy", 0.15, now + 2 * 86_400, WEEKLY_WINDOW_SECS, now, true);
        assert_eq!(surv_15.regime, MetabolicRegime::Survival);
        let surv_10 = evaluate("agy", 0.10, now + 4 * 86_400, WEEKLY_WINDOW_SECS, now, true);
        assert_eq!(surv_10.regime, MetabolicRegime::Survival);
    }

    #[test]
    fn formats_exact_spec_telemetry_tag() {
        let now = 1_000_000;
        let state = evaluate("agy", 0.50, now + 5 * 86_400, WEEKLY_WINDOW_SECS, now, true);
        assert_eq!(
            format_metabolic_tag(&state, now, &[]),
            "[brainjuice | google-one: 50% left (reset 5d0h) | burn-budget: 10.0%/day | state: ECONOME -> prefer Hydrogen/Carbon, lower effort, concise]"
        );
    }

    #[test]
    fn subtracts_local_drift_tokens_from_anchor() {
        let now = 1_000_000;
        let anchor = QuotaAnchor {
            provider: "agy".into(),
            pct_remaining: 0.50,
            reset_at: now + 5 * 86_400,
            window_secs: WEEKLY_WINDOW_SECS,
            anchored_at: now - 100,
            drift_tokens: 2_000_000,
        };
        // 2M out of 20M weekly cap = 10% drift => 40% effective remaining
        let state = evaluate_anchor(&anchor, 20_000_000.0, now);
        assert!((state.pct_remaining - 0.40).abs() < 1e-6);
        assert!((state.target_daily_burn_pct - 8.0).abs() < 1e-6);
    }
}
