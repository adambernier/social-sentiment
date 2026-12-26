//! Forward-only live signal ledger, automatic triple-barrier settlement,
//! opt-in Discord DM / webhook alert delivery, and `GET /api/stats/signal-ledger`.

use std::collections::BTreeMap;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, LazyLock, Mutex as StdMutex,
};
use std::time::Duration as StdDuration;

use axum::{
    extract::{Query, State},
    http::StatusCode,
    Json,
};
use chrono::{DateTime, Duration, Timelike, Utc};
use chrono_tz::America::New_York;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use social_sentiment_math::{
    conformal::wilson_hit_probability,
    meta_model::{predict_meta_probability, MetaModelInputs},
    portfolio::{
        simulate_paper_portfolio, PaperPortfolioConfig, PaperPortfolioSummary, PaperTrade,
    },
    scoring::{
        evaluate_triple_barrier, SignalQuality, TRIPLE_BARRIER_DOWN_MULT,
        TRIPLE_BARRIER_HORIZON_OPEN_BARS, TRIPLE_BARRIER_MIN_MOVE, TRIPLE_BARRIER_UP_MULT,
    },
};
use sqlx::{PgPool, Row};
use tokio::sync::Mutex;
use tracing::{error, info, warn};

use crate::{
    conformal_cal::{build_conformal_snapshot_with_candidates, ClosedHourCandidate},
    internal_error, AppState,
};

const MODEL_VERSION: &str = "v3";
const DEFAULT_POLL_SECONDS: u64 = 300;
const DEFAULT_ALERT_MAX_AGE_HOURS: i64 = 2;
const DEFAULT_EXPIRE_DAYS: i64 = 10;
const DEFAULT_LEDGER_HOUR_CLOSE_GRACE_MINUTES: u32 = 16;

static LEDGER_EMITTED: LazyLock<StdMutex<BTreeMap<String, u64>>> = LazyLock::new(|| {
    let mut map = BTreeMap::new();
    for tier in ["abstain", "high_conviction", "standard_buy"] {
        map.insert(tier.to_string(), 0);
    }
    StdMutex::new(map)
});

static LEDGER_SETTLED: LazyLock<StdMutex<BTreeMap<String, u64>>> = LazyLock::new(|| {
    let mut map = BTreeMap::new();
    for status in ["bad", "expired", "good"] {
        map.insert(status.to_string(), 0);
    }
    StdMutex::new(map)
});

static ALERT_DELIVERIES: LazyLock<StdMutex<BTreeMap<(String, String), u64>>> =
    LazyLock::new(|| {
        let mut map = BTreeMap::new();
        for status in ["error", "ok"] {
            for kind in ["emission", "settlement"] {
                map.insert((status.to_string(), kind.to_string()), 0);
            }
        }
        StdMutex::new(map)
    });

static LEDGER_CYCLE_ERRORS: AtomicU64 = AtomicU64::new(0);
static LEDGER_LAST_CYCLE_SUCCESS_TS: AtomicU64 = AtomicU64::new(0);
static LEDGER_PENDING_SIGNALS: AtomicU64 = AtomicU64::new(0);
static LEDGER_OLDEST_PENDING_AGE_SECS: AtomicU64 = AtomicU64::new(0);

fn record_emitted(tier: &str) {
    *LEDGER_EMITTED
        .lock()
        .expect("ledger emitted metrics lock")
        .entry(tier.to_string())
        .or_default() += 1;
}

fn record_settled(status: &str) {
    *LEDGER_SETTLED
        .lock()
        .expect("ledger settled metrics lock")
        .entry(status.to_string())
        .or_default() += 1;
}

fn record_alert_delivery(status: &str, kind: &str) {
    *ALERT_DELIVERIES
        .lock()
        .expect("alert delivery metrics lock")
        .entry((status.to_string(), kind.to_string()))
        .or_default() += 1;
}

fn record_cycle_error() {
    LEDGER_CYCLE_ERRORS.fetch_add(1, Ordering::Relaxed);
}

fn record_cycle_success(ts: DateTime<Utc>) {
    if let Ok(secs) = u64::try_from(ts.timestamp().max(0)) {
        LEDGER_LAST_CYCLE_SUCCESS_TS.store(secs, Ordering::Relaxed);
    }
}

fn set_pending_gauges(pending_count: u64, oldest_age_secs: u64) {
    LEDGER_PENDING_SIGNALS.store(pending_count, Ordering::Relaxed);
    LEDGER_OLDEST_PENDING_AGE_SECS.store(oldest_age_secs, Ordering::Relaxed);
}

