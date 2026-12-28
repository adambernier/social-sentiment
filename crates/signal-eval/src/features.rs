//! Strictly causal (zero-lookahead) hourly feature builder shared by baseline,
//! ablation, and walk-forward signal evaluations.

use chrono::{DateTime, Timelike, Utc};
use chrono_tz::America::New_York;
use social_sentiment_math::bounds::{
    effective_sample_size, sentiment_confidence_interval, DEFAULT_ALPHA,
};
use social_sentiment_math::market::SectorRelativeScore;
use social_sentiment_math::scoring::{
    compute_opportunity_v2, compute_opportunity_v3, evaluate_triple_barrier, BarrierEvaluation,
    ChecklistItem, OpportunityInputs, OpportunityResult, OpportunityV3Inputs,
    TRIPLE_BARRIER_DOWN_MULT, TRIPLE_BARRIER_MIN_MOVE, TRIPLE_BARRIER_UP_MULT,
};
use social_sentiment_math::timeseries::{
    compute_sentiment_macd, decayed_sentiment_series, pearson, rolling_hourly_atr,
    rolling_hourly_volatility, simple_return, trailing_trading_support_resistance,
    DEFAULT_ATR_MIN_BARS, DEFAULT_ATR_OPEN_BARS,
};
use social_sentiment_math::volatility::BROWNIAN_RANGE_FACTOR;
use std::collections::{HashMap, VecDeque};

/// Exact constants matching `crates/api-service/src/main.rs`.
pub const SIGNAL_WARMUP_HOURS: i64 = 120;
pub use social_sentiment_math::timeseries::SENTIMENT_HOURLY_DECAY;
pub const SIGNAL_SMA_PERIOD: usize = 12;
pub const SIGNAL_MACD_SLOW_PERIOD: usize = 26;
pub const SIGNAL_MACD_SIGNAL_PERIOD: usize = 9;
pub const SIGNAL_SR_OPEN_BARS: usize = 24;
pub const SIGNAL_SR_MIN_OPEN_BARS: usize = 4;
pub const SIGNAL_VOL_OPEN_BARS: usize = 24;
pub const SIGNAL_VOL_MIN_RETURNS: usize = 4;

/// Trailing causal window for per-ticker sentiment & buzz z-scores (28 days).
pub const BASELINE_Z_WINDOW_HOURS: usize = 28 * 24;
/// Minimum prior active hours required before emitting a trailing z-score.
pub const MIN_BASELINE_Z_SAMPLES: usize = 24;
/// Trailing causal lookback (in prior same-ET-hour observations) for hour-of-day RVOL.
pub const RVOL_LOOKBACK_DAYS: usize = 20;
pub const RVOL_MIN_SAMPLES: usize = 5;

/// Topics considered catalyst-bearing rather than generic chatter.
pub fn is_catalyst_topic(topic: &str) -> bool {
    matches!(
        topic,
        "Earnings & Guidance"
            | "M&A & Partnerships"
            | "Management & Insider"
            | "Product & Tech"
            | "Macro & Regulation"
    )
}

/// Raw per-hour market observation from `market_hourly_facts` / `stock_quotes`.
#[derive(Debug, Clone, Default)]
pub struct MarketBar {
    pub price: Option<f64>,
    pub high: Option<f64>,
    pub low: Option<f64>,
    pub volume: Option<f64>,
    pub is_market_open: bool,
}

/// Raw per-hour sentiment aggregates from cold (`hourly_sentiment_facts` / `hourly_sentiment_agg`)
/// and hot (`posts`) tiers, preserving news vs. social splits and catalyst counts.
#[derive(Debug, Clone, Default)]
pub struct SentimentBar {
    pub positive_count: i64,
    pub neutral_count: i64,
    pub negative_count: i64,
    pub total_weighted: f64,
    pub total_weight_sq: f64,
    pub weighted_signal: f64,
    pub unweighted_signal_sum: f64,
    pub unweighted_signal_sq_sum: f64,
    pub news_posts: i64,
    pub news_total_weighted: f64,
    pub news_weighted_signal: f64,
    pub primary_disclosure_posts: i64,
    pub primary_disclosure_total_weighted: f64,
    pub primary_disclosure_weighted_signal: f64,
    pub syndicated_news_posts: i64,
    pub syndicated_news_total_weighted: f64,
    pub syndicated_news_weighted_signal: f64,
    pub social_posts: i64,
    pub social_total_weighted: f64,
    pub social_weighted_signal: f64,
    pub stocktwits_native_positive: i64,
    pub stocktwits_native_negative: i64,
    pub catalyst_posts: i64,
    pub earnings_posts: i64,
    pub ma_posts: i64,
    pub macro_posts: i64,
    pub product_posts: i64,
    pub management_posts: i64,
    pub technical_posts: i64,
}

impl SentimentBar {
    pub fn total_posts(&self) -> u64 {
        (self.positive_count + self.neutral_count + self.negative_count).max(0) as u64
    }

    pub fn news_sentiment(&self) -> Option<f64> {
        (self.news_total_weighted > 0.0)
            .then_some(self.news_weighted_signal / self.news_total_weighted)
    }

    pub fn primary_disclosure_sentiment(&self) -> Option<f64> {
        (self.primary_disclosure_total_weighted > 0.0).then_some(
            self.primary_disclosure_weighted_signal / self.primary_disclosure_total_weighted,
        )
    }

