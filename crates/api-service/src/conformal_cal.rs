//! Strictly causal cross-symbol Mondrian conformal calibration cache (Track 5.2).
//!
//! Periodically (default every 10 minutes via `TtlCache`) replays the exact production
//! `compute_opportunity_v3` + triple-barrier pipeline over the last 88 days across all
//! active tracked equities/ETFs, producing a compact sorted list of resolved signals.
//!
//! Every live and historical lookup at timestamp `t` inspects ONLY signals whose
//! triple barrier resolved strictly prior to `t` (`resolved_at < t`) within the
//! trailing 28-day window `[t - 28d, t)` — guaranteeing zero lookahead.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use chrono::{DateTime, Duration, Timelike, Utc};
use chrono_tz::America::New_York;
use serde::{Deserialize, Serialize};
use social_sentiment_math::{
    bounds::{effective_sample_size, sentiment_confidence_interval, DEFAULT_ALPHA},
    conformal::{
        evaluate_conformal_signal_tier, mondrian_bad_score_threshold, wilson_hit_probability,
        ConformalSignalTier, DEFAULT_MONDRIAN_BAD_ALPHA, DEFAULT_MONDRIAN_MIN_BAD_SAMPLES,
    },
    market::SectorRelativeScore,
    scoring::{
        apply_signal_cooldown, compute_opportunity_v3, evaluate_triple_barrier,
        OpportunityV3Inputs, SignalQuality, SIGNAL_COOLDOWN_OPEN_BARS, TRIPLE_BARRIER_DOWN_MULT,
        TRIPLE_BARRIER_HORIZON_OPEN_BARS, TRIPLE_BARRIER_MIN_MOVE, TRIPLE_BARRIER_UP_MULT,
    },
    timeseries::{
        decayed_sentiment_series, rolling_hourly_atr, rolling_hourly_volatility, simple_return,
        trailing_trading_support_resistance, DEFAULT_ATR_MIN_BARS, DEFAULT_ATR_OPEN_BARS,
    },
    volatility::{predict_6h_volatility, VolatilityForecastInputs, VolatilityModelWeights},
};
use sqlx::{PgPool, Row};
use tokio::sync::Mutex;

use crate::{
    causal_lead_correlation, causal_z_score, days_to_next_earnings, point_in_time_lookup,
    BASELINE_Z_WINDOW_HOURS, MIN_BASELINE_Z_SAMPLES, RVOL_LOOKBACK_DAYS, RVOL_MIN_SAMPLES,
    SENTIMENT_HOURLY_DECAY, SIGNAL_SMA_PERIOD, SIGNAL_SR_MIN_OPEN_BARS, SIGNAL_SR_OPEN_BARS,
    SIGNAL_VOL_MIN_RETURNS, SIGNAL_VOL_OPEN_BARS, SIGNAL_VOL_SHORT_MIN_RETURNS,
    SIGNAL_VOL_SHORT_OPEN_BARS, SIGNAL_VOL_WEEKLY_MIN_RETURNS, SIGNAL_VOL_WEEKLY_OPEN_BARS,
};

pub const CONFORMAL_WINDOW_DAYS: i64 = 28;
/// Lookback window cached for historical display charts (30d display + 28d conformal warmup + 2d buffer).
const CONFORMAL_HISTORY_DAYS: i64 = 60;
const HOT_SENTIMENT_TAIL_HOURS: i64 = 6;
const FULL_SENTIMENT_RESYNC_HOURS: i64 = 24;
const MIN_TIER_PROB_SAMPLES: usize = 5;

#[derive(Debug, Clone)]
pub struct ResolvedV3Event {
    pub emitted_at: DateTime<Utc>,
    pub resolved_at: DateTime<Utc>,
    pub score: f64,
    pub is_good: bool,
    pub trailing_lead_r: Option<f64>,
    pub was_high_conviction: bool,
}

#[derive(Debug, Clone)]
pub struct SymbolRadarSnapshot {
    pub setup_score: f64,
    pub classification: String,
    pub trailing_lead_r: Option<f64>,
    pub expected_6h_range_pct: Option<f64>,
    pub expected_6h_range_low_pct: Option<f64>,
    pub expected_6h_range_high_pct: Option<f64>,
    pub vol_regime: Option<String>,
    pub days_to_earnings: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct ConformalCalibrationSnapshot {
    pub computed_at: DateTime<Utc>,
    /// Sorted ascending by `resolved_at`.
    pub events: Vec<ResolvedV3Event>,
    /// Latest per-symbol v3 setup score, 28d lead/lag, and 6h volatility forecast.
    pub radar_by_symbol: HashMap<String, SymbolRadarSnapshot>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ConformalCalibrationSummary {
    pub alpha: f64,
    #[serde(rename = "windowDays")]
    pub window_days: i64,
    #[serde(rename = "computedAt")]
    pub computed_at: String,
    #[serde(rename = "falseAlarmCeilingPct")]
    pub false_alarm_ceiling_pct: Option<f64>,
    #[serde(rename = "trailingBadSamples")]
    pub trailing_bad_samples: usize,
    #[serde(rename = "trailingResolved")]
    pub trailing_resolved: usize,
    #[serde(rename = "trailingGood")]
    pub trailing_good: usize,
    #[serde(rename = "trailingHitRate")]
    pub trailing_hit_rate: Option<f64>,
    #[serde(rename = "trailingWilsonLow")]
    pub trailing_wilson_low: Option<f64>,
    #[serde(rename = "trailingWilsonHigh")]
    pub trailing_wilson_high: Option<f64>,
    #[serde(rename = "highConvictionResolved")]
    pub high_conviction_resolved: usize,
    #[serde(rename = "highConvictionGood")]
    pub high_conviction_good: usize,
    #[serde(rename = "highConvictionHitRate")]
    pub high_conviction_hit_rate: Option<f64>,
    #[serde(rename = "highConvictionWilsonLow")]
    pub high_conviction_wilson_low: Option<f64>,
    #[serde(rename = "highConvictionWilsonHigh")]
    pub high_conviction_wilson_high: Option<f64>,
    #[serde(rename = "currentTier", skip_serializing_if = "Option::is_none")]
    pub current_tier: Option<String>,
    #[serde(rename = "calibratedHitProb", skip_serializing_if = "Option::is_none")]
    pub calibrated_hit_prob: Option<f64>,
    #[serde(
        rename = "calibratedHitProbLow",
        skip_serializing_if = "Option::is_none"
    )]
    pub calibrated_hit_prob_low: Option<f64>,
    #[serde(
        rename = "calibratedHitProbHigh",
        skip_serializing_if = "Option::is_none"
    )]
    pub calibrated_hit_prob_high: Option<f64>,
}

impl ConformalCalibrationSnapshot {
    /// Construct a snapshot from raw resolved events, sorting by `resolved_at` and
    /// precomputing each event's strictly causal `was_high_conviction` flag at `emitted_at`.
    pub fn from_events(computed_at: DateTime<Utc>, mut events: Vec<ResolvedV3Event>) -> Self {
        events.sort_by_key(|e| e.resolved_at);
        let mut snap = Self {
            computed_at,
            events,
            radar_by_symbol: HashMap::new(),
        };
        let mut hc_flags = Vec::with_capacity(snap.events.len());
        for ev in &snap.events {
            let (q_bad, _) = snap.q_bad_at(ev.emitted_at, CONFORMAL_WINDOW_DAYS);
            let tier = evaluate_conformal_signal_tier(ev.score, ev.trailing_lead_r, q_bad);
            hc_flags.push(tier == ConformalSignalTier::HighConviction);
        }
        for (ev, flag) in snap.events.iter_mut().zip(hc_flags) {
            ev.was_high_conviction = flag;
        }
        snap
    }

