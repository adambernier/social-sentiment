mod admin;
mod api_error;
mod conformal_cal;
mod docs;
mod global_context;
mod signal_ledger;

use anyhow::Result;
use axum::{
    extract::{ws::Message, ws::WebSocket, MatchedPath, Query, Request, State, WebSocketUpgrade},
    http::{HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use chrono::{DateTime, Timelike, Utc};
use serde::{Deserialize, Serialize};
use social_sentiment_core::{
    config::Config, observability::metrics_body, runtime::shutdown_signal,
};
use sqlx::{
    postgres::{PgListener, PgPoolOptions},
    PgPool, Row,
};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, RwLock};
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tracing::{error, info, warn};

use social_sentiment_math::{
    meta_model::{MetaModelWeights, META_FEATURE_COUNT, META_FEATURE_NAMES},
    scoring::refine_strategy_with_volatility_and_iv,
    volatility::{
        classify_vol_pricing_edge, classify_vol_pricing_edge_conformal, predict_6h_volatility,
        VolatilityForecastInputs, VolatilityModelWeights, VOL_FEATURE_COUNT, VOL_FEATURE_NAMES,
    },
};

const DEFAULT_STATS_CACHE_TTL_SECONDS: u64 = 15;
const DEFAULT_CONFORMAL_CACHE_TTL_SECONDS: u64 = 600;

#[derive(Debug, Deserialize)]
struct VolatilityModelFile {
    #[serde(default)]
    feature_names: Option<Vec<String>>,
    intercept: f64,
    means: Vec<f64>,
    stds: Vec<f64>,
    coefs: Vec<f64>,
    #[serde(default)]
    conformal_alpha: Option<f64>,
    #[serde(default)]
    conformal_q_log1p: Option<f64>,
}

fn load_volatility_model_from_json(raw: &str) -> Option<VolatilityModelWeights> {
    let parsed: VolatilityModelFile = serde_json::from_str(raw).ok()?;
    let names = parsed.feature_names.as_ref()?;
    if names.len() != VOL_FEATURE_COUNT
        || !names
            .iter()
            .zip(VOL_FEATURE_NAMES.iter())
            .all(|(a, b)| a == b)
    {
        return None;
    }
    if parsed.means.len() != VOL_FEATURE_COUNT
        || parsed.stds.len() != VOL_FEATURE_COUNT
        || parsed.coefs.len() != VOL_FEATURE_COUNT
    {
        return None;
    }
    let defaults = VolatilityModelWeights::default();
    let weights = VolatilityModelWeights {
        intercept: parsed.intercept,
        means: parsed.means.try_into().ok()?,
        stds: parsed.stds.try_into().ok()?,
        coefs: parsed.coefs.try_into().ok()?,
        conformal_alpha: parsed.conformal_alpha.unwrap_or(defaults.conformal_alpha),
        conformal_q_log1p: parsed
            .conformal_q_log1p
            .unwrap_or(defaults.conformal_q_log1p),
    };
    weights.is_valid().then_some(weights)
}

fn load_volatility_model_from_env() -> (VolatilityModelWeights, &'static str) {
    let Some(path) = std::env::var("VOLATILITY_MODEL_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return (VolatilityModelWeights::default(), "default");
    };
    match std::fs::read_to_string(&path) {
        Ok(raw) => match load_volatility_model_from_json(&raw) {
            Some(weights) => {
                info!(path = %path, "loaded calibrated 6h volatility model weights");
                (weights, "calibrated_file")
            }
            None => {
                warn!(path = %path, "invalid volatility model file; falling back to default weights");
                (VolatilityModelWeights::default(), "default")
            }
        },
        Err(error) => {
            warn!(path = %path, %error, "failed to read volatility model file; falling back to default weights");
            (VolatilityModelWeights::default(), "default")
        }
    }
}

#[derive(Debug, Deserialize)]
struct MetaModelFile {
    #[serde(default)]
    feature_names: Option<Vec<String>>,
    intercept: f64,
    means: Vec<f64>,
    stds: Vec<f64>,
    coefs: Vec<f64>,
}

fn load_meta_model_from_json(raw: &str) -> Option<MetaModelWeights> {
    let parsed: MetaModelFile = serde_json::from_str(raw).ok()?;
    let names = parsed.feature_names.as_ref()?;
    if names.len() != META_FEATURE_COUNT
        || !names
            .iter()
            .zip(META_FEATURE_NAMES.iter())
            .all(|(a, b)| a == b)
    {
        return None;
    }
    if parsed.means.len() != META_FEATURE_COUNT
        || parsed.stds.len() != META_FEATURE_COUNT
        || parsed.coefs.len() != META_FEATURE_COUNT
    {
        return None;
    }
    let weights = MetaModelWeights {
        intercept: parsed.intercept,
        means: parsed.means.try_into().ok()?,
        stds: parsed.stds.try_into().ok()?,
        coefs: parsed.coefs.try_into().ok()?,
    };
    weights.is_valid().then_some(weights)
}

fn load_meta_model_from_env() -> (Option<MetaModelWeights>, &'static str) {
    let Some(path) = std::env::var("META_MODEL_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return (Some(MetaModelWeights::default()), "default");
    };
    if matches!(
        path.to_ascii_lowercase().as_str(),
        "none" | "off" | "disabled"
    ) {
        return (None, "disabled");
    }
    match std::fs::read_to_string(&path) {
        Ok(raw) => match load_meta_model_from_json(&raw) {
            Some(weights) => {
                info!(path = %path, "loaded shadow-mode meta-labeling model weights");
                (Some(weights), "calibrated_file")
            }
            None => {
                warn!(path = %path, "invalid meta-model file; falling back to default weights");
                (Some(MetaModelWeights::default()), "default")
            }
        },
        Err(error) => {
            warn!(path = %path, %error, "failed to read meta-model file; falling back to default weights");
            (Some(MetaModelWeights::default()), "default")
        }
    }
}

#[derive(Clone)]
pub(crate) struct TtlCache<T> {
    ttl: Duration,
    entry: Arc<RwLock<Option<(Instant, T)>>>,
}

impl<T: Clone> TtlCache<T> {
    fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entry: Arc::new(RwLock::new(None)),
        }
    }

    async fn get(&self) -> Option<T> {
        self.get_at(Instant::now()).await
    }

    async fn get_at(&self, now: Instant) -> Option<T> {
        if self.ttl.is_zero() {
            return None;
        }
        let guard = self.entry.read().await;
        guard
            .as_ref()
            .filter(|(inserted_at, _)| now.saturating_duration_since(*inserted_at) < self.ttl)
            .map(|(_, value)| value.clone())
    }

    async fn set(&self, value: T) {
        self.set_at(Instant::now(), value).await;
    }

    async fn set_at(&self, now: Instant, value: T) {
        if self.ttl.is_zero() {
            return;
        }
        let mut guard = self.entry.write().await;
        *guard = Some((now, value));
    }

    pub(crate) async fn invalidate(&self) {
        let mut guard = self.entry.write().await;
        *guard = None;
    }
}

fn stats_cache_ttl_from_env() -> Duration {
    let seconds = std::env::var("API_STATS_CACHE_TTL_SECONDS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_STATS_CACHE_TTL_SECONDS);
    Duration::from_secs(seconds)
}

fn conformal_cache_ttl_from_env() -> Duration {
    let seconds = std::env::var("API_CONFORMAL_CACHE_TTL_SECONDS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_CONFORMAL_CACHE_TTL_SECONDS);
    Duration::from_secs(seconds)
}

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) pool: PgPool,
    post_events: broadcast::Sender<String>,
    vix_symbol: String,
    pub(crate) admin_api_key: String,
    pub(crate) global_context_enabled: bool,
    pub(crate) leaderboard_cache: TtlCache<Vec<LeaderboardEntry>>,
    sources_cache: TtlCache<Vec<SourceHealth>>,
    conformal_cache: TtlCache<conformal_cal::ConformalCalibrationSnapshot>,
    pub(crate) conformal_sentiment_cache: conformal_cal::ConformalSentimentCache,
    pub(crate) ledger_config: signal_ledger::SignalLedgerConfig,
    pub(crate) vol_model: VolatilityModelWeights,
    pub(crate) vol_model_source: &'static str,
    pub(crate) meta_model: Option<MetaModelWeights>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct PostResponse {
    id: String,
    symbol: String,
    platform: String,
    text: String,
    timestamp: DateTime<Utc>,
    sentiment: String,
    scores: serde_json::Value,
    topic_id: Option<i32>,
    topic_label: Option<String>,
    scored_at: DateTime<Utc>,
    engagement: i32,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct TopicStats {
    topic_label: Option<String>,
    count: i64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct SentimentStats {
    sentiment: String,
    count: i64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct LeaderboardEntry {
    symbol: String,
    post_count_4h: i64,
    sentiment_index_4h: f64,
    sentiment_ci_low_4h: Option<f64>,
    sentiment_ci_high_4h: Option<f64>,
    sentiment_half_width_4h: Option<f64>,
    sentiment_significant_4h: bool,
    sentiment_bound_method_4h: Option<String>,
    buzz_z: Option<f64>,
    baseline_hourly: f64,
    baseline_samples: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    setup_score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    setup_classification: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trailing_lead_r: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_6h_range_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_6h_range_low_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_6h_range_high_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vol_regime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    implied_6h_range_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    atm_iv_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vol_edge_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vol_pricing_edge: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vol_pricing_edge_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    put_call_volume_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    days_to_earnings: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    has_recent_8k: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    has_recent_insider_buy: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct SourceHealth {
    platform: String,
    posts_1h: i64,
    posts_24h: i64,
    last_ingest: Option<DateTime<Utc>>,
    age_seconds: Option<f64>,
    baseline_per_hour: Option<f64>,
    status: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct MarketQuote {
    symbol: String,
    timestamp: DateTime<Utc>,
    price: f64,
    volume: i64,
    market_session: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct MarketDelta {
    symbol: String,
    reference_price: f64,
    latest_price: f64,
    pct_change: f64,
    abs_change: f64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct StockMetricsResponse {
    symbol: String,
    pe_ratio: Option<f64>,
    beta: Option<f64>,
    avg_return_1y: Option<f64>,
    inflation_adj_return_1y: Option<f64>,
    pe_relative_sector: Option<f64>,
    beta_relative_sector: Option<f64>,
    return_relative_sector: Option<f64>,
    updated_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, Deserialize)]
struct DashboardResponse {
    sentiment_stats: Vec<SentimentStats>,
    topic_stats: Vec<TopicStats>,
    posts: Vec<PostResponse>,
    market_data: Vec<MarketQuote>,
    latest_quote: Option<MarketQuote>,
    metrics_data: Option<StockMetricsResponse>,
    primary_delta: Option<MarketDelta>,
    primary_future_symbol: Option<String>,
    primary_future_quote: Option<MarketQuote>,
    primary_future_delta: Option<MarketDelta>,
    primary_future_market_data: Vec<MarketQuote>,
    vix_quote: Option<MarketQuote>,
    vix_delta: Option<MarketDelta>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct CorrelationBucket {
    timestamp: String,
    positive: i64,
    neutral: i64,
    negative: i64,
    #[serde(rename = "priceChange")]
    price_change: Option<f64>,
    #[serde(rename = "pricePct")]
    price_pct: Option<f64>,
    #[serde(rename = "futureChange")]
    future_change: Option<f64>,
    #[serde(rename = "futurePct")]
    future_pct: Option<f64>,
    #[serde(rename = "isMarketOpen")]
    is_market_open: bool,
    #[serde(rename = "sentimentIndex")]
    sentiment_index: f64,
    #[serde(rename = "sentimentSMA")]
    sentiment_sma: f64,
    #[serde(rename = "rawPrice")]
    raw_price: Option<f64>,
    #[serde(rename = "buySignal")]
    buy_signal: Option<bool>,
    #[serde(rename = "signalQuality")]
    signal_quality: Option<String>,
    #[serde(rename = "buyScore")]
    buy_score: Option<f64>,
    #[serde(rename = "supportPrice")]
    support_price: Option<f64>,
    #[serde(rename = "supportPct")]
    support_pct: Option<f64>,
    #[serde(rename = "resistancePrice")]
    resistance_price: Option<f64>,
    #[serde(rename = "resistancePct")]
    resistance_pct: Option<f64>,
    #[serde(rename = "sentimentMACD")]
    sentiment_macd: Option<f64>,
    #[serde(rename = "sentimentSignal")]
    sentiment_signal: Option<f64>,
    #[serde(rename = "sentimentHist")]
    sentiment_hist: Option<f64>,
    #[serde(rename = "sentimentCiLow")]
    sentiment_ci_low: Option<f64>,
    #[serde(rename = "sentimentCiHigh")]
    sentiment_ci_high: Option<f64>,
    #[serde(rename = "sentimentHalfWidth")]
    sentiment_half_width: Option<f64>,
    #[serde(rename = "sentimentSignificant")]
    sentiment_significant: Option<bool>,
    #[serde(rename = "sentimentBoundMethod")]
    sentiment_bound_method: Option<String>,
    #[serde(rename = "signalReturnPct")]
    signal_return_pct: Option<f64>,
    #[serde(rename = "signalBarrierPct")]
    signal_barrier_pct: Option<f64>,
    #[serde(rename = "signalHorizonBars")]
    signal_horizon_bars: Option<usize>,
    #[serde(rename = "effectiveSampleSize")]
    effective_sample_size: Option<f64>,
    #[serde(rename = "sentimentZScore")]
    sentiment_z_score: Option<f64>,
    #[serde(rename = "rvol", skip_serializing_if = "Option::is_none")]
    rvol: Option<f64>,
    #[serde(rename = "newsSentiment", skip_serializing_if = "Option::is_none")]
    news_sentiment: Option<f64>,
    #[serde(rename = "socialSentiment", skip_serializing_if = "Option::is_none")]
    social_sentiment: Option<f64>,
    #[serde(rename = "daysToEarnings", skip_serializing_if = "Option::is_none")]
    days_to_earnings: Option<i32>,
    #[serde(rename = "trailingLeadR", skip_serializing_if = "Option::is_none")]
    trailing_lead_r: Option<f64>,
    #[serde(rename = "conformalTier", skip_serializing_if = "Option::is_none")]
    conformal_tier: Option<String>,
    #[serde(
        rename = "conformalThresholdPct",
        skip_serializing_if = "Option::is_none"
    )]
    conformal_threshold_pct: Option<f64>,
    #[serde(rename = "calibratedHitProb", skip_serializing_if = "Option::is_none")]
    calibrated_hit_prob: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct EarningsInfo {
    #[serde(rename = "reportDate")]
    report_date: String,
    #[serde(rename = "reportHour")]
    report_hour: Option<String>,
    #[serde(rename = "daysUntil")]
    days_until: i32,
    #[serde(rename = "epsEstimate")]
    eps_estimate: Option<f64>,
    quarter: Option<i16>,
    #[serde(rename = "fiscalYear")]
    fiscal_year: Option<i16>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct SecFilingSummary {
    #[serde(rename = "accessionNumber")]
    accession_number: String,
    #[serde(rename = "formType")]
    form_type: String,
    #[serde(rename = "acceptedAt")]
    accepted_at: String,
    items: Vec<String>,
    #[serde(rename = "filingUrl")]
    filing_url: String,
    #[serde(rename = "insiderName", skip_serializing_if = "Option::is_none")]
    insider_name: Option<String>,
    #[serde(rename = "insiderTitle", skip_serializing_if = "Option::is_none")]
    insider_title: Option<String>,
    #[serde(rename = "transactionCode", skip_serializing_if = "Option::is_none")]
    transaction_code: Option<String>,
    #[serde(rename = "is10b51", skip_serializing_if = "Option::is_none")]
    is_10b5_1: Option<bool>,
    #[serde(rename = "dollarValue", skip_serializing_if = "Option::is_none")]
    dollar_value: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct CalibrationEntry {
    platform: String,
    total_labeled: i64,
    agreed: i64,
    disagreed: i64,
    agreement_rate: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ClosedRegion {
    start: String,
    end: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct LagSweepValue {
    lag: i32,
    r: f64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct VolatilityForecastResponse {
    #[serde(rename = "expected6hRangePct")]
    expected_6h_range_pct: f64,
    #[serde(
        rename = "expected6hRangeLowPct",
        skip_serializing_if = "Option::is_none"
    )]
    expected_6h_range_low_pct: Option<f64>,
    #[serde(
        rename = "expected6hRangeHighPct",
        skip_serializing_if = "Option::is_none"
    )]
    expected_6h_range_high_pct: Option<f64>,
    #[serde(rename = "conformalAlpha", skip_serializing_if = "Option::is_none")]
    conformal_alpha: Option<f64>,
    #[serde(rename = "expected6hMoveDollars")]
    expected_6h_move_dollars: Option<f64>,
    #[serde(rename = "trailingExpected6hPct")]
    trailing_expected_6h_pct: Option<f64>,
    #[serde(rename = "volExpansionRatio")]
    vol_expansion_ratio: Option<f64>,
    regime: String,
    #[serde(rename = "regimeLabel")]
    regime_label: String,
    color: String,
    drivers: Vec<String>,
    #[serde(rename = "modelSource")]
    model_source: String,
    #[serde(rename = "implied6hRangePct", skip_serializing_if = "Option::is_none")]
    implied_6h_range_pct: Option<f64>,
    #[serde(rename = "atmIvPct", skip_serializing_if = "Option::is_none")]
    atm_iv_pct: Option<f64>,
    #[serde(rename = "volEdgeRatio", skip_serializing_if = "Option::is_none")]
    vol_edge_ratio: Option<f64>,
    #[serde(rename = "volPricingEdge", skip_serializing_if = "Option::is_none")]
    vol_pricing_edge: Option<String>,
    #[serde(
        rename = "volPricingEdgeLabel",
        skip_serializing_if = "Option::is_none"
    )]
    vol_pricing_edge_label: Option<String>,
    #[serde(rename = "putCallVolumeRatio", skip_serializing_if = "Option::is_none")]
    put_call_volume_ratio: Option<f64>,
    #[serde(rename = "optionsExpiration", skip_serializing_if = "Option::is_none")]
    options_expiration: Option<String>,
    #[serde(rename = "optionsDteDays", skip_serializing_if = "Option::is_none")]
    options_dte_days: Option<i32>,
}

#[derive(Debug, Clone)]
struct LatestOptionsImplied {
    expiration_date: chrono::NaiveDate,
    dte_days: i32,
    atm_iv: Option<f64>,
    implied_6h_range_pct: Option<f64>,
    put_call_volume_ratio: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct OpportunityResponse {
    score: f64,
    classification: String,
    color: String,
    strategy: String,
    description: String,
    checklist: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct CorrelationResponse {
    data: Vec<CorrelationBucket>,
    #[serde(rename = "closedRegions")]
    closed_regions: Vec<ClosedRegion>,
    #[serde(rename = "supportPrice")]
    support_price: f64,
    #[serde(rename = "supportPct")]
    support_pct: f64,
    #[serde(rename = "resistancePrice")]
    resistance_price: f64,
    #[serde(rename = "resistancePct")]
    resistance_pct: f64,
    #[serde(rename = "maxR")]
    max_r: f64,
    #[serde(rename = "bestLag")]
    best_lag: i32,
    #[serde(rename = "lagSweeps")]
    lag_sweeps: Vec<LagSweepValue>,
    #[serde(rename = "correlationText")]
    correlation_text: String,
    #[serde(rename = "correlationStrength")]
    correlation_strength: String,
    opportunity: Option<OpportunityResponse>,
    #[serde(rename = "coverageStart")]
    coverage_start: Option<String>,
    #[serde(rename = "coverageEnd")]
    coverage_end: String,
    #[serde(rename = "coverageComplete")]
    coverage_complete: bool,
    #[serde(rename = "coverageMode")]
    coverage_mode: String,
    #[serde(rename = "coverageNotice")]
    coverage_notice: Option<String>,
    #[serde(rename = "nextEarnings", skip_serializing_if = "Option::is_none")]
    next_earnings: Option<EarningsInfo>,
    #[serde(
        rename = "recentSecFilings",
        skip_serializing_if = "Vec::is_empty",
        default
    )]
    recent_sec_filings: Vec<SecFilingSummary>,
    #[serde(
        rename = "conformalCalibration",
        skip_serializing_if = "Option::is_none"
    )]
    conformal_calibration: Option<conformal_cal::ConformalCalibrationSummary>,
    #[serde(rename = "volatilityForecast", skip_serializing_if = "Option::is_none")]
    volatility_forecast: Option<VolatilityForecastResponse>,
}

#[derive(Debug, Deserialize)]
struct DashboardQueryParams {
    symbol: Option<String>,
    hours: Option<i64>,
    platform: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CorrelationQueryParams {
    symbol: Option<String>,
    hours: Option<i64>,
    platform: Option<String>,
    topic: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PostsQueryParams {
    symbol: Option<String>,
    platform: Option<String>,
    sentiment: Option<String>,
    topic: Option<String>,
    hour: Option<String>,
    start_time: Option<DateTime<Utc>>,
    end_time: Option<DateTime<Utc>>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct MarketQueryParams {
    symbol: String,
    hours: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct SymbolQueryParams {
    symbol: String,
}

#[derive(Debug, Deserialize)]
struct MarketDeltaQueryParams {
    symbol: String,
    since: DateTime<Utc>,
}

async fn health_handler(State(state): State<AppState>) -> (StatusCode, Json<serde_json::Value>) {
    match sqlx::query_scalar::<_, i32>("SELECT 1")
        .fetch_one(&state.pool)
        .await
    {
        Ok(_) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "status": "healthy",
                "database": "connected"
            })),
        ),
        Err(error) => {
            error!(%error, "health check database query failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "status": "unhealthy",
                    "database": "unavailable"
                })),
            )
        }
    }
}

fn cors_layer_from_env() -> Option<CorsLayer> {
    let origins = std::env::var("CORS_ALLOW_ORIGINS")
        .unwrap_or_default()
        .split(',')
        .filter_map(|origin| {
            let origin = origin.trim();
            (!origin.is_empty())
                .then(|| origin.parse::<HeaderValue>().ok())
                .flatten()
        })
        .collect::<Vec<_>>();
    (!origins.is_empty()).then(|| {
        CorsLayer::new()
            .allow_origin(AllowOrigin::list(origins))
            .allow_methods(Any)
            .allow_headers(Any)
    })
}

const HTTP_DURATION_BUCKETS: [f64; 9] = [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 5.0];

struct HttpDurationHist {
    buckets: [u64; HTTP_DURATION_BUCKETS.len()],
    count: u64,
    sum: f64,
}

impl Default for HttpDurationHist {
    fn default() -> Self {
        Self {
            buckets: [0; HTTP_DURATION_BUCKETS.len()],
            count: 0,
            sum: 0.0,
        }
    }
}

static HTTP_REQUEST_DURATION: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<(String, String), HttpDurationHist>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

async fn track_http_metrics(req: Request, next: Next) -> Response {
    let method = req.method().as_str().to_owned();
    let handler = req
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_owned())
        .unwrap_or_else(|| "unmatched".to_owned());
    let start = Instant::now();
    let response = next.run(req).await;
    // Skip /metrics and WebSocket upgrades so scrape/long-lived sockets don't skew API latency.
    if !matches!(handler.as_str(), "/metrics" | "/api/stats/stream" | "/ws") {
        let elapsed = start.elapsed().as_secs_f64();
        if let Ok(mut map) = HTTP_REQUEST_DURATION.lock() {
            let entry = map.entry((method, handler)).or_default();
            for (idx, bound) in HTTP_DURATION_BUCKETS.iter().enumerate() {
                if elapsed <= *bound {
                    entry.buckets[idx] += 1;
                }
            }
            entry.count += 1;
            entry.sum += elapsed;
        }
    }
    response
}