/// Render signal-ledger Prometheus metrics in text exposition format `0.0.4`.
pub(crate) fn prometheus_metrics_body() -> String {
    let mut body = String::from(
        "# HELP signal_ledger_emitted_total Total closed-hour signals emitted to signal_ledger.\n\
         # TYPE signal_ledger_emitted_total counter\n",
    );
    {
        let emitted = LEDGER_EMITTED.lock().expect("ledger emitted metrics lock");
        for (tier, count) in emitted.iter() {
            body.push_str(&format!(
                "signal_ledger_emitted_total{{tier=\"{tier}\"}} {count}\n"
            ));
        }
    }

    body.push_str(
        "# HELP signal_ledger_settled_total Total signal_ledger rows settled by terminal outcome.\n\
         # TYPE signal_ledger_settled_total counter\n",
    );
    {
        let settled = LEDGER_SETTLED.lock().expect("ledger settled metrics lock");
        for (status, count) in settled.iter() {
            body.push_str(&format!(
                "signal_ledger_settled_total{{status=\"{status}\"}} {count}\n"
            ));
        }
    }

    body.push_str(
        "# HELP signal_alert_deliveries_total Total outbound signal alert delivery attempts.\n\
         # TYPE signal_alert_deliveries_total counter\n",
    );
    {
        let deliveries = ALERT_DELIVERIES
            .lock()
            .expect("alert delivery metrics lock");
        for ((status, kind), count) in deliveries.iter() {
            body.push_str(&format!(
                "signal_alert_deliveries_total{{status=\"{status}\",kind=\"{kind}\"}} {count}\n"
            ));
        }
    }

    body.push_str(&format!(
        "# HELP signal_ledger_cycle_errors_total Total failed signal ledger background cycles.\n\
         # TYPE signal_ledger_cycle_errors_total counter\n\
         signal_ledger_cycle_errors_total {}\n\
         # HELP signal_ledger_last_cycle_success_timestamp_seconds Unix timestamp of the latest successful signal ledger cycle.\n\
         # TYPE signal_ledger_last_cycle_success_timestamp_seconds gauge\n\
         signal_ledger_last_cycle_success_timestamp_seconds {}\n\
         # HELP signal_ledger_pending_signals Number of currently pending rows in signal_ledger.\n\
         # TYPE signal_ledger_pending_signals gauge\n\
         signal_ledger_pending_signals {}\n\
         # HELP signal_ledger_oldest_pending_age_seconds Age in seconds of the oldest pending row in signal_ledger.\n\
         # TYPE signal_ledger_oldest_pending_age_seconds gauge\n\
         signal_ledger_oldest_pending_age_seconds {}\n",
        LEDGER_CYCLE_ERRORS.load(Ordering::Relaxed),
        LEDGER_LAST_CYCLE_SUCCESS_TS.load(Ordering::Relaxed),
        LEDGER_PENDING_SIGNALS.load(Ordering::Relaxed),
        LEDGER_OLDEST_PENDING_AGE_SECS.load(Ordering::Relaxed),
    ));
    body
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct LedgerScanState {
    last_scanned_hour: Option<DateTime<Utc>>,
    scanned_after_grace: bool,
}

fn truncate_to_utc_hour(ts: DateTime<Utc>) -> DateTime<Utc> {
    ts.with_minute(0)
        .and_then(|v| v.with_second(0))
        .and_then(|v| v.with_nanosecond(0))
        .unwrap_or(ts)
}

fn should_run_snapshot_scan(
    now: DateTime<Utc>,
    scan_state: LedgerScanState,
    grace_minutes: u32,
) -> bool {
    let current_hour = truncate_to_utc_hour(now);
    let past_grace = now.minute() >= grace_minutes;
    scan_state.last_scanned_hour != Some(current_hour)
        || (!scan_state.scanned_after_grace && past_grace)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertFormat {
    DiscordDm,
    DiscordWebhook,
    Slack,
    Ntfy,
    Json,
}

impl AlertFormat {
    pub fn from_env_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "discord_dm" | "discord-dm" | "dm" => Self::DiscordDm,
            "discord" | "discord_webhook" | "discord-webhook" => Self::DiscordWebhook,
            "slack" => Self::Slack,
            "ntfy" => Self::Ntfy,
            "json" => Self::Json,
            _ => Self::DiscordDm,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DiscordDm => "discord_dm",
            Self::DiscordWebhook => "discord",
            Self::Slack => "slack",
            Self::Ntfy => "ntfy",
            Self::Json => "json",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertMinTier {
    HighConviction,
    StandardBuy,
}

impl AlertMinTier {
    pub fn from_env_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "standard_buy" | "standard-buy" | "all" | "buy" => Self::StandardBuy,
            _ => Self::HighConviction,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HighConviction => "high_conviction",
            Self::StandardBuy => "standard_buy",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SignalLedgerConfig {
    pub ledger_enabled: bool,
    pub poll_interval: StdDuration,
    pub alerts_enabled: bool,
    pub settlement_alerts_enabled: bool,
    pub alert_format: AlertFormat,
    pub alert_min_tier: AlertMinTier,
    pub webhook_url: Option<String>,
    pub discord_bot_token: Option<String>,
    pub discord_dm_user_id: Option<String>,
    pub public_base_url: Option<String>,
    pub alert_max_age_hours: i64,
    pub expire_after_days: i64,
    pub grace_minutes: u32,
}

fn parse_bool_env(key: &str, default: bool) -> bool {
    match std::env::var(key) {
        Ok(v) => match v.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Err(_) => default,
    }
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn normalize_base_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        Some(trimmed.to_string())
    } else {
        Some(format!("https://{trimmed}"))
    }
}

impl SignalLedgerConfig {
    pub fn from_env() -> Self {
        let ledger_enabled = parse_bool_env("SIGNAL_LEDGER_ENABLED", true);
        let poll_seconds = std::env::var("SIGNAL_LEDGER_POLL_SECONDS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_POLL_SECONDS)
            .max(30);
        let alerts_enabled = parse_bool_env("SIGNAL_ALERTS_ENABLED", false);
        let settlement_alerts_enabled = parse_bool_env("SIGNAL_SETTLEMENT_ALERTS_ENABLED", false);
        let alert_format = std::env::var("SIGNAL_ALERT_FORMAT")
            .ok()
            .map(|v| AlertFormat::from_env_str(&v))
            .unwrap_or(AlertFormat::DiscordDm);
        let alert_min_tier = std::env::var("SIGNAL_ALERT_MIN_TIER")
            .ok()
            .map(|v| AlertMinTier::from_env_str(&v))
            .unwrap_or(AlertMinTier::HighConviction);
        let webhook_url = non_empty_env("SIGNAL_ALERT_WEBHOOK_URL");
        let discord_bot_token = non_empty_env("DISCORD_BOT_TOKEN");
        let discord_dm_user_id = non_empty_env("DISCORD_DM_USER_ID");
        let public_base_url = non_empty_env("SIGNAL_ALERT_BASE_URL")
            .or_else(|| non_empty_env("SITE_ADDRESS"))
            .and_then(|s| normalize_base_url(&s));
        let alert_max_age_hours = std::env::var("SIGNAL_ALERT_MAX_AGE_HOURS")
            .ok()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .unwrap_or(DEFAULT_ALERT_MAX_AGE_HOURS)
            .clamp(1, 24);
        let expire_after_days = std::env::var("SIGNAL_LEDGER_EXPIRE_DAYS")
            .ok()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .unwrap_or(DEFAULT_EXPIRE_DAYS)
            .clamp(1, 60);
        let grace_minutes = std::env::var("SIGNAL_LEDGER_GRACE_MINUTES")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(DEFAULT_LEDGER_HOUR_CLOSE_GRACE_MINUTES)
            .clamp(0, 55);

        Self {
            ledger_enabled,
            poll_interval: StdDuration::from_secs(poll_seconds),
            alerts_enabled,
            settlement_alerts_enabled,
            alert_format,
            alert_min_tier,
            webhook_url,
            discord_bot_token,
            discord_dm_user_id,
            public_base_url,
            alert_max_age_hours,
            expire_after_days,
            grace_minutes,
        }
    }
}

/// Normalize conformal tier strings from `social-sentiment-math` (`"standard"`)
/// into the `signal_ledger_tier_ck` vocabulary (`"high_conviction" | "standard_buy" | "abstain"`).
pub fn normalize_ledger_tier(raw: Option<&str>) -> &'static str {
    match raw {
        Some("high_conviction") => "high_conviction",
        Some("abstain") => "abstain",
        _ => "standard_buy",
    }
}

/// Pure eligibility gate for outbound alerts: enforces minimum conformal tier and
/// staleness cap (`bucket_hour` is hour start; closed at `bucket_hour + 1h`).
pub fn should_deliver_alert(
    tier: &str,
    min_tier: AlertMinTier,
    bucket_hour: DateTime<Utc>,
    now: DateTime<Utc>,
    max_age_hours: i64,
) -> bool {
    let normalized = normalize_ledger_tier(Some(tier));
    let tier_ok = match min_tier {
        AlertMinTier::HighConviction => normalized == "high_conviction",
        AlertMinTier::StandardBuy => {
            normalized == "high_conviction" || normalized == "standard_buy"
        }
    };
    if !tier_ok {
        return false;
    }
    let age = now - bucket_hour;
    age >= Duration::zero() && age <= Duration::hours(max_age_hours.saturating_add(1))
}

#[derive(Debug, Clone)]
pub struct AlertSignalPayload {
    pub id: i64,
    pub symbol: String,
    pub bucket_hour: DateTime<Utc>,
    pub entry_price: f64,
    pub support_price: Option<f64>,
    pub resistance_price: Option<f64>,
    pub barrier_pct: Option<f64>,
    pub horizon_bars: i32,
    pub score: f64,
    pub classification: String,
    pub strategy: String,
    pub checklist: Vec<String>,
    pub conformal_tier: String,
    pub calibrated_hit_prob: Option<f64>,
}

/// Build a rich Discord embed JSON object for a closed-hour signal alert.
pub fn build_discord_embed(sig: &AlertSignalPayload, public_base_url: Option<&str>) -> Value {
    let is_hc = sig.conformal_tier == "high_conviction";
    let tier_label = if is_hc {
        "HIGH CONVICTION"
    } else {
        "STANDARD BUY"
    };
    let color = if is_hc { 0x10B981_u32 } else { 0x14B8A6_u32 };
    let title = format!(
        "{} {} · {:.0}% ({})",
        sig.symbol, tier_label, sig.score, sig.classification
    );

    let barrier_field = match sig.barrier_pct {
        Some(pct) if pct.is_finite() && pct > 0.0 => {
            let up = sig.entry_price * (1.0 + pct / 100.0);
            let dn = sig.entry_price * (1.0 - pct / 100.0);
            format!("Target ${up:.2} (+{pct:.2}%) / Stop ${dn:.2} (-{pct:.2}%)")
        }
        _ => "N/A".to_string(),
    };
    let sr_field = match (sig.support_price, sig.resistance_price) {
        (Some(s), Some(r)) => format!("${s:.2} / ${r:.2}"),
        (Some(s), None) => format!("${s:.2} / ---"),
        (None, Some(r)) => format!("--- / ${r:.2}"),
        (None, None) => "---".to_string(),
    };
    let prob_field = sig
        .calibrated_hit_prob
        .map(|p| format!("{:.1}%", p * 100.0))
        .unwrap_or_else(|| "---".to_string());
    let checklist_text = if sig.checklist.is_empty() {
        "—".to_string()
    } else {
        sig.checklist
            .iter()
            .take(8)
            .map(|c| format!("• {c}"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let mut embed = json!({
        "title": title,
        "color": color,
        "fields": [
            { "name": "Entry Price", "value": format!("${:.2}", sig.entry_price), "inline": true },
            { "name": "Calibrated Hit Prob", "value": prob_field, "inline": true },
            { "name": "Support / Resistance", "value": sr_field, "inline": true },
            { "name": format!("Triple-Barrier (±{}h)", sig.horizon_bars), "value": barrier_field, "inline": false },
            { "name": "Strategy", "value": sig.strategy, "inline": false },
            { "name": "Checklist", "value": checklist_text, "inline": false },
        ],
        "footer": {
            "text": format!("Closed bar {} UTC · ledger #{}", sig.bucket_hour.format("%Y-%m-%d %H:%M"), sig.id)
        },
        "timestamp": sig.bucket_hour.to_rfc3339(),
    });
    if let Some(base) = public_base_url {
        embed["url"] = json!(format!("{base}/?symbol={}", sig.symbol));
    }
    embed
}

fn build_plain_summary(sig: &AlertSignalPayload, public_base_url: Option<&str>) -> String {
    let tier_label = if sig.conformal_tier == "high_conviction" {
        "HIGH CONVICTION"
    } else {
        "STANDARD BUY"
    };
    let barrier = sig
        .barrier_pct
        .map(|b| format!("±{b:.2}% ({}h)", sig.horizon_bars))
        .unwrap_or_else(|| "n/a".to_string());
    let link = public_base_url
        .map(|b| format!(" {b}/?symbol={}", sig.symbol))
        .unwrap_or_default();
    format!(
        "{} {} · {:.0}% | Entry ${:.2} | Barrier {} | {}{}",
        sig.symbol, tier_label, sig.score, sig.entry_price, barrier, sig.strategy, link
    )
}

#[derive(Debug, Clone)]
pub struct SettlementAlertPayload {
    pub id: i64,
    pub symbol: String,
    pub bucket_hour: DateTime<Utc>,
    pub resolved_at: DateTime<Utc>,
    pub status: String,
    pub conformal_tier: String,
    pub score: f64,
    pub entry_price: f64,
    pub exit_price: Option<f64>,
    pub realized_return_pct: Option<f64>,
    pub excess_return_vs_future_pct: Option<f64>,
    pub bars_observed: i32,
    pub horizon_bars: i32,
}

/// Build a rich Discord embed JSON object for a settled triple-barrier outcome.
pub fn build_settlement_discord_embed(
    sig: &SettlementAlertPayload,
    public_base_url: Option<&str>,
) -> Value {
    let status_upper = sig.status.to_ascii_uppercase();
    let color = match sig.status.as_str() {
        "good" => 0x10B981_u32,
        "bad" => 0xF43F5E_u32,
        _ => 0x64748B_u32,
    };
    let ret_str = sig
        .realized_return_pct
        .filter(|v| v.is_finite())
        .map(|r| format!("{r:+.2}%"))
        .unwrap_or_else(|| "N/A".to_string());
    let ex_str = sig
        .excess_return_vs_future_pct
        .filter(|v| v.is_finite())
        .map(|r| format!("{r:+.2}%"))
        .unwrap_or_else(|| "N/A".to_string());
    let exit_str = sig
        .exit_price
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|p| format!("${p:.2}"))
        .unwrap_or_else(|| "—".to_string());
    let tier_label = if sig.conformal_tier == "high_conviction" {
        "HIGH CONVICTION"
    } else if sig.conformal_tier == "standard_buy" {
        "STANDARD BUY"
    } else {
        "ABSTAIN"
    };

    let mut embed = json!({
        "title": format!("{} SETTLED {} · {}", sig.symbol, status_upper, ret_str),
        "color": color,
        "fields": [
            { "name": "Entry → Exit", "value": format!("${:.2} → {}", sig.entry_price, exit_str), "inline": true },
            { "name": "Realized / vs NQ=F", "value": format!("{ret_str} / {ex_str}"), "inline": true },
            { "name": "Tier & Score", "value": format!("{tier_label} · {:.0}%", sig.score), "inline": true },
            { "name": "Bars Observed", "value": format!("{}/{}h", sig.bars_observed, sig.horizon_bars), "inline": true },
        ],
        "footer": {
            "text": format!("Entry bar {} UTC · ledger #{}", sig.bucket_hour.format("%Y-%m-%d %H:%M"), sig.id)
        },
        "timestamp": sig.resolved_at.to_rfc3339(),
    });
    if let Some(base) = public_base_url {
        embed["url"] = json!(format!("{base}/?symbol={}", sig.symbol));
    }
    embed
}

fn build_settlement_plain_summary(
    sig: &SettlementAlertPayload,
    public_base_url: Option<&str>,
) -> String {
    let status_upper = sig.status.to_ascii_uppercase();
    let ret_str = sig
        .realized_return_pct
        .filter(|v| v.is_finite())
        .map(|r| format!("{r:+.2}%"))
        .unwrap_or_else(|| "n/a".to_string());
    let exit_str = sig
        .exit_price
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|p| format!("${p:.2}"))
        .unwrap_or_else(|| "—".to_string());
    let link = public_base_url
        .map(|b| format!(" {b}/?symbol={}", sig.symbol))
        .unwrap_or_default();
    format!(
        "{} SETTLED {} ({ret_str}) | ${:.2} → {} | {}/{}h{}",
        sig.symbol,
        status_upper,
        sig.entry_price,
        exit_str,
        sig.bars_observed,
        sig.horizon_bars,
        link
    )
}

#[derive(Clone)]
pub struct AlertSender {
    client: reqwest::Client,
    config: SignalLedgerConfig,
    discord_dm_channel_id: Arc<Mutex<Option<String>>>,
}

impl AlertSender {
    pub fn new(config: SignalLedgerConfig) -> Self {
        let client = reqwest::Client::builder()
            .timeout(StdDuration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            config,
            discord_dm_channel_id: Arc::new(Mutex::new(None)),
        }
    }

    async fn resolve_discord_dm_channel(
        &self,
        bot_token: &str,
        user_id: &str,
    ) -> anyhow::Result<String> {
        if let Some(existing) = self.discord_dm_channel_id.lock().await.clone() {
            return Ok(existing);
        }
        let resp = self
            .client
            .post("https://discord.com/api/v10/users/@me/channels")
            .header("Authorization", format!("Bot {bot_token}"))
            .json(&json!({ "recipient_id": user_id }))
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            anyhow::bail!("Discord create DM channel failed with HTTP {status}");
        }
        let body: Value = resp.json().await?;
        let channel_id = body
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("Discord DM channel response missing id"))?
            .to_string();
        *self.discord_dm_channel_id.lock().await = Some(channel_id.clone());
        Ok(channel_id)
    }

    pub async fn send(&self, sig: &AlertSignalPayload) -> anyhow::Result<&'static str> {
        let base = self.config.public_base_url.as_deref();
        match self.config.alert_format {
            AlertFormat::DiscordDm => {
                let token = self
                    .config
                    .discord_bot_token
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("DISCORD_BOT_TOKEN not set"))?;
                let user_id = self
                    .config
                    .discord_dm_user_id
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("DISCORD_DM_USER_ID not set"))?;
                let channel_id = self.resolve_discord_dm_channel(token, user_id).await?;
                let embed = build_discord_embed(sig, base);
                let resp = self
                    .client
                    .post(format!(
                        "https://discord.com/api/v10/channels/{channel_id}/messages"
                    ))
                    .header("Authorization", format!("Bot {token}"))
                    .json(&json!({ "embeds": [embed] }))
                    .send()
                    .await?;
                let status = resp.status();
                if status == reqwest::StatusCode::FORBIDDEN
                    || status == reqwest::StatusCode::NOT_FOUND
                {
                    *self.discord_dm_channel_id.lock().await = None;
                }
                if !status.is_success() {
                    anyhow::bail!("Discord DM send failed with HTTP {status}");
                }
                Ok("discord_dm")
            }
            AlertFormat::DiscordWebhook => {
                let url = self
                    .config
                    .webhook_url
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("SIGNAL_ALERT_WEBHOOK_URL not set"))?;
                let embed = build_discord_embed(sig, base);
                let resp = self
                    .client
                    .post(url)
                    .json(&json!({ "embeds": [embed] }))
                    .send()
                    .await?;
                if !resp.status().is_success() {
                    anyhow::bail!("Discord webhook returned HTTP {}", resp.status());
                }
                Ok("discord")
            }
            AlertFormat::Slack => {
                let url = self
                    .config
                    .webhook_url
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("SIGNAL_ALERT_WEBHOOK_URL not set"))?;
                let text = build_plain_summary(sig, base);
                let resp = self
                    .client
                    .post(url)
                    .json(&json!({ "text": text }))
                    .send()
                    .await?;
                if !resp.status().is_success() {
                    anyhow::bail!("Slack webhook returned HTTP {}", resp.status());
                }
                Ok("slack")
            }
            AlertFormat::Ntfy => {
                let url = self
                    .config
                    .webhook_url
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("SIGNAL_ALERT_WEBHOOK_URL not set"))?;
                let text = build_plain_summary(sig, base);
                let resp = self
                    .client
                    .post(url)
                    .header(
                        "Title",
                        format!("{} {} Signal", sig.symbol, sig.classification),
                    )
                    .body(text)
                    .send()
                    .await?;
                if !resp.status().is_success() {
                    anyhow::bail!("ntfy webhook returned HTTP {}", resp.status());
                }
                Ok("ntfy")
            }
            AlertFormat::Json => {
                let url = self
                    .config
                    .webhook_url
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("SIGNAL_ALERT_WEBHOOK_URL not set"))?;
                let payload = json!({
                    "id": sig.id,
                    "symbol": sig.symbol,
                    "bucketHour": sig.bucket_hour.to_rfc3339(),
                    "entryPrice": sig.entry_price,
                    "supportPrice": sig.support_price,
                    "resistancePrice": sig.resistance_price,
                    "barrierPct": sig.barrier_pct,
                    "horizonBars": sig.horizon_bars,
                    "score": sig.score,
                    "classification": sig.classification,
                    "strategy": sig.strategy,
                    "checklist": sig.checklist,
                    "conformalTier": sig.conformal_tier,
                    "calibratedHitProb": sig.calibrated_hit_prob,
                    "url": base.map(|b| format!("{b}/?symbol={}", sig.symbol)),
                });
                let resp = self.client.post(url).json(&payload).send().await?;
                if !resp.status().is_success() {
                    anyhow::bail!("JSON webhook returned HTTP {}", resp.status());
                }
                Ok("json")
            }
        }
    }

    pub async fn send_settlement(
        &self,
        sig: &SettlementAlertPayload,
    ) -> anyhow::Result<&'static str> {
        let base = self.config.public_base_url.as_deref();
        match self.config.alert_format {
            AlertFormat::DiscordDm => {
                let token = self
                    .config
                    .discord_bot_token
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("DISCORD_BOT_TOKEN not set"))?;
                let user_id = self
                    .config
                    .discord_dm_user_id
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("DISCORD_DM_USER_ID not set"))?;
                let channel_id = self.resolve_discord_dm_channel(token, user_id).await?;
                let embed = build_settlement_discord_embed(sig, base);
                let resp = self
                    .client
                    .post(format!(
                        "https://discord.com/api/v10/channels/{channel_id}/messages"
                    ))
                    .header("Authorization", format!("Bot {token}"))
                    .json(&json!({ "embeds": [embed] }))
                    .send()
                    .await?;
                let status = resp.status();
                if status == reqwest::StatusCode::FORBIDDEN
                    || status == reqwest::StatusCode::NOT_FOUND
                {
                    *self.discord_dm_channel_id.lock().await = None;
                }
                if !status.is_success() {
                    anyhow::bail!("Discord DM settlement send failed with HTTP {status}");
                }
                Ok("discord_dm")
            }
            AlertFormat::DiscordWebhook => {
                let url = self
                    .config
                    .webhook_url
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("SIGNAL_ALERT_WEBHOOK_URL not set"))?;
                let embed = build_settlement_discord_embed(sig, base);
                let resp = self
                    .client
                    .post(url)
                    .json(&json!({ "embeds": [embed] }))
                    .send()
                    .await?;
                if !resp.status().is_success() {
                    anyhow::bail!("Discord settlement webhook returned HTTP {}", resp.status());
                }
                Ok("discord")
            }
            AlertFormat::Slack => {
                let url = self
                    .config
                    .webhook_url
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("SIGNAL_ALERT_WEBHOOK_URL not set"))?;
                let text = build_settlement_plain_summary(sig, base);
                let resp = self
                    .client
                    .post(url)
                    .json(&json!({ "text": text }))
                    .send()
                    .await?;
                if !resp.status().is_success() {
                    anyhow::bail!("Slack settlement webhook returned HTTP {}", resp.status());
                }
                Ok("slack")
            }
            AlertFormat::Ntfy => {
                let url = self
                    .config
                    .webhook_url
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("SIGNAL_ALERT_WEBHOOK_URL not set"))?;
                let text = build_settlement_plain_summary(sig, base);
                let resp = self
                    .client
                    .post(url)
                    .header(
                        "Title",
                        format!("{} Settled {}", sig.symbol, sig.status.to_ascii_uppercase()),
                    )
                    .body(text)
                    .send()
                    .await?;
                if !resp.status().is_success() {
                    anyhow::bail!("ntfy settlement webhook returned HTTP {}", resp.status());
                }
                Ok("ntfy")
            }
            AlertFormat::Json => {
                let url = self
                    .config
                    .webhook_url
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("SIGNAL_ALERT_WEBHOOK_URL not set"))?;
                let payload = json!({
                    "kind": "settlement",
                    "id": sig.id,
                    "symbol": sig.symbol,
                    "bucketHour": sig.bucket_hour.to_rfc3339(),
                    "resolvedAt": sig.resolved_at.to_rfc3339(),
                    "status": sig.status,
                    "conformalTier": sig.conformal_tier,
                    "score": sig.score,
                    "entryPrice": sig.entry_price,
                    "exitPrice": sig.exit_price,
                    "realizedReturnPct": sig.realized_return_pct,
                    "excessReturnVsFuturePct": sig.excess_return_vs_future_pct,
                    "barsObserved": sig.bars_observed,
                    "horizonBars": sig.horizon_bars,
                    "url": base.map(|b| format!("{b}/?symbol={}", sig.symbol)),
                });
                let resp = self.client.post(url).json(&payload).send().await?;
                if !resp.status().is_success() {
                    anyhow::bail!("JSON settlement webhook returned HTTP {}", resp.status());
                }
                Ok("json")
            }
        }
    }
}