    /// Strictly causal Mondrian false-alarm ceiling `q_bad` at timestamp `t`,
    /// inspecting ONLY losing signals with `t - window_days <= resolved_at < t`.
    pub fn q_bad_at(&self, t: DateTime<Utc>, window_days: i64) -> (Option<f64>, usize) {
        let start = t - Duration::days(window_days);
        let end_idx = self.events.partition_point(|e| e.resolved_at < t);
        let start_idx = self.events[..end_idx].partition_point(|e| e.resolved_at < start);
        let mut bad_scores: Vec<f64> = self.events[start_idx..end_idx]
            .iter()
            .filter(|e| !e.is_good)
            .map(|e| (e.score / 100.0).clamp(0.0, 1.0))
            .collect();
        let bad_n = bad_scores.len();
        bad_scores.sort_by(|a, b| a.total_cmp(b));
        let q = mondrian_bad_score_threshold(
            &bad_scores,
            DEFAULT_MONDRIAN_BAD_ALPHA,
            DEFAULT_MONDRIAN_MIN_BAD_SAMPLES,
        );
        (q, bad_n)
    }

    /// Strictly causal empirical hit probability `(point, wilson_low, wilson_high)` at timestamp `t`
    /// for a signal classified into `tier`.
    pub fn calibrated_hit_prob_at(
        &self,
        t: DateTime<Utc>,
        tier: ConformalSignalTier,
    ) -> Option<(f64, f64, f64)> {
        if tier == ConformalSignalTier::Abstain {
            return None;
        }
        let start = t - Duration::days(CONFORMAL_WINDOW_DAYS);
        let end_idx = self.events.partition_point(|e| e.resolved_at < t);
        let start_idx = self.events[..end_idx].partition_point(|e| e.resolved_at < start);
        let slice = &self.events[start_idx..end_idx];

        if tier == ConformalSignalTier::HighConviction {
            let hc_total = slice.iter().filter(|e| e.was_high_conviction).count();
            if hc_total >= MIN_TIER_PROB_SAMPLES {
                let hc_good = slice
                    .iter()
                    .filter(|e| e.was_high_conviction && e.is_good)
                    .count();
                return wilson_hit_probability(hc_good, hc_total);
            }
        }
        let total = slice.len();
        let good = slice.iter().filter(|e| e.is_good).count();
        wilson_hit_probability(good, total)
    }

    /// Produce a full JSON-ready summary at timestamp `t`, optionally evaluating the
    /// live symbol's current `(score, trailing_lead_r)`.
    pub fn summarize_at(
        &self,
        t: DateTime<Utc>,
        current_score: Option<f64>,
        current_lead_r: Option<f64>,
    ) -> ConformalCalibrationSummary {
        let (q_bad, trailing_bad_samples) = self.q_bad_at(t, CONFORMAL_WINDOW_DAYS);
        let start = t - Duration::days(CONFORMAL_WINDOW_DAYS);
        let end_idx = self.events.partition_point(|e| e.resolved_at < t);
        let start_idx = self.events[..end_idx].partition_point(|e| e.resolved_at < start);
        let slice = &self.events[start_idx..end_idx];

        let trailing_resolved = slice.len();
        let trailing_good = slice.iter().filter(|e| e.is_good).count();
        let (trailing_hit_rate, trailing_wilson_low, trailing_wilson_high) =
            match wilson_hit_probability(trailing_good, trailing_resolved) {
                Some((p, lo, hi)) => (Some(p), Some(lo), Some(hi)),
                None => (None, None, None),
            };

        let high_conviction_resolved = slice.iter().filter(|e| e.was_high_conviction).count();
        let high_conviction_good = slice
            .iter()
            .filter(|e| e.was_high_conviction && e.is_good)
            .count();
        let (high_conviction_hit_rate, high_conviction_wilson_low, high_conviction_wilson_high) =
            match wilson_hit_probability(high_conviction_good, high_conviction_resolved) {
                Some((p, lo, hi)) => (Some(p), Some(lo), Some(hi)),
                None => (None, None, None),
            };

        let (current_tier, calibrated_hit_prob, calibrated_hit_prob_low, calibrated_hit_prob_high) =
            if let Some(score) = current_score {
                let tier = evaluate_conformal_signal_tier(score, current_lead_r, q_bad);
                let (p, lo, hi) = match self.calibrated_hit_prob_at(t, tier) {
                    Some((p, lo, hi)) => (Some(p), Some(lo), Some(hi)),
                    None => (None, None, None),
                };
                (Some(tier.as_str().to_string()), p, lo, hi)
            } else {
                (None, None, None, None)
            };

        ConformalCalibrationSummary {
            alpha: DEFAULT_MONDRIAN_BAD_ALPHA,
            window_days: CONFORMAL_WINDOW_DAYS,
            computed_at: self.computed_at.to_rfc3339().replace("+00:00", "Z"),
            false_alarm_ceiling_pct: q_bad.map(|q| q * 100.0),
            trailing_bad_samples,
            trailing_resolved,
            trailing_good,
            trailing_hit_rate,
            trailing_wilson_low,
            trailing_wilson_high,
            high_conviction_resolved,
            high_conviction_good,
            high_conviction_hit_rate,
            high_conviction_wilson_low,
            high_conviction_wilson_high,
            current_tier,
            calibrated_hit_prob,
            calibrated_hit_prob_low,
            calibrated_hit_prob_high,
        }
    }
}

#[derive(Debug, Default, Clone)]
struct CalSentimentBar {
    positive: i64,
    neutral: i64,
    negative: i64,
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
}

impl CalSentimentBar {
    fn add_assign(&mut self, other: &Self) {
        self.positive += other.positive;
        self.neutral += other.neutral;
        self.negative += other.negative;
        self.total_weighted += other.total_weighted;
        self.total_weight_sq += other.total_weight_sq;
        self.weighted_signal += other.weighted_signal;
        self.unweighted_signal_sum += other.unweighted_signal_sum;
        self.unweighted_signal_sq_sum += other.unweighted_signal_sq_sum;
        self.news_total_weighted += other.news_total_weighted;
        self.news_weighted_signal += other.news_weighted_signal;
        self.social_total_weighted += other.social_total_weighted;
        self.social_weighted_signal += other.social_weighted_signal;
        self.catalyst_posts += other.catalyst_posts;
    }
}