fn http_duration_metrics_body() -> String {
    let mut out = String::from(
        "# HELP http_request_duration_seconds HTTP request duration in seconds.\n\
         # TYPE http_request_duration_seconds histogram\n",
    );
    let Ok(map) = HTTP_REQUEST_DURATION.lock() else {
        return out;
    };
    let mut keys: Vec<_> = map.keys().collect();
    keys.sort();
    for key in keys {
        let hist = &map[key];
        let (method, handler) = key;
        for (idx, bound) in HTTP_DURATION_BUCKETS.iter().enumerate() {
            out.push_str(&format!(
                "http_request_duration_seconds_bucket{{method=\"{method}\",handler=\"{handler}\",le=\"{bound}\"}} {}\n",
                hist.buckets[idx]
            ));
        }
        out.push_str(&format!(
            "http_request_duration_seconds_bucket{{method=\"{method}\",handler=\"{handler}\",le=\"+Inf\"}} {}\n\
             http_request_duration_seconds_sum{{method=\"{method}\",handler=\"{handler}\"}} {:.6}\n\
             http_request_duration_seconds_count{{method=\"{method}\",handler=\"{handler}\"}} {}\n",
            hist.count, hist.sum, hist.count
        ));
    }
    out
}

async fn prometheus_handler() -> impl IntoResponse {
    let mut body = metrics_body("api");
    body.push_str(&http_duration_metrics_body());
    body.push_str(&signal_ledger::prometheus_metrics_body());
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
}

fn internal_error(error: sqlx::Error) -> (StatusCode, String) {
    error!(%error, "database query failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "database query failed".to_string(),
    )
}

fn validated_hours(hours: Option<i64>) -> Result<i64, (StatusCode, String)> {
    let hours = hours.unwrap_or(24);
    if !(1..=8760).contains(&hours) {
        return Err((
            StatusCode::BAD_REQUEST,
            "hours must be between 1 and 8760".to_string(),
        ));
    }
    Ok(hours)
}

#[allow(dead_code)]
fn market_delta(quotes: &[MarketQuote]) -> Option<MarketDelta> {
    let first = quotes.first()?;
    let last = quotes.last()?;
    let abs_change = last.price - first.price;
    let pct_change = if first.price == 0.0 {
        0.0
    } else {
        abs_change / first.price * 100.0
    };
    Some(MarketDelta {
        symbol: last.symbol.clone(),
        reference_price: first.price,
        latest_price: last.price,
        pct_change,
        abs_change,
    })
}

async fn fetch_market_series(
    pool: &PgPool,
    symbol: &str,
    cutoff: DateTime<Utc>,
) -> Result<Vec<MarketQuote>, (StatusCode, String)> {
    let rows = sqlx::query(
        r#"
        SELECT symbol, timestamp, price, volume, market_session
        FROM stock_quotes
        WHERE symbol = $1 AND timestamp >= $2
        ORDER BY timestamp ASC
        "#,
    )
    .bind(symbol)
    .bind(cutoff)
    .fetch_all(pool)
    .await
    .map_err(internal_error)?;

    Ok(rows
        .into_iter()
        .map(|row| MarketQuote {
            symbol: row.get("symbol"),
            timestamp: row.get("timestamp"),
            price: row.get("price"),
            volume: row.get("volume"),
            market_session: row.get("market_session"),
        })
        .collect())
}

async fn fetch_market_snapshot(
    pool: &PgPool,
    symbol: &str,
) -> Result<Option<(MarketQuote, MarketDelta)>, (StatusCode, String)> {
    let row = sqlx::query(
        r#"
        SELECT
            latest.symbol,
            latest.timestamp,
            latest.price,
            latest.volume,
            latest.market_session,
            COALESCE(
                previous_session.price,
                latest_session.price,
                oldest.price,
                latest.price
            ) AS reference_price
        FROM (
            SELECT symbol, timestamp, price, volume, market_session
            FROM stock_quotes
            WHERE symbol = $1
            ORDER BY timestamp DESC
            LIMIT 1
        ) AS latest
        LEFT JOIN LATERAL (
            SELECT timestamp, price
            FROM stock_quotes
            WHERE symbol = $1
              AND market_session = CASE WHEN RIGHT($1, 2) = '=F' THEN 'futures_open' ELSE 'regular' END
            ORDER BY timestamp DESC
            LIMIT 1
        ) AS latest_session ON TRUE
        LEFT JOIN LATERAL (
            SELECT price
            FROM stock_quotes
            WHERE symbol = $1
              AND market_session = CASE WHEN RIGHT($1, 2) = '=F' THEN 'futures_open' ELSE 'regular' END
              AND timestamp < latest_session.timestamp - INTERVAL '12 hours'
            ORDER BY timestamp DESC
            LIMIT 1
        ) AS previous_session ON TRUE
        LEFT JOIN LATERAL (
            SELECT price
            FROM stock_quotes
            WHERE symbol = $1
            ORDER BY timestamp ASC
            LIMIT 1
        ) AS oldest ON latest_session.timestamp IS NULL
        "#,
    )
    .bind(symbol)
    .fetch_optional(pool)
    .await
    .map_err(internal_error)?;

    let Some(r) = row else {
        return Ok(None);
    };

    let sym: String = r.get("symbol");
    let timestamp: DateTime<Utc> = r.get("timestamp");
    let price: f64 = r.get("price");
    let volume: i64 = r.get("volume");
    let market_session: String = r.get("market_session");
    let reference_price: Option<f64> = r.get("reference_price");

    let quote = MarketQuote {
        symbol: sym.clone(),
        timestamp,
        price,
        volume,
        market_session,
    };

    let delta = reference_price.map(|ref_price| {
        let abs_change = price - ref_price;
        let pct_change = if ref_price != 0.0 {
            abs_change / ref_price * 100.0
        } else {
            0.0
        };
        MarketDelta {
            symbol: sym,
            reference_price: ref_price,
            latest_price: price,
            pct_change,
            abs_change,
        }
    });

    Ok(Some((
        quote,
        delta.unwrap_or(MarketDelta {
            symbol: symbol.to_string(),
            reference_price: price,
            latest_price: price,
            pct_change: 0.0,
            abs_change: 0.0,
        }),
    )))
}

async fn tracked_symbols_handler(
    State(state): State<AppState>,
) -> Result<Json<Vec<String>>, (StatusCode, String)> {
    let rows = sqlx::query("SELECT symbol FROM tracked_symbols WHERE is_active ORDER BY symbol")
        .fetch_all(&state.pool)
        .await
        .map_err(internal_error)?;

    let symbols: Vec<String> = rows.into_iter().map(|r| r.get("symbol")).collect();
    Ok(Json(symbols))
}

const SENTIMENT_STATS_SQL: &str = r#"
    WITH cutoff_hour AS (
        SELECT date_trunc('hour', $1::TIMESTAMPTZ, 'UTC') AS start_hour
    ),
    canonical_by_bucket AS (
        SELECT
            symbol,
            bucket_hour,
            SUM(positive_count)::BIGINT AS positive_count,
            SUM(neutral_count)::BIGINT AS neutral_count,
            SUM(negative_count)::BIGINT AS negative_count
        FROM hourly_sentiment_facts, cutoff_hour
        WHERE bucket_hour >= cutoff_hour.start_hour
          AND ($2::TEXT IS NULL OR symbol = $2)
          AND ($3::TEXT IS NULL OR platform = $3)
        GROUP BY symbol, bucket_hour
    ),
    legacy_by_bucket AS (
        SELECT
            l.positive_count::BIGINT AS positive_count,
            l.neutral_count::BIGINT AS neutral_count,
            l.negative_count::BIGINT AS negative_count
        FROM hourly_sentiment_agg AS l, cutoff_hour
        WHERE $3::TEXT IS NULL
          AND l.bucket_hour >= cutoff_hour.start_hour
          AND ($2::TEXT IS NULL OR l.symbol = $2)
          AND NOT EXISTS (
              SELECT 1
              FROM canonical_by_bucket AS c
              WHERE c.symbol = l.symbol
                AND c.bucket_hour = l.bucket_hour
          )
    ),
    cold_totals AS (
        SELECT 'positive'::TEXT AS sentiment, COALESCE(SUM(positive_count), 0)::BIGINT AS count
        FROM canonical_by_bucket
        UNION ALL
        SELECT 'neutral'::TEXT, COALESCE(SUM(neutral_count), 0)::BIGINT
        FROM canonical_by_bucket
        UNION ALL
        SELECT 'negative'::TEXT, COALESCE(SUM(negative_count), 0)::BIGINT
        FROM canonical_by_bucket
        UNION ALL
        SELECT 'positive'::TEXT, COALESCE(SUM(positive_count), 0)::BIGINT
        FROM legacy_by_bucket
        UNION ALL
        SELECT 'neutral'::TEXT, COALESCE(SUM(neutral_count), 0)::BIGINT
        FROM legacy_by_bucket
        UNION ALL
        SELECT 'negative'::TEXT, COALESCE(SUM(negative_count), 0)::BIGINT
        FROM legacy_by_bucket
    ),
    hot_totals AS (
        SELECT sentiment, COUNT(*)::BIGINT AS count
        FROM posts
        WHERE timestamp >= $1
          AND ($2::TEXT IS NULL OR symbol = $2)
          AND ($3::TEXT IS NULL OR platform = $3)
        GROUP BY sentiment
    )
    SELECT sentiment, SUM(count)::BIGINT AS count
    FROM (
        SELECT sentiment, count FROM cold_totals
        UNION ALL
        SELECT sentiment, count FROM hot_totals
    ) AS combined
    GROUP BY sentiment
    HAVING SUM(count) > 0
"#;

const TOPIC_STATS_SQL: &str = r#"
    WITH cutoff_hour AS (
        SELECT date_trunc('hour', $1::TIMESTAMPTZ, 'UTC') AS start_hour
    ),
    cold_topics AS (
        SELECT
            NULLIF(topic_label, 'Unassigned') AS topic_label,
            SUM(post_count)::BIGINT AS count
        FROM hourly_sentiment_facts, cutoff_hour
        WHERE bucket_hour >= cutoff_hour.start_hour
          AND ($2::TEXT IS NULL OR symbol = $2)
          AND ($3::TEXT IS NULL OR platform = $3)
        GROUP BY NULLIF(topic_label, 'Unassigned')
    ),
    hot_topics AS (
        SELECT
            topic_label,
            COUNT(*)::BIGINT AS count
        FROM posts
        WHERE timestamp >= $1
          AND ($2::TEXT IS NULL OR symbol = $2)
          AND ($3::TEXT IS NULL OR platform = $3)
        GROUP BY topic_label
    )
    SELECT topic_label, SUM(count)::BIGINT AS count
    FROM (
        SELECT topic_label, count FROM cold_topics
        UNION ALL
        SELECT topic_label, count FROM hot_topics
    ) AS combined
    GROUP BY topic_label
    ORDER BY count DESC
"#;

const LEADERBOARD_SQL: &str = r#"
    WITH bounds AS (
        SELECT
            NOW() - INTERVAL '28 days' AS baseline_start,
            date_trunc('hour', NOW() - INTERVAL '28 days', 'UTC') AS baseline_start_hour,
            NOW() - INTERVAL '4 hours' AS current_start,
            date_trunc('hour', NOW() - INTERVAL '4 hours', 'UTC') AS current_start_hour
    ),
    current_stats AS (
        SELECT p.symbol,
               COUNT(*)::BIGINT AS post_count_4h,
               COUNT(*) FILTER (WHERE p.sentiment = 'positive')::BIGINT AS positive_count_4h,
               COUNT(*) FILTER (WHERE p.sentiment = 'negative')::BIGINT AS negative_count_4h,
               (COUNT(*) FILTER (WHERE p.sentiment = 'positive')
                - COUNT(*) FILTER (WHERE p.sentiment = 'negative'))::DOUBLE PRECISION
                 / NULLIF(COUNT(*), 0) AS sentiment_index_4h
        FROM posts AS p, bounds
        WHERE p.timestamp >= bounds.current_start
        GROUP BY p.symbol
    ),
    canonical_hourly AS (
        SELECT
            f.symbol,
            f.bucket_hour,
            SUM(f.post_count)::DOUBLE PRECISION AS post_count
        FROM hourly_sentiment_facts AS f, bounds
        WHERE f.bucket_hour >= bounds.baseline_start_hour
          AND f.bucket_hour < bounds.current_start_hour
        GROUP BY f.symbol, f.bucket_hour
    ),
    legacy_hourly AS (
        SELECT
            l.symbol,
            l.bucket_hour,
            (l.positive_count + l.neutral_count + l.negative_count)::DOUBLE PRECISION AS post_count
        FROM hourly_sentiment_agg AS l, bounds
        WHERE l.bucket_hour >= bounds.baseline_start_hour
          AND l.bucket_hour < bounds.current_start_hour
          AND NOT EXISTS (
              SELECT 1
              FROM canonical_hourly AS c
              WHERE c.symbol = l.symbol
                AND c.bucket_hour = l.bucket_hour
          )
    ),
    hot_hourly AS (
        SELECT
            p.symbol,
            date_trunc('hour', p.timestamp, 'UTC') AS bucket_hour,
            COUNT(*)::DOUBLE PRECISION AS post_count
        FROM posts AS p, bounds
        WHERE p.timestamp >= bounds.baseline_start
          AND p.timestamp < bounds.current_start
        GROUP BY p.symbol, date_trunc('hour', p.timestamp, 'UTC')
    ),
    hourly_counts AS (
        SELECT symbol, bucket_hour, SUM(post_count)::DOUBLE PRECISION AS post_count
        FROM (
            SELECT symbol, bucket_hour, post_count FROM canonical_hourly
            UNION ALL
            SELECT symbol, bucket_hour, post_count FROM legacy_hourly
            UNION ALL
            SELECT symbol, bucket_hour, post_count FROM hot_hourly
        ) AS combined_hourly
        GROUP BY symbol, bucket_hour
    ),
    baseline AS (
        SELECT symbol,
               AVG(post_count)::DOUBLE PRECISION AS mean_hourly,
               STDDEV_SAMP(post_count)::DOUBLE PRECISION AS stddev_hourly,
               COUNT(*)::BIGINT AS sample_count
        FROM hourly_counts
        GROUP BY symbol
    )
    SELECT universe.symbol,
           COALESCE(current_stats.post_count_4h, 0)::BIGINT AS post_count_4h,
           COALESCE(current_stats.positive_count_4h, 0)::BIGINT AS positive_count_4h,
           COALESCE(current_stats.negative_count_4h, 0)::BIGINT AS negative_count_4h,
           COALESCE(current_stats.sentiment_index_4h, 0.0)::DOUBLE PRECISION AS sentiment_index_4h,
           CASE
               WHEN baseline.sample_count < 8 OR baseline.stddev_hourly IS NULL
                    OR baseline.stddev_hourly = 0 THEN NULL
               ELSE (((COALESCE(current_stats.post_count_4h, 0) / 4.0)
                     - baseline.mean_hourly) / baseline.stddev_hourly)::DOUBLE PRECISION
           END AS buzz_z,
           COALESCE(baseline.mean_hourly, 0.0)::DOUBLE PRECISION AS baseline_hourly,
           COALESCE(baseline.sample_count, 0)::BIGINT AS baseline_samples
    FROM tracked_symbols AS universe
    LEFT JOIN current_stats USING (symbol)
    LEFT JOIN baseline USING (symbol)
    WHERE universe.is_active
    ORDER BY buzz_z DESC NULLS LAST, post_count_4h DESC, universe.symbol
"#;

async fn fetch_sentiment_stats(
    pool: &PgPool,
    symbol: Option<&str>,
    platform: Option<&str>,
    cutoff: DateTime<Utc>,
) -> Result<Vec<SentimentStats>, (StatusCode, String)> {
    let rows = sqlx::query(SENTIMENT_STATS_SQL)
        .bind(cutoff)
        .bind(symbol)
        .bind(platform)
        .fetch_all(pool)
        .await
        .map_err(internal_error)?;

    Ok(rows
        .into_iter()
        .map(|row| SentimentStats {
            sentiment: row.get("sentiment"),
            count: row.get("count"),
        })
        .collect())
}

async fn fetch_topic_stats(
    pool: &PgPool,
    symbol: Option<&str>,
    platform: Option<&str>,
    cutoff: DateTime<Utc>,
) -> Result<Vec<TopicStats>, (StatusCode, String)> {
    let rows = sqlx::query(TOPIC_STATS_SQL)
        .bind(cutoff)
        .bind(symbol)
        .bind(platform)
        .fetch_all(pool)
        .await
        .map_err(internal_error)?;

    Ok(rows
        .into_iter()
        .map(|row| TopicStats {
            topic_label: row.get("topic_label"),
            count: row.get("count"),
        })
        .collect())
}

async fn dashboard_handler(
    State(state): State<AppState>,
    Query(params): Query<DashboardQueryParams>,
) -> Result<Json<DashboardResponse>, (StatusCode, String)> {
    let symbol = params.symbol.unwrap_or_else(|| "SMH".to_string());
    let hours = validated_hours(params.hours)?;
    let platform = params.platform.filter(|value| value != "all");
    let cutoff = Utc::now() - chrono::Duration::hours(hours);

    let sentiment_fut = fetch_sentiment_stats(
        &state.pool,
        Some(symbol.as_str()),
        platform.as_deref(),
        cutoff,
    );
    let topic_fut = fetch_topic_stats(
        &state.pool,
        Some(symbol.as_str()),
        platform.as_deref(),
        cutoff,
    );
    let posts_fut = async {
        let post_rows = sqlx::query(
            r#"
            SELECT id, symbol, platform, text, timestamp, sentiment, scores, topic_id, topic_label, scored_at, engagement
            FROM posts
            WHERE symbol = $1 AND timestamp >= $2
              AND ($3::TEXT IS NULL OR platform = $3)
            ORDER BY timestamp DESC
            LIMIT 500
            "#,
        )
        .bind(&symbol)
        .bind(cutoff)
        .bind(platform.as_deref())
        .fetch_all(&state.pool)
        .await
        .map_err(internal_error)?;

        Ok::<Vec<PostResponse>, (StatusCode, String)>(
            post_rows
                .into_iter()
                .map(|r| PostResponse {
                    id: r.get("id"),
                    symbol: r.get("symbol"),
                    platform: r.get("platform"),
                    text: r.get("text"),
                    timestamp: r.get("timestamp"),
                    sentiment: r.get("sentiment"),
                    scores: r.get("scores"),
                    topic_id: r.get("topic_id"),
                    topic_label: r.get("topic_label"),
                    scored_at: r.get("scored_at"),
                    engagement: r.get("engagement"),
                })
                .collect(),
        )
    };
    let market_series_fut = fetch_market_series(&state.pool, &symbol, cutoff);
    let market_snapshot_fut = fetch_market_snapshot(&state.pool, &symbol);
    let metrics_fut = async {
        let metrics_row = sqlx::query(
            r#"
            SELECT symbol, pe_ratio, beta, avg_return_1y, inflation_adj_return_1y,
                   pe_relative_sector, beta_relative_sector, return_relative_sector, updated_at
            FROM stock_metrics
            WHERE symbol = $1
            "#,
        )
        .bind(&symbol)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal_error)?;

        Ok::<Option<StockMetricsResponse>, (StatusCode, String)>(metrics_row.map(|r| {
            StockMetricsResponse {
                symbol: r.get("symbol"),
                pe_ratio: r.get("pe_ratio"),
                beta: r.get("beta"),
                avg_return_1y: r.get("avg_return_1y"),
                inflation_adj_return_1y: r.get("inflation_adj_return_1y"),
                pe_relative_sector: r.get("pe_relative_sector"),
                beta_relative_sector: r.get("beta_relative_sector"),
                return_relative_sector: r.get("return_relative_sector"),
                updated_at: r.get("updated_at"),
            }
        }))
    };
    let future_data_fut = async {
        let primary_future_symbol = sqlx::query_scalar::<_, Option<String>>(
            "SELECT future FROM tracked_symbols WHERE symbol = $1 AND is_active",
        )
        .bind(&symbol)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal_error)?
        .flatten();

        if let Some(future_symbol) = primary_future_symbol.as_deref() {
            let (data, snap) = tokio::try_join!(
                fetch_market_series(&state.pool, future_symbol, cutoff),
                fetch_market_snapshot(&state.pool, future_symbol),
            )?;
            let (q, d) = snap.unzip();
            Ok::<
                (
                    Option<String>,
                    Option<MarketQuote>,
                    Option<MarketDelta>,
                    Vec<MarketQuote>,
                ),
                (StatusCode, String),
            >((primary_future_symbol, q, d, data))
        } else {
            Ok((None, None, None, Vec::new()))
        }
    };
    let vix_snapshot_fut = fetch_market_snapshot(&state.pool, &state.vix_symbol);

    let (
        sentiment_stats,
        topic_stats,
        posts,
        market_data,
        primary_snap,
        metrics_data,
        (
            primary_future_symbol,
            primary_future_quote,
            primary_future_delta,
            primary_future_market_data,
        ),
        vix_snap,
    ) = tokio::try_join!(
        sentiment_fut,
        topic_fut,
        posts_fut,
        market_series_fut,
        market_snapshot_fut,
        metrics_fut,
        future_data_fut,
        vix_snapshot_fut,
    )?;

    let (latest_quote, primary_delta) = primary_snap.unzip();
    let (vix_quote, vix_delta) = vix_snap.unzip();

    Ok(Json(DashboardResponse {
        sentiment_stats,
        topic_stats,
        posts,
        market_data,
        latest_quote,
        metrics_data,
        primary_delta,
        primary_future_symbol,
        primary_future_quote,
        primary_future_delta,
        primary_future_market_data,
        vix_quote,
        vix_delta,
    }))
}