    pub fn syndicated_news_sentiment(&self) -> Option<f64> {
        (self.syndicated_news_total_weighted > 0.0)
            .then_some(self.syndicated_news_weighted_signal / self.syndicated_news_total_weighted)
    }

    pub fn social_sentiment(&self) -> Option<f64> {
        (self.social_total_weighted > 0.0)
            .then_some(self.social_weighted_signal / self.social_total_weighted)
    }

    pub fn stocktwits_native_sentiment(&self) -> Option<f64> {
        let total = self.stocktwits_native_positive + self.stocktwits_native_negative;
        if total <= 0 {
            return None;
        }
        let val = (self.stocktwits_native_positive - self.stocktwits_native_negative) as f64
            / (total as f64);
        val.is_finite().then_some(val)
    }
}

/// Normalized SEC EDGAR filing record used for strictly causal filing-window slicing.
#[derive(Debug, Clone)]
pub struct SecFilingRecord {
    pub accepted_at: DateTime<Utc>,
    pub form_type: String,
    pub items: Vec<String>,
    pub transaction_code: Option<String>,
    pub is_10b5_1: Option<bool>,
}

/// Strictly causal (`accepted_at <= bucket_time`) trailing SEC EDGAR filing flags.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SecWindowFlags {
    /// Open-market Form 4 purchase (`P`) accepted within trailing 14 days.
    pub insider_buy_14d: bool,
    /// Non-10b5-1 discretionary Form 4 sale (`S`, `is_10b5_1 == Some(false)`) in trailing 14 days.
    pub discretionary_sell_14d: bool,
    /// Scheduled 10b5-1 Form 4 sale (`S`, `is_10b5_1 == Some(true)`) in trailing 14 days.
    pub scheduled_sell_14d: bool,
    /// Material catalyst 8-K (`1.01`, `2.02`, `7.01`, `8.01`) or `6-K` accepted within trailing 72h.
    pub catalyst_8k_3d: bool,
    /// Equity dilution / shelf offering (`424B5`, `S-3`, `S-3ASR`, `S-3/A`, or `8-K` Item `3.02`) in trailing 7 days.
    pub dilution_7d: bool,
    /// Adverse material event (`8-K` Item `1.05`, `2.06`, `4.02`, or `5.02`) in trailing 7 days.
    pub adverse_8k_7d: bool,
}

/// All raw inputs required to construct a causal hourly timeline for one symbol.
#[derive(Debug, Clone)]
pub struct SymbolHistory {
    pub symbol: String,
    pub start_hour: DateTime<Utc>,
    pub end_hour: DateTime<Utc>,
    pub market: HashMap<DateTime<Utc>, MarketBar>,
    pub future_market: HashMap<DateTime<Utc>, MarketBar>,
    pub sentiment: HashMap<DateTime<Utc>, SentimentBar>,
    pub pe_history: Vec<(DateTime<Utc>, SectorRelativeScore)>,
    pub vix_history: Vec<(DateTime<Utc>, f64)>,
    pub earnings_calendar: Vec<(chrono::NaiveDate, Option<String>)>,
    pub sec_filings: Vec<SecFilingRecord>,
}

/// Strictly causal features + production v2 scoring + forward triple-barrier outcome
/// for a single hourly bar `t`.
#[derive(Debug, Clone)]
pub struct EvaluatedBar {
    pub symbol: String,
    pub bucket_time: DateTime<Utc>,
    pub et_hour: u32,
    pub is_market_open: bool,
    pub price: Option<f64>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub support: Option<f64>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub resistance: Option<f64>,
    pub hourly_atr: Option<f64>,
    pub hourly_volatility: Option<f64>,
    pub support_distance_atr: Option<f64>,
    pub resistance_distance_atr: Option<f64>,
    pub pe_relative: Option<f64>,
    pub decayed_sentiment: f64,
    pub sentiment_sma: f64,
    pub sentiment_macd_hist: Option<f64>,
    pub sample_count: u64,
    pub effective_sample_size: f64,
    pub sentiment_z_score: Option<f64>,
    pub buzz_z: Option<f64>,
    pub rvol: Option<f64>,
    pub future_ret_3h_pct: Option<f64>,
    pub news_sentiment: Option<f64>,
    pub primary_disclosure_sentiment: Option<f64>,
    pub syndicated_news_sentiment: Option<f64>,
    pub social_sentiment: Option<f64>,
    pub news_social_divergence: Option<f64>,
    pub has_news: bool,
    pub has_primary_disclosure: bool,
    pub stocktwits_native_sentiment: Option<f64>,
    pub news_decayed_sentiment: f64,
    pub news_sentiment_sma: f64,
    pub has_catalyst_topic: bool,
    pub catalyst_post_share: Option<f64>,
    pub earnings_post_share: Option<f64>,
    pub technical_post_share: Option<f64>,
    pub vix_price: Option<f64>,
    pub days_to_earnings: Option<i32>,
    pub days_since_earnings: Option<i32>,
    /// Strictly causal trailing SEC EDGAR filing flags (`accepted_at <= bucket_time`).
    pub sec_flags: SecWindowFlags,
    /// Strictly causal trailing 28d max positive lead correlation `r(sent_t, ret_{t+lag})` for `lag in 1..=4`.
    pub trailing_lead_r: Option<f64>,
    /// Strictly causal trailing 28d max absolute chasing correlation `|r(sent_t, ret_{t+lag})|` for `lag in -4..=-1`.
    pub trailing_lag_abs_r: Option<f64>,
    pub prod_opportunity: OpportunityResult,
    pub prod_v3_opportunity: OpportunityResult,
    /// Forward triple-barrier evaluation if this bar were triggered as a buy signal.
    pub forward_barrier: BarrierEvaluation,
    /// Timestamp when `forward_barrier` resolved (used to enforce strict `resolved_at < t` causality in self-auditing).
    pub forward_resolved_at: Option<DateTime<Utc>>,
    /// Realized excess return (`symbol_ret_pct - future_ret_pct`) at the exact barrier exit bar.
    pub forward_excess_return_pct: Option<f64>,
    /// Realized high-to-low percentage range over the next `horizon_bars` regular-session open bars.
    pub forward_realized_range_pct: Option<f64>,
    /// Ratio of `forward_realized_range_pct` to trailing Brownian expected high-low range
    /// (`hourly_volatility * sqrt(horizon_bars) * BROWNIAN_RANGE_FACTOR * 100`).
    /// Timestamp of the last regular-session open bar included in `forward_realized_range_pct`
    /// (used for purged volatility cross-validation so full 6h range targets cannot leak).
    pub forward_range_end_at: Option<DateTime<Utc>>,
    pub forward_range_vol_ratio: Option<f64>,
}