struct CachedSentimentState {
    symbols: Vec<String>,
    covered_from: DateTime<Utc>,
    frozen_before: DateTime<Utc>,
    last_full_sync: DateTime<Utc>,
    frozen_bars: HashMap<String, HashMap<DateTime<Utc>, CalSentimentBar>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SentimentFetchMode {
    Full,
    Incremental,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SentimentFetchPlan {
    mode: SentimentFetchMode,
    query_start: DateTime<Utc>,
    new_frozen_before: DateTime<Utc>,
}

fn plan_sentiment_fetch(
    cached: Option<&CachedSentimentState>,
    symbols: &[String],
    fetch_start: DateTime<Utc>,
    end_hour: DateTime<Utc>,
    now: DateTime<Utc>,
) -> SentimentFetchPlan {
    let new_frozen_before = (end_hour - Duration::hours(HOT_SENTIMENT_TAIL_HOURS)).max(fetch_start);
    if let Some(c) = cached {
        let same_symbols = c.symbols == symbols;
        let covers_start = fetch_start >= c.covered_from;
        let monotonic_window =
            c.frozen_before >= fetch_start && c.frozen_before <= new_frozen_before;
        let fresh_full_sync = now - c.last_full_sync < Duration::hours(FULL_SENTIMENT_RESYNC_HOURS);
        if same_symbols && covers_start && monotonic_window && fresh_full_sync {
            return SentimentFetchPlan {
                mode: SentimentFetchMode::Incremental,
                query_start: c.frozen_before,
                new_frozen_before,
            };
        }
    }
    SentimentFetchPlan {
        mode: SentimentFetchMode::Full,
        query_start: fetch_start,
        new_frozen_before,
    }
}

fn apply_sentiment_fetch(
    cached: &mut Option<CachedSentimentState>,
    plan: SentimentFetchPlan,
    symbols: &[String],
    fetch_start: DateTime<Utc>,
    now: DateTime<Utc>,
    delta: HashMap<String, HashMap<DateTime<Utc>, CalSentimentBar>>,
) -> HashMap<String, HashMap<DateTime<Utc>, CalSentimentBar>> {
    match plan.mode {
        SentimentFetchMode::Full => {
            let mut frozen_bars: HashMap<String, HashMap<DateTime<Utc>, CalSentimentBar>> =
                HashMap::new();
            let mut combined: HashMap<String, HashMap<DateTime<Utc>, CalSentimentBar>> =
                HashMap::new();
            for (sym, hours) in delta {
                for (hour, bar) in hours {
                    if hour < fetch_start {
                        continue;
                    }
                    if hour < plan.new_frozen_before {
                        frozen_bars
                            .entry(sym.clone())
                            .or_default()
                            .insert(hour, bar.clone());
                    }
                    combined.entry(sym.clone()).or_default().insert(hour, bar);
                }
            }
            *cached = Some(CachedSentimentState {
                symbols: symbols.to_vec(),
                covered_from: fetch_start,
                frozen_before: plan.new_frozen_before,
                last_full_sync: now,
                frozen_bars,
            });
            combined
        }
        SentimentFetchMode::Incremental => {
            let state = cached
                .as_mut()
                .expect("incremental sentiment fetch requires existing cache state");
            for hours in state.frozen_bars.values_mut() {
                hours.retain(|&hour, _| hour >= fetch_start);
            }
            state.frozen_bars.retain(|_, hours| !hours.is_empty());
            state.covered_from = fetch_start;

            let mut tail_bars: Vec<(String, DateTime<Utc>, CalSentimentBar)> = Vec::new();
            for (sym, hours) in delta {
                for (hour, bar) in hours {
                    if hour >= plan.query_start && hour < plan.new_frozen_before {
                        state
                            .frozen_bars
                            .entry(sym.clone())
                            .or_default()
                            .insert(hour, bar);
                    } else if hour >= plan.new_frozen_before {
                        tail_bars.push((sym.clone(), hour, bar));
                    }
                }
            }
            state.frozen_before = plan.new_frozen_before;

            let mut combined = state.frozen_bars.clone();
            for (sym, hour, bar) in tail_bars {
                combined.entry(sym).or_default().insert(hour, bar);
            }
            combined
        }
    }
}

/// Incremental in-memory cache of closed-hour `(symbol, bucket_hour)` sentiment rollups
/// shared across conformal calibration refreshes.
#[derive(Clone, Default)]
pub struct ConformalSentimentCache {
    inner: Arc<Mutex<Option<CachedSentimentState>>>,
}

impl ConformalSentimentCache {
    pub fn new() -> Self {
        Self::default()
    }

    async fn fetch_sentiment(
        &self,
        pool: &PgPool,
        symbols: &[String],
        fetch_start: DateTime<Utc>,
        end_hour: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<HashMap<String, HashMap<DateTime<Utc>, CalSentimentBar>>, sqlx::Error> {
        let plan = {
            let guard = self.inner.lock().await;
            plan_sentiment_fetch(guard.as_ref(), symbols, fetch_start, end_hour, now)
        };

        let sent_rows = sqlx::query(
            r#"
            SELECT
                symbol,
                bucket_hour,
                SUM(positive_count)::BIGINT AS positive,
                SUM(neutral_count)::BIGINT AS neutral,
                SUM(negative_count)::BIGINT AS negative,
                SUM(weight_sum)::DOUBLE PRECISION AS total_weighted,
                SUM(CASE
                    WHEN weight_sq_sum > 0.0 THEN weight_sq_sum
                    WHEN weight_sum > 0.0 AND post_count > 0 THEN
                        (2.0 * weight_sum * weight_sum) / GREATEST(post_count, 1)::DOUBLE PRECISION
                    ELSE 0.0
                END)::DOUBLE PRECISION AS total_weight_sq,
                SUM(weighted_signal_sum)::DOUBLE PRECISION AS weighted_signal,
                SUM(signal_sum)::DOUBLE PRECISION AS unweighted_signal_sum,
                SUM(signal_sq_sum)::DOUBLE PRECISION AS unweighted_signal_sq_sum,
                COALESCE(SUM(weight_sum) FILTER (WHERE platform IN ('finnhub', 'alpaca', 'press_wire', 'yahoo_rss', 'sec_edgar')), 0.0)::DOUBLE PRECISION AS news_total_weighted,
                COALESCE(SUM(weighted_signal_sum) FILTER (WHERE platform IN ('finnhub', 'alpaca', 'press_wire', 'yahoo_rss', 'sec_edgar')), 0.0)::DOUBLE PRECISION AS news_weighted_signal,
                COALESCE(SUM(weight_sum) FILTER (WHERE platform IN ('bluesky', 'stocktwits', 'reddit')), 0.0)::DOUBLE PRECISION AS social_total_weighted,
                COALESCE(SUM(weighted_signal_sum) FILTER (WHERE platform IN ('bluesky', 'stocktwits', 'reddit')), 0.0)::DOUBLE PRECISION AS social_weighted_signal,
                COALESCE(SUM(post_count) FILTER (WHERE topic_label IN ('Earnings & Guidance', 'M&A & Partnerships', 'Management & Insider', 'Product & Tech', 'Macro & Regulation')), 0)::BIGINT AS catalyst_posts
            FROM hourly_sentiment_facts
            WHERE symbol = ANY($1) AND bucket_hour >= $2 AND bucket_hour <= $3
            GROUP BY symbol, bucket_hour

            UNION ALL

            SELECT
                p.symbol,
                date_trunc('hour', p.timestamp, 'UTC') AS bucket_hour,
                COUNT(*) FILTER (WHERE p.sentiment = 'positive')::BIGINT AS positive,
                COUNT(*) FILTER (WHERE p.sentiment NOT IN ('positive', 'negative'))::BIGINT AS neutral,
                COUNT(*) FILTER (WHERE p.sentiment = 'negative')::BIGINT AS negative,
                COALESCE(SUM(derived.weight), 0.0)::DOUBLE PRECISION AS total_weighted,
                COALESCE(SUM(derived.weight * derived.weight), 0.0)::DOUBLE PRECISION AS total_weight_sq,
                COALESCE(SUM(derived.weight * derived.signal), 0.0)::DOUBLE PRECISION AS weighted_signal,
                COALESCE(SUM(derived.signal), 0.0)::DOUBLE PRECISION AS unweighted_signal_sum,
                COALESCE(SUM(derived.signal * derived.signal), 0.0)::DOUBLE PRECISION AS unweighted_signal_sq_sum,
                COALESCE(SUM(derived.weight) FILTER (WHERE p.platform IN ('finnhub', 'alpaca', 'press_wire', 'yahoo_rss', 'sec_edgar')), 0.0)::DOUBLE PRECISION AS news_total_weighted,
                COALESCE(SUM(derived.weight * derived.signal) FILTER (WHERE p.platform IN ('finnhub', 'alpaca', 'press_wire', 'yahoo_rss', 'sec_edgar')), 0.0)::DOUBLE PRECISION AS news_weighted_signal,
                COALESCE(SUM(derived.weight) FILTER (WHERE p.platform IN ('bluesky', 'stocktwits', 'reddit')), 0.0)::DOUBLE PRECISION AS social_total_weighted,
                COALESCE(SUM(derived.weight * derived.signal) FILTER (WHERE p.platform IN ('bluesky', 'stocktwits', 'reddit')), 0.0)::DOUBLE PRECISION AS social_weighted_signal,
                COALESCE(SUM(CASE WHEN p.topic_label IN ('Earnings & Guidance', 'M&A & Partnerships', 'Management & Insider', 'Product & Tech', 'Macro & Regulation') THEN 1 ELSE 0 END), 0)::BIGINT AS catalyst_posts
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
            WHERE p.symbol = ANY($1)
              AND p.timestamp >= $2
              AND p.timestamp < ($3 + INTERVAL '1 hour')
            GROUP BY p.symbol, date_trunc('hour', p.timestamp, 'UTC')
            "#,
        )
        .bind(symbols)
        .bind(plan.query_start)
        .bind(end_hour)
        .fetch_all(pool)
        .await?;

        let mut delta: HashMap<String, HashMap<DateTime<Utc>, CalSentimentBar>> = HashMap::new();
        for r in sent_rows {
            let sym: String = r.get("symbol");
            let hour: DateTime<Utc> = r.get("bucket_hour");
            let bar = CalSentimentBar {
                positive: r.get("positive"),
                neutral: r.get("neutral"),
                negative: r.get("negative"),
                total_weighted: r.get("total_weighted"),
                total_weight_sq: r.get("total_weight_sq"),
                weighted_signal: r.get("weighted_signal"),
                unweighted_signal_sum: r.get("unweighted_signal_sum"),
                unweighted_signal_sq_sum: r.get("unweighted_signal_sq_sum"),
                news_total_weighted: r.get("news_total_weighted"),
                news_weighted_signal: r.get("news_weighted_signal"),
                social_total_weighted: r.get("social_total_weighted"),
                social_weighted_signal: r.get("social_weighted_signal"),
                catalyst_posts: r.get("catalyst_posts"),
            };
            delta
                .entry(sym)
                .or_default()
                .entry(hour)
                .or_default()
                .add_assign(&bar);
        }

        let mut guard = self.inner.lock().await;
        Ok(apply_sentiment_fetch(
            &mut guard,
            plan,
            symbols,
            fetch_start,
            now,
            delta,
        ))
    }
}

#[derive(Default, Clone)]
struct CalMarketBar {
    price: Option<f64>,
    high: Option<f64>,
    low: Option<f64>,
    volume: Option<f64>,
    is_open: bool,
}

#[derive(Debug, Clone)]
pub struct ClosedHourCandidate {
    pub symbol: String,
    pub bucket_hour: DateTime<Utc>,
    pub entry_price: f64,
    pub support_price: Option<f64>,
    pub resistance_price: Option<f64>,
    pub hourly_atr: Option<f64>,
    pub hourly_volatility: Option<f64>,
    pub score: f64,
    pub classification: &'static str,
    pub strategy: &'static str,
    pub checklist: Vec<String>,
    pub sentiment_index: f64,
    pub sentiment_sma: f64,
    pub sentiment_z_score: Option<f64>,
    pub buzz_z: Option<f64>,
    pub news_sentiment: Option<f64>,
    pub social_sentiment: Option<f64>,
    pub rvol: Option<f64>,
    pub vix_price: Option<f64>,
    pub trailing_lead_r: Option<f64>,
    pub days_to_earnings: Option<i32>,
    pub future_symbol: Option<String>,
    pub future_entry_price: Option<f64>,
}

/// Build a fresh cross-symbol `ConformalCalibrationSnapshot` from PostgreSQL.
pub async fn build_conformal_snapshot(
    pool: &PgPool,
    vix_symbol: &str,
    sentiment_cache: &ConformalSentimentCache,
    vol_model: &VolatilityModelWeights,
) -> Result<ConformalCalibrationSnapshot, sqlx::Error> {
    let (snap, _) =
        build_conformal_snapshot_with_candidates(pool, vix_symbol, sentiment_cache, vol_model)
            .await?;
    Ok(snap)
}

/// Build a fresh cross-symbol `ConformalCalibrationSnapshot` alongside any closed-hour
/// (`[end_hour - 2h, end_hour - 1h]`) regular-session `v3` buy-signal candidates ready to
/// persist into `signal_ledger`.
pub async fn build_conformal_snapshot_with_candidates(
    pool: &PgPool,
    vix_symbol: &str,
    sentiment_cache: &ConformalSentimentCache,
    vol_model: &VolatilityModelWeights,
) -> Result<(ConformalCalibrationSnapshot, Vec<ClosedHourCandidate>), sqlx::Error> {
    let now = Utc::now();
    let end_hour = now
        .with_minute(0)
        .and_then(|v| v.with_second(0))
        .and_then(|v| v.with_nanosecond(0))
        .unwrap_or(now);
    let total_hours = CONFORMAL_HISTORY_DAYS * 24 + BASELINE_Z_WINDOW_HOURS as i64;
    let fetch_start = end_hour - Duration::hours(total_hours);

    let sym_rows = sqlx::query(
        r#"
        SELECT symbol, future
        FROM tracked_symbols
        WHERE is_active = TRUE
        ORDER BY symbol ASC
        "#,
    )
    .fetch_all(pool)
    .await?;

    let mut symbols: Vec<String> = Vec::new();
    let mut future_by_sym: HashMap<String, String> = HashMap::new();
    let mut market_symbols_set: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();

    for r in sym_rows {
        let sym: String = r.get("symbol");
        if sym.starts_with('^') || sym.ends_with("=F") {
            continue;
        }
        market_symbols_set.insert(sym.clone());
        if let Some(fut) = r
            .get::<Option<String>, _>("future")
            .map(|f| f.trim().to_string())
            .filter(|f| !f.is_empty())
        {
            market_symbols_set.insert(fut.clone());
            future_by_sym.insert(sym.clone(), fut);
        }
        symbols.push(sym);
    }

    if symbols.is_empty() {
        return Ok((
            ConformalCalibrationSnapshot::from_events(now, Vec::new()),
            Vec::new(),
        ));
    }

    let market_symbols: Vec<String> = market_symbols_set.into_iter().collect();

    let market_fut = sqlx::query(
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
            WHERE symbol = ANY($1) AND bucket_hour >= $2 AND bucket_hour <= $3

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
            WHERE symbol = ANY($1) AND timestamp >= $2 AND timestamp <= ($3 + INTERVAL '1 hour')
            GROUP BY symbol, date_trunc('hour', timestamp, 'UTC')
        )
        SELECT
            symbol,
            bucket_hour,
            MAX(high_price) AS high_price,
            MIN(low_price) AS low_price,
            (array_agg(close_price ORDER BY last_observed_at DESC))[1] AS price,
            (array_agg(volume ORDER BY last_observed_at DESC))[1] AS volume,
            bool_or(is_market_open) AS is_market_open
        FROM hourly_sources
        GROUP BY symbol, bucket_hour
        "#,
    )
    .bind(&market_symbols)
    .bind(fetch_start)
    .bind(end_hour)
    .fetch_all(pool);

    let vix_fut = sqlx::query(
        r#"
        WITH vix_window AS (
            SELECT
                COALESCE(last_observed_at, bucket_hour + INTERVAL '59 minutes') AS observed_at,
                close_price AS price
            FROM market_hourly_facts
            WHERE symbol = $1 AND bucket_hour >= $2 - INTERVAL '14 days'
            UNION ALL
            SELECT timestamp AS observed_at, price
            FROM stock_quotes
            WHERE symbol = $1 AND timestamp >= $2 - INTERVAL '14 days'
        )
        SELECT observed_at, price
        FROM vix_window
        WHERE price IS NOT NULL AND price > 0
        ORDER BY observed_at ASC
        "#,
    )
    .bind(vix_symbol)
    .bind(fetch_start)
    .fetch_all(pool);

    let pe_fut = sqlx::query(
        r#"
        SELECT symbol, observed_at, pe_relative_sector
        FROM stock_metrics_history
        WHERE symbol = ANY($1) AND pe_relative_sector IS NOT NULL
        ORDER BY symbol, observed_at ASC
        "#,
    )
    .bind(&symbols)
    .fetch_all(pool);

    let earnings_fut = sqlx::query(
        r#"
        SELECT symbol, report_date, report_hour
        FROM symbol_earnings_calendar
        WHERE symbol = ANY($1)
        ORDER BY symbol, report_date ASC
        "#,
    )
    .bind(&symbols)
    .fetch_all(pool);

    let sent_fut = sentiment_cache.fetch_sentiment(pool, &symbols, fetch_start, end_hour, now);

    let (market_rows, vix_rows, pe_rows, earnings_rows, sent_by_sym) =
        tokio::try_join!(market_fut, vix_fut, pe_fut, earnings_fut, sent_fut)?;

    let mut market_by_sym: HashMap<String, HashMap<DateTime<Utc>, CalMarketBar>> = HashMap::new();
    for r in market_rows {
        let sym: String = r.get("symbol");
        let hour: DateTime<Utc> = r.get("bucket_hour");
        market_by_sym.entry(sym).or_default().insert(
            hour,
            CalMarketBar {
                price: r.get("price"),
                high: r.get("high_price"),
                low: r.get("low_price"),
                volume: r.get("volume"),
                is_open: r.get("is_market_open"),
            },
        );
    }

    let vix_history: Vec<(DateTime<Utc>, f64)> = vix_rows
        .into_iter()
        .filter_map(|r| {
            let ts: DateTime<Utc> = r.get("observed_at");
            let price: f64 = r.get("price");
            (price.is_finite() && price > 0.0).then_some((ts, price))
        })
        .collect();

    let mut pe_by_sym: HashMap<String, Vec<(DateTime<Utc>, SectorRelativeScore)>> = HashMap::new();
    for r in pe_rows {
        let sym: String = r.get("symbol");
        let ts: DateTime<Utc> = r.get("observed_at");
        let raw: Option<f64> = r.get("pe_relative_sector");
        if let Some(score) = raw.and_then(SectorRelativeScore::from_stored) {
            pe_by_sym.entry(sym).or_default().push((ts, score));
        }
    }

    let mut earnings_by_sym: HashMap<String, Vec<(chrono::NaiveDate, Option<String>)>> =
        HashMap::new();
    for r in earnings_rows {
        let sym: String = r.get("symbol");
        earnings_by_sym
            .entry(sym)
            .or_default()
            .push((r.get("report_date"), r.get("report_hour")));
    }

    let n = (total_hours + 1) as usize;
    let times: Vec<DateTime<Utc>> = (0..n)
        .map(|idx| fetch_start + Duration::hours(idx as i64))
        .collect();

    let closed_range = (end_hour - Duration::hours(2), end_hour - Duration::hours(1));
    let mut all_events = Vec::new();
    let mut candidates = Vec::new();
    let mut radar_by_symbol = HashMap::with_capacity(symbols.len());
    for sym in &symbols {
        let market = market_by_sym.get(sym);
        let fut_sym = future_by_sym.get(sym).map(String::as_str);
        let fut_market = fut_sym.and_then(|f| market_by_sym.get(f));
        let sent = sent_by_sym.get(sym);
        let pe_hist = pe_by_sym.get(sym).map(Vec::as_slice).unwrap_or(&[]);
        let earnings = earnings_by_sym.get(sym).map(Vec::as_slice).unwrap_or(&[]);
        if let Some(radar) = replay_symbol_v3_events(
            sym,
            fut_sym,
            fut_market,
            closed_range,
            &times,
            market,
            sent,
            pe_hist,
            &vix_history,
            earnings,
            vol_model,
            &mut all_events,
            &mut candidates,
        ) {
            radar_by_symbol.insert(sym.clone(), radar);
        }
    }

    let mut snap = ConformalCalibrationSnapshot::from_events(now, all_events);
    snap.radar_by_symbol = radar_by_symbol;
    Ok((snap, candidates))
}

#[allow(clippy::too_many_arguments)]
fn replay_symbol_v3_events(
    symbol: &str,
    future_symbol: Option<&str>,
    future_market: Option<&HashMap<DateTime<Utc>, CalMarketBar>>,
    closed_range: (DateTime<Utc>, DateTime<Utc>),
    times: &[DateTime<Utc>],
    market: Option<&HashMap<DateTime<Utc>, CalMarketBar>>,
    sent: Option<&HashMap<DateTime<Utc>, CalSentimentBar>>,
    pe_history: &[(DateTime<Utc>, SectorRelativeScore)],
    vix_history: &[(DateTime<Utc>, f64)],
    earnings_calendar: &[(chrono::NaiveDate, Option<String>)],
    vol_model: &VolatilityModelWeights,
    out: &mut Vec<ResolvedV3Event>,
    candidates_out: &mut Vec<ClosedHourCandidate>,
) -> Option<SymbolRadarSnapshot> {
    let n = times.len();
    if n == 0 {
        return None;
    }
    let mut prices: Vec<Option<f64>> = Vec::with_capacity(n);
    let mut highs: Vec<Option<f64>> = Vec::with_capacity(n);
    let mut lows: Vec<Option<f64>> = Vec::with_capacity(n);
    let mut volumes: Vec<Option<f64>> = Vec::with_capacity(n);
    let mut is_open: Vec<bool> = Vec::with_capacity(n);
    let mut raw_sentiment: Vec<Option<f64>> = Vec::with_capacity(n);
    let mut sample_counts: Vec<u64> = Vec::with_capacity(n);
    let mut eff_sizes: Vec<f64> = Vec::with_capacity(n);
    let mut sample_vars: Vec<Option<f64>> = Vec::with_capacity(n);
    let mut news_sent: Vec<Option<f64>> = Vec::with_capacity(n);
    let mut social_sent: Vec<Option<f64>> = Vec::with_capacity(n);
    let mut catalyst_posts: Vec<i64> = Vec::with_capacity(n);

    for &ts in times {
        let mb = market.and_then(|m| m.get(&ts));
        prices.push(mb.and_then(|b| b.price.filter(|v| v.is_finite() && *v > 0.0)));
        highs.push(mb.and_then(|b| b.high.filter(|v| v.is_finite() && *v > 0.0)));
        lows.push(mb.and_then(|b| b.low.filter(|v| v.is_finite() && *v > 0.0)));
        volumes.push(mb.and_then(|b| b.volume.filter(|v| v.is_finite() && *v > 0.0)));
        is_open.push(mb.is_some_and(|b| b.is_open));

        if let Some(sb) = sent.and_then(|s| s.get(&ts)) {
            let count = (sb.positive + sb.neutral + sb.negative).max(0) as u64;
            sample_counts.push(count);
            raw_sentiment
                .push((sb.total_weighted > 0.0).then_some(sb.weighted_signal / sb.total_weighted));
            eff_sizes.push(effective_sample_size(
                sb.total_weighted,
                sb.total_weight_sq,
                count,
            ));
            let var = sentiment_confidence_interval(
                count,
                sb.unweighted_signal_sum,
                sb.unweighted_signal_sq_sum,
                DEFAULT_ALPHA,
            )
            .and_then(|ci| ci.sample_variance);
            sample_vars.push(var);
            news_sent.push(
                (sb.news_total_weighted > 0.0)
                    .then_some(sb.news_weighted_signal / sb.news_total_weighted),
            );
            social_sent.push(
                (sb.social_total_weighted > 0.0)
                    .then_some(sb.social_weighted_signal / sb.social_total_weighted),
            );
            catalyst_posts.push(sb.catalyst_posts);
        } else {
            sample_counts.push(0);
            raw_sentiment.push(None);
            eff_sizes.push(0.0);
            sample_vars.push(None);
            news_sent.push(None);
            social_sent.push(None);
            catalyst_posts.push(0);
        }
    }

    let decayed = decayed_sentiment_series(&raw_sentiment, SENTIMENT_HOURLY_DECAY);
    let trailing_sr = trailing_trading_support_resistance(
        &prices,
        &is_open,
        SIGNAL_SR_OPEN_BARS,
        SIGNAL_SR_MIN_OPEN_BARS,
    );
    let trailing_atr = rolling_hourly_atr(
        &highs,
        &lows,
        &prices,
        &is_open,
        DEFAULT_ATR_OPEN_BARS,
        DEFAULT_ATR_MIN_BARS,
    );
    let trailing_vol = rolling_hourly_volatility(
        &prices,
        &is_open,
        SIGNAL_VOL_OPEN_BARS,
        SIGNAL_VOL_MIN_RETURNS,
    );
    let trailing_vol_6h = rolling_hourly_volatility(
        &prices,
        &is_open,
        SIGNAL_VOL_SHORT_OPEN_BARS,
        SIGNAL_VOL_SHORT_MIN_RETURNS,
    );
    let trailing_vol_5d = rolling_hourly_volatility(
        &prices,
        &is_open,
        SIGNAL_VOL_WEEKLY_OPEN_BARS,
        SIGNAL_VOL_WEEKLY_MIN_RETURNS,
    );

    let mut open_returns: Vec<Option<f64>> = vec![None; n];
    let mut prev_open: Option<f64> = None;
    for k in 0..n {
        if is_open[k] {
            if let Some(p) = prices[k] {
                if let Some(prev) = prev_open {
                    open_returns[k] = simple_return(prev, p);
                }
                prev_open = Some(p);
            } else {
                prev_open = None;
            }
        } else {
            prev_open = None;
        }
    }

    let mut raw_buy = vec![false; n];
    let mut scores = vec![0.0_f64; n];
    let mut lead_rs: Vec<Option<f64>> = vec![None; n];
    let mut sma_series = vec![0.0_f64; n];
    let mut z_series: Vec<Option<f64>> = vec![None; n];
    let mut buzz_z_series: Vec<Option<f64>> = vec![None; n];
    let mut rvol_series: Vec<Option<f64>> = vec![None; n];
    let mut vix_series: Vec<Option<f64>> = vec![None; n];
    let mut earn_series: Vec<Option<i32>> = vec![None; n];
    let mut opp_snapshots: Vec<Option<social_sentiment_math::scoring::OpportunityResult>> =
        vec![None; n];
    let mut prior_active_sent: VecDeque<f64> = VecDeque::with_capacity(BASELINE_Z_WINDOW_HOURS + 1);
    let mut prior_post_counts: VecDeque<f64> = VecDeque::with_capacity(BASELINE_Z_WINDOW_HOURS + 1);
    let mut prior_vol_by_et_hour: HashMap<u32, VecDeque<f64>> = HashMap::new();
    let mut last_open_idx: Option<usize> = None;
    let mut last_open_class: Option<&'static str> = None;
    let mut latest_class: &'static str = "NO SETUP / WAIT";

    for i in 0..n {
        if is_open[i] {
            last_open_idx = Some(i);
        }
        let ts = times[i];
        let et_hour = ts.with_timezone(&New_York).hour();
        let sma_start = (i + 1).saturating_sub(SIGNAL_SMA_PERIOD);
        let sma_slice = &decayed[sma_start..=i];
        let sentiment_sma = sma_slice.iter().sum::<f64>() / sma_slice.len() as f64;
        sma_series[i] = sentiment_sma;

        let sentiment_z_score = raw_sentiment[i]
            .and_then(|s| causal_z_score(s, &prior_active_sent, MIN_BASELINE_Z_SAMPLES));
        z_series[i] = sentiment_z_score;
        buzz_z_series[i] = causal_z_score(
            sample_counts[i] as f64,
            &prior_post_counts,
            MIN_BASELINE_Z_SAMPLES,
        );
        let rvol = if is_open[i] {
            volumes[i].and_then(|v| {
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
        rvol_series[i] = rvol;

        let trailing_lead_r = if is_open[i] || i + 1 == n {
            causal_lead_correlation(&decayed, &open_returns, i, BASELINE_Z_WINDOW_HOURS, 10)
        } else {
            None
        };
        lead_rs[i] = trailing_lead_r;

        if is_open[i] || i + 1 == n {
            let pit_vix = point_in_time_lookup(vix_history, ts);
            let pit_pe = point_in_time_lookup(pe_history, ts);
            let days_to_earnings = days_to_next_earnings(earnings_calendar, ts);
            vix_series[i] = pit_vix;
            earn_series[i] = days_to_earnings;
            let (support, resistance) = trailing_sr[i].unzip();
            let opp = compute_opportunity_v3(&OpportunityV3Inputs {
                price: prices[i],
                support,
                resistance,
                atr: trailing_atr[i],
                sentiment: decayed[i],
                sentiment_sma,
                sample_count: sample_counts[i],
                effective_sample_size: eff_sizes[i],
                sample_variance: sample_vars[i],
                news_sentiment: news_sent[i],
                social_sentiment: social_sent[i],
                sentiment_z_score,
                rvol,
                vix_price: pit_vix,
                pe_relative: pit_pe,
                et_hour: is_open[i].then_some(et_hour),
                days_to_earnings,
                trailing_lead_r,
            });
            scores[i] = opp.score;
            latest_class = opp.classification;
            if is_open[i] {
                last_open_class = Some(opp.classification);
                raw_buy[i] = opp.class.is_buy_signal();
                if raw_buy[i] && ts >= closed_range.0 && ts <= closed_range.1 {
                    opp_snapshots[i] = Some(opp);
                }
            }
        }

        if let Some(s) = raw_sentiment[i] {
            if prior_active_sent.len() == BASELINE_Z_WINDOW_HOURS {
                prior_active_sent.pop_front();
            }
            prior_active_sent.push_back(s);
        }
        if prior_post_counts.len() == BASELINE_Z_WINDOW_HOURS {
            prior_post_counts.pop_front();
        }
        prior_post_counts.push_back(sample_counts[i] as f64);
        if is_open[i] {
            if let Some(v) = volumes[i] {
                let hist = prior_vol_by_et_hour.entry(et_hour).or_default();
                if hist.len() == RVOL_LOOKBACK_DAYS {
                    hist.pop_front();
                }
                hist.push_back(v);
            }
        }
    }

    let emitted = apply_signal_cooldown(&raw_buy, &is_open, SIGNAL_COOLDOWN_OPEN_BARS);
    for i in 0..n {
        if !emitted[i] {
            continue;
        }
        let ts = times[i];
        if ts >= closed_range.0 && ts <= closed_range.1 {
            if let (Some(entry_price), Some(opp)) = (prices[i], opp_snapshots[i].take()) {
                let (support_price, resistance_price) = trailing_sr[i].unzip();
                let future_entry_price = future_market
                    .and_then(|fm| fm.get(&ts))
                    .and_then(|mb| mb.price)
                    .filter(|p| p.is_finite() && *p > 0.0);
                candidates_out.push(ClosedHourCandidate {
                    symbol: symbol.to_string(),
                    bucket_hour: ts,
                    entry_price,
                    support_price,
                    resistance_price,
                    hourly_atr: trailing_atr[i],
                    hourly_volatility: trailing_vol[i],
                    score: opp.score,
                    classification: opp.classification,
                    strategy: opp.strategy,
                    checklist: opp.checklist_strings(),
                    sentiment_index: decayed[i],
                    sentiment_sma: sma_series[i],
                    sentiment_z_score: z_series[i],
                    buzz_z: buzz_z_series[i],
                    news_sentiment: news_sent[i],
                    social_sentiment: social_sent[i],
                    rvol: rvol_series[i],
                    vix_price: vix_series[i],
                    trailing_lead_r: lead_rs[i],
                    days_to_earnings: earn_series[i],
                    future_symbol: future_symbol.map(str::to_string),
                    future_entry_price,
                });
            }
        }
        let mut forward_open_prices = Vec::with_capacity(TRIPLE_BARRIER_HORIZON_OPEN_BARS);
        let mut forward_open_times = Vec::with_capacity(TRIPLE_BARRIER_HORIZON_OPEN_BARS);
        let unclosed_hour = times[n - 1];
        for j in (i + 1)..n {
            // Exclude the mutable in-progress UTC hour from live conformal resolutions.
            if times[j] >= unclosed_hour {
                break;
            }
            if is_open[j] {
                if let Some(rp) = prices[j] {
                    forward_open_prices.push(rp);
                    forward_open_times.push(times[j]);
                    if forward_open_prices.len() >= TRIPLE_BARRIER_HORIZON_OPEN_BARS {
                        break;
                    }
                }
            }
        }
        let eval = evaluate_triple_barrier(
            true,
            prices[i],
            trailing_vol[i],
            TRIPLE_BARRIER_HORIZON_OPEN_BARS,
            TRIPLE_BARRIER_UP_MULT,
            TRIPLE_BARRIER_DOWN_MULT,
            TRIPLE_BARRIER_MIN_MOVE,
            &forward_open_prices,
        );
        if eval.bars_observed == 0 || eval.quality == SignalQuality::Pending {
            continue;
        }
        let Some(&resolved_at) = forward_open_times.get(eval.bars_observed - 1) else {
            continue;
        };
        out.push(ResolvedV3Event {
            emitted_at: times[i],
            resolved_at,
            score: scores[i],
            is_good: eval.quality == SignalQuality::Good,
            trailing_lead_r: lead_rs[i],
            was_high_conviction: false,
        });
    }

    let last_idx = n - 1;
    let vol_idx = if is_open[last_idx] {
        last_idx
    } else {
        last_open_idx.unwrap_or(last_idx)
    };
    let vol_price = prices.iter().rev().flatten().copied().next();
    let days_to_earnings = days_to_next_earnings(earnings_calendar, times[last_idx]);
    let vol_fc = predict_6h_volatility(
        &VolatilityForecastInputs {
            hourly_volatility: trailing_vol[vol_idx],
            days_to_earnings,
            has_catalyst_topic: catalyst_posts[vol_idx] > 0,
            price: vol_price,
            resistance: trailing_sr[vol_idx].map(|(_, r)| r),
            hourly_atr: trailing_atr[vol_idx],
            effective_sample_size: eff_sizes[vol_idx],
            news_sentiment: news_sent[vol_idx],
            social_sentiment: social_sent[vol_idx],
            sentiment_z_score: z_series[vol_idx],
            et_hour: Some(times[vol_idx].with_timezone(&New_York).hour()),
            hourly_volatility_6h: trailing_vol_6h[vol_idx],
            hourly_volatility_5d: trailing_vol_5d[vol_idx],
        },
        vol_model,
    );
    let (radar_score, radar_class) = if is_open[last_idx] {
        (scores[last_idx], latest_class)
    } else if let Some(idx) = last_open_idx {
        (scores[idx], last_open_class.unwrap_or(latest_class))
    } else {
        (scores[last_idx], latest_class)
    };
    Some(SymbolRadarSnapshot {
        setup_score: radar_score,
        classification: radar_class.to_owned(),
        trailing_lead_r: lead_rs[vol_idx],
        expected_6h_range_pct: vol_fc.as_ref().map(|fc| fc.expected_6h_range_pct),
        expected_6h_range_low_pct: vol_fc.as_ref().map(|fc| fc.expected_6h_range_low_pct),
        expected_6h_range_high_pct: vol_fc.as_ref().map(|fc| fc.expected_6h_range_high_pct),
        vol_regime: vol_fc.as_ref().map(|fc| fc.regime.as_str().to_owned()),
        days_to_earnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conformal_snapshot_enforces_strict_resolved_at_causality() {
        let t0 = DateTime::parse_from_rfc3339("2026-12-10T15:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut events = Vec::new();
        // 8 losing signals resolved strictly BEFORE t0 with scores 50..55 -> q_bad = 0.55
        for k in 0..8_i64 {
            events.push(ResolvedV3Event {
                emitted_at: t0 - Duration::days(10 - k),
                resolved_at: t0 - Duration::days(10 - k) + Duration::hours(6),
                score: if k < 4 { 50.0 } else { 55.0 },
                is_good: false,
                trailing_lead_r: Some(0.15),
                was_high_conviction: false,
            });
        }
        // 1 future losing signal resolved AT t0 with score 90 -> MUST NOT leak into q_bad(t0)
        events.push(ResolvedV3Event {
            emitted_at: t0 - Duration::hours(6),
            resolved_at: t0,
            score: 90.0,
            is_good: false,
            trailing_lead_r: Some(0.20),
            was_high_conviction: false,
        });

        let snap = ConformalCalibrationSnapshot::from_events(t0, events);
        let (q_at_t0, bad_n) = snap.q_bad_at(t0, 28);
        assert_eq!(bad_n, 8);
        assert!((q_at_t0.unwrap() - 0.55).abs() < 1e-12);

        let summary = snap.summarize_at(t0, Some(65.0), Some(0.18));
        assert_eq!(summary.current_tier.as_deref(), Some("high_conviction"));
        assert!((summary.false_alarm_ceiling_pct.unwrap() - 55.0).abs() < 1e-9);
    }

    fn test_bar(pos: i64, weighted: f64) -> CalSentimentBar {
        CalSentimentBar {
            positive: pos,
            total_weighted: weighted,
            weighted_signal: weighted,
            ..Default::default()
        }
    }

    fn insert_bar(
        map: &mut HashMap<String, HashMap<DateTime<Utc>, CalSentimentBar>>,
        sym: &str,
        hour: DateTime<Utc>,
        pos: i64,
        weighted: f64,
    ) {
        map.entry(sym.to_string())
            .or_default()
            .insert(hour, test_bar(pos, weighted));
    }

    #[test]
    fn sentiment_cache_handles_full_incremental_rollover_and_eviction() {
        let symbols = vec!["NVDA".to_string(), "AMD".to_string()];
        let end_h0 = DateTime::parse_from_rfc3339("2026-12-21T20:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let fetch_start_0 = end_h0 - Duration::hours(10);
        let now_0 = end_h0 + Duration::minutes(5);
        let mut cache: Option<CachedSentimentState> = None;

        // 1. Cold start -> Full scan from fetch_start_0, frozen before end_h0 - 6h (= 14:00Z).
        let plan_full =
            plan_sentiment_fetch(cache.as_ref(), &symbols, fetch_start_0, end_h0, now_0);
        assert_eq!(plan_full.mode, SentimentFetchMode::Full);
        assert_eq!(plan_full.query_start, fetch_start_0);
        assert_eq!(plan_full.new_frozen_before, end_h0 - Duration::hours(6));

        let mut delta_0 = HashMap::new();
        insert_bar(&mut delta_0, "NVDA", fetch_start_0, 1, 1.0); // 10:00Z (will be evicted at rollover)
        insert_bar(&mut delta_0, "NVDA", end_h0 - Duration::hours(7), 2, 2.0); // 13:00Z (frozen)
        insert_bar(&mut delta_0, "NVDA", end_h0 - Duration::hours(6), 3, 3.0); // 14:00Z (live tail)
        insert_bar(&mut delta_0, "NVDA", end_h0, 4, 4.0); // 20:00Z (live tail)

        let combined_0 = apply_sentiment_fetch(
            &mut cache,
            plan_full,
            &symbols,
            fetch_start_0,
            now_0,
            delta_0,
        );
        assert_eq!(combined_0["NVDA"].len(), 4);

        // 2. Same-hour refresh -> Incremental from 14:00Z, no promotion, tail overwritten cleanly.
        let now_same = end_h0 + Duration::minutes(15);
        let plan_same =
            plan_sentiment_fetch(cache.as_ref(), &symbols, fetch_start_0, end_h0, now_same);
        assert_eq!(plan_same.mode, SentimentFetchMode::Incremental);
        assert_eq!(plan_same.query_start, end_h0 - Duration::hours(6));
        assert_eq!(plan_same.new_frozen_before, end_h0 - Duration::hours(6));

        let mut delta_same = HashMap::new();
        // Deliberately include an older frozen hour that must be ignored rather than double-counted.
        insert_bar(
            &mut delta_same,
            "NVDA",
            end_h0 - Duration::hours(7),
            99,
            99.0,
        );
        insert_bar(&mut delta_same, "NVDA", end_h0 - Duration::hours(6), 3, 3.0);
        insert_bar(&mut delta_same, "NVDA", end_h0, 7, 7.0); // updated live bar

        let combined_same = apply_sentiment_fetch(
            &mut cache,
            plan_same,
            &symbols,
            fetch_start_0,
            now_same,
            delta_same,
        );
        assert_eq!(
            combined_same["NVDA"][&(end_h0 - Duration::hours(7))].positive,
            2
        );
        assert_eq!(
            combined_same["NVDA"][&(end_h0 - Duration::hours(6))].positive,
            3
        );
        assert_eq!(combined_same["NVDA"][&end_h0].positive, 7);

        // 3. Next-hour rollover -> evicts 10:00Z, promotes 14:00Z into frozen_bars, keeps live tail >= 15:00Z.
        let end_h1 = end_h0 + Duration::hours(1);
        let fetch_start_1 = fetch_start_0 + Duration::hours(1);
        let now_h1 = end_h1 + Duration::minutes(3);
        let plan_roll =
            plan_sentiment_fetch(cache.as_ref(), &symbols, fetch_start_1, end_h1, now_h1);
        assert_eq!(plan_roll.mode, SentimentFetchMode::Incremental);
        assert_eq!(plan_roll.query_start, end_h0 - Duration::hours(6)); // 14:00Z
        assert_eq!(plan_roll.new_frozen_before, end_h1 - Duration::hours(6)); // 15:00Z

        let mut delta_roll = HashMap::new();
        insert_bar(&mut delta_roll, "NVDA", end_h0 - Duration::hours(6), 5, 5.0); // 14:00Z promoted
        insert_bar(&mut delta_roll, "NVDA", end_h1 - Duration::hours(6), 6, 6.0); // 15:00Z live tail
        insert_bar(&mut delta_roll, "NVDA", end_h1, 8, 8.0); // 21:00Z live tail

        let combined_roll = apply_sentiment_fetch(
            &mut cache,
            plan_roll,
            &symbols,
            fetch_start_1,
            now_h1,
            delta_roll,
        );
        assert!(!combined_roll["NVDA"].contains_key(&fetch_start_0)); // 10:00Z evicted
        assert_eq!(
            combined_roll["NVDA"][&(end_h0 - Duration::hours(7))].positive,
            2
        );
        assert_eq!(
            combined_roll["NVDA"][&(end_h0 - Duration::hours(6))].positive,
            5
        );
        assert_eq!(
            combined_roll["NVDA"][&(end_h1 - Duration::hours(6))].positive,
            6
        );
        assert_eq!(combined_roll["NVDA"][&end_h1].positive, 8);
        assert_eq!(
            cache.as_ref().unwrap().frozen_bars["NVDA"].len(),
            2 // 13:00Z and 14:00Z
        );
    }

    #[test]
    fn sentiment_cache_falls_back_to_full_on_symbols_resync_or_clock_skew() {
        let symbols = vec!["AMD".to_string(), "NVDA".to_string()];
        let end_hour = DateTime::parse_from_rfc3339("2026-12-21T20:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let fetch_start = end_hour - Duration::hours(10);
        let now = end_hour + Duration::minutes(5);
        let mut cache: Option<CachedSentimentState> = None;

        let initial_plan = plan_sentiment_fetch(None, &symbols, fetch_start, end_hour, now);
        apply_sentiment_fetch(
            &mut cache,
            initial_plan,
            &symbols,
            fetch_start,
            now,
            HashMap::new(),
        );

        // Symbol set changed -> Full
        let changed_symbols = vec!["AMD".to_string(), "MU".to_string(), "NVDA".to_string()];
        assert_eq!(
            plan_sentiment_fetch(cache.as_ref(), &changed_symbols, fetch_start, end_hour, now).mode,
            SentimentFetchMode::Full
        );

        // Full resync interval elapsed -> Full
        let after_resync = now + Duration::hours(FULL_SENTIMENT_RESYNC_HOURS);
        assert_eq!(
            plan_sentiment_fetch(
                cache.as_ref(),
                &symbols,
                fetch_start,
                end_hour,
                after_resync
            )
            .mode,
            SentimentFetchMode::Full
        );

        // Backward clock skew (new_frozen_before < cached.frozen_before) -> Full
        let skewed_end = end_hour - Duration::hours(2);
        let skewed_start = skewed_end - Duration::hours(10);
        assert_eq!(
            plan_sentiment_fetch(cache.as_ref(), &symbols, skewed_start, skewed_end, now).mode,
            SentimentFetchMode::Full
        );
    }
}