async fn leaderboard_handler(
    State(state): State<AppState>,
) -> Result<Json<Vec<LeaderboardEntry>>, (StatusCode, String)> {
    if let Some(cached) = state.leaderboard_cache.get().await {
        return Ok(Json(cached));
    }

    type LatestOptionsMetrics = (Option<f64>, Option<f64>, Option<f64>);
    let options_fut = async {
        let rows = sqlx::query(
            r#"
            SELECT DISTINCT ON (symbol)
                symbol, atm_iv, implied_6h_range_pct, put_call_volume_ratio
            FROM symbol_options_snapshots
            WHERE observed_at >= NOW() - INTERVAL '7 days'
            ORDER BY symbol, observed_at DESC
            "#,
        )
        .fetch_all(&state.pool)
        .await;
        let mut map: std::collections::HashMap<String, LatestOptionsMetrics> =
            std::collections::HashMap::new();
        if let Ok(list) = rows {
            for r in list {
                map.insert(
                    r.get("symbol"),
                    (
                        r.get("atm_iv"),
                        r.get("implied_6h_range_pct"),
                        r.get("put_call_volume_ratio"),
                    ),
                );
            }
        }
        map
    };
    let sec_flags_fut = async {
        let rows = sqlx::query(
            r#"
            SELECT
                symbol,
                bool_or(form_type IN ('8-K', '8-K/A', '6-K', '6-K/A')) AS has_8k,
                bool_or(form_type IN ('4', '4/A') AND transaction_code = 'P') AS has_insider_buy
            FROM sec_filings
            WHERE accepted_at >= NOW() - INTERVAL '14 days'
            GROUP BY symbol
            "#,
        )
        .fetch_all(&state.pool)
        .await;
        let mut map: std::collections::HashMap<String, (bool, bool)> =
            std::collections::HashMap::new();
        if let Ok(list) = rows {
            for r in list {
                map.insert(
                    r.get("symbol"),
                    (
                        r.get::<Option<bool>, _>("has_8k").unwrap_or(false),
                        r.get::<Option<bool>, _>("has_insider_buy").unwrap_or(false),
                    ),
                );
            }
        }
        map
    };
    let lb_fut = async {
        sqlx::query(LEADERBOARD_SQL)
            .fetch_all(&state.pool)
            .await
            .map_err(internal_error)
    };
    let (rows_res, snap_opt, options_map, sec_flags_map) = tokio::join!(
        lb_fut,
        get_or_refresh_conformal_snapshot(&state),
        options_fut,
        sec_flags_fut
    );
    let rows = rows_res?;

    let entries: Vec<LeaderboardEntry> = rows
        .into_iter()
        .map(|row| {
            let symbol: String = row.get("symbol");
            let post_count_4h: i64 = row.get("post_count_4h");
            let positive_count_4h: i64 = row.get("positive_count_4h");
            let negative_count_4h: i64 = row.get("negative_count_4h");
            let signal_sum = (positive_count_4h - negative_count_4h) as f64;
            let signal_sq_sum = (positive_count_4h + negative_count_4h) as f64;
            let ci = sentiment_confidence_interval(
                post_count_4h.max(0) as u64,
                signal_sum,
                signal_sq_sum,
                DEFAULT_ALPHA,
            );
            let radar = snap_opt
                .as_ref()
                .and_then(|s| s.radar_by_symbol.get(&symbol));
            let (atm_iv, implied_6h, pc_ratio) = options_map
                .get(&symbol)
                .copied()
                .unwrap_or((None, None, None));
            let edge_info = radar
                .and_then(|r| r.expected_6h_range_pct)
                .zip(implied_6h)
                .and_then(|(pred, imp)| {
                    if let (Some(lo), Some(hi)) = (
                        radar.and_then(|r| r.expected_6h_range_low_pct),
                        radar.and_then(|r| r.expected_6h_range_high_pct),
                    ) {
                        classify_vol_pricing_edge_conformal(pred, lo, hi, imp)
                    } else {
                        classify_vol_pricing_edge(pred, imp)
                    }
                });
            let (has_8k, has_insider_buy) = sec_flags_map
                .get(&symbol)
                .copied()
                .unwrap_or((false, false));

            LeaderboardEntry {
                symbol,
                post_count_4h,
                sentiment_index_4h: row.get("sentiment_index_4h"),
                sentiment_ci_low_4h: ci.map(|c| c.lower),
                sentiment_ci_high_4h: ci.map(|c| c.upper),
                sentiment_half_width_4h: ci.map(|c| c.half_width),
                sentiment_significant_4h: ci.is_some_and(|c| c.significant_nonzero),
                sentiment_bound_method_4h: ci.map(|c| c.method.as_str().to_string()),
                buzz_z: row.get("buzz_z"),
                baseline_hourly: row.get("baseline_hourly"),
                baseline_samples: row.get("baseline_samples"),
                setup_score: radar.map(|r| r.setup_score),
                setup_classification: radar.map(|r| r.classification.clone()),
                trailing_lead_r: radar.and_then(|r| r.trailing_lead_r),
                expected_6h_range_pct: radar.and_then(|r| r.expected_6h_range_pct),
                expected_6h_range_low_pct: radar.and_then(|r| r.expected_6h_range_low_pct),
                expected_6h_range_high_pct: radar.and_then(|r| r.expected_6h_range_high_pct),
                vol_regime: radar.and_then(|r| r.vol_regime.clone()),
                implied_6h_range_pct: implied_6h,
                atm_iv_pct: atm_iv.map(|v| v * 100.0),
                vol_edge_ratio: edge_info.map(|(ratio, _)| ratio),
                vol_pricing_edge: edge_info.map(|(_, e)| e.as_str().to_string()),
                vol_pricing_edge_label: edge_info.map(|(_, e)| e.label().to_string()),
                put_call_volume_ratio: pc_ratio,
                days_to_earnings: radar.and_then(|r| r.days_to_earnings),
                has_recent_8k: Some(has_8k),
                has_recent_insider_buy: Some(has_insider_buy),
            }
        })
        .collect();
    state.leaderboard_cache.set(entries.clone()).await;
    Ok(Json(entries))
}

fn source_status(posts_1h: i64, posts_24h: i64, age_seconds: Option<f64>) -> String {
    if posts_24h == 0 {
        return "silent".to_string();
    }
    let expected_gap = 86_400.0 / posts_24h as f64;
    if age_seconds.is_some_and(|age| age > 1_800.0 && age > 12.0 * expected_gap) {
        "stalled".to_string()
    } else if posts_1h > 0 {
        "active".to_string()
    } else {
        "quiet".to_string()
    }
}

async fn sources_handler(
    State(state): State<AppState>,
) -> Result<Json<Vec<SourceHealth>>, (StatusCode, String)> {
    if let Some(cached) = state.sources_cache.get().await {
        return Ok(Json(cached));
    }

    let platforms = vec![
        "bluesky",
        "stocktwits",
        "finnhub",
        "alpaca",
        "press_wire",
        "yahoo_rss",
        "sec_edgar",
    ];
    let posts_fut = async {
        sqlx::query(
            r#"
            SELECT platform,
                   COUNT(*) FILTER (WHERE timestamp > NOW() - INTERVAL '1 hour') AS posts_1h,
                   COUNT(*) FILTER (WHERE timestamp > NOW() - INTERVAL '24 hours') AS posts_24h,
                   MAX(timestamp) AS last_ingest
            FROM posts
            WHERE platform = ANY($1) AND timestamp > NOW() - INTERVAL '7 days'
            GROUP BY platform
            "#,
        )
        .bind(&platforms)
        .fetch_all(&state.pool)
        .await
        .map_err(internal_error)
    };
    let market_fut = async {
        sqlx::query(
            r#"
            SELECT COUNT(*) FILTER (WHERE timestamp > NOW() - INTERVAL '1 hour') AS posts_1h,
                   COUNT(*) FILTER (WHERE timestamp > NOW() - INTERVAL '24 hours') AS posts_24h,
                   MAX(timestamp) AS last_ingest,
                   (array_agg(market_session ORDER BY timestamp DESC))[1] AS market_session
            FROM stock_quotes
            WHERE timestamp > NOW() - INTERVAL '7 days'
            "#,
        )
        .fetch_one(&state.pool)
        .await
        .map_err(internal_error)
    };
    let (rows, market_row) = tokio::try_join!(posts_fut, market_fut)?;

    let mut by_platform = std::collections::HashMap::new();
    for row in rows {
        by_platform.insert(
            row.get::<String, _>("platform"),
            (
                row.get::<i64, _>("posts_1h"),
                row.get::<i64, _>("posts_24h"),
                row.get::<Option<DateTime<Utc>>, _>("last_ingest"),
            ),
        );
    }

    let now = Utc::now();
    let mut health = platforms
        .into_iter()
        .map(|platform| {
            let (posts_1h, posts_24h, last_ingest) =
                by_platform.remove(platform).unwrap_or((0, 0, None));
            let age_seconds =
                last_ingest.map(|timestamp| (now - timestamp).num_milliseconds() as f64 / 1_000.0);
            SourceHealth {
                platform: platform.to_string(),
                posts_1h,
                posts_24h,
                last_ingest,
                age_seconds,
                baseline_per_hour: (posts_24h > 0).then_some(posts_24h as f64 / 24.0),
                status: source_status(posts_1h, posts_24h, age_seconds),
            }
        })
        .collect::<Vec<_>>();

    let posts_1h: i64 = market_row.get("posts_1h");
    let posts_24h: i64 = market_row.get("posts_24h");
    let last_ingest: Option<DateTime<Utc>> = market_row.get("last_ingest");
    let age_seconds =
        last_ingest.map(|timestamp| (now - timestamp).num_milliseconds() as f64 / 1_000.0);
    let mut status = source_status(posts_1h, posts_24h, age_seconds);
    let market_session: Option<String> = market_row.get("market_session");
    if market_session.as_deref() != Some("regular")
        && matches!(status.as_str(), "stalled" | "silent")
    {
        status = "quiet".to_string();
    }
    health.push(SourceHealth {
        platform: "yfinance".to_string(),
        posts_1h,
        posts_24h,
        last_ingest,
        age_seconds,
        baseline_per_hour: (posts_24h > 0).then_some(posts_24h as f64 / 24.0),
        status,
    });

    health.sort_by_key(|source| match source.status.as_str() {
        "silent" => 0,
        "stalled" => 1,
        "quiet" => 2,
        _ => 3,
    });

    state.sources_cache.set(health.clone()).await;
    Ok(Json(health))
}

async fn sentiment_stats_handler(
    State(state): State<AppState>,
    Query(params): Query<DashboardQueryParams>,
) -> Result<Json<Vec<SentimentStats>>, (StatusCode, String)> {
    let cutoff = Utc::now() - chrono::Duration::hours(validated_hours(params.hours)?);
    let platform = params.platform.filter(|value| value != "all");
    let stats = fetch_sentiment_stats(
        &state.pool,
        params.symbol.as_deref(),
        platform.as_deref(),
        cutoff,
    )
    .await?;
    Ok(Json(stats))
}

async fn topic_stats_handler(
    State(state): State<AppState>,
    Query(params): Query<DashboardQueryParams>,
) -> Result<Json<Vec<TopicStats>>, (StatusCode, String)> {
    let cutoff = Utc::now() - chrono::Duration::hours(validated_hours(params.hours)?);
    let platform = params.platform.filter(|value| value != "all");
    let stats = fetch_topic_stats(
        &state.pool,
        params.symbol.as_deref(),
        platform.as_deref(),
        cutoff,
    )
    .await?;
    Ok(Json(stats))
}

async fn market_handler(
    State(state): State<AppState>,
    Query(params): Query<MarketQueryParams>,
) -> Result<Json<Vec<MarketQuote>>, (StatusCode, String)> {
    let cutoff = Utc::now() - chrono::Duration::hours(validated_hours(params.hours)?);
    Ok(Json(
        fetch_market_series(&state.pool, &params.symbol, cutoff).await?,
    ))
}

async fn latest_market_handler(
    State(state): State<AppState>,
    Query(params): Query<SymbolQueryParams>,
) -> Result<Json<Option<MarketQuote>>, (StatusCode, String)> {
    let row = sqlx::query(
        r#"
        SELECT symbol, timestamp, price, volume, market_session
        FROM stock_quotes
        WHERE symbol = $1
        ORDER BY timestamp DESC
        LIMIT 1
        "#,
    )
    .bind(&params.symbol)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_error)?;
    Ok(Json(row.map(|row| MarketQuote {
        symbol: row.get("symbol"),
        timestamp: row.get("timestamp"),
        price: row.get("price"),
        volume: row.get("volume"),
        market_session: row.get("market_session"),
    })))
}

async fn market_delta_handler(
    State(state): State<AppState>,
    Query(params): Query<MarketDeltaQueryParams>,
) -> Result<Json<Option<MarketDelta>>, (StatusCode, String)> {
    let latest = sqlx::query_scalar::<_, f64>(
        "SELECT price FROM stock_quotes WHERE symbol = $1 ORDER BY timestamp DESC LIMIT 1",
    )
    .bind(&params.symbol)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_error)?;
    let Some(latest_price) = latest else {
        return Ok(Json(None));
    };
    let mut reference = sqlx::query_scalar::<_, f64>(
        r#"
        SELECT price FROM stock_quotes
        WHERE symbol = $1 AND timestamp <= $2
        ORDER BY timestamp DESC LIMIT 1
        "#,
    )
    .bind(&params.symbol)
    .bind(params.since)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_error)?;
    if reference.is_none() {
        reference = sqlx::query_scalar::<_, f64>(
            "SELECT price FROM stock_quotes WHERE symbol = $1 ORDER BY timestamp LIMIT 1",
        )
        .bind(&params.symbol)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal_error)?;
    }
    let Some(reference_price) = reference else {
        return Ok(Json(None));
    };
    let abs_change = latest_price - reference_price;
    let pct_change = if reference_price == 0.0 {
        0.0
    } else {
        abs_change / reference_price * 100.0
    };
    Ok(Json(Some(MarketDelta {
        symbol: params.symbol,
        reference_price,
        latest_price,
        pct_change,
        abs_change,
    })))
}

async fn stock_metrics_handler(
    State(state): State<AppState>,
    Query(params): Query<SymbolQueryParams>,
) -> Result<Json<Option<StockMetricsResponse>>, (StatusCode, String)> {
    let row = sqlx::query(
        r#"
        SELECT symbol, pe_ratio, beta, avg_return_1y, inflation_adj_return_1y,
               pe_relative_sector, beta_relative_sector, return_relative_sector, updated_at
        FROM stock_metrics WHERE symbol = $1
        "#,
    )
    .bind(&params.symbol)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_error)?;
    Ok(Json(row.map(|row| StockMetricsResponse {
        symbol: row.get("symbol"),
        pe_ratio: row.get("pe_ratio"),
        beta: row.get("beta"),
        avg_return_1y: row.get("avg_return_1y"),
        inflation_adj_return_1y: row.get("inflation_adj_return_1y"),
        pe_relative_sector: row.get("pe_relative_sector"),
        beta_relative_sector: row.get("beta_relative_sector"),
        return_relative_sector: row.get("return_relative_sector"),
        updated_at: row.get("updated_at"),
    })))
}

const POSTS_QUERY_SQL: &str = r#"
        SELECT id, symbol, platform, text, timestamp, sentiment, scores, topic_id, topic_label, scored_at, engagement
        FROM posts
        WHERE ($1::TEXT IS NULL OR symbol = $1)
          AND ($2::TEXT IS NULL OR platform = $2)
          AND ($3::TEXT IS NULL OR sentiment = $3)
          AND ($4::TEXT IS NULL OR topic_label = $4 OR ($4 = 'General / Outlier' AND topic_label IS NULL))
          AND ($5::TIMESTAMPTZ IS NULL OR date_trunc('hour', timestamp) = date_trunc('hour', $5))
          AND ($6::TIMESTAMPTZ IS NULL OR timestamp >= $6)
          AND ($7::TIMESTAMPTZ IS NULL OR timestamp < $7)
        ORDER BY timestamp DESC
        LIMIT $8 OFFSET $9
    "#;

async fn posts_handler(
    State(state): State<AppState>,
    Query(params): Query<PostsQueryParams>,
) -> Result<Json<Vec<PostResponse>>, (StatusCode, String)> {
    let limit = params.limit.unwrap_or(20);
    let offset = params.offset.unwrap_or(0);
    if !(1..=1_000).contains(&limit) {
        return Err((
            StatusCode::BAD_REQUEST,
            "limit must be between 1 and 1000".to_string(),
        ));
    }
    if offset < 0 {
        return Err((
            StatusCode::BAD_REQUEST,
            "offset must be non-negative".to_string(),
        ));
    }

    let platform = params.platform.filter(|value| value != "all");
    let sentiment = params.sentiment.filter(|value| value != "all");
    if sentiment
        .as_deref()
        .is_some_and(|value| !matches!(value, "positive" | "neutral" | "negative"))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "sentiment must be positive, neutral, or negative".to_string(),
        ));
    }
    let hour = params
        .hour
        .as_deref()
        .map(DateTime::parse_from_rfc3339)
        .transpose()
        .map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                "hour must be an RFC 3339 timestamp".to_string(),
            )
        })?
        .map(|value| value.with_timezone(&Utc));

    let rows = sqlx::query(POSTS_QUERY_SQL)
        .bind(params.symbol.as_deref())
        .bind(platform.as_deref())
        .bind(sentiment.as_deref())
        .bind(params.topic.as_deref())
        .bind(hour)
        .bind(params.start_time)
        .bind(params.end_time)
        .bind(limit)
        .bind(offset)
        .fetch_all(&state.pool)
        .await
        .map_err(internal_error)?;

    let posts = rows
        .into_iter()
        .map(|r| PostResponse {
            id: r.get("id"),
            symbol: r.get("symbol"),
            platform: r.get("platform"),
            text: r.get("text"),
            timestamp: r.get("timestamp"),
            sentiment: r.get("sentiment"),
            scores: r.get("scores"),
            topic_id: r.get("topic_id"),
            topic_label: r.get("topic_label"),
            scored_at: r.get("scored_at"),
            engagement: r.get("engagement"),
        })
        .collect();

    Ok(Json(posts))
}

use chrono_tz::America::New_York;
use social_sentiment_math::{
    bounds::{effective_sample_size, sentiment_confidence_interval, DEFAULT_ALPHA},
    market::SectorRelativeScore,
    scoring::{
        apply_signal_cooldown, compute_opportunity_v3, evaluate_triple_barrier,
        OpportunityV3Inputs, SIGNAL_COOLDOWN_OPEN_BARS, TRIPLE_BARRIER_DOWN_MULT,
        TRIPLE_BARRIER_HORIZON_OPEN_BARS, TRIPLE_BARRIER_MIN_MOVE, TRIPLE_BARRIER_UP_MULT,
    },
    timeseries::{
        compute_sentiment_macd, decayed_sentiment_series, pearson, percentile, rolling_hourly_atr,
        rolling_hourly_volatility, simple_return, trailing_trading_support_resistance,
        DEFAULT_ATR_MIN_BARS, DEFAULT_ATR_OPEN_BARS, SENTIMENT_HOURLY_DECAY,
    },
};