/// Calendar days until the next upcoming earnings event (skipping same-day `bmo` once >= 09 ET)
/// and calendar days since the most recent past earnings event.
pub fn earnings_proximity(
    calendar: &[(chrono::NaiveDate, Option<String>)],
    bucket_time: DateTime<Utc>,
) -> (Option<i32>, Option<i32>) {
    let et = bucket_time.with_timezone(&New_York);
    let et_date = et.date_naive();
    let et_hour = et.hour();
    let mut next_days: Option<i32> = None;
    let mut prev_days: Option<i32> = None;
    for (report_date, report_hour) in calendar {
        let diff = (*report_date - et_date).num_days();
        let already_happened =
            diff < 0 || (diff == 0 && report_hour.as_deref() == Some("bmo") && et_hour >= 9);
        if already_happened {
            prev_days = i32::try_from(-diff).ok();
        } else if next_days.is_none() {
            next_days = i32::try_from(diff).ok();
        }
    }
    (next_days, prev_days)
}

/// Evaluate strictly causal trailing SEC EDGAR filing flags at `bucket_time`.
/// Only filings with `accepted_at <= bucket_time` are visible (zero lookahead).
pub fn causal_sec_window_flags(
    filings: &[SecFilingRecord],
    bucket_time: DateTime<Utc>,
) -> SecWindowFlags {
    let mut flags = SecWindowFlags::default();
    if filings.is_empty() {
        return flags;
    }
    let cutoff_14d = bucket_time - chrono::Duration::days(14);
    let cutoff_7d = bucket_time - chrono::Duration::days(7);
    let cutoff_3d = bucket_time - chrono::Duration::hours(72);

    // `filings` is sorted ascending by `accepted_at`; stop at first filing > `bucket_time`.
    let end = filings.partition_point(|f| f.accepted_at <= bucket_time);
    for f in filings[..end].iter().rev() {
        if f.accepted_at < cutoff_14d {
            break;
        }
        let form = f.form_type.as_str();
        if matches!(form, "4" | "4/A") {
            match f.transaction_code.as_deref() {
                Some("P") => flags.insider_buy_14d = true,
                Some("S") => match f.is_10b5_1 {
                    Some(false) => flags.discretionary_sell_14d = true,
                    Some(true) => flags.scheduled_sell_14d = true,
                    None => {}
                },
                _ => {}
            }
        }
        if f.accepted_at >= cutoff_7d {
            if matches!(form, "424B5" | "S-3" | "S-3ASR" | "S-3/A") {
                flags.dilution_7d = true;
            }
            if matches!(form, "8-K" | "8-K/A") {
                if f.items.iter().any(|it| it == "3.02") {
                    flags.dilution_7d = true;
                }
                if f.items
                    .iter()
                    .any(|it| matches!(it.as_str(), "1.05" | "2.06" | "4.02" | "5.02"))
                {
                    flags.adverse_8k_7d = true;
                }
            }
        }
        if f.accepted_at >= cutoff_3d
            && (matches!(form, "6-K" | "6-K/A")
                || (matches!(form, "8-K" | "8-K/A")
                    && f.items
                        .iter()
                        .any(|it| matches!(it.as_str(), "1.01" | "2.02" | "7.01" | "8.01"))))
        {
            flags.catalyst_8k_3d = true;
        }
    }
    flags
}

/// Strictly causal trailing lead vs. lag correlation at index `i`:
/// uses ONLY pairs `(decayed[t], open_returns[t + lag])` where BOTH `t < i` and `t + lag < i`
/// within the trailing `window_hours` window (zero lookahead).
pub fn causal_lead_lag_correlation(
    decayed: &[f64],
    open_returns: &[Option<f64>],
    i: usize,
    window_hours: usize,
    min_pairs: usize,
) -> (Option<f64>, Option<f64>) {
    if i < 6 {
        return (None, None);
    }
    let start = i.saturating_sub(window_hours);
    let mut best_lead: Option<f64> = None;
    let mut best_lag_abs: Option<f64> = None;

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

    for lag in 1..=4_usize {
        let mut pairs = Vec::new();
        for (t, &s) in decayed.iter().enumerate().take(i).skip(start + lag) {
            if let Some(r) = open_returns[t - lag] {
                pairs.push((s, r));
            }
        }
        if pairs.len() >= min_pairs {
            if let Some(c) = pearson(&pairs) {
                let a = c.abs();
                best_lag_abs = Some(best_lag_abs.map_or(a, |prev| prev.max(a)));
            }
        }
    }

    (best_lead, best_lag_abs)
}

