use std::time::Duration;

/// Where the final booking request is sent from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitVia {
    /// Ask the user's own Node worker to submit from its signed-in browser
    /// page (same path as the per-user worker). Default.
    Worker,
    /// Submit straight from Rust with the user's token and cookies.
    Direct,
}

#[derive(Debug, Clone)]
pub struct HunterConfig {
    pub poll: Duration,
    pub jitter_ms: u64,
    pub scan_timeout: Duration,
    pub heartbeat: Duration,
    pub max_months: usize,
    pub date_lookup_concurrency: usize,
    pub slot_lookup_concurrency: usize,
    pub conflict_fallback_limit: usize,
    pub submit_via: SubmitVia,
    pub dry_run: bool,
    pub booking_timeout: Duration,
    /// Skip a user as scanner when their token expires within this lead.
    pub token_expiry_lead_ms: i64,
}

impl Default for HunterConfig {
    fn default() -> Self {
        Self {
            poll: Duration::from_millis(750),
            jitter_ms: 100,
            scan_timeout: Duration::from_millis(4000),
            heartbeat: Duration::from_millis(10_000),
            max_months: 12,
            date_lookup_concurrency: 3,
            slot_lookup_concurrency: 2,
            conflict_fallback_limit: 2,
            submit_via: SubmitVia::Worker,
            dry_run: false,
            booking_timeout: Duration::from_secs(120),
            token_expiry_lead_ms: 30_000,
        }
    }
}

fn env_num(name: &str) -> Option<f64> {
    std::env::var(name).ok().and_then(|v| v.trim().parse::<f64>().ok()).filter(|v| v.is_finite())
}

fn env_flag(name: &str) -> bool {
    matches!(
        std::env::var(name).unwrap_or_default().trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

impl HunterConfig {
    /// Reads the same variables as the Node API worker, with the same floors.
    pub fn from_env() -> Self {
        let d = Self::default();
        let ms = |name: &str, floor: f64, default: Duration| {
            Duration::from_millis(env_num(name).map_or(default.as_millis() as f64, |v| v.max(floor)) as u64)
        };
        let count = |name: &str, floor: f64, default: usize| env_num(name).map_or(default, |v| v.max(floor) as usize);
        Self {
            poll: ms("VISA_FIRST_MONTH_POLL_MS", 250.0, d.poll),
            jitter_ms: env_num("VISA_SCAN_JITTER_MS").map_or(d.jitter_ms, |v| v.max(0.0) as u64),
            scan_timeout: ms("VISA_SCAN_TIMEOUT_MS", 1000.0, d.scan_timeout),
            heartbeat: ms("VISA_HEARTBEAT_MS", 1000.0, d.heartbeat),
            max_months: count("VISA_API_MAX_MONTHS", 1.0, d.max_months),
            date_lookup_concurrency: count("VISA_DATE_LOOKUP_CONCURRENCY", 1.0, d.date_lookup_concurrency),
            slot_lookup_concurrency: count("VISA_SLOT_LOOKUP_CONCURRENCY", 1.0, d.slot_lookup_concurrency),
            conflict_fallback_limit: count("VISA_CONFLICT_FALLBACK_LIMIT", 0.0, d.conflict_fallback_limit),
            submit_via: match std::env::var("HUNTER_SUBMIT_VIA").unwrap_or_default().trim().to_ascii_lowercase().as_str() {
                "direct" => SubmitVia::Direct,
                _ => SubmitVia::Worker,
            },
            dry_run: env_flag("HUNTER_DRY_RUN"),
            booking_timeout: ms("HUNTER_BOOKING_TIMEOUT_MS", 10_000.0, d.booking_timeout),
            token_expiry_lead_ms: d.token_expiry_lead_ms,
        }
    }
}