/// Hours fetched prior to `cutoff` (`28 days = 672h`) so causal 28d sentiment z-scores,
/// 20-day same-ET-hour RVOL, SMA, MACD, trading-hour S/R, volatility, and cooldown state
/// are warmed up and invariant to the user's selected `hours` window.
const SIGNAL_WARMUP_HOURS: i64 = 28 * 24;

/// Fixed sentiment SMA period (hours) used by both the chart line and opportunity scoring,
/// preventing historical buy arrows from flipping when switching UI timeframes.
const SIGNAL_SMA_PERIOD: usize = 12;
const SIGNAL_MACD_SLOW_PERIOD: usize = 26;
const SIGNAL_MACD_SIGNAL_PERIOD: usize = 9;
const SIGNAL_SR_OPEN_BARS: usize = 24;
const SIGNAL_SR_MIN_OPEN_BARS: usize = 4;
const SIGNAL_VOL_OPEN_BARS: usize = 24;
const SIGNAL_VOL_MIN_RETURNS: usize = 4;
const SIGNAL_VOL_SHORT_OPEN_BARS: usize = 6;
const SIGNAL_VOL_SHORT_MIN_RETURNS: usize = 4;
const SIGNAL_VOL_WEEKLY_OPEN_BARS: usize = 35;
const SIGNAL_VOL_WEEKLY_MIN_RETURNS: usize = 8;
const BASELINE_Z_WINDOW_HOURS: usize = 28 * 24;
const MIN_BASELINE_Z_SAMPLES: usize = 24;
const RVOL_LOOKBACK_DAYS: usize = 20;
const RVOL_MIN_SAMPLES: usize = 5;

fn point_in_time_lookup<T: Copy>(
    series: &[(DateTime<Utc>, T)],
    target: DateTime<Utc>,
) -> Option<T> {
    let idx = series.partition_point(|(ts, _)| *ts <= target);
    idx.checked_sub(1).map(|i| series[i].1)
}

fn causal_z_score(
    current: f64,
    window: &std::collections::VecDeque<f64>,
    min_samples: usize,
) -> Option<f64> {
    if !current.is_finite() || window.len() < min_samples {
        return None;
    }
    let n = window.len() as f64;
    let mean = window.iter().sum::<f64>() / n;
    let var = window
        .iter()
        .map(|v| {
            let d = *v - mean;
            d * d
        })
        .sum::<f64>()
        / (n - 1.0).max(1.0);
    let std = var.sqrt();
    if !std.is_finite() || std < 1e-6 {
        return None;
    }
    let z = (current - mean) / std;
    z.is_finite().then_some(z)
}

#[derive(Debug, Clone)]
struct BucketAccum {
    bucket_time: DateTime<Utc>,
    total_weighted: f64,
    total_weight_sq: f64,
    weighted_signal: f64,
    unweighted_signal_sum: f64,
    unweighted_signal_sq_sum: f64,
    news_total_weighted: f64,
    news_weighted_signal: f64,
    social_total_weighted: f64,
    social_weighted_signal: f64,
    catalyst_posts: i64,
    high_price: Option<f64>,
    low_price: Option<f64>,
    volume: Option<f64>,
}

struct TimelineEvaluation {
    opportunity: Option<OpportunityResponse>,
    volatility_forecast: Option<VolatilityForecastResponse>,
}

fn causal_lead_correlation(
    decayed: &[f64],
    open_returns: &[Option<f64>],
    i: usize,
    window_hours: usize,
    min_pairs: usize,
) -> Option<f64> {
    if i < 6 {
        return None;
    }
    let start = i.saturating_sub(window_hours);
    let mut best_lead: Option<f64> = None;
    for lag in 1..=4_usize {
        let mut pairs = Vec::new();
        for (t, &s) in decayed.iter().enumerate().take(i).skip(start) {
            let target = t + lag;
            if target >= i {
                break;
            }
            if let Some(r) = open_returns[target] {
                pairs.push((s, r));
            }
        }
        if pairs.len() >= min_pairs {
            if let Some(c) = pearson(&pairs) {
                best_lead = Some(best_lead.map_or(c, |prev| prev.max(c)));
            }
        }
    }
    best_lead
}

fn days_to_next_earnings(
    calendar: &[(chrono::NaiveDate, Option<String>)],
    bucket_time: DateTime<Utc>,
) -> Option<i32> {
    let et = bucket_time.with_timezone(&New_York);
    let et_date = et.date_naive();
    let et_hour = et.hour();
    for (report_date, report_hour) in calendar {
        let diff = (*report_date - et_date).num_days();
        if diff < 0 {
            continue;
        }
        if diff == 0 && report_hour.as_deref() == Some("bmo") && et_hour >= 9 {
            continue;
        }
        return i32::try_from(diff).ok();
    }
    None
}

/// Populate decayed sentiment, fixed-window SMA/MACD, trailing regular-session S/R,
/// volatility, CI-gated opportunity scores, open-session cooldown, and volatility-scaled
/// triple-barrier evaluations across `buckets` (warmup + display).
///
/// Returns the latest bucket's `OpportunityResponse` and `VolatilityForecastResponse`.
#[allow(clippy::too_many_arguments)]
fn evaluate_signal_timeline(
    buckets: &mut [CorrelationBucket],
    accum: &[BucketAccum],
    vix_history: &[(DateTime<Utc>, f64)],
    pe_history: &[(DateTime<Utc>, SectorRelativeScore)],
    earnings_calendar: &[(chrono::NaiveDate, Option<String>)],
    vol_model: &VolatilityModelWeights,
    vol_model_source: &str,
    options_iv: Option<&LatestOptionsImplied>,
) -> TimelineEvaluation {
    let n = buckets.len();
    if n == 0 {
        return TimelineEvaluation {
            opportunity: None,
            volatility_forecast: None,
        };
    }

    // 1. Raw per-hour sentiment + finite-sample CIs + Kish effective sample size
    let mut raw_sentiment: Vec<Option<f64>> = Vec::with_capacity(n);
    let mut sample_counts: Vec<u64> = Vec::with_capacity(n);
    let mut eff_sizes: Vec<f64> = Vec::with_capacity(n);
    let mut sample_vars: Vec<Option<f64>> = Vec::with_capacity(n);

    for i in 0..n {
        let count = (buckets[i].positive + buckets[i].neutral + buckets[i].negative).max(0) as u64;
        sample_counts.push(count);
        let raw_s = (accum[i].total_weighted > 0.0)
            .then_some(accum[i].weighted_signal / accum[i].total_weighted);
        raw_sentiment.push(raw_s);

        let n_eff = effective_sample_size(accum[i].total_weighted, accum[i].total_weight_sq, count);
        eff_sizes.push(n_eff);
        buckets[i].effective_sample_size = (count > 0).then_some(n_eff);

        if let Some(ci) = sentiment_confidence_interval(
            count,
            accum[i].unweighted_signal_sum,
            accum[i].unweighted_signal_sq_sum,
            DEFAULT_ALPHA,
        ) {
            buckets[i].sentiment_ci_low = Some(ci.lower);
            buckets[i].sentiment_ci_high = Some(ci.upper);
            buckets[i].sentiment_half_width = Some(ci.half_width);
            buckets[i].sentiment_significant = Some(ci.significant_nonzero);
            buckets[i].sentiment_bound_method = Some(ci.method.as_str().to_string());
            sample_vars.push(ci.sample_variance);
        } else {
            sample_vars.push(None);
        }
    }

    // 2. Smooth exponential decay on empty hours (eliminates phantom 0.0 crossovers)
    let decayed = decayed_sentiment_series(&raw_sentiment, SENTIMENT_HOURLY_DECAY);
    for i in 0..n {
        buckets[i].sentiment_index = decayed[i];
    }

    // 3. Fixed-window SMA & MACD (timeframe-invariant)
    for i in 0..n {
        let start_idx = (i + 1).saturating_sub(SIGNAL_SMA_PERIOD);
        let slice = &decayed[start_idx..=i];
        buckets[i].sentiment_sma = slice.iter().sum::<f64>() / slice.len() as f64;
    }

    let decayed_opts: Vec<Option<f64>> = decayed.iter().copied().map(Some).collect();
    let macd_series = compute_sentiment_macd(
        &decayed_opts,
        SIGNAL_SMA_PERIOD,
        SIGNAL_MACD_SLOW_PERIOD,
        SIGNAL_MACD_SIGNAL_PERIOD,
    );
    for (i, m) in macd_series.into_iter().enumerate() {
        buckets[i].sentiment_macd = m.macd;
        buckets[i].sentiment_signal = m.signal;
        buckets[i].sentiment_hist = m.hist;
    }

    // 4. Strictly trailing regular-session S/R, rolling hourly ATR, and volatility (zero lookahead)
    let raw_prices: Vec<Option<f64>> = buckets.iter().map(|b| b.raw_price).collect();
    let high_prices: Vec<Option<f64>> = accum.iter().map(|a| a.high_price).collect();
    let low_prices: Vec<Option<f64>> = accum.iter().map(|a| a.low_price).collect();
    let is_open: Vec<bool> = buckets.iter().map(|b| b.is_market_open).collect();
    let trailing_sr = trailing_trading_support_resistance(
        &raw_prices,
        &is_open,
        SIGNAL_SR_OPEN_BARS,
        SIGNAL_SR_MIN_OPEN_BARS,
    );
    let trailing_atr = rolling_hourly_atr(
        &high_prices,
        &low_prices,
        &raw_prices,
        &is_open,
        DEFAULT_ATR_OPEN_BARS,
        DEFAULT_ATR_MIN_BARS,
    );
    let trailing_vol = rolling_hourly_volatility(
        &raw_prices,
        &is_open,
        SIGNAL_VOL_OPEN_BARS,
        SIGNAL_VOL_MIN_RETURNS,
    );
    let trailing_vol_6h = rolling_hourly_volatility(
        &raw_prices,
        &is_open,
        SIGNAL_VOL_SHORT_OPEN_BARS,
        SIGNAL_VOL_SHORT_MIN_RETURNS,
    );
    let trailing_vol_5d = rolling_hourly_volatility(
        &raw_prices,
        &is_open,
        SIGNAL_VOL_WEEKLY_OPEN_BARS,
        SIGNAL_VOL_WEEKLY_MIN_RETURNS,
    );

    // Adjacent regular-session intraday 1h returns (strictly backward-looking at index `k`).
    let mut open_returns: Vec<Option<f64>> = vec![None; n];
    let mut prev_open_for_ret: Option<f64> = None;
    for k in 0..n {
        if is_open[k] {
            if let Some(p) = raw_prices[k].filter(|v| v.is_finite() && *v > 0.0) {
                if let Some(prev) = prev_open_for_ret {
                    open_returns[k] = simple_return(prev, p);
                }
                prev_open_for_ret = Some(p);
            } else {
                prev_open_for_ret = None;
            }
        } else {
            prev_open_for_ret = None;
        }
    }

    for i in 0..n {
        if let Some((sup, res)) = trailing_sr[i] {
            buckets[i].support_price = Some(sup);
            buckets[i].resistance_price = Some(res);
        }
    }

    // 5. Point-in-time v3 multi-factor opportunity scoring (causal z-score, RVOL, news/social consensus)
    let mut raw_buy = vec![false; n];
    let mut last_opp = None;
    let mut last_vol_forecast = None;
    let mut prior_active_sent: std::collections::VecDeque<f64> =
        std::collections::VecDeque::with_capacity(BASELINE_Z_WINDOW_HOURS + 1);
    let mut prior_vol_by_et_hour: std::collections::HashMap<u32, std::collections::VecDeque<f64>> =
        std::collections::HashMap::new();
    let mut last_open_idx: Option<usize> = None;

    for i in 0..n {
        if is_open[i] {
            last_open_idx = Some(i);
        }
        let et_hour = accum[i].bucket_time.with_timezone(&New_York).hour();
        let news_sentiment = (accum[i].news_total_weighted > 0.0)
            .then_some(accum[i].news_weighted_signal / accum[i].news_total_weighted);
        let social_sentiment = (accum[i].social_total_weighted > 0.0)
            .then_some(accum[i].social_weighted_signal / accum[i].social_total_weighted);
        let sentiment_z = raw_sentiment[i]
            .and_then(|s| causal_z_score(s, &prior_active_sent, MIN_BASELINE_Z_SAMPLES));
        let rvol = if is_open[i] {
            accum[i]
                .volume
                .filter(|v| v.is_finite() && *v > 0.0)
                .and_then(|v| {
                    let hist = prior_vol_by_et_hour.get(&et_hour)?;
                    if hist.len() < RVOL_MIN_SAMPLES {
                        return None;
                    }
                    let mean = hist.iter().sum::<f64>() / hist.len() as f64;
                    (mean > 0.0 && mean.is_finite()).then_some(v / mean)
                })
        } else {
            None
        };

        buckets[i].news_sentiment = news_sentiment;
        buckets[i].social_sentiment = social_sentiment;
        buckets[i].sentiment_z_score = sentiment_z;
        buckets[i].rvol = rvol;

        let pit_vix = point_in_time_lookup(vix_history, accum[i].bucket_time);
        let pit_pe = point_in_time_lookup(pe_history, accum[i].bucket_time);
        let days_to_earnings = days_to_next_earnings(earnings_calendar, accum[i].bucket_time);
        let trailing_lead_r = if is_open[i] || i + 1 == n {
            causal_lead_correlation(&decayed, &open_returns, i, BASELINE_Z_WINDOW_HOURS, 10)
        } else {
            None
        };
        buckets[i].days_to_earnings = days_to_earnings;
        buckets[i].trailing_lead_r = trailing_lead_r;
        let (bucket_sup, bucket_res) = trailing_sr[i].unzip();

        let opp = compute_opportunity_v3(&OpportunityV3Inputs {
            price: raw_prices[i],
            support: bucket_sup,
            resistance: bucket_res,
            atr: trailing_atr[i],
            sentiment: buckets[i].sentiment_index,
            sentiment_sma: buckets[i].sentiment_sma,
            sample_count: sample_counts[i],
            effective_sample_size: eff_sizes[i],
            sample_variance: sample_vars[i],
            news_sentiment,
            social_sentiment,
            sentiment_z_score: sentiment_z,
            rvol,
            vix_price: pit_vix,
            pe_relative: pit_pe,
            et_hour: is_open[i].then_some(et_hour),
            days_to_earnings,
            trailing_lead_r,
        });

        buckets[i].buy_score = Some(opp.score);
        raw_buy[i] = opp.class.is_buy_signal();

        if i + 1 == n {
            let vol_idx = if is_open[i] {
                i
            } else {
                last_open_idx.unwrap_or(i)
            };
            let vol_price = raw_prices[..=i]
                .iter()
                .rev()
                .find_map(|p| p.filter(|v| v.is_finite() && *v > 0.0));
            let vol_et_hour = accum[vol_idx].bucket_time.with_timezone(&New_York).hour();
            let vol_fc = predict_6h_volatility(
                &VolatilityForecastInputs {
                    hourly_volatility: trailing_vol[vol_idx],
                    days_to_earnings,
                    has_catalyst_topic: accum[vol_idx].catalyst_posts > 0,
                    price: vol_price,
                    resistance: trailing_sr[vol_idx].map(|(_, r)| r),
                    hourly_atr: trailing_atr[vol_idx],
                    effective_sample_size: eff_sizes[vol_idx],
                    news_sentiment: buckets[vol_idx].news_sentiment,
                    social_sentiment: buckets[vol_idx].social_sentiment,
                    sentiment_z_score: buckets[vol_idx].sentiment_z_score,
                    et_hour: Some(vol_et_hour),
                    hourly_volatility_6h: trailing_vol_6h[vol_idx],
                    hourly_volatility_5d: trailing_vol_5d[vol_idx],
                },
                vol_model,
            );
            let edge_info = vol_fc
                .as_ref()
                .zip(options_iv.and_then(|o| o.implied_6h_range_pct))
                .and_then(|(fc, implied)| {
                    classify_vol_pricing_edge_conformal(
                        fc.expected_6h_range_pct,
                        fc.expected_6h_range_low_pct,
                        fc.expected_6h_range_high_pct,
                        implied,
                    )
                });
            let refined_strategy = refine_strategy_with_volatility_and_iv(
                opp.class,
                pit_vix,
                vol_fc.as_ref().map(|fc| fc.regime),
                edge_info.map(|(_, edge)| edge),
            );
            last_opp = Some(OpportunityResponse {
                score: opp.score,
                classification: opp.classification.to_string(),
                color: opp.color.to_string(),
                strategy: refined_strategy.as_str().to_string(),
                description: refined_strategy.description().to_string(),
                checklist: opp.checklist_strings(),
            });
            last_vol_forecast = vol_fc.map(|fc| VolatilityForecastResponse {
                expected_6h_range_pct: fc.expected_6h_range_pct,
                expected_6h_range_low_pct: Some(fc.expected_6h_range_low_pct),
                expected_6h_range_high_pct: Some(fc.expected_6h_range_high_pct),
                conformal_alpha: Some(fc.conformal_alpha),
                expected_6h_move_dollars: fc.expected_6h_move_dollars,
                trailing_expected_6h_pct: fc.trailing_expected_6h_pct,
                vol_expansion_ratio: fc.vol_expansion_ratio,
                regime: fc.regime.as_str().to_string(),
                regime_label: fc.regime.label().to_string(),
                color: fc.regime.color().to_string(),
                drivers: fc
                    .drivers
                    .into_iter()
                    .map(|d| d.as_str().to_string())
                    .collect(),
                model_source: vol_model_source.to_string(),
                implied_6h_range_pct: options_iv.and_then(|o| o.implied_6h_range_pct),
                atm_iv_pct: options_iv.and_then(|o| o.atm_iv.map(|v| v * 100.0)),
                vol_edge_ratio: edge_info.map(|(ratio, _)| ratio),
                vol_pricing_edge: edge_info.map(|(_, edge)| edge.as_str().to_string()),
                vol_pricing_edge_label: edge_info.map(|(_, edge)| edge.label().to_string()),
                put_call_volume_ratio: options_iv.and_then(|o| o.put_call_volume_ratio),
                options_expiration: options_iv
                    .map(|o| o.expiration_date.format("%Y-%m-%d").to_string()),
                options_dte_days: options_iv.map(|o| o.dte_days),
            });
        }

        // Update strictly-prior causal buffers AFTER evaluating bar `i`.
        if let Some(s) = raw_sentiment[i] {
            if prior_active_sent.len() == BASELINE_Z_WINDOW_HOURS {
                prior_active_sent.pop_front();
            }
            prior_active_sent.push_back(s);
        }
        if is_open[i] {
            if let Some(v) = accum[i].volume.filter(|v| v.is_finite() && *v > 0.0) {
                let hist = prior_vol_by_et_hour.entry(et_hour).or_default();
                if hist.len() == RVOL_LOOKBACK_DAYS {
                    hist.pop_front();
                }
                hist.push_back(v);
            }
        }
    }

    // 6. Regular-session gating + refractory cooldown
    let emitted_buy = apply_signal_cooldown(&raw_buy, &is_open, SIGNAL_COOLDOWN_OPEN_BARS);
    for i in 0..n {
        buckets[i].buy_signal = Some(emitted_buy[i]);
    }

    // 7. Path-aware, volatility-scaled triple-barrier forward evaluation (open-session bars only)
    for i in 0..n {
        if !emitted_buy[i] {
            buckets[i].signal_quality = Some("pending".to_string());
            continue;
        }
        let mut forward_open_prices = Vec::with_capacity(TRIPLE_BARRIER_HORIZON_OPEN_BARS);
        for j in (i + 1)..n {
            if is_open[j] {
                if let Some(rp) = raw_prices[j].filter(|v| v.is_finite() && *v > 0.0) {
                    forward_open_prices.push(rp);
                    if forward_open_prices.len() >= TRIPLE_BARRIER_HORIZON_OPEN_BARS {
                        break;
                    }
                }
            }
        }
        let eval = evaluate_triple_barrier(
            true,
            raw_prices[i],
            trailing_vol[i],
            TRIPLE_BARRIER_HORIZON_OPEN_BARS,
            TRIPLE_BARRIER_UP_MULT,
            TRIPLE_BARRIER_DOWN_MULT,
            TRIPLE_BARRIER_MIN_MOVE,
            &forward_open_prices,
        );
        buckets[i].signal_quality = Some(eval.quality.as_str().to_string());
        buckets[i].signal_return_pct = eval.realized_return_pct;
        buckets[i].signal_barrier_pct = eval.barrier_pct;
        buckets[i].signal_horizon_bars = Some(TRIPLE_BARRIER_HORIZON_OPEN_BARS);
    }

    TimelineEvaluation {
        opportunity: last_opp,
        volatility_forecast: last_vol_forecast,
    }
}

fn lagged_correlations(buckets: &[CorrelationBucket]) -> (f64, i32, Vec<LagSweepValue>) {
    let mut max_r: f64 = 0.0;
    let mut best_lag = 0;
    let mut sweeps = Vec::with_capacity(11);
    for lag in -5_i32..=5 {
        let mut pairs = Vec::new();
        for (index, sentiment_bucket) in buckets.iter().enumerate() {
            let price_index = index as isize + lag as isize;
            if price_index < 0 || price_index >= buckets.len() as isize {
                continue;
            }
            let price_bucket = &buckets[price_index as usize];
            if let Some(price_change) = price_bucket.price_change {
                if price_bucket.is_market_open {
                    pairs.push((sentiment_bucket.sentiment_index, price_change));
                }
            }
        }
        let correlation = if pairs.len() < 4 {
            0.0
        } else {
            pearson(&pairs).unwrap_or(0.0)
        };
        sweeps.push(LagSweepValue {
            lag,
            r: correlation,
        });
        if correlation.abs() > max_r.abs() {
            max_r = correlation;
            best_lag = lag;
        }
    }
    (max_r, best_lag, sweeps)
}