/// Spawn the background emission + alert + settlement loop inside `api-service`.
pub(crate) fn spawn_signal_ledger_loop(state: AppState) {
    let config = state.ledger_config.clone();
    let sender = AlertSender::new(config.clone());
    info!(
        poll_seconds = config.poll_interval.as_secs(),
        alerts_enabled = config.alerts_enabled,
        settlement_alerts_enabled = config.settlement_alerts_enabled,
        alert_format = config.alert_format.as_str(),
        alert_min_tier = config.alert_min_tier.as_str(),
        "Starting forward signal ledger background loop"
    );
    tokio::spawn(async move {
        tokio::time::sleep(StdDuration::from_secs(5)).await;
        let mut ticker = tokio::time::interval(config.poll_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut scan_state = LedgerScanState::default();
        loop {
            ticker.tick().await;
            match run_ledger_cycle(&state, &sender, &mut scan_state).await {
                Ok(()) => record_cycle_success(Utc::now()),
                Err(err) => {
                    record_cycle_error();
                    error!(%err, "signal ledger cycle failed");
                }
            }
        }
    });
}

async fn run_ledger_cycle(
    state: &AppState,
    sender: &AlertSender,
    scan_state: &mut LedgerScanState,
) -> anyhow::Result<()> {
    let now = Utc::now();
    let mut emitted_count = 0_usize;
    let grace_minutes = state.ledger_config.grace_minutes;
    if should_run_snapshot_scan(now, *scan_state, grace_minutes) {
        let (snap, candidates) = build_conformal_snapshot_with_candidates(
            &state.pool,
            &state.vix_symbol,
            &state.conformal_sentiment_cache,
            &state.vol_model,
        )
        .await?;
        state.conformal_cache.set(snap.clone()).await;

        for cand in &candidates {
            let cal = snap.summarize_at(cand.bucket_hour, Some(cand.score), cand.trailing_lead_r);
            let tier = normalize_ledger_tier(cal.current_tier.as_deref());
            let barrier_pct = evaluate_triple_barrier(
                true,
                Some(cand.entry_price),
                cand.hourly_volatility,
                TRIPLE_BARRIER_HORIZON_OPEN_BARS,
                TRIPLE_BARRIER_UP_MULT,
                TRIPLE_BARRIER_DOWN_MULT,
                TRIPLE_BARRIER_MIN_MOVE,
                &[],
            )
            .barrier_pct;

            let meta_prob = state.meta_model.as_ref().and_then(|weights| {
                let et_hour = cand.bucket_hour.with_timezone(&New_York).hour();
                predict_meta_probability(
                    &MetaModelInputs {
                        prod_v3_score: cand.score,
                        vix_price: cand.vix_price,
                        hourly_volatility: cand.hourly_volatility,
                        price: Some(cand.entry_price),
                        support: cand.support_price,
                        resistance: cand.resistance_price,
                        hourly_atr: cand.hourly_atr,
                        sentiment_z_score: cand.sentiment_z_score,
                        sentiment_sma: Some(cand.sentiment_sma),
                        buzz_z: cand.buzz_z,
                        rvol: cand.rvol,
                        news_sentiment: cand.news_sentiment,
                        social_sentiment: cand.social_sentiment,
                        trailing_lead_r: cand.trailing_lead_r,
                        et_hour: Some(et_hour),
                    },
                    weights,
                )
            });

            if insert_emission(
                &state.pool,
                cand,
                tier,
                cal.false_alarm_ceiling_pct,
                cal.calibrated_hit_prob,
                meta_prob,
                barrier_pct,
            )
            .await?
            {
                emitted_count += 1;
                record_emitted(tier);
            }
        }

        scan_state.last_scanned_hour = Some(truncate_to_utc_hour(now));
        scan_state.scanned_after_grace = now.minute() >= grace_minutes;
    }

    if state.ledger_config.alerts_enabled {
        deliver_pending_alerts(&state.pool, &state.ledger_config, sender).await?;
    }

    let settled_count = settle_pending_signals(&state.pool, &state.ledger_config, sender).await?;
    if emitted_count > 0 || settled_count > 0 {
        info!(
            emitted = emitted_count,
            settled = settled_count,
            "signal ledger cycle completed"
        );
    }
    Ok(())
}

async fn insert_emission(
    pool: &PgPool,
    cand: &ClosedHourCandidate,
    conformal_tier: &str,
    conformal_threshold_pct: Option<f64>,
    calibrated_hit_prob: Option<f64>,
    meta_prob: Option<f64>,
    barrier_pct: Option<f64>,
) -> Result<bool, sqlx::Error> {
    let checklist_json = serde_json::to_value(&cand.checklist).unwrap_or_else(|_| json!([]));
    let row = sqlx::query(
        r#"
        INSERT INTO signal_ledger (
            symbol, bucket_hour, model_version,
            entry_price, support_price, resistance_price,
            hourly_atr, hourly_volatility, future_symbol, future_entry_price,
            score, classification, strategy, checklist,
            conformal_tier, conformal_threshold_pct, calibrated_hit_prob, meta_prob,
            sentiment_index, sentiment_sma, sentiment_z_score,
            news_sentiment, social_sentiment, rvol, vix_price,
            trailing_lead_r, days_to_earnings,
            barrier_pct, horizon_bars
        )
        VALUES (
            $1, $2, $3,
            $4, $5, $6,
            $7, $8, $9, $10,
            $11, $12, $13, $14,
            $15, $16, $17, $18,
            $19, $20, $21,
            $22, $23, $24, $25,
            $26, $27,
            $28, $29
        )
        ON CONFLICT (symbol, bucket_hour, model_version) DO NOTHING
        RETURNING id
        "#,
    )
    .bind(&cand.symbol)
    .bind(cand.bucket_hour)
    .bind(MODEL_VERSION)
    .bind(cand.entry_price)
    .bind(cand.support_price)
    .bind(cand.resistance_price)
    .bind(cand.hourly_atr)
    .bind(cand.hourly_volatility)
    .bind(&cand.future_symbol)
    .bind(cand.future_entry_price)
    .bind(cand.score)
    .bind(cand.classification)
    .bind(cand.strategy)
    .bind(checklist_json)
    .bind(conformal_tier)
    .bind(conformal_threshold_pct)
    .bind(calibrated_hit_prob)
    .bind(meta_prob)
    .bind(cand.sentiment_index)
    .bind(cand.sentiment_sma)
    .bind(cand.sentiment_z_score)
    .bind(cand.news_sentiment)
    .bind(cand.social_sentiment)
    .bind(cand.rvol)
    .bind(cand.vix_price)
    .bind(cand.trailing_lead_r)
    .bind(cand.days_to_earnings)
    .bind(barrier_pct)
    .bind(TRIPLE_BARRIER_HORIZON_OPEN_BARS as i32)
    .fetch_optional(pool)
    .await?;

    Ok(row.is_some())
}

async fn deliver_pending_alerts(
    pool: &PgPool,
    config: &SignalLedgerConfig,
    sender: &AlertSender,
) -> Result<(), sqlx::Error> {
    let now = Utc::now();
    let min_bucket = now - Duration::hours(config.alert_max_age_hours.saturating_add(1));
    let rows = sqlx::query(
        r#"
        SELECT
            id, symbol, bucket_hour, entry_price, support_price, resistance_price,
            barrier_pct, horizon_bars, score, classification, strategy, checklist,
            conformal_tier, calibrated_hit_prob
        FROM signal_ledger
        WHERE status = 'pending'
          AND alert_sent_at IS NULL
          AND bucket_hour >= $1
        ORDER BY bucket_hour ASC, id ASC
        "#,
    )
    .bind(min_bucket)
    .fetch_all(pool)
    .await?;

    for row in rows {
        let tier: String = row.get("conformal_tier");
        let bucket_hour: DateTime<Utc> = row.get("bucket_hour");
        if !should_deliver_alert(
            &tier,
            config.alert_min_tier,
            bucket_hour,
            now,
            config.alert_max_age_hours,
        ) {
            continue;
        }
        let checklist_val: Value = row.get("checklist");
        let checklist: Vec<String> = checklist_val
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let payload = AlertSignalPayload {
            id: row.get("id"),
            symbol: row.get("symbol"),
            bucket_hour,
            entry_price: row.get("entry_price"),
            support_price: row.get("support_price"),
            resistance_price: row.get("resistance_price"),
            barrier_pct: row.get("barrier_pct"),
            horizon_bars: row.get("horizon_bars"),
            score: row.get("score"),
            classification: row.get("classification"),
            strategy: row.get("strategy"),
            checklist,
            conformal_tier: tier,
            calibrated_hit_prob: row.get("calibrated_hit_prob"),
        };

        match sender.send(&payload).await {
            Ok(channel) => {
                sqlx::query(
                    "UPDATE signal_ledger SET alert_sent_at = NOW(), alert_channel = $2 WHERE id = $1",
                )
                .bind(payload.id)
                .bind(channel)
                .execute(pool)
                .await?;
                record_alert_delivery("ok", "emission");
                info!(id = payload.id, symbol = %payload.symbol, channel, "delivered signal alert");
            }
            Err(err) => {
                record_alert_delivery("error", "emission");
                warn!(id = payload.id, symbol = %payload.symbol, %err, "failed to deliver signal alert");
            }
        }
    }
    Ok(())
}

async fn settle_pending_signals(
    pool: &PgPool,
    config: &SignalLedgerConfig,
    sender: &AlertSender,
) -> Result<usize, sqlx::Error> {
    let expire_after_days = config.expire_after_days;
    let now = Utc::now();
    let current_hour = truncate_to_utc_hour(now);
    let pending = sqlx::query(
        r#"
        SELECT
            id, symbol, bucket_hour, entry_price, hourly_volatility,
            horizon_bars, bars_observed, future_symbol, future_entry_price,
            conformal_tier, alert_sent_at, score
        FROM signal_ledger
        WHERE status = 'pending'
        ORDER BY bucket_hour ASC
        "#,
    )
    .fetch_all(pool)
    .await?;

    let mut settled = 0_usize;
    let mut remaining_pending = 0_u64;
    let mut oldest_pending_bucket: Option<DateTime<Utc>> = None;
    for row in pending {
        let id: i64 = row.get("id");
        let symbol: String = row.get("symbol");
        let bucket_hour: DateTime<Utc> = row.get("bucket_hour");
        let entry_price: f64 = row.get("entry_price");
        let hourly_vol: Option<f64> = row.get("hourly_volatility");
        let horizon_bars: i32 = row.get("horizon_bars");
        let prev_bars_observed: i32 = row.get("bars_observed");
        let future_symbol: Option<String> = row.get("future_symbol");
        let future_entry_price: Option<f64> = row.get("future_entry_price");
        let conformal_tier: String = row.get("conformal_tier");
        let alert_sent_at: Option<DateTime<Utc>> = row.get("alert_sent_at");
        let score: f64 = row.get("score");

        let bar_rows = sqlx::query(
            r#"
            WITH hourly_sources AS (
                SELECT
                    bucket_hour,
                    close_price,
                    had_regular_session AS is_market_open,
                    last_observed_at
                FROM market_hourly_facts
                WHERE symbol = $1 AND bucket_hour > $2 AND bucket_hour < $3

                UNION ALL

                SELECT
                    date_trunc('hour', timestamp, 'UTC') AS bucket_hour,
                    (array_agg(price ORDER BY timestamp DESC))[1] AS close_price,
                    bool_or(market_session = 'regular') AS is_market_open,
                    MAX(timestamp) AS last_observed_at
                FROM stock_quotes
                WHERE symbol = $1
                  AND timestamp >= ($2 + INTERVAL '1 hour')
                  AND timestamp < $3
                GROUP BY date_trunc('hour', timestamp, 'UTC')
            )
            SELECT
                bucket_hour,
                (array_agg(close_price ORDER BY last_observed_at DESC))[1] AS price,
                bool_or(is_market_open) AS is_market_open
            FROM hourly_sources
            GROUP BY bucket_hour
            ORDER BY bucket_hour ASC
            "#,
        )
        .bind(&symbol)
        .bind(bucket_hour)
        .bind(current_hour)
        .fetch_all(pool)
        .await?;

        let horizon = horizon_bars.max(1) as usize;
        let mut forward_prices = Vec::with_capacity(horizon);
        let mut forward_times = Vec::with_capacity(horizon);
        for br in bar_rows {
            if !br.get::<bool, _>("is_market_open") {
                continue;
            }
            if let Some(p) = br
                .get::<Option<f64>, _>("price")
                .filter(|v| v.is_finite() && *v > 0.0)
            {
                let ts: DateTime<Utc> = br.get("bucket_hour");
                forward_prices.push(p);
                forward_times.push(ts);
                if forward_prices.len() >= horizon {
                    break;
                }
            }
        }

        let eval = evaluate_triple_barrier(
            true,
            Some(entry_price),
            hourly_vol,
            horizon,
            TRIPLE_BARRIER_UP_MULT,
            TRIPLE_BARRIER_DOWN_MULT,
            TRIPLE_BARRIER_MIN_MOVE,
            &forward_prices,
        );

        match eval.quality {
            SignalQuality::Good | SignalQuality::Bad => {
                let status = eval.quality.as_str();
                let exit_idx = eval.bars_observed.saturating_sub(1);
                let exit_price = forward_prices.get(exit_idx).copied();
                let resolved_at = forward_times.get(exit_idx).copied().unwrap_or(now);

                let excess_vs_future = match (
                    eval.realized_return_pct,
                    future_symbol.as_deref(),
                    future_entry_price.filter(|v| v.is_finite() && *v > 0.0),
                ) {
                    (Some(sym_ret), Some(fut_sym), Some(f_entry)) => {
                        let f_exit = fetch_future_close_at(pool, fut_sym, resolved_at).await?;
                        f_exit.map(|fe| sym_ret - ((fe - f_entry) / f_entry) * 100.0)
                    }
                    _ => None,
                };

                sqlx::query(
                    r#"
                    UPDATE signal_ledger
                    SET status = $2,
                        resolved_at = $3,
                        exit_price = $4,
                        realized_return_pct = $5,
                        barrier_pct = COALESCE($6, barrier_pct),
                        bars_observed = $7,
                        excess_return_vs_future_pct = $8
                    WHERE id = $1 AND status = 'pending'
                    "#,
                )
                .bind(id)
                .bind(status)
                .bind(resolved_at)
                .bind(exit_price)
                .bind(eval.realized_return_pct)
                .bind(eval.barrier_pct)
                .bind(eval.bars_observed as i32)
                .bind(excess_vs_future)
                .execute(pool)
                .await?;
                record_settled(status);
                settled += 1;

                if config.alerts_enabled
                    && config.settlement_alerts_enabled
                    && alert_sent_at.is_some()
                {
                    let payload = SettlementAlertPayload {
                        id,
                        symbol: symbol.clone(),
                        bucket_hour,
                        resolved_at,
                        status: status.to_string(),
                        conformal_tier,
                        score,
                        entry_price,
                        exit_price,
                        realized_return_pct: eval.realized_return_pct,
                        excess_return_vs_future_pct: excess_vs_future,
                        bars_observed: eval.bars_observed as i32,
                        horizon_bars,
                    };
                    match sender.send_settlement(&payload).await {
                        Ok(channel) => {
                            record_alert_delivery("ok", "settlement");
                            info!(id, %symbol, status, channel, "delivered settlement alert");
                        }
                        Err(err) => {
                            record_alert_delivery("error", "settlement");
                            warn!(id, %symbol, status, %err, "failed to deliver settlement alert");
                        }
                    }
                }
            }
            SignalQuality::Pending => {
                if now - bucket_hour > Duration::days(expire_after_days) {
                    sqlx::query(
                        r#"
                        UPDATE signal_ledger
                        SET status = 'expired',
                            resolved_at = $2,
                            bars_observed = $3
                        WHERE id = $1 AND status = 'pending'
                        "#,
                    )
                    .bind(id)
                    .bind(now)
                    .bind(eval.bars_observed as i32)
                    .execute(pool)
                    .await?;
                    record_settled("expired");
                    settled += 1;

                    if config.alerts_enabled
                        && config.settlement_alerts_enabled
                        && alert_sent_at.is_some()
                    {
                        let payload = SettlementAlertPayload {
                            id,
                            symbol: symbol.clone(),
                            bucket_hour,
                            resolved_at: now,
                            status: "expired".to_string(),
                            conformal_tier,
                            score,
                            entry_price,
                            exit_price: None,
                            realized_return_pct: None,
                            excess_return_vs_future_pct: None,
                            bars_observed: eval.bars_observed as i32,
                            horizon_bars,
                        };
                        match sender.send_settlement(&payload).await {
                            Ok(channel) => {
                                record_alert_delivery("ok", "settlement");
                                info!(id, %symbol, status = "expired", channel, "delivered settlement alert");
                            }
                            Err(err) => {
                                record_alert_delivery("error", "settlement");
                                warn!(id, %symbol, status = "expired", %err, "failed to deliver settlement alert");
                            }
                        }
                    }
                } else {
                    remaining_pending += 1;
                    oldest_pending_bucket = match oldest_pending_bucket {
                        Some(existing) if existing <= bucket_hour => Some(existing),
                        _ => Some(bucket_hour),
                    };
                    if (eval.bars_observed as i32) > prev_bars_observed {
                        sqlx::query(
                            "UPDATE signal_ledger SET bars_observed = $2 WHERE id = $1 AND status = 'pending'",
                        )
                        .bind(id)
                        .bind(eval.bars_observed as i32)
                        .execute(pool)
                        .await?;
                    }
                }
            }
        }
    }
    let oldest_age_secs = oldest_pending_bucket
        .and_then(|oldest| u64::try_from((now - oldest).num_seconds().max(0)).ok())
        .unwrap_or(0);
    set_pending_gauges(remaining_pending, oldest_age_secs);
    Ok(settled)
}

async fn fetch_future_close_at(
    pool: &PgPool,
    symbol: &str,
    bucket_hour: DateTime<Utc>,
) -> Result<Option<f64>, sqlx::Error> {
    let row = sqlx::query(
        r#"
        WITH hourly_sources AS (
            SELECT close_price, last_observed_at
            FROM market_hourly_facts
            WHERE symbol = $1 AND bucket_hour = $2
            UNION ALL
            SELECT
                (array_agg(price ORDER BY timestamp DESC))[1] AS close_price,
                MAX(timestamp) AS last_observed_at
            FROM stock_quotes
            WHERE symbol = $1
              AND timestamp >= $2
              AND timestamp < ($2 + INTERVAL '1 hour')
            GROUP BY date_trunc('hour', timestamp, 'UTC')
        )
        SELECT close_price
        FROM hourly_sources
        ORDER BY last_observed_at DESC
        LIMIT 1
        "#,
    )
    .bind(symbol)
    .bind(bucket_hour)
    .fetch_optional(pool)
    .await?;

    Ok(row
        .and_then(|r| r.get::<Option<f64>, _>("close_price"))
        .filter(|v| v.is_finite() && *v > 0.0))
}

#[derive(Debug, Deserialize)]
pub struct SignalLedgerQuery {
    limit: Option<i64>,
    symbol: Option<String>,
    tier: Option<String>,
    status: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LedgerSliceSummary {
    #[serde(rename = "totalEmitted")]
    pub total_emitted: usize,
    pub pending: usize,
    pub resolved: usize,
    pub expired: usize,
    pub good: usize,
    pub bad: usize,
    #[serde(rename = "hitRate")]
    pub hit_rate: Option<f64>,
    #[serde(rename = "wilsonLow")]
    pub wilson_low: Option<f64>,
    #[serde(rename = "wilsonHigh")]
    pub wilson_high: Option<f64>,
    #[serde(rename = "avgReturnPct")]
    pub avg_return_pct: Option<f64>,
    #[serde(rename = "avgExcessNqPct")]
    pub avg_excess_nq_pct: Option<f64>,
    #[serde(rename = "profitFactor")]
    pub profit_factor: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SignalLedgerEntry {
    pub id: i64,
    pub symbol: String,
    #[serde(rename = "bucketHour")]
    pub bucket_hour: String,
    #[serde(rename = "modelVersion")]
    pub model_version: String,
    #[serde(rename = "emittedAt")]
    pub emitted_at: String,
    #[serde(rename = "entryPrice")]
    pub entry_price: f64,
    #[serde(rename = "supportPrice")]
    pub support_price: Option<f64>,
    #[serde(rename = "resistancePrice")]
    pub resistance_price: Option<f64>,
    #[serde(rename = "hourlyAtr")]
    pub hourly_atr: Option<f64>,
    pub score: f64,
    pub classification: String,
    pub strategy: String,
    pub checklist: Value,
    #[serde(rename = "conformalTier")]
    pub conformal_tier: String,
    #[serde(rename = "conformalThresholdPct")]
    pub conformal_threshold_pct: Option<f64>,
    #[serde(rename = "calibratedHitProb")]
    pub calibrated_hit_prob: Option<f64>,
    #[serde(rename = "metaProb", skip_serializing_if = "Option::is_none")]
    pub meta_prob: Option<f64>,
    #[serde(rename = "sentimentZScore")]
    pub sentiment_z_score: Option<f64>,
    pub rvol: Option<f64>,
    #[serde(rename = "vixPrice")]
    pub vix_price: Option<f64>,
    #[serde(rename = "trailingLeadR")]
    pub trailing_lead_r: Option<f64>,
    #[serde(rename = "daysToEarnings")]
    pub days_to_earnings: Option<i32>,
    #[serde(rename = "alertSentAt")]
    pub alert_sent_at: Option<String>,
    #[serde(rename = "alertChannel")]
    pub alert_channel: Option<String>,
    pub status: String,
    #[serde(rename = "resolvedAt")]
    pub resolved_at: Option<String>,
    #[serde(rename = "exitPrice")]
    pub exit_price: Option<f64>,
    #[serde(rename = "realizedReturnPct")]
    pub realized_return_pct: Option<f64>,
    #[serde(rename = "barrierPct")]
    pub barrier_pct: Option<f64>,
    #[serde(rename = "horizonBars")]
    pub horizon_bars: i32,
    #[serde(rename = "barsObserved")]
    pub bars_observed: i32,
    #[serde(rename = "excessReturnVsFuturePct")]
    pub excess_return_vs_future_pct: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EquityCurvePointView {
    pub ts: String,
    pub equity: f64,
    #[serde(rename = "drawdownPct")]
    pub drawdown_pct: f64,
    #[serde(rename = "openPositions")]
    pub open_positions: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct PaperPortfolioView {
    #[serde(rename = "initialEquity")]
    pub initial_equity: f64,
    #[serde(rename = "finalEquity")]
    pub final_equity: f64,
    #[serde(rename = "totalReturnPct")]
    pub total_return_pct: f64,
    #[serde(rename = "maxDrawdownPct")]
    pub max_drawdown_pct: f64,
    #[serde(rename = "tradesTaken")]
    pub trades_taken: usize,
    #[serde(rename = "tradesSkippedCapacity")]
    pub trades_skipped_capacity: usize,
    #[serde(rename = "peakConcurrent")]
    pub peak_concurrent: usize,
    #[serde(rename = "maxConcurrentPositions")]
    pub max_concurrent_positions: usize,
    #[serde(rename = "roundTripCostBps")]
    pub round_trip_cost_bps: f64,
    #[serde(rename = "netProfitFactor")]
    pub net_profit_factor: Option<f64>,
    #[serde(rename = "avgNetTradeReturnPct")]
    pub avg_net_trade_return_pct: Option<f64>,
    #[serde(rename = "equityCurve")]
    pub equity_curve: Vec<EquityCurvePointView>,
}

impl From<PaperPortfolioSummary> for PaperPortfolioView {
    fn from(s: PaperPortfolioSummary) -> Self {
        let equity_curve = s
            .equity_curve
            .into_iter()
            .map(|pt| {
                let ts = DateTime::<Utc>::from_timestamp(pt.ts, 0)
                    .map(|dt| dt.to_rfc3339().replace("+00:00", "Z"))
                    .unwrap_or_else(|| pt.ts.to_string());
                EquityCurvePointView {
                    ts,
                    equity: pt.equity,
                    drawdown_pct: pt.drawdown_pct,
                    open_positions: pt.open_positions,
                }
            })
            .collect();
        Self {
            initial_equity: s.initial_equity,
            final_equity: s.final_equity,
            total_return_pct: s.total_return_pct,
            max_drawdown_pct: s.max_drawdown_pct,
            trades_taken: s.trades_taken,
            trades_skipped_capacity: s.trades_skipped_capacity,
            peak_concurrent: s.peak_concurrent,
            max_concurrent_positions: s.max_concurrent_positions,
            round_trip_cost_bps: s.round_trip_cost_bps,
            net_profit_factor: s.net_profit_factor,
            avg_net_trade_return_pct: s.avg_net_trade_return_pct,
            equity_curve,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct SignalLedgerResponse {
    pub enabled: bool,
    #[serde(rename = "alertsEnabled")]
    pub alerts_enabled: bool,
    #[serde(rename = "alertFormat")]
    pub alert_format: String,
    #[serde(rename = "alertMinTier")]
    pub alert_min_tier: String,
    pub summary: LedgerSliceSummary,
    #[serde(rename = "highConviction")]
    pub high_conviction: LedgerSliceSummary,
    #[serde(rename = "paperPortfolio")]
    pub paper_portfolio: PaperPortfolioView,
    #[serde(rename = "highConvictionPortfolio")]
    pub high_conviction_portfolio: PaperPortfolioView,
    pub signals: Vec<SignalLedgerEntry>,
}

#[derive(Debug, Clone)]
pub struct LedgerMetricRow {
    pub id: i64,
    pub bucket_hour: DateTime<Utc>,
    pub resolved_at: Option<DateTime<Utc>>,
    pub conformal_tier: String,
    pub status: String,
    pub realized_return_pct: Option<f64>,
    pub excess_return_vs_future_pct: Option<f64>,
}

fn build_paper_trades(rows: &[&LedgerMetricRow]) -> Vec<PaperTrade> {
    rows.iter()
        .filter(|r| r.status == "good" || r.status == "bad")
        .filter_map(|r| {
            let ret = r.realized_return_pct.filter(|v| v.is_finite())?;
            let entry_ts = r.bucket_hour.timestamp();
            let exit_ts = r
                .resolved_at
                .map(|t| t.timestamp())
                .unwrap_or(entry_ts)
                .max(entry_ts);
            Some(PaperTrade {
                id: r.id,
                entry_ts,
                exit_ts,
                realized_return_pct: ret,
            })
        })
        .collect()
}

pub fn build_paper_portfolio_views(
    rows: &[LedgerMetricRow],
) -> (PaperPortfolioView, PaperPortfolioView) {
    let config = PaperPortfolioConfig::default();
    let all_refs: Vec<&LedgerMetricRow> = rows.iter().collect();
    let hc_refs: Vec<&LedgerMetricRow> = rows
        .iter()
        .filter(|r| r.conformal_tier == "high_conviction")
        .collect();
    let all_summary = simulate_paper_portfolio(&build_paper_trades(&all_refs), config);
    let hc_summary = simulate_paper_portfolio(&build_paper_trades(&hc_refs), config);
    (all_summary.into(), hc_summary.into())
}

fn summarize_slice(rows: &[&LedgerMetricRow]) -> LedgerSliceSummary {
    let total_emitted = rows.len();
    let mut pending = 0_usize;
    let mut expired = 0_usize;
    let mut good = 0_usize;
    let mut bad = 0_usize;
    let mut ret_sum = 0.0_f64;
    let mut ret_n = 0_usize;
    let mut ex_sum = 0.0_f64;
    let mut ex_n = 0_usize;
    let mut gross_win = 0.0_f64;
    let mut gross_loss = 0.0_f64;

    for r in rows {
        match r.status.as_str() {
            "pending" => pending += 1,
            "expired" => expired += 1,
            "good" => {
                good += 1;
                if let Some(ret) = r.realized_return_pct.filter(|v| v.is_finite()) {
                    ret_sum += ret;
                    ret_n += 1;
                    if ret > 0.0 {
                        gross_win += ret;
                    } else {
                        gross_loss += -ret;
                    }
                }
                if let Some(ex) = r.excess_return_vs_future_pct.filter(|v| v.is_finite()) {
                    ex_sum += ex;
                    ex_n += 1;
                }
            }
            "bad" => {
                bad += 1;
                if let Some(ret) = r.realized_return_pct.filter(|v| v.is_finite()) {
                    ret_sum += ret;
                    ret_n += 1;
                    if ret > 0.0 {
                        gross_win += ret;
                    } else {
                        gross_loss += -ret;
                    }
                }
                if let Some(ex) = r.excess_return_vs_future_pct.filter(|v| v.is_finite()) {
                    ex_sum += ex;
                    ex_n += 1;
                }
            }
            _ => {}
        }
    }

    let resolved = good + bad;
    let (hit_rate, wilson_low, wilson_high) = if resolved > 0 {
        match wilson_hit_probability(good, resolved) {
            Some((pt, lo, hi)) => (Some(pt), Some(lo), Some(hi)),
            None => (None, None, None),
        }
    } else {
        (None, None, None)
    };
    let avg_return_pct = (ret_n > 0).then_some(ret_sum / (ret_n as f64));
    let avg_excess_nq_pct = (ex_n > 0).then_some(ex_sum / (ex_n as f64));
    let profit_factor = if gross_loss > 0.0 {
        Some(gross_win / gross_loss)
    } else {
        None
    };

    LedgerSliceSummary {
        total_emitted,
        pending,
        resolved,
        expired,
        good,
        bad,
        hit_rate,
        wilson_low,
        wilson_high,
        avg_return_pct,
        avg_excess_nq_pct,
        profit_factor,
    }
}

pub fn summarize_ledger_rows(rows: &[LedgerMetricRow]) -> (LedgerSliceSummary, LedgerSliceSummary) {
    let all_refs: Vec<&LedgerMetricRow> = rows.iter().collect();
    let hc_refs: Vec<&LedgerMetricRow> = rows
        .iter()
        .filter(|r| r.conformal_tier == "high_conviction")
        .collect();
    (summarize_slice(&all_refs), summarize_slice(&hc_refs))
}

pub(crate) async fn signal_ledger_handler(
    State(state): State<AppState>,
    Query(params): Query<SignalLedgerQuery>,
) -> Result<Json<SignalLedgerResponse>, (StatusCode, String)> {
    let limit = params.limit.unwrap_or(50).clamp(1, 200);
    let symbol_filter = params
        .symbol
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty());
    let tier_filter = params
        .tier
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let status_filter = params
        .status
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let metric_rows = sqlx::query(
        r#"
        SELECT id, bucket_hour, resolved_at, conformal_tier, status, realized_return_pct, excess_return_vs_future_pct
        FROM signal_ledger
        WHERE ($1::text IS NULL OR symbol = $1)
          AND ($2::text IS NULL OR conformal_tier = $2)
        "#,
    )
    .bind(&symbol_filter)
    .bind(&tier_filter)
    .fetch_all(&state.pool)
    .await
    .map_err(internal_error)?;

    let metrics_vec: Vec<LedgerMetricRow> = metric_rows
        .into_iter()
        .map(|r| LedgerMetricRow {
            id: r.get("id"),
            bucket_hour: r.get("bucket_hour"),
            resolved_at: r.get("resolved_at"),
            conformal_tier: r.get("conformal_tier"),
            status: r.get("status"),
            realized_return_pct: r.get("realized_return_pct"),
            excess_return_vs_future_pct: r.get("excess_return_vs_future_pct"),
        })
        .collect();
    let (summary, high_conviction) = summarize_ledger_rows(&metrics_vec);
    let (paper_portfolio, high_conviction_portfolio) = build_paper_portfolio_views(&metrics_vec);

    let signal_rows = sqlx::query(
        r#"
        SELECT
            id, symbol, bucket_hour, model_version, emitted_at,
            entry_price, support_price, resistance_price, hourly_atr,
            score, classification, strategy, checklist,
            conformal_tier, conformal_threshold_pct, calibrated_hit_prob, meta_prob,
            sentiment_z_score, rvol, vix_price, trailing_lead_r, days_to_earnings,
            alert_sent_at, alert_channel,
            status, resolved_at, exit_price, realized_return_pct, barrier_pct,
            horizon_bars, bars_observed, excess_return_vs_future_pct
        FROM signal_ledger
        WHERE ($1::text IS NULL OR symbol = $1)
          AND ($2::text IS NULL OR conformal_tier = $2)
          AND ($3::text IS NULL OR status = $3)
        ORDER BY bucket_hour DESC, id DESC
        LIMIT $4
        "#,
    )
    .bind(&symbol_filter)
    .bind(&tier_filter)
    .bind(&status_filter)
    .bind(limit)
    .fetch_all(&state.pool)
    .await
    .map_err(internal_error)?;

    let signals = signal_rows
        .into_iter()
        .map(|r| SignalLedgerEntry {
            id: r.get("id"),
            symbol: r.get("symbol"),
            bucket_hour: r
                .get::<DateTime<Utc>, _>("bucket_hour")
                .to_rfc3339()
                .replace("+00:00", "Z"),
            model_version: r.get("model_version"),
            emitted_at: r
                .get::<DateTime<Utc>, _>("emitted_at")
                .to_rfc3339()
                .replace("+00:00", "Z"),
            entry_price: r.get("entry_price"),
            support_price: r.get("support_price"),
            resistance_price: r.get("resistance_price"),
            hourly_atr: r.get("hourly_atr"),
            score: r.get("score"),
            classification: r.get("classification"),
            strategy: r.get("strategy"),
            checklist: r.get("checklist"),
            conformal_tier: r.get("conformal_tier"),
            conformal_threshold_pct: r.get("conformal_threshold_pct"),
            calibrated_hit_prob: r.get("calibrated_hit_prob"),
            meta_prob: r.get("meta_prob"),
            sentiment_z_score: r.get("sentiment_z_score"),
            rvol: r.get("rvol"),
            vix_price: r.get("vix_price"),
            trailing_lead_r: r.get("trailing_lead_r"),
            days_to_earnings: r.get("days_to_earnings"),
            alert_sent_at: r
                .get::<Option<DateTime<Utc>>, _>("alert_sent_at")
                .map(|t| t.to_rfc3339().replace("+00:00", "Z")),
            alert_channel: r.get("alert_channel"),
            status: r.get("status"),
            resolved_at: r
                .get::<Option<DateTime<Utc>>, _>("resolved_at")
                .map(|t| t.to_rfc3339().replace("+00:00", "Z")),
            exit_price: r.get("exit_price"),
            realized_return_pct: r.get("realized_return_pct"),
            barrier_pct: r.get("barrier_pct"),
            horizon_bars: r.get("horizon_bars"),
            bars_observed: r.get("bars_observed"),
            excess_return_vs_future_pct: r.get("excess_return_vs_future_pct"),
        })
        .collect();

    Ok(Json(SignalLedgerResponse {
        enabled: state.ledger_config.ledger_enabled,
        alerts_enabled: state.ledger_config.alerts_enabled,
        alert_format: state.ledger_config.alert_format.as_str().to_string(),
        alert_min_tier: state.ledger_config.alert_min_tier.as_str().to_string(),
        summary,
        high_conviction,
        paper_portfolio,
        high_conviction_portfolio,
        signals,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_and_url_normalization() {
        assert_eq!(
            normalize_base_url("sentiment.example.com/"),
            Some("https://sentiment.example.com".to_string())
        );
        assert_eq!(
            normalize_base_url("http://localhost:3000/"),
            Some("http://localhost:3000".to_string())
        );
        assert_eq!(normalize_base_url("   "), None);
        assert_eq!(
            AlertFormat::from_env_str("discord_dm"),
            AlertFormat::DiscordDm
        );
        assert_eq!(
            AlertFormat::from_env_str("discord"),
            AlertFormat::DiscordWebhook
        );
        assert_eq!(AlertFormat::from_env_str("slack"), AlertFormat::Slack);
        assert_eq!(
            AlertMinTier::from_env_str("standard_buy"),
            AlertMinTier::StandardBuy
        );
        assert_eq!(
            AlertMinTier::from_env_str("high_conviction"),
            AlertMinTier::HighConviction
        );
    }

    #[test]
    fn should_deliver_alert_enforces_tier_and_staleness() {
        let now = DateTime::parse_from_rfc3339("2026-12-19T16:10:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let fresh_closed = now - Duration::hours(1);
        let stale = now - Duration::hours(5);

        assert!(should_deliver_alert(
            "high_conviction",
            AlertMinTier::HighConviction,
            fresh_closed,
            now,
            2
        ));
        assert!(!should_deliver_alert(
            "standard_buy",
            AlertMinTier::HighConviction,
            fresh_closed,
            now,
            2
        ));
        assert!(should_deliver_alert(
            "standard_buy",
            AlertMinTier::StandardBuy,
            fresh_closed,
            now,
            2
        ));
        assert!(should_deliver_alert(
            "standard",
            AlertMinTier::StandardBuy,
            fresh_closed,
            now,
            2
        ));
        assert_eq!(normalize_ledger_tier(Some("standard")), "standard_buy");
        assert_eq!(normalize_ledger_tier(Some("standard_buy")), "standard_buy");
        assert_eq!(
            normalize_ledger_tier(Some("high_conviction")),
            "high_conviction"
        );
        assert_eq!(normalize_ledger_tier(Some("abstain")), "abstain");
        assert_eq!(normalize_ledger_tier(None), "standard_buy");
        assert!(!should_deliver_alert(
            "abstain",
            AlertMinTier::StandardBuy,
            fresh_closed,
            now,
            2
        ));
        assert!(!should_deliver_alert(
            "high_conviction",
            AlertMinTier::HighConviction,
            stale,
            now,
            2
        ));
    }

    #[test]
    fn build_discord_embed_contains_expected_fields_and_link() {
        let sig = AlertSignalPayload {
            id: 42,
            symbol: "NVDA".to_string(),
            bucket_hour: DateTime::parse_from_rfc3339("2026-12-19T15:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            entry_price: 130.0,
            support_price: Some(128.0),
            resistance_price: Some(138.0),
            barrier_pct: Some(2.0),
            horizon_bars: 6,
            score: 75.0,
            classification: "STRONG BUY".to_string(),
            strategy: "Long Shares / Bull Call Spread".to_string(),
            checklist: vec!["News & social cross-channel bullish consensus".to_string()],
            conformal_tier: "high_conviction".to_string(),
            calibrated_hit_prob: Some(0.64),
        };
        let embed = build_discord_embed(&sig, Some("https://sentiment.example.com"));
        assert_eq!(embed["color"], 0x10B981);
        assert_eq!(embed["url"], "https://sentiment.example.com/?symbol=NVDA");
        assert!(embed["title"]
            .as_str()
            .unwrap()
            .contains("NVDA HIGH CONVICTION"));
        let fields = embed["fields"].as_array().unwrap();
        assert!(fields[3]["value"]
            .as_str()
            .unwrap()
            .contains("Target $132.60"));
        assert!(fields[3]["value"]
            .as_str()
            .unwrap()
            .contains("Stop $127.40"));
    }

    #[test]
    fn summarize_ledger_rows_computes_metrics_and_hc_slice() {
        let t0 = DateTime::parse_from_rfc3339("2026-12-19T15:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t1 = t0 + Duration::hours(6);
        let rows = vec![
            LedgerMetricRow {
                id: 1,
                bucket_hour: t0,
                resolved_at: Some(t1),
                conformal_tier: "high_conviction".to_string(),
                status: "good".to_string(),
                realized_return_pct: Some(3.0),
                excess_return_vs_future_pct: Some(2.0),
            },
            LedgerMetricRow {
                id: 2,
                bucket_hour: t0,
                resolved_at: Some(t1),
                conformal_tier: "high_conviction".to_string(),
                status: "good".to_string(),
                realized_return_pct: Some(1.0),
                excess_return_vs_future_pct: Some(0.5),
            },
            LedgerMetricRow {
                id: 3,
                bucket_hour: t0,
                resolved_at: Some(t1),
                conformal_tier: "standard_buy".to_string(),
                status: "bad".to_string(),
                realized_return_pct: Some(-2.0),
                excess_return_vs_future_pct: Some(-1.0),
            },
            LedgerMetricRow {
                id: 4,
                bucket_hour: t0,
                resolved_at: None,
                conformal_tier: "high_conviction".to_string(),
                status: "pending".to_string(),
                realized_return_pct: None,
                excess_return_vs_future_pct: None,
            },
        ];
        let (all, hc) = summarize_ledger_rows(&rows);
        assert_eq!(all.total_emitted, 4);
        assert_eq!(all.pending, 1);
        assert_eq!(all.resolved, 3);
        assert_eq!(all.good, 2);
        assert_eq!(all.bad, 1);
        assert!((all.profit_factor.unwrap() - 2.0).abs() < 1e-9);
        assert!((all.avg_excess_nq_pct.unwrap() - 0.5).abs() < 1e-9);
        assert_eq!(hc.total_emitted, 3);
        assert_eq!(hc.resolved, 2);
        assert_eq!(hc.good, 2);
        assert!((hc.hit_rate.unwrap() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn build_paper_portfolio_views_separates_all_and_hc_slices() {
        let t0 = DateTime::parse_from_rfc3339("2026-12-19T15:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t1 = t0 + Duration::hours(6);
        let rows = vec![
            LedgerMetricRow {
                id: 1,
                bucket_hour: t0,
                resolved_at: Some(t1),
                conformal_tier: "high_conviction".to_string(),
                status: "good".to_string(),
                realized_return_pct: Some(4.1),
                excess_return_vs_future_pct: Some(2.0),
            },
            LedgerMetricRow {
                id: 2,
                bucket_hour: t0,
                resolved_at: Some(t1),
                conformal_tier: "standard_buy".to_string(),
                status: "bad".to_string(),
                realized_return_pct: Some(-1.9),
                excess_return_vs_future_pct: Some(-1.0),
            },
            LedgerMetricRow {
                id: 3,
                bucket_hour: t0,
                resolved_at: None,
                conformal_tier: "high_conviction".to_string(),
                status: "pending".to_string(),
                realized_return_pct: None,
                excess_return_vs_future_pct: None,
            },
        ];
        let (all_pf, hc_pf) = build_paper_portfolio_views(&rows);
        assert_eq!(all_pf.trades_taken, 2);
        assert_eq!(hc_pf.trades_taken, 1);
        // HC: $2,500 * 1.04 = $2,600 => $10,100
        assert!((hc_pf.final_equity - 10_100.0).abs() < 1e-6);
        // All: $2,500 * +4.0% (+$100) + $2,500 * -2.0% (-$50) => $10,050
        assert!((all_pf.final_equity - 10_050.0).abs() < 1e-6);
        assert!(!all_pf.equity_curve.is_empty());
        assert!(all_pf.equity_curve[0].ts.ends_with('Z'));
    }

    #[test]
    fn build_settlement_discord_embed_formats_outcome_and_link() {
        let t0 = DateTime::parse_from_rfc3339("2026-12-19T15:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t1 = t0 + Duration::hours(5);
        let payload = SettlementAlertPayload {
            id: 99,
            symbol: "AMD".to_string(),
            bucket_hour: t0,
            resolved_at: t1,
            status: "good".to_string(),
            conformal_tier: "high_conviction".to_string(),
            score: 72.0,
            entry_price: 120.0,
            exit_price: Some(123.6),
            realized_return_pct: Some(3.0),
            excess_return_vs_future_pct: Some(1.5),
            bars_observed: 5,
            horizon_bars: 6,
        };
        let embed = build_settlement_discord_embed(&payload, Some("https://sentiment.example.com"));
        assert_eq!(embed["color"], 0x10B981);
        assert_eq!(embed["url"], "https://sentiment.example.com/?symbol=AMD");
        assert!(embed["title"]
            .as_str()
            .unwrap()
            .contains("AMD SETTLED GOOD"));
    }

    #[test]
    fn prometheus_metrics_body_exposes_all_signal_ledger_metrics() {
        let body = prometheus_metrics_body();
        for name in [
            "signal_ledger_emitted_total{tier=\"high_conviction\"}",
            "signal_ledger_settled_total{status=\"good\"}",
            "signal_alert_deliveries_total{status=\"error\",kind=\"emission\"}",
            "signal_alert_deliveries_total{status=\"ok\",kind=\"settlement\"}",
            "signal_ledger_cycle_errors_total",
            "signal_ledger_last_cycle_success_timestamp_seconds",
            "signal_ledger_pending_signals",
            "signal_ledger_oldest_pending_age_seconds",
        ] {
            assert!(body.contains(name), "missing metric series: {name}");
        }
    }

    #[test]
    fn should_run_snapshot_scan_gates_per_closed_hour_with_grace() {
        let t = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        let mut state = LedgerScanState::default();
        let grace = DEFAULT_LEDGER_HOUR_CLOSE_GRACE_MINUTES;
        assert_eq!(grace, 16);

        // Startup always runs.
        assert!(should_run_snapshot_scan(
            t("2026-12-21T20:00:30Z"),
            state,
            grace
        ));
        state.last_scanned_hour = Some(truncate_to_utc_hour(t("2026-12-21T20:00:30Z")));
        state.scanned_after_grace = false;

        // Still before :16 grace window in same hour -> skip.
        assert!(!should_run_snapshot_scan(
            t("2026-12-21T20:15:30Z"),
            state,
            grace
        ));

        // Once >= :16 in same hour and we only scanned pre-grace -> run one confirmatory scan.
        assert!(should_run_snapshot_scan(
            t("2026-12-21T20:16:00Z"),
            state,
            grace
        ));
        state.scanned_after_grace = true;

        // Subsequent ticks in the same hour skip.
        assert!(!should_run_snapshot_scan(
            t("2026-12-21T20:20:00Z"),
            state,
            grace
        ));
        assert!(!should_run_snapshot_scan(
            t("2026-12-21T20:59:59Z"),
            state,
            grace
        ));

        // Next UTC hour triggers a fresh scan.
        assert!(should_run_snapshot_scan(
            t("2026-12-21T21:00:10Z"),
            state,
            grace
        ));

        // If startup happens at or after :16, no second scan fires in the same hour.
        let post_grace_state = LedgerScanState {
            last_scanned_hour: Some(truncate_to_utc_hour(t("2026-12-21T21:18:00Z"))),
            scanned_after_grace: true,
        };
        assert!(!should_run_snapshot_scan(
            t("2026-12-21T21:25:00Z"),
            post_grace_state,
            grace
        ));
    }
}