/// Point-in-time lookup: returns the most recent value at or before `target` (zero lookahead).
pub fn point_in_time_lookup<T: Copy>(
    history: &[(DateTime<Utc>, T)],
    target: DateTime<Utc>,
) -> Option<T> {
    if history.is_empty() {
        return None;
    }
    let idx = history.partition_point(|(ts, _)| *ts <= target);
    if idx == 0 {
        None
    } else {
        Some(history[idx - 1].1)
    }
}

/// Compute strictly causal z-score of `current` against prior values in `window` (excluding `current`).
pub fn causal_z_score(current: f64, window: &VecDeque<f64>, min_samples: usize) -> Option<f64> {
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

/// Build the complete hourly feature & forward-label timeline for a single symbol.
///
/// Every feature at index `i` uses strictly data from `[0..=i]` (and trailing z-score /
/// RVOL windows use strictly `[..i)`). Forward prices from `(i..n)` are ONLY used to
/// populate `forward_barrier` and `forward_excess_return_pct`.
pub fn build_symbol_timeline(history: &SymbolHistory, horizon_bars: usize) -> Vec<EvaluatedBar> {
    if history.end_hour < history.start_hour {
        return Vec::new();
    }

    let total_hours = ((history.end_hour - history.start_hour).num_hours() + 1).max(0) as usize;
    let mut times = Vec::with_capacity(total_hours);
    let mut prices = Vec::with_capacity(total_hours);
    let mut highs = Vec::with_capacity(total_hours);
    let mut lows = Vec::with_capacity(total_hours);
    let mut future_prices = Vec::with_capacity(total_hours);
    let mut volumes = Vec::with_capacity(total_hours);
    let mut is_open = Vec::with_capacity(total_hours);
    let mut raw_sentiment: Vec<Option<f64>> = Vec::with_capacity(total_hours);
    let mut sample_counts: Vec<u64> = Vec::with_capacity(total_hours);
    let mut eff_sizes: Vec<f64> = Vec::with_capacity(total_hours);
    let mut sample_vars: Vec<Option<f64>> = Vec::with_capacity(total_hours);
    let mut news_sent: Vec<Option<f64>> = Vec::with_capacity(total_hours);
    let mut primary_disc_sent: Vec<Option<f64>> = Vec::with_capacity(total_hours);
    let mut syndicated_news_sent: Vec<Option<f64>> = Vec::with_capacity(total_hours);
    let mut social_sent: Vec<Option<f64>> = Vec::with_capacity(total_hours);
    let mut has_news: Vec<bool> = Vec::with_capacity(total_hours);
    let mut has_primary_disc: Vec<bool> = Vec::with_capacity(total_hours);
    let mut stocktwits_native_sent: Vec<Option<f64>> = Vec::with_capacity(total_hours);
    let mut has_catalyst: Vec<bool> = Vec::with_capacity(total_hours);
    let mut catalyst_shares: Vec<Option<f64>> = Vec::with_capacity(total_hours);
    let mut earnings_shares: Vec<Option<f64>> = Vec::with_capacity(total_hours);
    let mut technical_shares: Vec<Option<f64>> = Vec::with_capacity(total_hours);

    let mut cur = history.start_hour;
    while cur <= history.end_hour {
        times.push(cur);

        let m = history.market.get(&cur);
        prices.push(
            m.and_then(|b| b.price)
                .filter(|v| v.is_finite() && *v > 0.0),
        );
        highs.push(m.and_then(|b| b.high).filter(|v| v.is_finite() && *v > 0.0));
        lows.push(m.and_then(|b| b.low).filter(|v| v.is_finite() && *v > 0.0));
        volumes.push(
            m.and_then(|b| b.volume)
                .filter(|v| v.is_finite() && *v > 0.0),
        );
        is_open.push(m.map(|b| b.is_market_open).unwrap_or(false));

        let fm = history.future_market.get(&cur);
        future_prices.push(
            fm.and_then(|b| b.price)
                .filter(|v| v.is_finite() && *v > 0.0),
        );

        if let Some(s) = history.sentiment.get(&cur) {
            let count = s.total_posts();
            sample_counts.push(count);
            let raw_s = (s.total_weighted > 0.0).then_some(s.weighted_signal / s.total_weighted);
            raw_sentiment.push(raw_s);
            let n_eff = effective_sample_size(s.total_weighted, s.total_weight_sq, count);
            eff_sizes.push(n_eff);
            let sv = sentiment_confidence_interval(
                count,
                s.unweighted_signal_sum,
                s.unweighted_signal_sq_sum,
                DEFAULT_ALPHA,
            )
            .and_then(|ci| ci.sample_variance);
            sample_vars.push(sv);
            news_sent.push(s.news_sentiment());
            primary_disc_sent.push(s.primary_disclosure_sentiment());
            syndicated_news_sent.push(s.syndicated_news_sentiment());
            social_sent.push(s.social_sentiment());
            has_news.push(s.news_posts > 0);
            has_primary_disc.push(s.primary_disclosure_posts > 0);
            stocktwits_native_sent.push(s.stocktwits_native_sentiment());
            has_catalyst.push(s.catalyst_posts > 0);
            if count > 0 {
                let denom = count as f64;
                catalyst_shares.push(Some((s.catalyst_posts.max(0) as f64) / denom));
                earnings_shares.push(Some((s.earnings_posts.max(0) as f64) / denom));
                technical_shares.push(Some((s.technical_posts.max(0) as f64) / denom));
            } else {
                catalyst_shares.push(None);
                earnings_shares.push(None);
                technical_shares.push(None);
            }
        } else {
            sample_counts.push(0);
            raw_sentiment.push(None);
            eff_sizes.push(0.0);
            sample_vars.push(None);
            news_sent.push(None);
            primary_disc_sent.push(None);
            syndicated_news_sent.push(None);
            social_sent.push(None);
            has_news.push(false);
            has_primary_disc.push(false);
            stocktwits_native_sent.push(None);
            has_catalyst.push(false);
            catalyst_shares.push(None);
            earnings_shares.push(None);
            technical_shares.push(None);
        }

        cur += chrono::Duration::hours(1);
    }

    let n = times.len();
    let decayed = decayed_sentiment_series(&raw_sentiment, SENTIMENT_HOURLY_DECAY);
    let news_decayed = decayed_sentiment_series(&news_sent, SENTIMENT_HOURLY_DECAY);
    let decayed_opts: Vec<Option<f64>> = decayed.iter().copied().map(Some).collect();
    let macd_series = compute_sentiment_macd(
        &decayed_opts,
        SIGNAL_SMA_PERIOD,
        SIGNAL_MACD_SLOW_PERIOD,
        SIGNAL_MACD_SIGNAL_PERIOD,
    );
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

    // Adjacent regular-session intraday 1h returns (strictly backward-looking at index `k`).
    let mut open_returns: Vec<Option<f64>> = vec![None; n];
    let mut prev_open_for_ret: Option<f64> = None;
    for k in 0..n {
        if is_open[k] {
            if let Some(p) = prices[k] {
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

    // Strictly causal sliding state for z-scores, RVOL, and trailing open prices / futures.
    let mut prior_active_sent: VecDeque<f64> = VecDeque::with_capacity(BASELINE_Z_WINDOW_HOURS + 1);
    let mut prior_post_counts: VecDeque<f64> = VecDeque::with_capacity(BASELINE_Z_WINDOW_HOURS + 1);
    let mut prior_vol_by_et_hour: HashMap<u32, VecDeque<f64>> = HashMap::new();
    let mut recent_open_prices: Vec<f64> = Vec::with_capacity(n);
    let mut recent_future_prices: Vec<f64> = Vec::with_capacity(n);

    let mut out = Vec::with_capacity(n);

    for i in 0..n {
        let ts = times[i];
        let et_hour = ts.with_timezone(&New_York).hour();

        if is_open[i] {
            if let Some(p) = prices[i] {
                recent_open_prices.push(p);
            }
        }
        if let Some(fp) = future_prices[i] {
            recent_future_prices.push(fp);
        }

        // Fixed-window SMA (matches `api-service`).
        let sma_start = (i + 1).saturating_sub(SIGNAL_SMA_PERIOD);
        let sma_slice = &decayed[sma_start..=i];
        let sentiment_sma = sma_slice.iter().sum::<f64>() / sma_slice.len() as f64;
        let news_sma_slice = &news_decayed[sma_start..=i];
        let news_sentiment_sma = news_sma_slice.iter().sum::<f64>() / news_sma_slice.len() as f64;

        // Causal trailing 28d sentiment z-score & buzz z-score (strictly prior hours).
        let sentiment_z_score = raw_sentiment[i]
            .and_then(|s| causal_z_score(s, &prior_active_sent, MIN_BASELINE_Z_SAMPLES));
        let buzz_z = causal_z_score(
            sample_counts[i] as f64,
            &prior_post_counts,
            MIN_BASELINE_Z_SAMPLES,
        );

        // Causal hour-of-day RVOL (strictly prior days at the same ET hour).
        let rvol = if is_open[i] {
            volumes[i].and_then(|v| {
                let hist = prior_vol_by_et_hour.get(&et_hour)?;
                if hist.len() < RVOL_MIN_SAMPLES {
                    return None;
                }
                let mean = hist.iter().sum::<f64>() / hist.len() as f64;
                if mean > 0.0 && mean.is_finite() {
                    Some(v / mean)
                } else {
                    None
                }
            })
        } else {
            None
        };

        // 3-bar trailing return of primary future (e.g. NQ=F).
        let future_ret_3h_pct = if recent_future_prices.len() >= 4 {
            let len = recent_future_prices.len();
            let prev = recent_future_prices[len - 4];
            let curr = recent_future_prices[len - 1];
            (prev > 0.0).then_some(((curr - prev) / prev) * 100.0)
        } else {
            None
        };

        let price_window_start = recent_open_prices.len().saturating_sub(3);
        let prev_prices = &recent_open_prices[price_window_start..];
        let sent_start = i.saturating_sub(2);
        let prev_sentiments = &decayed[sent_start..=i];

        let pit_vix = point_in_time_lookup(&history.vix_history, ts);
        let pit_pe = point_in_time_lookup(&history.pe_history, ts);
        let (days_to_earnings, days_since_earnings) =
            earnings_proximity(&history.earnings_calendar, ts);
        let sec_flags = causal_sec_window_flags(&history.sec_filings, ts);
        let (support, resistance) = trailing_sr[i].unzip();

        let (trailing_lead_r, trailing_lag_abs_r) = if is_open[i] {
            causal_lead_lag_correlation(&decayed, &open_returns, i, BASELINE_Z_WINDOW_HOURS, 10)
        } else {
            (None, None)
        };

        let prod_opportunity = compute_opportunity_v2(&OpportunityInputs {
            price: prices[i],
            support,
            resistance,
            sentiment: decayed[i],
            sentiment_sma,
            sample_count: sample_counts[i],
            effective_sample_size: eff_sizes[i],
            sample_variance: sample_vars[i],
            vix_price: pit_vix,
            pe_relative: pit_pe,
            prev_prices,
            prev_sentiments,
        });

        let prod_v3_opportunity = compute_opportunity_v3(&OpportunityV3Inputs {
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

        // Ex-post forward triple-barrier evaluation & realized range (open-session bars only).
        let mut forward_open_prices = Vec::with_capacity(horizon_bars);
        let mut forward_open_highs = Vec::with_capacity(horizon_bars);
        let mut forward_open_lows = Vec::with_capacity(horizon_bars);
        let mut forward_future_prices = Vec::with_capacity(horizon_bars);
        let mut forward_open_times = Vec::with_capacity(horizon_bars);
        for j in (i + 1)..n {
            if is_open[j] {
                if let Some(rp) = prices[j] {
                    forward_open_prices.push(rp);
                    forward_open_highs.push(highs[j].unwrap_or(rp));
                    forward_open_lows.push(lows[j].unwrap_or(rp));
                    forward_future_prices.push(future_prices[j]);
                    forward_open_times.push(times[j]);
                    if forward_open_prices.len() >= horizon_bars {
                        break;
                    }
                }
            }
        }

        let forward_range_end_at = (horizon_bars > 0 && forward_open_prices.len() == horizon_bars)
            .then(|| forward_open_times.last().copied())
            .flatten();
        let forward_realized_range_pct = match prices[i] {
            Some(entry)
                if entry.is_finite()
                    && entry > 0.0
                    && horizon_bars > 0
                    && forward_open_prices.len() == horizon_bars =>
            {
                let max_h = forward_open_highs
                    .iter()
                    .copied()
                    .fold(f64::NEG_INFINITY, f64::max);
                let min_l = forward_open_lows
                    .iter()
                    .copied()
                    .fold(f64::INFINITY, f64::min);
                if max_h.is_finite() && min_l.is_finite() && max_h >= min_l {
                    Some(((max_h - min_l) / entry) * 100.0)
                } else {
                    None
                }
            }
            _ => None,
        };
        let forward_range_vol_ratio = match (forward_realized_range_pct, trailing_vol[i]) {
            (Some(range_pct), Some(vol))
                if range_pct.is_finite() && vol.is_finite() && vol > 0.0 && horizon_bars > 0 =>
            {
                let expected_pct =
                    vol * (horizon_bars as f64).sqrt() * BROWNIAN_RANGE_FACTOR * 100.0;
                (expected_pct.is_finite() && expected_pct > 0.0).then_some(range_pct / expected_pct)
            }
            _ => None,
        };

        let support_distance_atr = match (prices[i], support, trailing_atr[i]) {
            (Some(p), Some(s), Some(atr))
                if p.is_finite() && s.is_finite() && atr.is_finite() && atr > 0.0 =>
            {
                Some((p - s) / atr)
            }
            _ => None,
        };
        let resistance_distance_atr = match (prices[i], resistance, trailing_atr[i]) {
            (Some(p), Some(r), Some(atr))
                if p.is_finite() && r.is_finite() && atr.is_finite() && atr > 0.0 =>
            {
                Some((r - p) / atr)
            }
            _ => None,
        };
        let news_social_divergence = match (news_sent[i], social_sent[i]) {
            (Some(ns), Some(ss)) if ns.is_finite() && ss.is_finite() => Some(ns - ss),
            _ => None,
        };

        let forward_barrier = evaluate_triple_barrier(
            true,
            prices[i],
            trailing_vol[i],
            horizon_bars,
            TRIPLE_BARRIER_UP_MULT,
            TRIPLE_BARRIER_DOWN_MULT,
            TRIPLE_BARRIER_MIN_MOVE,
            &forward_open_prices,
        );

        let forward_resolved_at = (forward_barrier.bars_observed > 0
            && forward_barrier.quality != social_sentiment_math::scoring::SignalQuality::Pending)
            .then(|| {
                forward_open_times
                    .get(forward_barrier.bars_observed - 1)
                    .copied()
            })
            .flatten();

        let forward_excess_return_pct = match (
            forward_barrier.realized_return_pct,
            forward_barrier.bars_observed,
            future_prices[i],
        ) {
            (Some(sym_ret), bars, Some(f_entry)) if bars > 0 && f_entry > 0.0 => {
                forward_future_prices
                    .get(bars - 1)
                    .copied()
                    .flatten()
                    .map(|f_exit| sym_ret - ((f_exit - f_entry) / f_entry) * 100.0)
            }
            _ => None,
        };

        out.push(EvaluatedBar {
            symbol: history.symbol.clone(),
            bucket_time: ts,
            et_hour,
            is_market_open: is_open[i],
            price: prices[i],
            support,
            resistance,
            hourly_atr: trailing_atr[i],
            hourly_volatility: trailing_vol[i],
            support_distance_atr,
            resistance_distance_atr,
            pe_relative: pit_pe.map(SectorRelativeScore::value),
            decayed_sentiment: decayed[i],
            sentiment_sma,
            sentiment_macd_hist: macd_series.get(i).and_then(|m| m.hist),
            sample_count: sample_counts[i],
            effective_sample_size: eff_sizes[i],
            sentiment_z_score,
            buzz_z,
            rvol,
            future_ret_3h_pct,
            news_sentiment: news_sent[i],
            primary_disclosure_sentiment: primary_disc_sent[i],
            syndicated_news_sentiment: syndicated_news_sent[i],
            social_sentiment: social_sent[i],
            news_social_divergence,
            has_news: has_news[i],
            has_primary_disclosure: has_primary_disc[i],
            stocktwits_native_sentiment: stocktwits_native_sent[i],
            news_decayed_sentiment: news_decayed[i],
            news_sentiment_sma,
            has_catalyst_topic: has_catalyst[i],
            catalyst_post_share: catalyst_shares[i],
            earnings_post_share: earnings_shares[i],
            technical_post_share: technical_shares[i],
            vix_price: pit_vix,
            days_to_earnings,
            days_since_earnings,
            sec_flags,
            trailing_lead_r,
            trailing_lag_abs_r,
            prod_opportunity,
            prod_v3_opportunity,
            forward_barrier,
            forward_resolved_at,
            forward_excess_return_pct,
            forward_realized_range_pct,
            forward_range_end_at,
            forward_range_vol_ratio,
        });

        // Update strictly-prior causal buffers AFTER evaluating bar `i`.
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

    out
}

/// Recompute the opportunity score (`0..=100`) when ablating (dropping) a specific rule family.
pub fn ablated_score_without(opp: &OpportunityResult, dropped: DroppedRule) -> f64 {
    let mut raw_points = 0.0_f64;
    for &item in &opp.items {
        let exclude = match dropped {
            DroppedRule::PeRelative => matches!(
                item,
                ChecklistItem::UndervaluedRelativeToSector
                    | ChecklistItem::FairlyValuedRelativeToSector
            ),
            DroppedRule::Divergence => matches!(item, ChecklistItem::BullishSentimentDivergence),
            DroppedRule::ResistancePenalty => matches!(item, ChecklistItem::PriceNearResistance),
            DroppedRule::Support => matches!(
                item,
                ChecklistItem::PriceNearSupport | ChecklistItem::PriceApproachingSupport
            ),
            DroppedRule::Crossover => matches!(
                item,
                ChecklistItem::BullishSentimentCrossoverPositiveSma
                    | ChecklistItem::BullishSentimentCrossoverNegativeSma
            ),
        };
        if !exclude {
            raw_points += item.points();
        }
    }
    (raw_points * 10.0).clamp(0.0, 100.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DroppedRule {
    PeRelative,
    Divergence,
    ResistancePenalty,
    Support,
    Crossover,
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn point_in_time_lookup_never_peeks_into_future() {
        let t0 = Utc.with_ymd_and_hms(2026, 10, 1, 14, 0, 0).unwrap();
        let t1 = t0 + chrono::Duration::hours(2);
        let t2 = t0 + chrono::Duration::hours(5);
        let hist = vec![(t1, 10.0), (t2, 20.0)];

        assert_eq!(point_in_time_lookup(&hist, t0), None);
        assert_eq!(point_in_time_lookup(&hist, t1), Some(10.0));
        assert_eq!(
            point_in_time_lookup(&hist, t1 + chrono::Duration::hours(1)),
            Some(10.0)
        );
        assert_eq!(point_in_time_lookup(&hist, t2), Some(20.0));
    }

    #[test]
    fn causal_z_score_excludes_current_observation_and_respects_min_samples() {
        let mut w = VecDeque::new();
        for i in 0..24 {
            w.push_back(if i % 2 == 0 { -0.2 } else { 0.2 });
        }
        assert!(causal_z_score(0.6, &w, 25).is_none());
        let z = causal_z_score(0.6, &w, 24).unwrap();
        // mean = 0, sample std ~= 0.2043 -> z ~= 2.94
        assert!(z > 2.8 && z < 3.1);
    }

    #[test]
    fn build_symbol_timeline_features_are_zero_lookahead() {
        let start = Utc.with_ymd_and_hms(2026, 10, 1, 14, 0, 0).unwrap();
        let mut market = HashMap::new();
        let mut sentiment = HashMap::new();

        for h in 0..40 {
            let ts = start + chrono::Duration::hours(h);
            market.insert(
                ts,
                MarketBar {
                    price: Some(100.0 + (h as f64) * 0.25),
                    high: Some(100.5 + (h as f64) * 0.25),
                    low: Some(99.5 + (h as f64) * 0.25),
                    volume: Some(1000.0 + (h as f64) * 10.0),
                    is_market_open: true,
                },
            );
            sentiment.insert(
                ts,
                SentimentBar {
                    positive_count: 6,
                    neutral_count: 2,
                    negative_count: 2,
                    total_weighted: 10.0,
                    total_weight_sq: 12.0,
                    weighted_signal: 4.0,
                    unweighted_signal_sum: 4.0,
                    unweighted_signal_sq_sum: 4.0,
                    ..Default::default()
                },
            );
        }

        let hist_a = SymbolHistory {
            symbol: "NVDA".to_string(),
            start_hour: start,
            end_hour: start + chrono::Duration::hours(39),
            market: market.clone(),
            future_market: HashMap::new(),
            sentiment: sentiment.clone(),
            pe_history: Vec::new(),
            vix_history: Vec::new(),
            earnings_calendar: Vec::new(),
            sec_filings: Vec::new(),
        };

        // Perturb ONLY future bars (>= 30) dramatically.
        let mut market_b = market;
        let mut sentiment_b = sentiment;
        for h in 30..40 {
            let ts = start + chrono::Duration::hours(h);
            market_b.insert(
                ts,
                MarketBar {
                    price: Some(500.0),
                    high: Some(510.0),
                    low: Some(490.0),
                    volume: Some(9_999_999.0),
                    is_market_open: true,
                },
            );
            sentiment_b.insert(
                ts,
                SentimentBar {
                    negative_count: 50,
                    total_weighted: 50.0,
                    total_weight_sq: 50.0,
                    weighted_signal: -50.0,
                    unweighted_signal_sum: -50.0,
                    unweighted_signal_sq_sum: 50.0,
                    ..Default::default()
                },
            );
        }
        let hist_b = SymbolHistory {
            market: market_b,
            sentiment: sentiment_b,
            ..hist_a.clone()
        };

        let tl_a = build_symbol_timeline(&hist_a, 6);
        let tl_b = build_symbol_timeline(&hist_b, 6);

        // Every causal feature at bars 0..30 must be bit-for-bit identical.
        for i in 0..30 {
            assert_eq!(tl_a[i].support, tl_b[i].support);
            assert_eq!(tl_a[i].resistance, tl_b[i].resistance);
            assert_eq!(tl_a[i].decayed_sentiment, tl_b[i].decayed_sentiment);
            assert_eq!(tl_a[i].sentiment_sma, tl_b[i].sentiment_sma);
            assert_eq!(
                tl_a[i].primary_disclosure_sentiment,
                tl_b[i].primary_disclosure_sentiment
            );
            assert_eq!(
                tl_a[i].syndicated_news_sentiment,
                tl_b[i].syndicated_news_sentiment
            );
            assert_eq!(
                tl_a[i].has_primary_disclosure,
                tl_b[i].has_primary_disclosure
            );
            assert_eq!(
                tl_a[i].stocktwits_native_sentiment,
                tl_b[i].stocktwits_native_sentiment
            );
            assert_eq!(
                tl_a[i].news_decayed_sentiment,
                tl_b[i].news_decayed_sentiment
            );
            assert_eq!(tl_a[i].news_sentiment_sma, tl_b[i].news_sentiment_sma);
            assert_eq!(tl_a[i].sentiment_z_score, tl_b[i].sentiment_z_score);
            assert_eq!(tl_a[i].buzz_z, tl_b[i].buzz_z);
            assert_eq!(tl_a[i].rvol, tl_b[i].rvol);
            assert_eq!(tl_a[i].trailing_lead_r, tl_b[i].trailing_lead_r);
            assert_eq!(tl_a[i].trailing_lag_abs_r, tl_b[i].trailing_lag_abs_r);
            assert_eq!(
                tl_a[i].prod_opportunity.score,
                tl_b[i].prod_opportunity.score
            );
            assert_eq!(
                tl_a[i].prod_v3_opportunity.score,
                tl_b[i].prod_v3_opportunity.score
            );
        }
    }

    #[test]
    fn causal_sec_window_flags_enforces_strict_acceptance_timestamp() {
        let t0 = DateTime::parse_from_rfc3339("2026-11-10T15:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let filings = vec![
            SecFilingRecord {
                accepted_at: t0 - chrono::Duration::days(2),
                form_type: "4".to_string(),
                items: vec![],
                transaction_code: Some("P".to_string()),
                is_10b5_1: Some(false),
            },
            SecFilingRecord {
                accepted_at: t0 + chrono::Duration::seconds(1),
                form_type: "424B5".to_string(),
                items: vec![],
                transaction_code: None,
                is_10b5_1: None,
            },
        ];
        let at_t0 = causal_sec_window_flags(&filings, t0);
        assert!(at_t0.insider_buy_14d);
        assert!(!at_t0.dilution_7d, "future filing must never leak into t0");

        let after_t0 = causal_sec_window_flags(&filings, t0 + chrono::Duration::seconds(1));
        assert!(after_t0.insider_buy_14d);
        assert!(after_t0.dilution_7d);
    }

    #[test]
    fn forward_range_vol_ratio_uses_brownian_range_factor() {
        let start = Utc.with_ymd_and_hms(2026, 10, 1, 14, 0, 0).unwrap();
        let mut market = HashMap::new();
        for h in 0..24 {
            let ts = start + chrono::Duration::hours(h);
            let p = 100.0 + if h % 2 == 0 { 0.0 } else { 1.0 };
            market.insert(
                ts,
                MarketBar {
                    price: Some(p),
                    high: Some(p + 0.5),
                    low: Some(p - 0.5),
                    volume: Some(1000.0),
                    is_market_open: true,
                },
            );
        }
        let hist = SymbolHistory {
            symbol: "NVDA".to_string(),
            start_hour: start,
            end_hour: start + chrono::Duration::hours(23),
            market,
            future_market: HashMap::new(),
            sentiment: HashMap::new(),
            pe_history: Vec::new(),
            vix_history: Vec::new(),
            earnings_calendar: Vec::new(),
            sec_filings: Vec::new(),
        };
        let horizon = 6_usize;
        let tl = build_symbol_timeline(&hist, horizon);
        let bar = &tl[10];
        let range = bar.forward_realized_range_pct.unwrap();
        let vol = bar.hourly_volatility.unwrap();
        let expected_denom = vol * (horizon as f64).sqrt() * BROWNIAN_RANGE_FACTOR * 100.0;
        let ratio = bar.forward_range_vol_ratio.unwrap();
        assert!((ratio - range / expected_denom).abs() < 1e-12);
    }
}