#[cfg(test)]
const HOT_POSTS_HOURLY_SQL: &str = r#"
    SELECT
        date_trunc('hour', p.timestamp, 'UTC') AS bucket_hour,
        COUNT(*) FILTER (WHERE p.sentiment = 'positive')::BIGINT AS positive_count,
        COUNT(*) FILTER (WHERE p.sentiment NOT IN ('positive', 'negative'))::BIGINT
            AS neutral_count,
        COUNT(*) FILTER (WHERE p.sentiment = 'negative')::BIGINT AS negative_count,
        COALESCE(SUM(derived.weight), 0.0)::DOUBLE PRECISION AS total_weighted,
        COALESCE(SUM(derived.weight * derived.weight), 0.0)::DOUBLE PRECISION AS total_weight_sq,
        COALESCE(SUM(derived.weight * derived.signal), 0.0)::DOUBLE PRECISION
            AS weighted_signal_sum,
        COALESCE(SUM(derived.signal), 0.0)::DOUBLE PRECISION AS signal_sum,
        COALESCE(SUM(derived.signal * derived.signal), 0.0)::DOUBLE PRECISION AS signal_sq_sum,
        COALESCE(SUM(derived.weight) FILTER (WHERE p.platform IN ('finnhub', 'alpaca', 'press_wire', 'yahoo_rss', 'sec_edgar')), 0.0)::DOUBLE PRECISION
            AS news_total_weighted,
        COALESCE(SUM(derived.weight * derived.signal) FILTER (WHERE p.platform IN ('finnhub', 'alpaca', 'press_wire', 'yahoo_rss', 'sec_edgar')), 0.0)::DOUBLE PRECISION
            AS news_weighted_signal,
        COALESCE(SUM(derived.weight) FILTER (WHERE p.platform IN ('bluesky', 'stocktwits', 'reddit')), 0.0)::DOUBLE PRECISION
            AS social_total_weighted,
        COALESCE(SUM(derived.weight * derived.signal) FILTER (WHERE p.platform IN ('bluesky', 'stocktwits', 'reddit')), 0.0)::DOUBLE PRECISION
            AS social_weighted_signal,
        COALESCE(SUM(CASE WHEN p.topic_label IN ('Earnings & Guidance', 'M&A & Partnerships', 'Management & Insider', 'Product & Tech', 'Macro & Regulation') THEN 1 ELSE 0 END), 0)::BIGINT
            AS catalyst_posts
    FROM posts AS p
    CROSS JOIN LATERAL (
        SELECT
            CASE
                WHEN p.platform IN ('finnhub', 'alpaca', 'press_wire', 'yahoo_rss', 'sec_edgar') THEN
                    CASE p.source_tier
                        WHEN 1 THEN 3.0
                        WHEN 2 THEN 1.8
                        ELSE 1.0
                    END
                ELSE LEAST(LN(GREATEST(COALESCE(p.engagement, 1), 0) + 1.0), LN(501.0))
            END AS weight,
            COALESCE(
                (p.scores ->> 'positive')::DOUBLE PRECISION,
                CASE WHEN p.sentiment = 'positive' THEN 1.0 ELSE 0.0 END
            ) - COALESCE(
                (p.scores ->> 'negative')::DOUBLE PRECISION,
                CASE WHEN p.sentiment = 'negative' THEN 1.0 ELSE 0.0 END
            ) AS signal
    ) AS derived
    WHERE p.symbol = $1 AND p.timestamp >= $2
      AND ($3::TEXT IS NULL OR p.platform = $3)
      AND ($4::TEXT IS NULL OR p.topic_label = $4)
    GROUP BY date_trunc('hour', p.timestamp, 'UTC')
    ORDER BY bucket_hour
"#;

const SENTIMENT_BASELINE_28D_SQL: &str = r#"
    WITH bounds AS (
        SELECT
            NOW() - INTERVAL '28 days' AS baseline_start,
            date_trunc('hour', NOW() - INTERVAL '28 days', 'UTC') AS baseline_start_hour
    ),
    cold_hourly AS (
        SELECT
            f.bucket_hour,
            COALESCE(SUM(f.weighted_signal_sum), 0.0)::DOUBLE PRECISION AS ws,
            COALESCE(SUM(f.weight_sum), 0.0)::DOUBLE PRECISION AS tw
        FROM hourly_sentiment_facts AS f, bounds
        WHERE f.symbol = $1
          AND f.bucket_hour >= bounds.baseline_start_hour
          AND ($2::TEXT IS NULL OR f.platform = $2)
          AND ($3::TEXT IS NULL OR f.topic_label = $3)
        GROUP BY f.bucket_hour
    ),
    hot_hourly AS (
        SELECT
            date_trunc('hour', p.timestamp, 'UTC') AS bucket_hour,
            COALESCE(SUM(derived.weight * derived.signal), 0.0)::DOUBLE PRECISION AS ws,
            COALESCE(SUM(derived.weight), 0.0)::DOUBLE PRECISION AS tw
        FROM posts AS p, bounds
        CROSS JOIN LATERAL (
            SELECT
                CASE
                    WHEN p.platform IN ('finnhub', 'alpaca', 'press_wire', 'yahoo_rss', 'sec_edgar') THEN
                        CASE p.source_tier
                            WHEN 1 THEN 3.0
                            WHEN 2 THEN 1.8
                            ELSE 1.0
                        END
                    ELSE LEAST(LN(GREATEST(COALESCE(p.engagement, 1), 0) + 1.0), LN(501.0))
                END AS weight,
                COALESCE(
                    (p.scores ->> 'positive')::DOUBLE PRECISION,
                    CASE WHEN p.sentiment = 'positive' THEN 1.0 ELSE 0.0 END
                ) - COALESCE(
                    (p.scores ->> 'negative')::DOUBLE PRECISION,
                    CASE WHEN p.sentiment = 'negative' THEN 1.0 ELSE 0.0 END
                ) AS signal
        ) AS derived
        WHERE p.symbol = $1
          AND p.timestamp >= bounds.baseline_start
          AND ($2::TEXT IS NULL OR p.platform = $2)
          AND ($3::TEXT IS NULL OR p.topic_label = $3)
        GROUP BY date_trunc('hour', p.timestamp, 'UTC')
    ),
    combined AS (
        SELECT
            bucket_hour,
            SUM(ws) / NULLIF(SUM(tw), 0.0) AS sentiment_index
        FROM (
            SELECT bucket_hour, ws, tw FROM cold_hourly
            UNION ALL
            SELECT bucket_hour, ws, tw FROM hot_hourly
        ) AS all_hours
        GROUP BY bucket_hour
        HAVING SUM(tw) > 0.0
    )
    SELECT
        AVG(sentiment_index)::DOUBLE PRECISION AS mean_sentiment,
        STDDEV_SAMP(sentiment_index)::DOUBLE PRECISION AS stddev_sentiment,
        COUNT(*)::BIGINT AS sample_hours
    FROM combined
"#;

const CALIBRATION_AGREEMENT_SQL: &str = r#"
    SELECT
        platform,
        COUNT(*)::BIGINT AS total_labeled,
        COUNT(*) FILTER (WHERE sentiment = native_sentiment)::BIGINT AS agreed,
        COUNT(*) FILTER (WHERE sentiment <> native_sentiment)::BIGINT AS disagreed
    FROM posts
    WHERE timestamp >= NOW() - INTERVAL '14 days'
      AND native_sentiment IS NOT NULL
      AND sentiment IN ('positive', 'negative')
    GROUP BY platform
    ORDER BY platform
"#;

async fn calibration_handler(
    State(state): State<AppState>,
) -> Result<Json<Vec<CalibrationEntry>>, (StatusCode, String)> {
    let rows = sqlx::query(CALIBRATION_AGREEMENT_SQL)
        .fetch_all(&state.pool)
        .await
        .map_err(internal_error)?;

    let entries = rows
        .into_iter()
        .map(|row| {
            let total_labeled: i64 = row.get("total_labeled");
            let agreed: i64 = row.get("agreed");
            let disagreed: i64 = row.get("disagreed");
            let agreement_rate =
                (total_labeled > 0).then_some(agreed as f64 / total_labeled as f64);
            CalibrationEntry {
                platform: row.get("platform"),
                total_labeled,
                agreed,
                disagreed,
                agreement_rate,
            }
        })
        .collect();
    Ok(Json(entries))
}

fn compute_sentiment_z_score(sentiment: f64, baseline: Option<(f64, f64, i64)>) -> Option<f64> {
    let (mean, stddev, samples) = baseline?;
    if samples < 8
        || !mean.is_finite()
        || !stddev.is_finite()
        || stddev <= 1e-6
        || !sentiment.is_finite()
    {
        return None;
    }
    let z = (sentiment - mean) / stddev;
    z.is_finite().then_some(z)
}

