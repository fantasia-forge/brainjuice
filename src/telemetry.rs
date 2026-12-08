use crate::providers::{ProviderSnapshot, QuotaWindow, SnapshotSource, WindowStatus};
use crate::util::{format_reset_compact, format_reset_date};

#[derive(Debug, Clone, PartialEq)]
pub struct FallbackInfo {
    pub provider: String,
    pub remaining_pct: f64,
}

/// Formats a model-agnostic interoceptive telemetry line from a provider snapshot.
///
/// Energy is expressed as remaining capacity (`100%` down to `0%`), prefixed with
/// `~` when derived from local estimation rather than live provider telemetry.
pub fn format_line(snapshot: &ProviderSnapshot, fallbacks: &[FallbackInfo]) -> String {
    let binding = if snapshot.windows.is_empty() {
        0.0
    } else {
        snapshot.binding_remaining_pct()
    };
    let tilde = match snapshot.source {
        SnapshotSource::Estimated => "~",
        SnapshotSource::Api | SnapshotSource::AgyUsage => "",
    };

    let windows: Vec<String> = snapshot.windows.iter().map(format_window).collect();
    let mut out = format!(
        "{}:{} energy={}{:.0}% ({})",
        snapshot.provider,
        snapshot.account,
        tilde,
        binding,
        windows.join(" ")
    );

    if let Some(status) = &snapshot.account_status
        && !status.is_empty()
        && status != "healthy"
        && status != "ok"
    {
        out.push_str(&format!(" status={status}"));
    }

    if !fallbacks.is_empty() {
        let fb_str: Vec<String> = fallbacks
            .iter()
            .map(|fb| format!("{}:{:.0}%", fb.provider, fb.remaining_pct.clamp(0.0, 100.0)))
            .collect();
        out.push_str(&format!(" fallback={}", fb_str.join(",")));
    }

    out
}

pub fn format_tag(line: &str) -> String {
    format!("[brainjuice] {line}")
}

fn format_window(window: &QuotaWindow) -> String {
    let pct = window.remaining_pct.clamp(0.0, 100.0);
    let mut out = format!("{}:{:.0}%", window.name, pct);

    match window.status {
        WindowStatus::RateLimited => out.push_str("RL"),
        WindowStatus::Degraded => out.push('!'),
        WindowStatus::Ok => {}
    }

    if let Some(resets_at) = &window.resets_at
        && !resets_at.is_empty()
        && !resets_at.starts_with("1970-01-01")
    {
        let marker = if window.compact_date_only {
            format_reset_date(resets_at)
        } else {
            format_reset_compact(resets_at)
        };
        out.push('@');
        out.push_str(&marker);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_opencode_snapshot_with_fallbacks() {
        let snap = ProviderSnapshot {
            provider: "opencode".into(),
            account: "main".into(),
            windows: vec![
                QuotaWindow {
                    name: "5h".into(),
                    remaining_pct: 100.0,
                    used_raw: None,
                    max_raw: None,
                    unit: None,
                    status: WindowStatus::Ok,
                    resets_at: Some("2026-11-23T23:43:21.533Z".into()),
                    compact_date_only: false,
                },
                QuotaWindow {
                    name: "w".into(),
                    remaining_pct: 33.0,
                    used_raw: None,
                    max_raw: None,
                    unit: None,
                    status: WindowStatus::Ok,
                    resets_at: Some("2026-11-30T00:00:00.000Z".into()),
                    compact_date_only: true,
                },
                QuotaWindow {
                    name: "m".into(),
                    remaining_pct: 0.0,
                    used_raw: None,
                    max_raw: None,
                    unit: None,
                    status: WindowStatus::RateLimited,
                    resets_at: Some("2026-12-15T18:03:10.000Z".into()),
                    compact_date_only: true,
                },
            ],
            account_status: None,
            source: SnapshotSource::Api,
        };

        let fallbacks = vec![
            FallbackInfo {
                provider: "zenmux".into(),
                remaining_pct: 62.4,
            },
            FallbackInfo {
                provider: "agy".into(),
                remaining_pct: 99.0,
            },
        ];

        assert_eq!(
            format_line(&snap, &fallbacks),
            "opencode:main energy=0% (5h:100%@11-23T23:43Z w:33%@11-30 m:0%RL@12-15) fallback=zenmux:62%,agy:99%"
        );
    }

    #[test]
    fn formats_estimated_snapshot_suppresses_epoch_and_shows_bad_status() {
        let snap = ProviderSnapshot {
            provider: "agy".into(),
            account: "google-one".into(),
            windows: vec![
                QuotaWindow {
                    name: "g5h".into(),
                    remaining_pct: 42.2,
                    used_raw: None,
                    max_raw: None,
                    unit: None,
                    status: WindowStatus::Ok,
                    resets_at: Some("1970-01-01T00:00:00Z".into()),
                    compact_date_only: false,
                },
                QuotaWindow {
                    name: "gw".into(),
                    remaining_pct: 49.0,
                    used_raw: None,
                    max_raw: None,
                    unit: None,
                    status: WindowStatus::Degraded,
                    resets_at: Some("2026-12-14T13:47:19Z".into()),
                    compact_date_only: true,
                },
            ],
            account_status: Some("monitored".into()),
            source: SnapshotSource::Estimated,
        };

        assert_eq!(
            format_line(&snap, &[]),
            "agy:google-one energy=~42% (g5h:42% gw:49%!@12-14) status=monitored"
        );
    }

    #[test]
    fn formats_tag_prefix() {
        assert_eq!(
            format_tag("zenmux:starter energy=49% (5h:49%)"),
            "[brainjuice] zenmux:starter energy=49% (5h:49%)"
        );
    }
}
