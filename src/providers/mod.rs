pub mod agy;
pub mod opencode;
pub mod zenmux;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowStatus {
    Ok,
    RateLimited,
    Degraded,
}

impl WindowStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            WindowStatus::Ok => "ok",
            WindowStatus::RateLimited => "rate_limited",
            WindowStatus::Degraded => "degraded",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "rate_limited" | "rate-limited" => WindowStatus::RateLimited,
            "degraded" => WindowStatus::Degraded,
            _ => WindowStatus::Ok,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotSource {
    Api,
    AgyUsage,
    Estimated,
}

impl SnapshotSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            SnapshotSource::Api => "api",
            SnapshotSource::AgyUsage => "agy_usage",
            SnapshotSource::Estimated => "estimated",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "agy_usage" => SnapshotSource::AgyUsage,
            "estimated" => SnapshotSource::Estimated,
            _ => SnapshotSource::Api,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuotaWindow {
    pub name: String,
    pub remaining_pct: f64,
    pub used_raw: Option<f64>,
    pub max_raw: Option<f64>,
    pub unit: Option<String>,
    pub status: WindowStatus,
    pub resets_at: Option<String>,
    pub compact_date_only: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderSnapshot {
    pub provider: String,
    pub account: String,
    pub windows: Vec<QuotaWindow>,
    pub account_status: Option<String>,
    pub source: SnapshotSource,
}

impl ProviderSnapshot {
    pub fn binding_remaining_pct(&self) -> f64 {
        self.windows
            .iter()
            .map(|w| w.remaining_pct)
            .fold(f64::INFINITY, f64::min)
            .clamp(0.0, 100.0)
    }
}