async fn correlation_handler(
    State(state): State<AppState>,
    Query(params): Query<CorrelationQueryParams>,
) -> Result<Json<CorrelationResponse>, (StatusCode, String)> {
    let symbol = params.symbol.unwrap_or_else(|| "SMH".to_string());
    let hours = validated_hours(params.hours)?;
    let platform = params.platform.filter(|value| value != "all");
    let topic = params.topic.filter(|value| value != "all");
    let is_filtered = platform.is_some() || topic.is_some();
    let now = Utc::now();
    let cutoff = (now - chrono::Duration::hours(hours))
        .with_minute(0)
        .and_then(|v| v.with_second(0))
        .and_then(|v| v.with_nanosecond(0))
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to construct cutoff timeline".to_string(),
            )
        })?;

    let current_hour = now
        .with_minute(0)
        .and_then(|value| value.with_second(0))
        .and_then(|value| value.with_nanosecond(0))
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to construct hourly timeline".to_string(),
            )
        })?;

    let warmup_cutoff = cutoff - chrono::Duration::hours(SIGNAL_WARMUP_HOURS);
    let db_cutoff = warmup_cutoff - chrono::Duration::hours(1);

    // Fetch all independent inputs concurrently (with warmup buffer prior to `cutoff`).
    let market_fut = async {
        let primary_future_symbol = sqlx::query_scalar::<_, Option<String>>(
            "SELECT future FROM tracked_symbols WHERE symbol = $1 AND is_active",
        )
        .bind(&symbol)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal_error)?
        .flatten();

        let mut market_symbols = vec![symbol.clone()];
        if let Some(ref fut) = primary_future_symbol {
            if fut != &symbol {
                market_symbols.push(fut.clone());
            }
        }

        let hourly_market_rows = sqlx::query(
            r#"
            WITH hourly_sources AS (
                SELECT
                    symbol,
                    bucket_hour,
                    high_price,
                    low_price,
                    close_price,
                    last_volume::DOUBLE PRECISION AS volume,
                    had_regular_session AS is_market_open,
                    last_observed_at
                FROM market_hourly_facts
                WHERE symbol = ANY($1) AND bucket_hour >= $2

                UNION ALL

                SELECT
                    symbol,
                    date_trunc('hour', timestamp, 'UTC') AS bucket_hour,
                    MAX(price) AS high_price,
                    MIN(price) AS low_price,
                    (array_agg(price ORDER BY timestamp DESC))[1] AS close_price,
                    (array_agg(volume ORDER BY timestamp DESC))[1]::DOUBLE PRECISION AS volume,
                    bool_or(market_session = 'regular') AS is_market_open,
                    MAX(timestamp) AS last_observed_at
                FROM stock_quotes
                WHERE symbol = ANY($1) AND timestamp >= $2
                GROUP BY symbol, date_trunc('hour', timestamp, 'UTC')
            ),
            hourly_closes AS (
                SELECT
                    symbol,
                    bucket_hour,
                    MAX(high_price) AS high_price,
                    MIN(low_price) AS low_price,
                    (array_agg(close_price ORDER BY last_observed_at DESC))[1]
                        AS close_price,
                    (array_agg(volume ORDER BY last_observed_at DESC))[1]
                        AS volume,
                    bool_or(is_market_open) AS is_market_open
                FROM hourly_sources
                GROUP BY symbol, bucket_hour
            ),
            hourly_with_previous AS (
                SELECT
                    symbol,
                    bucket_hour,
                    high_price,
                    low_price,
                    close_price,
                    volume,
                    is_market_open,
                    lag(bucket_hour) OVER (
                        PARTITION BY symbol ORDER BY bucket_hour
                    ) AS previous_hour,
                    lag(close_price) OVER (
                        PARTITION BY symbol ORDER BY bucket_hour
                    ) AS previous_close
                FROM hourly_closes
            )
            SELECT
                symbol,
                bucket_hour,
                high_price,
                low_price,
                close_price AS price,
                volume,
                CASE
                    WHEN previous_hour = bucket_hour - INTERVAL '1 hour'
                         AND previous_close <> 0
                    THEN ((close_price - previous_close) / previous_close) * 100.0
                    ELSE NULL
                END AS price_change,
                is_market_open
            FROM hourly_with_previous
            ORDER BY symbol, bucket_hour
            "#,
        )
        .bind(&market_symbols)
        .bind(db_cutoff)
        .fetch_all(&state.pool)
        .await
        .map_err(internal_error)?;

        Ok::<_, (StatusCode, String)>((primary_future_symbol, hourly_market_rows))
    };

    let sentiment_fut = async {
        sqlx::query(
            r#"
            WITH canonical AS (
                SELECT
                    bucket_hour,
                    SUM(positive_count)::bigint AS positive_count,
                    SUM(neutral_count)::bigint AS neutral_count,
                    SUM(negative_count)::bigint AS negative_count,
                    COALESCE(SUM(positive_weight_sum), 0.0)::double precision AS positive_weighted,
                    COALESCE(SUM(negative_weight_sum), 0.0)::double precision AS negative_weighted,
                    COALESCE(SUM(neutral_weight_sum), 0.0)::double precision AS neutral_weighted,
                    COALESCE(SUM(weight_sum), 0.0)::double precision AS total_weighted,
                    COALESCE(
                        SUM(
                            CASE
                                WHEN weight_sq_sum > 0.0 THEN weight_sq_sum
                                WHEN weight_sum > 0.0 AND post_count > 0 THEN
                                    (2.0 * weight_sum * weight_sum)
                                        / GREATEST(post_count, 1)::double precision
                                ELSE 0.0
                            END
                        ),
                        0.0
                    )::double precision AS total_weight_sq,
                    COALESCE(SUM(weighted_signal_sum), 0.0)::double precision AS weighted_signal_sum,
                    COALESCE(SUM(signal_sum), 0.0)::double precision AS signal_sum,
                    COALESCE(SUM(signal_sq_sum), 0.0)::double precision AS signal_sq_sum,
                    COALESCE(SUM(weight_sum) FILTER (WHERE platform IN ('finnhub', 'alpaca', 'press_wire', 'yahoo_rss', 'sec_edgar')), 0.0)::double precision
                        AS news_total_weighted,
                    COALESCE(SUM(weighted_signal_sum) FILTER (WHERE platform IN ('finnhub', 'alpaca', 'press_wire', 'yahoo_rss', 'sec_edgar')), 0.0)::double precision
                        AS news_weighted_signal,
                    COALESCE(SUM(weight_sum) FILTER (WHERE platform IN ('bluesky', 'stocktwits', 'reddit')), 0.0)::double precision
                        AS social_total_weighted,
                    COALESCE(SUM(weighted_signal_sum) FILTER (WHERE platform IN ('bluesky', 'stocktwits', 'reddit')), 0.0)::double precision
                        AS social_weighted_signal,
                    COALESCE(SUM(post_count) FILTER (WHERE topic_label IN ('Earnings & Guidance', 'M&A & Partnerships', 'Management & Insider', 'Product & Tech', 'Macro & Regulation')), 0)::bigint
                        AS catalyst_posts
                FROM hourly_sentiment_facts
                WHERE symbol = $1 AND bucket_hour >= $2
                  AND ($3::TEXT IS NULL OR platform = $3)
                  AND ($4::TEXT IS NULL OR topic_label = $4 OR ($4 = 'General / Outlier' AND (topic_label IS NULL OR topic_label = 'Unassigned')))
                GROUP BY bucket_hour
            ),
            legacy AS (
                SELECT
                    legacy.bucket_hour,
                    legacy.positive_count::bigint AS positive_count,
                    legacy.neutral_count::bigint AS neutral_count,
                    legacy.negative_count::bigint AS negative_count,
                    legacy.positive_weighted::double precision AS positive_weighted,
                    legacy.negative_weighted::double precision AS negative_weighted,
                    legacy.neutral_weighted::double precision AS neutral_weighted,
                    legacy.total_weighted::double precision AS total_weighted,
                    CASE
                        WHEN legacy.total_weighted > 0.0
                             AND (legacy.positive_count + legacy.neutral_count + legacy.negative_count) > 0
                        THEN (2.0 * legacy.total_weighted * legacy.total_weighted)
                             / GREATEST(
                                 legacy.positive_count + legacy.neutral_count + legacy.negative_count,
                                 1
                             )::double precision
                        ELSE 0.0
                    END::double precision AS total_weight_sq,
                    (legacy.positive_weighted - legacy.negative_weighted)::double precision
                        AS weighted_signal_sum,
                    (legacy.positive_count - legacy.negative_count)::double precision AS signal_sum,
                    (legacy.positive_count + legacy.negative_count)::double precision AS signal_sq_sum,
                    0.0::double precision AS news_total_weighted,
                    0.0::double precision AS news_weighted_signal,
                    0.0::double precision AS social_total_weighted,
                    0.0::double precision AS social_weighted_signal,
                    0::bigint AS catalyst_posts
                FROM hourly_sentiment_agg AS legacy
                WHERE legacy.symbol = $1
                  AND legacy.bucket_hour >= $2
                  AND $5::BOOLEAN = FALSE
                  AND NOT EXISTS (
                      SELECT 1
                      FROM canonical
                      WHERE canonical.bucket_hour = legacy.bucket_hour
                  )
            ),
            hot AS (
                SELECT
                    date_trunc('hour', p.timestamp, 'UTC') AS bucket_hour,
                    COUNT(*) FILTER (WHERE p.sentiment = 'positive')::bigint AS positive_count,
                    COUNT(*) FILTER (WHERE p.sentiment NOT IN ('positive', 'negative'))::bigint AS neutral_count,
                    COUNT(*) FILTER (WHERE p.sentiment = 'negative')::bigint AS negative_count,
                    COALESCE(SUM(derived.weight) FILTER (WHERE p.sentiment = 'positive'), 0.0)::double precision AS positive_weighted,
                    COALESCE(SUM(derived.weight) FILTER (WHERE p.sentiment = 'negative'), 0.0)::double precision AS negative_weighted,
                    COALESCE(SUM(derived.weight) FILTER (WHERE p.sentiment NOT IN ('positive', 'negative')), 0.0)::double precision AS neutral_weighted,
                    COALESCE(SUM(derived.weight), 0.0)::double precision AS total_weighted,
                    COALESCE(SUM(derived.weight * derived.weight), 0.0)::double precision AS total_weight_sq,
                    COALESCE(SUM(derived.weight * derived.signal), 0.0)::double precision AS weighted_signal_sum,
                    COALESCE(SUM(derived.signal), 0.0)::double precision AS signal_sum,
                    COALESCE(SUM(derived.signal * derived.signal), 0.0)::double precision AS signal_sq_sum,
                    COALESCE(SUM(derived.weight) FILTER (WHERE p.platform IN ('finnhub', 'alpaca', 'press_wire', 'yahoo_rss', 'sec_edgar')), 0.0)::double precision
                        AS news_total_weighted,
                    COALESCE(SUM(derived.weight * derived.signal) FILTER (WHERE p.platform IN ('finnhub', 'alpaca', 'press_wire', 'yahoo_rss', 'sec_edgar')), 0.0)::double precision
                        AS news_weighted_signal,
                    COALESCE(SUM(derived.weight) FILTER (WHERE p.platform IN ('bluesky', 'stocktwits', 'reddit')), 0.0)::double precision
                        AS social_total_weighted,
                    COALESCE(SUM(derived.weight * derived.signal) FILTER (WHERE p.platform IN ('bluesky', 'stocktwits', 'reddit')), 0.0)::double precision
                        AS social_weighted_signal,
                    COALESCE(SUM(CASE WHEN p.topic_label IN ('Earnings & Guidance', 'M&A & Partnerships', 'Management & Insider', 'Product & Tech', 'Macro & Regulation') THEN 1 ELSE 0 END), 0)::bigint
                        AS catalyst_posts
                FROM posts AS p
                CROSS JOIN LATERAL (
                    SELECT
                        CASE
                            WHEN p.platform IN ('finnhub', 'alpaca', 'press_wire', 'yahoo_rss', 'sec_edgar') THEN
                                CASE p.source_tier
                                    WHEN 1 THEN 3.0
                                    WHEN 2 THEN 1.8
                                    ELSE 1.0
                                END
                            ELSE LEAST(LN(GREATEST(COALESCE(p.engagement, 1), 0) + 1.0), LN(501.0))
                        END AS weight,
                        COALESCE(
                            (p.scores ->> 'positive')::double precision,
                            CASE WHEN p.sentiment = 'positive' THEN 1.0 ELSE 0.0 END
                        ) - COALESCE(
                            (p.scores ->> 'negative')::double precision,
                            CASE WHEN p.sentiment = 'negative' THEN 1.0 ELSE 0.0 END
                        ) AS signal
                ) AS derived
                WHERE p.symbol = $1 AND p.timestamp >= $2
                  AND ($3::TEXT IS NULL OR p.platform = $3)
                  AND ($4::TEXT IS NULL OR p.topic_label = $4 OR ($4 = 'General / Outlier' AND p.topic_label IS NULL))
                GROUP BY date_trunc('hour', p.timestamp, 'UTC')
            )
            SELECT
                bucket_hour, positive_count, neutral_count, negative_count,
                positive_weighted, negative_weighted, neutral_weighted,
                total_weighted, total_weight_sq, weighted_signal_sum,
                signal_sum, signal_sq_sum, news_total_weighted,
                news_weighted_signal, social_total_weighted,
                social_weighted_signal, catalyst_posts
            FROM canonical
            UNION ALL
            SELECT
                bucket_hour, positive_count, neutral_count, negative_count,
                positive_weighted, negative_weighted, neutral_weighted,
                total_weighted, total_weight_sq, weighted_signal_sum,
                signal_sum, signal_sq_sum, news_total_weighted,
                news_weighted_signal, social_total_weighted,
                social_weighted_signal, catalyst_posts
            FROM legacy
            UNION ALL
            SELECT
                bucket_hour, positive_count, neutral_count, negative_count,
                positive_weighted, negative_weighted, neutral_weighted,
                total_weighted, total_weight_sq, weighted_signal_sum,
                signal_sum, signal_sq_sum, news_total_weighted,
                news_weighted_signal, social_total_weighted,
                social_weighted_signal, catalyst_posts
            FROM hot
            ORDER BY bucket_hour
            "#,
        )
        .bind(&symbol)
        .bind(warmup_cutoff)
        .bind(platform.as_deref())
        .bind(topic.as_deref())
        .bind(is_filtered)
        .fetch_all(&state.pool)
        .await
        .map_err(internal_error)
    };

    let latest_session_fut = async {
        Ok::<_, (StatusCode, String)>(
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT market_session FROM stock_quotes WHERE symbol = $1 ORDER BY timestamp DESC LIMIT 1",
            )
            .bind(&symbol)
            .fetch_optional(&state.pool)
            .await
            .map_err(internal_error)?
            .flatten(),
        )
    };

    let pe_history_fut = async {
        let rows = sqlx::query(
            r#"
            SELECT observed_at, pe_relative_sector
            FROM stock_metrics_history
            WHERE symbol = $1
              AND pe_relative_sector IS NOT NULL
            ORDER BY observed_at ASC
            "#,
        )
        .bind(&symbol)
        .fetch_all(&state.pool)
        .await
        .map_err(internal_error)?;

        let history: Vec<(DateTime<Utc>, SectorRelativeScore)> = rows
            .into_iter()
            .filter_map(|row| {
                let ts: DateTime<Utc> = row.get("observed_at");
                let raw: Option<f64> = row.get("pe_relative_sector");
                raw.and_then(SectorRelativeScore::from_stored)
                    .map(|score| (ts, score))
            })
            .collect();
        Ok::<_, (StatusCode, String)>(history)
    };

    let vix_history_fut = async {
        let rows = sqlx::query(
            r#"
            WITH vix_window AS (
                SELECT
                    COALESCE(last_observed_at, bucket_hour + INTERVAL '59 minutes') AS observed_at,
                    close_price AS price,
                    1 AS source_rank
                FROM market_hourly_facts
                WHERE symbol = $1 AND bucket_hour >= $2 AND close_price IS NOT NULL AND close_price > 0

                UNION ALL

                SELECT
                    timestamp AS observed_at,
                    price,
                    0 AS source_rank
                FROM stock_quotes
                WHERE symbol = $1 AND timestamp >= $2 AND price IS NOT NULL AND price > 0

                UNION ALL

                (
                    SELECT timestamp AS observed_at, price, 0 AS source_rank
                    FROM stock_quotes
                    WHERE symbol = $1 AND timestamp < $2 AND price IS NOT NULL AND price > 0
                    ORDER BY timestamp DESC
                    LIMIT 1
                )

                UNION ALL

                (
                    SELECT
                        COALESCE(last_observed_at, bucket_hour + INTERVAL '59 minutes') AS observed_at,
                        close_price AS price,
                        1 AS source_rank
                    FROM market_hourly_facts
                    WHERE symbol = $1 AND bucket_hour < $2 AND close_price IS NOT NULL AND close_price > 0
                    ORDER BY bucket_hour DESC
                    LIMIT 1
                )
            )
            SELECT DISTINCT ON (observed_at) observed_at, price
            FROM vix_window
            WHERE price IS NOT NULL AND price > 0
            ORDER BY observed_at ASC, source_rank ASC
            "#,
        )
        .bind(&state.vix_symbol)
        .bind(warmup_cutoff)
        .fetch_all(&state.pool)
        .await
        .map_err(internal_error)?;

        let history: Vec<(DateTime<Utc>, f64)> = rows
            .into_iter()
            .map(|row| (row.get("observed_at"), row.get("price")))
            .collect();
        Ok::<_, (StatusCode, String)>(history)
    };

    let coverage_fut = async {
        sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
            r#"
            SELECT LEAST(
                (SELECT MIN(timestamp) FROM posts
                 WHERE symbol = $1
                   AND ($2::TEXT IS NULL OR platform = $2)
                   AND ($3::TEXT IS NULL OR topic_label = $3)),
                (SELECT MIN(bucket_hour) FROM hourly_sentiment_facts
                 WHERE symbol = $1
                   AND ($2::TEXT IS NULL OR platform = $2)
                   AND ($3::TEXT IS NULL OR topic_label = $3)),
                CASE WHEN $4::BOOLEAN = FALSE THEN
                    (SELECT MIN(bucket_hour) FROM hourly_sentiment_agg WHERE symbol = $1)
                ELSE NULL END
            ) AS coverage_start
            "#,
        )
        .bind(&symbol)
        .bind(platform.as_deref())
        .bind(topic.as_deref())
        .bind(is_filtered)
        .fetch_one(&state.pool)
        .await
        .map_err(internal_error)
    };

    let sentiment_baseline_fut = async {
        let row = sqlx::query(SENTIMENT_BASELINE_28D_SQL)
            .bind(&symbol)
            .bind(platform.as_deref())
            .bind(topic.as_deref())
            .fetch_optional(&state.pool)
            .await
            .map_err(internal_error)?;
        Ok::<Option<(f64, f64, i64)>, (StatusCode, String)>(row.and_then(|r| {
            let mean: Option<f64> = r.get("mean_sentiment");
            let stddev: Option<f64> = r.get("stddev_sentiment");
            let samples: i64 = r.get("sample_hours");
            Some((mean?, stddev?, samples))
        }))
    };

    let earnings_fut = async {
        let rows = sqlx::query(
            r#"
            SELECT report_date, report_hour, eps_estimate, quarter, fiscal_year
            FROM symbol_earnings_calendar
            WHERE symbol = $1
            ORDER BY report_date ASC
            "#,
        )
        .bind(&symbol)
        .fetch_all(&state.pool)
        .await
        .map_err(internal_error)?;
        Ok::<_, (StatusCode, String)>(rows)
    };

    let sec_filings_fut = async {
        let rows = sqlx::query(
            r#"
            SELECT accession_number, form_type, accepted_at, items, filing_url,
                   insider_name, insider_title, transaction_code, is_10b5_1, dollar_value
            FROM sec_filings
            WHERE symbol = $1
              AND accepted_at >= NOW() - INTERVAL '30 days'
              AND (
                  form_type NOT IN ('4', '4/A')
                  OR transaction_code = 'P'
                  OR (transaction_code = 'S' AND is_10b5_1 IS NOT TRUE)
              )
            ORDER BY accepted_at DESC
            LIMIT 6
            "#,
        )
        .bind(&symbol)
        .fetch_all(&state.pool)
        .await
        .map_err(internal_error)?;
        Ok::<_, (StatusCode, String)>(rows)
    };

    let options_iv_fut = async {
        let row = sqlx::query(
            r#"
            SELECT expiration_date, dte_days, atm_iv, implied_6h_range_pct, put_call_volume_ratio
            FROM symbol_options_snapshots
            WHERE symbol = $1
              AND observed_at >= NOW() - INTERVAL '7 days'
            ORDER BY observed_at DESC
            LIMIT 1
            "#,
        )
        .bind(&symbol)
        .fetch_optional(&state.pool)
        .await;
        match row {
            Ok(Some(r)) => Some(LatestOptionsImplied {
                expiration_date: r.get("expiration_date"),
                dte_days: r.get("dte_days"),
                atm_iv: r.get("atm_iv"),
                implied_6h_range_pct: r.get("implied_6h_range_pct"),
                put_call_volume_ratio: r.get("put_call_volume_ratio"),
            }),
            Ok(None) => None,
            Err(error) => {
                tracing::debug!(symbol = %symbol, %error, "options snapshot lookup skipped");
                None
            }
        }
    };

    let (
        (primary_future_symbol, hourly_market_rows),
        sentiment_rows,
        latest_market_session,
        pe_history,
        vix_history,
        coverage_start,
        sentiment_baseline,
        earnings_rows,
        sec_filing_rows,
    ) = tokio::try_join!(
        market_fut,
        sentiment_fut,
        latest_session_fut,
        pe_history_fut,
        vix_history_fut,
        coverage_fut,
        sentiment_baseline_fut,
        earnings_fut,
        sec_filings_fut,
    )?;
    let latest_options_iv = options_iv_fut.await;

    let recent_sec_filings: Vec<SecFilingSummary> = sec_filing_rows
        .into_iter()
        .map(|row| {
            let accepted_at: DateTime<Utc> = row.get("accepted_at");
            SecFilingSummary {
                accession_number: row.get("accession_number"),
                form_type: row.get("form_type"),
                accepted_at: accepted_at.to_rfc3339().replace("+00:00", "Z"),
                items: row.get("items"),
                filing_url: row.get("filing_url"),
                insider_name: row.get("insider_name"),
                insider_title: row.get("insider_title"),
                transaction_code: row.get("transaction_code"),
                is_10b5_1: row.get("is_10b5_1"),
                dollar_value: row.get("dollar_value"),
            }
        })
        .collect();

    let earnings_calendar: Vec<(chrono::NaiveDate, Option<String>)> = earnings_rows
        .iter()
        .map(|row| (row.get("report_date"), row.get("report_hour")))
        .collect();
    let next_earnings: Option<EarningsInfo> = {
        let et_now = now.with_timezone(&New_York);
        let et_today = et_now.date_naive();
        let et_hour_now = et_now.hour();
        earnings_rows.iter().find_map(|row| {
            let report_date: chrono::NaiveDate = row.get("report_date");
            let report_hour: Option<String> = row.get("report_hour");
            let diff = (report_date - et_today).num_days();
            if diff < 0 || (diff == 0 && report_hour.as_deref() == Some("bmo") && et_hour_now >= 9)
            {
                return None;
            }
            let days_until = i32::try_from(diff).ok()?;
            Some(EarningsInfo {
                report_date: report_date.format("%Y-%m-%d").to_string(),
                report_hour,
                days_until,
                eps_estimate: row.get("eps_estimate"),
                quarter: row.get("quarter"),
                fiscal_year: row.get("fiscal_year"),
            })
        })
    };

    let total_hours = hours + SIGNAL_WARMUP_HOURS;
    let total_len = total_hours as usize + 1;
    let mut full_buckets: Vec<CorrelationBucket> = Vec::with_capacity(total_len);
    let mut accum: Vec<BucketAccum> = Vec::with_capacity(total_len);
    let mut bucket_indices: std::collections::HashMap<DateTime<Utc>, usize> =
        std::collections::HashMap::with_capacity(total_len);

    for offset in (0..=total_hours).rev() {
        let bucket_time = current_hour - chrono::Duration::hours(offset);
        let ts_str = bucket_time.to_rfc3339().replace("+00:00", "Z");
        let idx = full_buckets.len();
        bucket_indices.insert(bucket_time, idx);
        accum.push(BucketAccum {
            bucket_time,
            total_weighted: 0.0,
            total_weight_sq: 0.0,
            weighted_signal: 0.0,
            unweighted_signal_sum: 0.0,
            unweighted_signal_sq_sum: 0.0,
            news_total_weighted: 0.0,
            news_weighted_signal: 0.0,
            social_total_weighted: 0.0,
            social_weighted_signal: 0.0,
            catalyst_posts: 0,
            high_price: None,
            low_price: None,
            volume: None,
        });
        full_buckets.push(CorrelationBucket {
            timestamp: ts_str,
            positive: 0,
            neutral: 0,
            negative: 0,
            price_change: None,
            price_pct: None,
            future_change: None,
            future_pct: None,
            is_market_open: false,
            sentiment_index: 0.0,
            sentiment_sma: 0.0,
            raw_price: None,
            buy_signal: None,
            signal_quality: None,
            buy_score: None,
            support_price: None,
            support_pct: None,
            resistance_price: None,
            resistance_pct: None,
            sentiment_macd: None,
            sentiment_signal: None,
            sentiment_hist: None,
            sentiment_ci_low: None,
            sentiment_ci_high: None,
            sentiment_half_width: None,
            sentiment_significant: None,
            sentiment_bound_method: None,
            signal_return_pct: None,
            signal_barrier_pct: None,
            signal_horizon_bars: None,
            effective_sample_size: None,
            sentiment_z_score: None,
            rvol: None,
            news_sentiment: None,
            social_sentiment: None,
            days_to_earnings: None,
            trailing_lead_r: None,
            conformal_tier: None,
            conformal_threshold_pct: None,
            calibrated_hit_prob: None,
        });
    }

    // 1. Apply resampled target and future quotes to UTC-hour closes
    struct HourlyMarketRow {
        bucket_hour: DateTime<Utc>,
        price: f64,
        price_change: Option<f64>,
    }

    let mut target_market_data = Vec::new();
    let mut future_market_data = Vec::new();
    for row in hourly_market_rows {
        let sym: String = row.get("symbol");
        let b_hour: DateTime<Utc> = row.get("bucket_hour");
        let high_price: Option<f64> = row.get("high_price");
        let low_price: Option<f64> = row.get("low_price");
        let price: f64 = row.get("price");
        let volume: Option<f64> = row.get("volume");
        let price_change: Option<f64> = row.get("price_change");
        let is_market_open: bool = row.get("is_market_open");

        if sym == symbol {
            target_market_data.push(HourlyMarketRow {
                bucket_hour: b_hour,
                price,
                price_change,
            });
            let b_hour_aligned = b_hour
                .with_minute(0)
                .and_then(|v| v.with_second(0))
                .and_then(|v| v.with_nanosecond(0))
                .unwrap_or(b_hour);
            if let Some(&idx) = bucket_indices.get(&b_hour_aligned) {
                full_buckets[idx].price_change = price_change;
                full_buckets[idx].raw_price = Some(price);
                full_buckets[idx].is_market_open = is_market_open;
                accum[idx].high_price = high_price;
                accum[idx].low_price = low_price;
                accum[idx].volume = volume;
            }
        } else if primary_future_symbol.as_deref() == Some(&sym) {
            future_market_data.push(HourlyMarketRow {
                bucket_hour: b_hour,
                price,
                price_change,
            });
        }
    }

    let latest_future_price = future_market_data.last().map(|row| row.price);
    for row in future_market_data {
        let b_hour_aligned = row
            .bucket_hour
            .with_minute(0)
            .and_then(|v| v.with_second(0))
            .and_then(|v| v.with_nanosecond(0))
            .unwrap_or(row.bucket_hour);
        if let Some(&idx) = bucket_indices.get(&b_hour_aligned) {
            full_buckets[idx].future_change = row.price_change;
            if let Some(lfp) = latest_future_price.filter(|&p| p != 0.0) {
                full_buckets[idx].future_pct = Some((row.price - lfp) / lfp * 100.0);
            }
        }
    }

    // 2. Apply single-snapshot cold (canonical/legacy) + hot hourly sentiment rows
    for row in sentiment_rows {
        let b_hour: DateTime<Utc> = row.get("bucket_hour");
        let b_hour_aligned = b_hour
            .with_minute(0)
            .and_then(|v| v.with_second(0))
            .and_then(|v| v.with_nanosecond(0))
            .unwrap_or(b_hour);
        if let Some(&idx) = bucket_indices.get(&b_hour_aligned) {
            let pos = row.get::<i64, _>("positive_count");
            let neu = row.get::<i64, _>("neutral_count");
            let neg = row.get::<i64, _>("negative_count");
            let row_n = (pos + neu + neg).max(0) as f64;
            let tw: f64 = row.get("total_weighted");
            let tw_sq: f64 = row.get("total_weight_sq");
            full_buckets[idx].positive += pos;
            full_buckets[idx].neutral += neu;
            full_buckets[idx].negative += neg;
            accum[idx].total_weighted += tw;
            // Use persisted exact weight_sq_sum when present (migration 0010+),
            // falling back to uniform-weight approximation for legacy pre-0010 rows.
            accum[idx].total_weight_sq += if tw_sq > 0.0 {
                tw_sq
            } else if row_n > 0.0 {
                (tw * tw) / row_n
            } else {
                0.0
            };
            accum[idx].weighted_signal += row.get::<f64, _>("weighted_signal_sum");
            accum[idx].unweighted_signal_sum += row.get::<f64, _>("signal_sum");
            accum[idx].unweighted_signal_sq_sum += row.get::<f64, _>("signal_sq_sum");
            accum[idx].news_total_weighted += row.get::<f64, _>("news_total_weighted");
            accum[idx].news_weighted_signal += row.get::<f64, _>("news_weighted_signal");
            accum[idx].social_total_weighted += row.get::<f64, _>("social_total_weighted");
            accum[idx].social_weighted_signal += row.get::<f64, _>("social_weighted_signal");
            accum[idx].catalyst_posts += row.get::<i64, _>("catalyst_posts");
        }
    }

    // 4. Evaluate decayed sentiment, fixed SMA/MACD, trailing S/R, volatility,
    //    causal 28d z-score & RVOL, point-in-time v3 opportunity scores, cooldown,
    //    and triple-barrier outcomes.
    let timeline_eval = evaluate_signal_timeline(
        &mut full_buckets,
        &accum,
        &vix_history,
        &pe_history,
        &earnings_calendar,
        &state.vol_model,
        state.vol_model_source,
        latest_options_iv.as_ref(),
    );
    let current_opp = timeline_eval.opportunity;
    let volatility_forecast = timeline_eval.volatility_forecast;

    // 5. Trim warmup prefix to return exactly the requested display window (`hours + 1`)
    let display_start = full_buckets.len().saturating_sub(hours as usize + 1);
    let mut buckets = full_buckets.split_off(display_start);

    // 5b. Backfill 28-day z-score only if causal window had <24 warmup samples
    for b in &mut buckets {
        if b.sentiment_z_score.is_none() && b.positive + b.neutral + b.negative > 0 {
            b.sentiment_z_score = compute_sentiment_z_score(b.sentiment_index, sentiment_baseline);
        }
    }

    // 6. Relative price/S&R percentages normalized to latest price
    let latest_price = target_market_data.last().map(|q| q.price);
    let (mut support_price, mut resistance_price) = buckets
        .iter()
        .rev()
        .find_map(|b| b.support_price.zip(b.resistance_price))
        .unwrap_or((0.0, 0.0));
    if support_price == 0.0 && resistance_price == 0.0 {
        let display_prices: Vec<f64> = buckets.iter().filter_map(|b| b.raw_price).collect();
        if !display_prices.is_empty() {
            let mut sorted_prices = display_prices;
            sorted_prices.sort_by(f64::total_cmp);
            support_price = percentile(&sorted_prices, 0.05);
            resistance_price = percentile(&sorted_prices, 0.95);
        }
    }
    let (support_pct, resistance_pct) = if let Some(lp) = latest_price.filter(|&p| p != 0.0) {
        (
            (support_price - lp) / lp * 100.0,
            (resistance_price - lp) / lp * 100.0,
        )
    } else {
        (0.0, 0.0)
    };

    for b in &mut buckets {
        if let Some(lp) = latest_price.filter(|&p| p != 0.0) {
            if let Some(sup) = b.support_price {
                b.support_pct = Some((sup - lp) / lp * 100.0);
            }
            if let Some(res) = b.resistance_price {
                b.resistance_pct = Some((res - lp) / lp * 100.0);
            }
            if let Some(rp) = b.raw_price {
                b.price_pct = Some((rp - lp) / lp * 100.0);
            }
        }
    }

    // 7. Calculate Pearson correlation with lag sweeps over display window
    let (max_r, best_lag, lag_sweeps) = lagged_correlations(&buckets);
    let correlation_strength = if max_r.abs() > 0.6 {
        "strong"
    } else if max_r.abs() > 0.35 {
        "moderate"
    } else {
        "weak"
    };
    let sign = if max_r >= 0.0 { "+" } else { "" };
    let correlation_text = if max_r.abs() >= 0.15 {
        let relationship = if max_r >= 0.0 { "positive" } else { "negative" };
        if best_lag > 0 {
            format!("Sentiment leads price by {best_lag}h ({relationship}, r = {sign}{max_r:.2})")
        } else if best_lag < 0 {
            format!(
                "Price leads sentiment by {}h ({relationship}, r = {sign}{max_r:.2})",
                best_lag.abs()
            )
        } else {
            format!("Coincident correlation ({relationship}, r = {sign}{max_r:.2})")
        }
    } else {
        format!("Weak or no correlation (r = {sign}{max_r:.2})")
    };

    // 8. Closed regions over display window
    let mut raw_closed_regions = Vec::new();
    let mut current_start = None::<String>;
    for idx in 0..buckets.len() {
        if !buckets[idx].is_market_open {
            if current_start.is_none() {
                current_start = Some(buckets[idx].timestamp.clone());
            }
        } else if let Some(start_ts) = current_start.take() {
            let end_ts = buckets[idx.saturating_sub(1)].timestamp.clone();
            raw_closed_regions.push(ClosedRegion {
                start: start_ts,
                end: end_ts,
            });
        }
    }
    if let (Some(start_ts), Some(last)) = (current_start, buckets.last()) {
        raw_closed_regions.push(ClosedRegion {
            start: start_ts,
            end: last.timestamp.clone(),
        });
    }

    if latest_market_session.as_deref() == Some("regular") && !raw_closed_regions.is_empty() {
        if let (Some(last_region), Some(last_bucket)) = (raw_closed_regions.last(), buckets.last())
        {
            if last_region.end == last_bucket.timestamp {
                raw_closed_regions.pop();
            }
        }
    }

    let mut closed_regions = Vec::new();
    for r in raw_closed_regions {
        if let (Ok(t_start), Ok(t_end)) = (
            DateTime::parse_from_rfc3339(&r.start),
            DateTime::parse_from_rfc3339(&r.end),
        ) {
            if (t_end - t_start) >= chrono::Duration::hours(8) {
                closed_regions.push(r);
            }
        }
    }

    // 9. Coverage
    let coverage_complete = coverage_start.is_some_and(|start| start <= cutoff);
    let coverage_start_text = coverage_start.map(|value| value.to_rfc3339().replace("+00:00", "Z"));
    let coverage_notice = (!coverage_complete).then(|| {
        let boundary = coverage_start_text
            .as_deref()
            .unwrap_or("the first canonical observation");
        format!("Requested history begins before {boundary}; earlier buckets are reported as unavailable zeros.")
    });

    // 10. Strictly causal Mondrian conformal tiering & calibrated hit probability (Track 5.2)
    let conformal_calibration =
        if let Some(snapshot) = get_or_refresh_conformal_snapshot(&state).await {
            for bucket in &mut buckets {
                if bucket.buy_signal != Some(true) {
                    continue;
                }
                let Some(score) = bucket.buy_score else {
                    continue;
                };
                let Ok(ts) = DateTime::parse_from_rfc3339(&bucket.timestamp)
                    .map(|dt| dt.with_timezone(&Utc))
                else {
                    continue;
                };
                let (q_bad, _) = snapshot.q_bad_at(ts, conformal_cal::CONFORMAL_WINDOW_DAYS);
                let tier = social_sentiment_math::conformal::evaluate_conformal_signal_tier(
                    score,
                    bucket.trailing_lead_r,
                    q_bad,
                );
                bucket.conformal_tier = Some(tier.as_str().to_string());
                bucket.conformal_threshold_pct = q_bad.map(|q| q * 100.0);
                bucket.calibrated_hit_prob =
                    snapshot.calibrated_hit_prob_at(ts, tier).map(|(p, _, _)| p);
            }
            let latest_lead_r = buckets.last().and_then(|b| b.trailing_lead_r);
            Some(snapshot.summarize_at(now, current_opp.as_ref().map(|o| o.score), latest_lead_r))
        } else {
            None
        };

    Ok(Json(CorrelationResponse {
        data: buckets,
        closed_regions,
        support_price,
        support_pct,
        resistance_price,
        resistance_pct,
        max_r,
        best_lag,
        lag_sweeps,
        correlation_text,
        correlation_strength: correlation_strength.to_string(),
        opportunity: current_opp,
        coverage_start: coverage_start_text,
        coverage_end: now.to_rfc3339().replace("+00:00", "Z"),
        coverage_complete,
        coverage_mode: if is_filtered {
            "dimension-preserving".to_string()
        } else {
            "legacy-unfiltered+canonical".to_string()
        },
        coverage_notice,
        next_earnings,
        recent_sec_filings,
        conformal_calibration,
        volatility_forecast,
    }))
}

async fn get_or_refresh_conformal_snapshot(
    state: &AppState,
) -> Option<conformal_cal::ConformalCalibrationSnapshot> {
    if let Some(cached) = state.conformal_cache.get().await {
        return Some(cached);
    }
    match conformal_cal::build_conformal_snapshot(
        &state.pool,
        &state.vix_symbol,
        &state.conformal_sentiment_cache,
        &state.vol_model,
    )
    .await
    {
        Ok(snapshot) => {
            state.conformal_cache.set(snapshot.clone()).await;
            Some(snapshot)
        }
        Err(error) => {
            warn!(%error, "failed to compute conformal calibration snapshot");
            None
        }
    }
}

async fn conformal_calibration_handler(
    State(state): State<AppState>,
) -> Result<Json<conformal_cal::ConformalCalibrationSummary>, (StatusCode, String)> {
    let snapshot = get_or_refresh_conformal_snapshot(&state)
        .await
        .ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "conformal calibration snapshot unavailable".to_string(),
            )
        })?;
    Ok(Json(snapshot.summarize_at(Utc::now(), None, None)))
}

async fn postgres_listener(database_dsn: String, post_events: broadcast::Sender<String>) {
    loop {
        match PgListener::connect(&database_dsn).await {
            Ok(mut listener) => {
                if let Err(error) = listener.listen("new_posts").await {
                    warn!(%error, "failed to subscribe to PostgreSQL notifications");
                } else {
                    info!("listening for new_posts PostgreSQL notifications");
                    loop {
                        match listener.recv().await {
                            Ok(notification) => {
                                let _ = post_events.send(notification.payload().to_string());
                            }
                            Err(error) => {
                                warn!(%error, "PostgreSQL notification listener disconnected");
                                break;
                            }
                        }
                    }
                }
            }
            Err(error) => warn!(%error, "failed to connect PostgreSQL notification listener"),
        }
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
}

async fn ws_handler(State(state): State<AppState>, ws: WebSocketUpgrade) -> impl IntoResponse {
    let receiver = state.post_events.subscribe();
    ws.on_upgrade(move |socket| handle_socket(socket, receiver))
}

async fn handle_socket(mut socket: WebSocket, mut receiver: broadcast::Receiver<String>) {
    info!("WebSocket client connected");
    loop {
        tokio::select! {
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
            event = receiver.recv() => {
                match event {
                    Ok(payload) => {
                        if socket.send(Message::Text(payload)).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(skipped, "WebSocket client lagged behind post stream");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    info!("WebSocket client disconnected");
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    eprintln!("Starting Rust Axum api-service...");
    info!("Starting Rust Axum api-service...");

    let config = Config::from_env();
    let pool = PgPoolOptions::new()
        .max_connections(20)
        .connect(&config.database_dsn)
        .await?;
    let (post_events, _) = broadcast::channel(256);
    tokio::spawn(postgres_listener(
        config.database_dsn.clone(),
        post_events.clone(),
    ));
    let cache_ttl = stats_cache_ttl_from_env();
    let conformal_ttl = conformal_cache_ttl_from_env();
    let ledger_config = signal_ledger::SignalLedgerConfig::from_env();
    let (vol_model, vol_model_source) = load_volatility_model_from_env();
    let (meta_model, meta_model_source) = load_meta_model_from_env();
    info!(
        source = meta_model_source,
        "shadow-mode meta-model configured"
    );
    let state = AppState {
        pool,
        post_events,
        vix_symbol: config.vix_symbol,
        admin_api_key: std::env::var("ADMIN_API_KEY").unwrap_or_default(),
        global_context_enabled: config.global_context_enabled,
        leaderboard_cache: TtlCache::new(cache_ttl),
        sources_cache: TtlCache::new(cache_ttl),
        conformal_cache: TtlCache::new(conformal_ttl),
        conformal_sentiment_cache: conformal_cal::ConformalSentimentCache::new(),
        ledger_config: ledger_config.clone(),
        vol_model,
        vol_model_source,
        meta_model,
    };
    if ledger_config.ledger_enabled {
        signal_ledger::spawn_signal_ledger_loop(state.clone());
    }

    let app = build_app(state);

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8000);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    eprintln!("Listening on http://{}", addr);
    info!("Listening on http://{}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    Ok(())
}

fn build_app(state: AppState) -> Router {
    let mut app = Router::new()
        .route("/health", get(health_handler))
        .route("/api/health", get(health_handler))
        .route("/metrics", get(prometheus_handler))
        .route("/api/v1/sentiment", get(dashboard_handler))
        .route("/api/v1/tracked-symbols", get(tracked_symbols_handler))
        .route("/api/stats/dashboard", get(dashboard_handler))
        .route("/api/stats/sentiment", get(sentiment_stats_handler))
        .route("/api/stats/topics", get(topic_stats_handler))
        .route("/api/stats/correlation", get(correlation_handler))
        .route("/api/stats/leaderboard", get(leaderboard_handler))
        .route("/api/stats/sources", get(sources_handler))
        .route("/api/stats/calibration", get(calibration_handler))
        .route("/api/stats/conformal", get(conformal_calibration_handler))
        .route(
            "/api/stats/signal-ledger",
            get(signal_ledger::signal_ledger_handler),
        )
        .route("/api/stats/market", get(market_handler))
        .route("/api/stats/market/latest", get(latest_market_handler))
        .route("/api/stats/market/delta", get(market_delta_handler))
        .route("/api/stats/metrics", get(stock_metrics_handler))
        .route("/api/posts", get(posts_handler))
        .route("/api/stats/posts", get(posts_handler))
        .route("/api/stats/stream", get(ws_handler))
        .route("/ws", get(ws_handler))
        .merge(admin::router())
        .merge(docs::router())
        .merge(global_context::router())
        .layer(middleware::from_fn(track_http_metrics))
        .with_state(state);
    if let Some(cors) = cors_layer_from_env() {
        app = app.layer(cors);
    }
    app
}

#[cfg(test)]
mod tests {
    use super::{
        compute_sentiment_macd, compute_sentiment_z_score, evaluate_signal_timeline, pearson,
        percentile, point_in_time_lookup, source_status, validated_hours, BucketAccum,
        CorrelationBucket, SectorRelativeScore, TtlCache, CALIBRATION_AGREEMENT_SQL,
        HOT_POSTS_HOURLY_SQL, LEADERBOARD_SQL, SENTIMENT_BASELINE_28D_SQL, SENTIMENT_STATS_SQL,
        SIGNAL_WARMUP_HOURS, TOPIC_STATS_SQL,
    };
    use chrono::{DateTime, Duration as ChronoDuration, Utc};
    use social_sentiment_math::scoring::compute_opportunity;
    use std::time::{Duration, Instant};

    fn sample_timeline(
        start: DateTime<Utc>,
        len: usize,
    ) -> (Vec<CorrelationBucket>, Vec<BucketAccum>) {
        let mut buckets = Vec::with_capacity(len);
        let mut accum = Vec::with_capacity(len);
        for i in 0..len {
            let t = start + ChronoDuration::hours(i as i64);
            let is_open = (i % 24) >= 9 && (i % 24) <= 15;
            // Create oscillating price around 100..112 with a pullback & recovery near the end
            let phase = (i % 16) as f64;
            let price = 100.0 + (phase - 8.0).abs();
            let (pos, neu, neg, sig_mean) = if i % 24 == 12 {
                // Strong consensus bullish hour
                (18, 2, 0, 0.72)
            } else if i % 24 == 10 {
                // Empty 0-post hour (must never trigger crossover!)
                (0, 0, 0, 0.0)
            } else {
                (4, 4, 6, -0.15)
            };
            let n = (pos + neu + neg) as f64;
            let w = 1.5;
            accum.push(BucketAccum {
                bucket_time: t,
                total_weighted: n * w,
                total_weight_sq: n * w * w,
                weighted_signal: n * w * sig_mean,
                unweighted_signal_sum: n * sig_mean,
                unweighted_signal_sq_sum: n * sig_mean * sig_mean
                    + if n > 1.0 { 0.05 * n } else { 0.0 },
                news_total_weighted: if pos > 0 { 1.8 } else { 0.0 },
                news_weighted_signal: if pos > 0 { 1.8 * sig_mean } else { 0.0 },
                social_total_weighted: if n > 0.0 { n * w } else { 0.0 },
                social_weighted_signal: if n > 0.0 { n * w * sig_mean } else { 0.0 },
                catalyst_posts: if i % 24 == 12 { 1 } else { 0 },
                high_price: Some(price + 0.5),
                low_price: Some((price - 0.5).max(0.01)),
                volume: is_open.then_some(1_000_000.0 + (i % 7) as f64 * 100_000.0),
            });
            buckets.push(CorrelationBucket {
                timestamp: t.to_rfc3339().replace("+00:00", "Z"),
                positive: pos,
                neutral: neu,
                negative: neg,
                price_change: None,
                price_pct: None,
                future_change: None,
                future_pct: None,
                is_market_open: is_open,
                sentiment_index: 0.0,
                sentiment_sma: 0.0,
                raw_price: Some(price),
                buy_signal: None,
                signal_quality: None,
                buy_score: None,
                support_price: None,
                support_pct: None,
                resistance_price: None,
                resistance_pct: None,
                sentiment_macd: None,
                sentiment_signal: None,
                sentiment_hist: None,
                sentiment_ci_low: None,
                sentiment_ci_high: None,
                sentiment_half_width: None,
                sentiment_significant: None,
                sentiment_bound_method: None,
                signal_return_pct: None,
                signal_barrier_pct: None,
                signal_horizon_bars: None,
                effective_sample_size: None,
                sentiment_z_score: None,
                rvol: None,
                news_sentiment: None,
                social_sentiment: None,
                days_to_earnings: None,
                trailing_lead_r: None,
                conformal_tier: None,
                conformal_threshold_pct: None,
                calibrated_hit_prob: None,
            });
        }
        (buckets, accum)
    }

    #[test]
    fn signal_timeline_is_invariant_to_display_window_and_blocks_zero_post_fires() {
        let start = DateTime::parse_from_rfc3339("2026-08-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let total = 900usize; // > 168 + SIGNAL_WARMUP_HOURS (672)
        let (full_buckets, full_accum) = sample_timeline(start, total);
        let vix_hist = vec![(start, 20.0)];
        let pe_hist = vec![(start, SectorRelativeScore::from_stored(0.25).unwrap())];

        // Simulate `hours = 168` (warmup 120 + display 169 = 289)
        let len_168 = (168 + SIGNAL_WARMUP_HOURS) as usize + 1;
        let offset_168 = total - len_168;
        let mut b_168 = full_buckets[offset_168..].to_vec();
        let default_vol = super::VolatilityModelWeights::default();
        evaluate_signal_timeline(
            &mut b_168,
            &full_accum[offset_168..],
            &vix_hist,
            &pe_hist,
            &[],
            &default_vol,
            "default",
            None,
        );
        let display_168 = b_168.split_off(b_168.len() - 169);

        // Simulate `hours = 24` (warmup 120 + display 25 = 145)
        let len_24 = (24 + SIGNAL_WARMUP_HOURS) as usize + 1;
        let offset_24 = total - len_24;
        let mut b_24 = full_buckets[offset_24..].to_vec();
        evaluate_signal_timeline(
            &mut b_24,
            &full_accum[offset_24..],
            &vix_hist,
            &pe_hist,
            &[],
            &default_vol,
            "default",
            None,
        );
        let display_24 = b_24.split_off(b_24.len() - 25);

        // Every overlapping bucket in the last 24h must match identically across timeframes!
        let overlap_168 = &display_168[display_168.len() - 25..];
        for (a, b) in overlap_168.iter().zip(display_24.iter()) {
            assert_eq!(a.timestamp, b.timestamp);
            assert!((a.sentiment_index - b.sentiment_index).abs() < 1e-12);
            assert!((a.sentiment_sma - b.sentiment_sma).abs() < 1e-12);
            assert_eq!(a.support_price, b.support_price);
            assert_eq!(a.resistance_price, b.resistance_price);
            assert_eq!(a.buy_score, b.buy_score);
            assert_eq!(a.buy_signal, b.buy_signal);
            assert_eq!(a.signal_quality, b.signal_quality);
            assert_eq!(a.signal_return_pct, b.signal_return_pct);
        }

        // Closed hours must never emit buy arrows
        for b in &display_168 {
            if !b.is_market_open {
                assert_eq!(b.buy_signal, Some(false));
            }
        }
    }

    #[test]
    fn point_in_time_lookup_never_looks_ahead() {
        let t0 = DateTime::parse_from_rfc3339("2026-08-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t1 = t0 + ChronoDuration::hours(10);
        let t2 = t0 + ChronoDuration::hours(20);
        let series = vec![(t1, 1.0), (t2, 2.0)];

        assert_eq!(point_in_time_lookup(&series, t0), None);
        assert_eq!(point_in_time_lookup(&series, t1), Some(1.0));
        assert_eq!(
            point_in_time_lookup(&series, t1 + ChronoDuration::hours(5)),
            Some(1.0)
        );
        assert_eq!(point_in_time_lookup(&series, t2), Some(2.0));
    }

    #[test]
    fn volatility_forecast_falls_back_to_last_known_price_after_hours() {
        let start = DateTime::parse_from_rfc3339("2026-08-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let (mut buckets, mut accum) = sample_timeline(start, 200);
        let last_idx = buckets.len() - 1;
        buckets[last_idx].raw_price = None;
        buckets[last_idx].is_market_open = false;
        accum[last_idx].catalyst_posts = 0;

        let last_open_idx = buckets[..last_idx]
            .iter()
            .rposition(|b| b.is_market_open)
            .expect("expected prior regular-session open bar");
        accum[last_open_idx].catalyst_posts = 3;

        let last_price = buckets[..last_idx]
            .iter()
            .rev()
            .find_map(|b| b.raw_price.filter(|v| v.is_finite() && *v > 0.0))
            .expect("expected prior valid price in sample timeline");

        let default_vol = super::VolatilityModelWeights::default();
        let res = evaluate_signal_timeline(
            &mut buckets,
            &accum,
            &[],
            &[],
            &[],
            &default_vol,
            "default",
            None,
        );
        let fc = res
            .volatility_forecast
            .expect("expected volatility forecast");
        let dollars = fc
            .expected_6h_move_dollars
            .expect("expected dollar move using last known price");
        let expected_dollars = last_price * fc.expected_6h_range_pct / 100.0;
        assert!((dollars - expected_dollars).abs() < 1e-9);
        assert!(
            fc.drivers.iter().any(|d| d == "Catalyst topic active"),
            "expected closed-hour forecast to inherit catalyst driver from last open bar, got {:?}",
            fc.drivers
        );
    }

    #[test]
    fn volatility_forecast_populates_options_iv_edge_fields() {
        let start = DateTime::parse_from_rfc3339("2026-08-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let (mut buckets, accum) = sample_timeline(start, 200);
        let default_vol = super::VolatilityModelWeights::default();
        let exp = chrono::NaiveDate::from_ymd_opt(2026, 8, 28).unwrap();
        let opts = super::LatestOptionsImplied {
            expiration_date: exp,
            dte_days: 19,
            atm_iv: Some(0.95),
            implied_6h_range_pct: Some(15.0),
            put_call_volume_ratio: Some(1.32),
        };
        let res = evaluate_signal_timeline(
            &mut buckets,
            &accum,
            &[],
            &[],
            &[],
            &default_vol,
            "default",
            Some(&opts),
        );
        let fc = res
            .volatility_forecast
            .expect("expected volatility forecast");
        assert_eq!(fc.implied_6h_range_pct, Some(15.0));
        assert!((fc.atm_iv_pct.unwrap() - 95.0).abs() < 1e-9);
        assert_eq!(fc.vol_pricing_edge.as_deref(), Some("rich_iv"));
        assert_eq!(fc.vol_pricing_edge_label.as_deref(), Some("IV RICH"));
        assert_eq!(fc.put_call_volume_ratio, Some(1.32));
        assert_eq!(fc.options_expiration.as_deref(), Some("2026-08-28"));
        assert_eq!(fc.options_dte_days, Some(19));
    }

    #[tokio::test]
    async fn ttl_cache_hits_expires_invalidates_and_respects_zero_ttl() {
        let cache = TtlCache::new(Duration::from_secs(15));
        let start = Instant::now();
        assert_eq!(cache.get_at(start).await, None);

        cache.set_at(start, vec!["NVDA".to_string()]).await;
        assert_eq!(
            cache.get_at(start + Duration::from_secs(14)).await,
            Some(vec!["NVDA".to_string()])
        );
        assert_eq!(cache.get_at(start + Duration::from_secs(15)).await, None);

        cache.set_at(start, vec!["AMD".to_string()]).await;
        cache.invalidate().await;
        assert_eq!(cache.get_at(start).await, None);

        let disabled = TtlCache::new(Duration::ZERO);
        disabled.set_at(start, vec!["SMH".to_string()]).await;
        assert_eq!(disabled.get_at(start).await, None);
    }

    #[test]
    fn analytical_queries_union_cold_and_hot_tiers_and_aggregate_hot_posts() {
        assert!(LEADERBOARD_SQL.contains("hourly_sentiment_facts"));
        assert!(LEADERBOARD_SQL.contains("hourly_sentiment_agg"));
        assert!(LEADERBOARD_SQL.contains("date_trunc('hour', p.timestamp, 'UTC')"));

        assert!(SENTIMENT_STATS_SQL.contains("hourly_sentiment_facts"));
        assert!(SENTIMENT_STATS_SQL.contains("hourly_sentiment_agg"));
        assert!(SENTIMENT_STATS_SQL.contains("FROM posts"));

        assert!(TOPIC_STATS_SQL.contains("hourly_sentiment_facts"));
        assert!(TOPIC_STATS_SQL.contains("NULLIF(topic_label, 'Unassigned')"));
        assert!(TOPIC_STATS_SQL.contains("FROM posts"));

        assert!(HOT_POSTS_HOURLY_SQL.contains("GROUP BY date_trunc('hour', p.timestamp, 'UTC')"));
        assert!(HOT_POSTS_HOURLY_SQL.contains("weighted_signal_sum"));
        assert!(HOT_POSTS_HOURLY_SQL.contains("catalyst_posts"));
    }

    #[test]
    fn loads_valid_volatility_model_json_and_rejects_invalid() {
        let valid_json = r#"{
            "feature_names": [
                "log_hourly_volatility",
                "earnings_proximity",
                "has_catalyst_topic",
                "resistance_distance_atr",
                "effective_sample_size",
                "news_sentiment",
                "abs_news_social_divergence",
                "abs_sentiment_z",
                "et_hour_sq_offset",
                "log_vol_6h",
                "log_vol_5d"
            ],
            "conformal_alpha": 0.2,
            "conformal_q_log1p": 0.45,
            "intercept": 1.5,
            "means": [-4.7, 0.1, 0.5, 2.0, 20.0, 0.0, 0.2, 0.5, 4.2, -4.8, -4.7],
            "stds": [0.5, 0.2, 0.5, 1.5, 10.0, 0.4, 0.2, 0.5, 4.0, 0.6, 0.5],
            "coefs": [0.15, 0.1, 0.08, 0.03, 0.05, -0.04, 0.03, 0.02, -0.1, 0.07, 0.2]
        }"#;
        let parsed = super::load_volatility_model_from_json(valid_json).unwrap();
        assert!((parsed.intercept - 1.5).abs() < 1e-12);
        assert_eq!(parsed.coefs[0], 0.15);
        assert_eq!(parsed.conformal_alpha, 0.2);
        assert_eq!(parsed.conformal_q_log1p, 0.45);

        let v2_json = r#"{
            "feature_names": [
                "log_hourly_volatility",
                "earnings_proximity",
                "has_catalyst_topic",
                "resistance_distance_atr",
                "effective_sample_size",
                "news_sentiment",
                "abs_news_social_divergence",
                "abs_sentiment_z"
            ],
            "intercept": 1.5,
            "means": [-4.7, 0.1, 0.5, 2.0, 20.0, 0.0, 0.2, 0.5],
            "stds": [0.5, 0.2, 0.5, 1.5, 10.0, 0.4, 0.2, 0.5],
            "coefs": [0.4, 0.1, 0.08, 0.03, 0.05, -0.04, 0.03, 0.02]
        }"#;
        assert!(super::load_volatility_model_from_json(v2_json).is_none());

        let v1_json = r#"{
            "feature_names": [
                "hourly_volatility",
                "earnings_proximity",
                "has_catalyst_topic",
                "resistance_distance_atr",
                "effective_sample_size",
                "news_sentiment",
                "abs_news_social_divergence",
                "abs_sentiment_z"
            ],
            "intercept": 1.5,
            "means": [0.01, 0.1, 0.5, 2.0, 20.0, 0.0, 0.2, 0.5],
            "stds": [0.005, 0.2, 0.5, 1.5, 10.0, 0.4, 0.2, 0.5],
            "coefs": [0.4, 0.1, 0.08, 0.03, 0.05, -0.04, 0.03, 0.02]
        }"#;
        assert!(super::load_volatility_model_from_json(v1_json).is_none());

        let bad_std = r#"{
            "feature_names": [
                "log_hourly_volatility",
                "earnings_proximity",
                "has_catalyst_topic",
                "resistance_distance_atr",
                "effective_sample_size",
                "news_sentiment",
                "abs_news_social_divergence",
                "abs_sentiment_z",
                "et_hour_sq_offset",
                "log_vol_6h",
                "log_vol_5d"
            ],
            "intercept": 1.5,
            "means": [-4.7, 0.1, 0.5, 2.0, 20.0, 0.0, 0.2, 0.5, 4.2, -4.8, -4.7],
            "stds": [0.0, 0.2, 0.5, 1.5, 10.0, 0.4, 0.2, 0.5, 4.0, 0.6, 0.5],
            "coefs": [0.15, 0.1, 0.08, 0.03, 0.05, -0.04, 0.03, 0.02, -0.1, 0.07, 0.2]
        }"#;
        assert!(super::load_volatility_model_from_json(bad_std).is_none());

        let no_conformal = r#"{
            "feature_names": [
                "log_hourly_volatility",
                "earnings_proximity",
                "has_catalyst_topic",
                "resistance_distance_atr",
                "effective_sample_size",
                "news_sentiment",
                "abs_news_social_divergence",
                "abs_sentiment_z",
                "et_hour_sq_offset",
                "log_vol_6h",
                "log_vol_5d"
            ],
            "intercept": 1.5,
            "means": [-4.7, 0.1, 0.5, 2.0, 20.0, 0.0, 0.2, 0.5, 4.2, -4.8, -4.7],
            "stds": [0.5, 0.2, 0.5, 1.5, 10.0, 0.4, 0.2, 0.5, 4.0, 0.6, 0.5],
            "coefs": [0.15, 0.1, 0.08, 0.03, 0.05, -0.04, 0.03, 0.02, -0.1, 0.07, 0.2]
        }"#;
        let parsed_default_conf = super::load_volatility_model_from_json(no_conformal).unwrap();
        assert_eq!(
            parsed_default_conf.conformal_q_log1p,
            super::VolatilityModelWeights::default().conformal_q_log1p
        );

        let missing_names = r#"{
            "intercept": 1.5,
            "means": [-4.7, 0.1, 0.5, 2.0, 20.0, 0.0, 0.2, 0.5],
            "stds": [0.5, 0.2, 0.5, 1.5, 10.0, 0.4, 0.2, 0.5],
            "coefs": [0.4, 0.1, 0.08, 0.03, 0.05, -0.04, 0.03, 0.02]
        }"#;
        assert!(super::load_volatility_model_from_json(missing_names).is_none());

        let wrong_len = r#"{"feature_names": ["log_hourly_volatility"], "intercept": 1.5, "means": [0.0], "stds": [1.0], "coefs": [0.1]}"#;
        assert!(super::load_volatility_model_from_json(wrong_len).is_none());
        assert!(HOT_POSTS_HOURLY_SQL.contains("signal_sq_sum"));
        assert!(HOT_POSTS_HOURLY_SQL.contains("total_weight_sq"));
        assert!(HOT_POSTS_HOURLY_SQL.contains("p.source_tier"));
        assert!(SENTIMENT_BASELINE_28D_SQL.contains("STDDEV_SAMP"));
        assert!(CALIBRATION_AGREEMENT_SQL.contains("native_sentiment"));
    }

    #[test]
    fn loads_valid_meta_model_json_and_rejects_invalid() {
        let valid_json = r#"{
            "feature_names": [
                "prod_v3_score",
                "vix_price",
                "hourly_volatility",
                "support_distance_atr",
                "resistance_distance_atr",
                "sentiment_z_score",
                "sentiment_sma",
                "buzz_z",
                "rvol",
                "news_social_divergence",
                "trailing_lead_r",
                "et_hour"
            ],
            "intercept": 0.08,
            "means": [44.6, 21.2, 0.011, 2.1, 4.1, 0.5, 0.0, 1.5, 1.4, 0.3, 0.15, 12.4],
            "stds": [10.9, 4.6, 0.006, 3.1, 3.6, 0.75, 0.2, 2.5, 1.1, 0.4, 0.07, 1.9],
            "coefs": [0.22, 0.22, 0.16, 0.04, 0.05, 0.13, -0.12, 0.17, 0.09, 0.01, -0.06, 0.08]
        }"#;
        let parsed = super::load_meta_model_from_json(valid_json).unwrap();
        assert!((parsed.intercept - 0.08).abs() < 1e-12);
        assert_eq!(parsed.coefs[6], -0.12);

        let wrong_names = r#"{
            "feature_names": ["prod_v3_score"],
            "intercept": 0.0,
            "means": [44.6],
            "stds": [10.9],
            "coefs": [0.2]
        }"#;
        assert!(super::load_meta_model_from_json(wrong_names).is_none());

        let zero_std = valid_json.replace("10.9", "0.0");
        assert!(super::load_meta_model_from_json(&zero_std).is_none());
    }

    #[test]
    fn computes_per_ticker_sentiment_z_score_with_sample_guard() {
        assert_eq!(
            compute_sentiment_z_score(0.5, Some((0.2, 0.15, 20))),
            Some(2.0)
        );
        assert_eq!(compute_sentiment_z_score(0.5, Some((0.2, 0.15, 5))), None);
        assert_eq!(compute_sentiment_z_score(0.5, Some((0.2, 0.0, 20))), None);
        assert_eq!(compute_sentiment_z_score(0.5, None), None);
    }

    #[test]
    fn validates_query_window_bounds() {
        assert_eq!(validated_hours(None).expect("default window"), 24);
        assert!(validated_hours(Some(0)).is_err());
        assert!(validated_hours(Some(8_761)).is_err());
    }

    #[test]
    fn computes_pearson_from_observations() {
        let pairs = [(1.0, 2.0), (2.0, 4.0), (3.0, 6.0)];
        assert_eq!(pearson(&pairs), Some(1.0));
        assert_eq!(pearson(&pairs[..2]), None);
        assert_eq!(pearson(&[(1.0, 1.0), (1.0, 2.0), (1.0, 3.0)]), None);
    }

    #[test]
    fn computes_nearest_rank_percentile() {
        let values = [10.0, 20.0, 30.0, 40.0, 50.0];
        assert_eq!(percentile(&values, 0.05), 10.0);
        assert_eq!(percentile(&values, 0.95), 40.0);
        assert_eq!(percentile(&[], 0.5), 0.0);
    }

    #[test]
    fn reports_source_health_from_actual_cadence() {
        assert_eq!(source_status(0, 0, None), "silent");
        assert_eq!(source_status(2, 12, Some(60.0)), "active");
        assert_eq!(source_status(0, 12, Some(60.0)), "quiet");
        assert_eq!(source_status(0, 100, Some(20_000.0)), "stalled");
    }

    #[test]
    fn computes_opportunity_scoring_and_classification() {
        let opp = compute_opportunity(
            Some(101.0),
            100.0,
            120.0,
            0.5,
            0.2,
            Some(14.0),
            SectorRelativeScore::from_stored(0.5),
            &[105.0, 103.0, 101.0],
            &[0.1, 0.3, 0.5],
        );
        assert_eq!(opp.score, 100.0);
        assert_eq!(opp.classification, "STRONG BUY");
        assert_eq!(opp.color, "emerald");
        assert_eq!(opp.strategy, "Long Call Option (Buy Call)");
        assert_eq!(opp.items.len(), 4);
        assert_eq!(opp.checklist_strings().len(), 4);

        // Overvalued (negative pe_relative_sector) must not get the undervalued bonus.
        let overvalued = compute_opportunity(
            Some(101.0),
            100.0,
            120.0,
            0.5,
            0.2,
            Some(14.0),
            SectorRelativeScore::from_stored(-0.5),
            &[105.0, 103.0, 101.0],
            &[0.1, 0.3, 0.5],
        );
        assert_eq!(overvalued.score, 80.0);
        assert_eq!(overvalued.items.len(), 3);
        assert_eq!(overvalued.checklist_strings().len(), 3);
    }

    #[test]
    fn computes_sentiment_macd_carry_forward() {
        let indices = vec![Some(0.1), None, Some(0.3), Some(0.4), Some(0.5), Some(0.6)];
        let macd = compute_sentiment_macd(&indices, 3, 5, 2);
        assert_eq!(macd.len(), 6);
        assert_eq!(macd[0].macd, None);
        assert_eq!(macd[3].macd, None);
        assert!(macd[4].macd.is_some());
    }

    fn test_state_with_pool(
        pool: sqlx::PgPool,
        admin_api_key: &str,
        global_context_enabled: bool,
    ) -> super::AppState {
        let (post_events, _) = tokio::sync::broadcast::channel(16);
        super::AppState {
            pool,
            post_events,
            vix_symbol: "^VIX".to_string(),
            admin_api_key: admin_api_key.to_string(),
            global_context_enabled,
            leaderboard_cache: TtlCache::new(Duration::from_secs(10)),
            sources_cache: TtlCache::new(Duration::from_secs(10)),
            conformal_cache: TtlCache::new(Duration::from_secs(10)),
            conformal_sentiment_cache: super::conformal_cal::ConformalSentimentCache::new(),
            ledger_config: super::signal_ledger::SignalLedgerConfig::from_env(),
            vol_model: social_sentiment_math::volatility::VolatilityModelWeights::default(),
            vol_model_source: "default",
            meta_model: Some(social_sentiment_math::meta_model::MetaModelWeights::default()),
        }
    }

    fn test_state(admin_api_key: &str, global_context_enabled: bool) -> super::AppState {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(50))
            .connect_lazy("postgres://127.0.0.1:1/test")
            .expect("build lazy unreachable pool");
        test_state_with_pool(pool, admin_api_key, global_context_enabled)
    }

    async fn oneshot_request(
        app: axum::Router,
        req: axum::http::Request<axum::body::Body>,
    ) -> (axum::http::StatusCode, axum::http::HeaderMap, Vec<u8>) {
        use tower::ServiceExt;
        let response = app.oneshot(req).await.expect("execute request");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("read body");
        (status, headers, bytes.to_vec())
    }

    #[tokio::test]
    async fn health_routes_return_503_with_sanitized_body_when_db_unavailable() {
        for path in ["/health", "/api/health"] {
            let app = super::build_app(test_state("", false));
            let req = axum::http::Request::builder()
                .uri(path)
                .body(axum::body::Body::empty())
                .unwrap();
            let (status, _, body) = oneshot_request(app, req).await;
            assert_eq!(
                status,
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "{path}"
            );
            let text = String::from_utf8(body).unwrap();
            let json: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(
                json,
                serde_json::json!({"status": "unhealthy", "database": "unavailable"})
            );
            let lower = text.to_lowercase();
            assert!(!lower.contains("sqlx"));
            assert!(!lower.contains("postgres"));
            assert!(!lower.contains("127.0.0.1"));
        }
    }

    #[tokio::test]
    async fn admin_routes_fail_closed_and_validate_payloads() {
        // Empty server key fails closed even when an empty header is sent.
        let req = axum::http::Request::builder()
            .uri("/api/admin/symbols")
            .header("x-api-key", "")
            .body(axum::body::Body::empty())
            .unwrap();
        let (status, _, _) = oneshot_request(super::build_app(test_state("", false)), req).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);

        // Missing or wrong key fails with 403 on GET and POST.
        for (method, uri, body) in [
            ("GET", "/api/admin/symbols", axum::body::Body::empty()),
            (
                "POST",
                "/api/admin/symbols",
                axum::body::Body::from(r#"{"symbol":"NVDA"}"#),
            ),
        ] {
            let req = axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(body)
                .unwrap();
            let (status, _, _) =
                oneshot_request(super::build_app(test_state("top-secret", false)), req).await;
            assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        }

        let req = axum::http::Request::builder()
            .uri("/api/admin/symbols")
            .header("x-api-key", "wrong-key")
            .body(axum::body::Body::empty())
            .unwrap();
        let (status, _, _) =
            oneshot_request(super::build_app(test_state("top-secret", false)), req).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);

        // Global context disabled returns 404 after passing auth.
        let dup_exposures = serde_json::json!({
            "exposures": [
                {"instrument_key": "index:spx", "reason": "a", "display_order": 0},
                {"instrument_key": "index:spx", "reason": "b", "display_order": 1}
            ]
        })
        .to_string();
        let req = axum::http::Request::builder()
            .method("PUT")
            .uri("/api/admin/global-context/NVDA/exposures")
            .header("x-api-key", "top-secret")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(dup_exposures.clone()))
            .unwrap();
        let (status, _, _) =
            oneshot_request(super::build_app(test_state("top-secret", false)), req).await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);

        // Duplicate exposures return 422 when global context is enabled.
        let req = axum::http::Request::builder()
            .method("PUT")
            .uri("/api/admin/global-context/NVDA/exposures")
            .header("x-api-key", "top-secret")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(dup_exposures))
            .unwrap();
        let (status, _, _) =
            oneshot_request(super::build_app(test_state("top-secret", true)), req).await;
        assert_eq!(status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);

        // Empty match dimensions on event rules return 422 when enabled.
        let empty_rule = serde_json::json!({
            "rules": [{"name": "empty", "countries": [], "themes": [], "query_terms": []}]
        })
        .to_string();
        let req = axum::http::Request::builder()
            .method("PUT")
            .uri("/api/admin/global-context/NVDA/event-rules")
            .header("x-api-key", "top-secret")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(empty_rule))
            .unwrap();
        let (status, _, _) =
            oneshot_request(super::build_app(test_state("top-secret", true)), req).await;
        assert_eq!(status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);

        // Blank symbol creation is rejected with 422 after passing auth.
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/admin/symbols")
            .header("x-api-key", "top-secret")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(r#"{"symbol":"   "}"#))
            .unwrap();
        let (status, _, _) =
            oneshot_request(super::build_app(test_state("top-secret", true)), req).await;
        assert_eq!(status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn posts_routes_validate_query_params_and_general_outlier_sql() {
        for (uri, expected) in [
            ("/api/posts?limit=0", "limit must be between 1 and 1000"),
            ("/api/posts?limit=1001", "limit must be between 1 and 1000"),
            ("/api/stats/posts?offset=-1", "offset must be non-negative"),
            (
                "/api/posts?sentiment=bullish",
                "sentiment must be positive, neutral, or negative",
            ),
            (
                "/api/posts?hour=not-a-timestamp",
                "hour must be an RFC 3339 timestamp",
            ),
        ] {
            let req = axum::http::Request::builder()
                .uri(uri)
                .body(axum::body::Body::empty())
                .unwrap();
            let (status, _, body) =
                oneshot_request(super::build_app(test_state("", false)), req).await;
            assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{uri}");
            assert!(
                String::from_utf8(body).unwrap().contains(expected),
                "unexpected body for {uri}"
            );
        }

        assert!(super::POSTS_QUERY_SQL.contains("$4 = 'General / Outlier' AND topic_label IS NULL"));
    }

    #[tokio::test]
    async fn stats_and_global_context_routes_validate_inputs() {
        for uri in [
            "/api/stats/sentiment?symbol=NVDA&hours=0",
            "/api/stats/sentiment?symbol=NVDA&hours=9000",
        ] {
            let req = axum::http::Request::builder()
                .uri(uri)
                .body(axum::body::Body::empty())
                .unwrap();
            let (status, _, _) =
                oneshot_request(super::build_app(test_state("", false)), req).await;
            assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{uri}");
        }

        let req = axum::http::Request::builder()
            .uri("/api/stats/global-context?symbol=NVDA")
            .body(axum::body::Body::empty())
            .unwrap();
        let (status, _, _) = oneshot_request(super::build_app(test_state("", false)), req).await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);

        let req = axum::http::Request::builder()
            .uri("/api/stats/global-context?symbol=NVDA&horizon_sessions=45")
            .body(axum::body::Body::empty())
            .unwrap();
        let (status, _, _) = oneshot_request(super::build_app(test_state("", true)), req).await;
        assert_eq!(status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn metrics_and_docs_routes_respond_without_db() {
        let req = axum::http::Request::builder()
            .uri("/openapi.json")
            .body(axum::body::Body::empty())
            .unwrap();
        let (status, _, body) = oneshot_request(super::build_app(test_state("", false)), req).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let spec: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(spec["openapi"], "3.1.0");
        assert!(spec["paths"].get("/api/health").is_some());
        assert!(spec["paths"].get("/api/posts").is_some());
        assert!(spec["paths"].get("/api/stats/signal-ledger").is_some());

        let req = axum::http::Request::builder()
            .uri("/metrics")
            .body(axum::body::Body::empty())
            .unwrap();
        let (status, _, body) = oneshot_request(super::build_app(test_state("", false)), req).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let metrics_text = String::from_utf8(body).unwrap();
        assert!(metrics_text.contains("signal_ledger_"));
        assert!(metrics_text.contains(
            "http_request_duration_seconds_count{method=\"GET\",handler=\"/openapi.json\"}"
        ));

        let req = axum::http::Request::builder()
            .uri("/docs")
            .body(axum::body::Body::empty())
            .unwrap();
        let (status, headers, body) =
            oneshot_request(super::build_app(test_state("", false)), req).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(
            headers
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert!(String::from_utf8(body).unwrap().contains("/openapi.json"));
    }

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_DSN"]
    async fn live_postgres_health_and_posts_routes() {
        let dsn = std::env::var("TEST_DATABASE_DSN").expect("TEST_DATABASE_DSN must be set");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&dsn)
            .await
            .expect("connect to TEST_DATABASE_DSN");
        let state = test_state_with_pool(pool, "", false);

        let req = axum::http::Request::builder()
            .uri("/health")
            .body(axum::body::Body::empty())
            .unwrap();
        let (status, _, body) = oneshot_request(super::build_app(state.clone()), req).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"status": "healthy", "database": "connected"})
        );

        let req = axum::http::Request::builder()
            .uri("/api/posts?topic=General%20%2F%20Outlier&limit=5")
            .body(axum::body::Body::empty())
            .unwrap();
        let (status, _, body) = oneshot_request(super::build_app(state), req).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let posts: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(posts.is_array());
    }
}
