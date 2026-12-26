//! Pure, zero-dependency 6-hour realized volatility forecasting model.
//!
//! Predicts `log1p(expected_6h_range_pct)` and split-conformal prediction bounds from
//! 11 standardized causal features (including session-phase `et_hour_sq_offset` and HAR
//! multi-horizon realized vol) calibrated offline via purged walk-forward Ridge regression
//! (`ml-research/analyze.py`).

use crate::timeseries::sqrt_nonneg;

/// Number of features consumed by [`VolatilityModelWeights`].
pub const VOL_FEATURE_COUNT: usize = 11;

/// Ordered feature contract shared between Rust inference and `ml-research/analyze.py`.
pub const VOL_FEATURE_NAMES: [&str; VOL_FEATURE_COUNT] = [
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
    "log_vol_5d",
];

/// Default split-conformal miscoverage level (`0.20` => 80% prediction interval).
pub const VOL_CONFORMAL_ALPHA_DEFAULT: f64 = 0.20;

/// Upper bound on the conformal half-width in `log1p(range_pct)` space.
pub const VOL_CONFORMAL_Q_MAX: f64 = 2.0;

/// Lower clamp applied to `hourly_volatility` before taking `ln` (avoids log(0) / extreme outliers).
pub const VOL_HV_MIN: f64 = 1e-4;

/// Upper clamp applied to `hourly_volatility` before taking `ln`.
pub const VOL_HV_MAX: f64 = 1.0;

/// Expected Brownian high-low range multiplier relative to 1σ close-to-close return (`sqrt(8 / π)`).
pub const BROWNIAN_RANGE_FACTOR: f64 = 1.595_769_121_605_730_8;

/// Lower clamp on predicted `log1p(range_pct)` (`exp(0.10) - 1 ≈ 0.105%`).
pub const VOL_LOG1P_MIN: f64 = 0.10;

/// Upper clamp on predicted `log1p(range_pct)` (`exp(3.60) - 1 ≈ 35.6%`).
pub const VOL_LOG1P_MAX: f64 = 3.60;

/// Per-feature z-score winsorization bound (`[-4, 4]`).
pub const VOL_Z_CLIP: f64 = 4.0;

/// Forecast horizon in regular-session hours.
pub const VOL_FORECAST_HORIZON_HOURS: f64 = 6.0;

/// Approximate regular-session trading hours per year (`252 * 6.5`).
pub const TRADING_HOURS_PER_YEAR: f64 = 1_638.0;

/// Comparison of predicted 6-hour realized range vs. options-implied 6-hour range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolPricingEdge {
    /// Predicted realized range meaningfully exceeds options-implied move (options look cheap).
    CheapIv,
    /// Predicted realized range is broadly in line with options-implied move.
    FairIv,
    /// Options-implied move meaningfully exceeds predicted realized range (options look rich).
    RichIv,
}

impl VolPricingEdge {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CheapIv => "cheap_iv",
            Self::FairIv => "fair_iv",
            Self::RichIv => "rich_iv",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::CheapIv => "IV CHEAP",
            Self::FairIv => "IV FAIR",
            Self::RichIv => "IV RICH",
        }
    }

    pub const fn color(self) -> &'static str {
        match self {
            Self::CheapIv => "emerald",
            Self::FairIv => "slate",
            Self::RichIv => "amber",
        }
    }
}

/// Convert annualized ATM implied volatility (decimal, e.g. `0.25` for 25% IV) into the
/// expected Brownian 6-hour high-low percentage range (`iv * sqrt(6 / 1638) * sqrt(8 / π) * 100`).
pub fn implied_6h_range_pct_from_iv(atm_iv: f64) -> Option<f64> {
    if !atm_iv.is_finite() || atm_iv <= 0.0 || atm_iv > 10.0 {
        return None;
    }
    let frac_year = VOL_FORECAST_HORIZON_HOURS / TRADING_HOURS_PER_YEAR;
    let pct = atm_iv * sqrt_nonneg(frac_year) * BROWNIAN_RANGE_FACTOR * 100.0;
    (pct.is_finite() && pct > 0.0).then_some(pct)
}

/// Classify whether options-implied volatility looks cheap, fair, or rich relative to
/// the model's predicted 6-hour high-low range percentage.
pub fn classify_vol_pricing_edge(
    predicted_6h_range_pct: f64,
    implied_6h_range_pct: f64,
) -> Option<(f64, VolPricingEdge)> {
    if !predicted_6h_range_pct.is_finite()
        || !implied_6h_range_pct.is_finite()
        || predicted_6h_range_pct <= 0.0
        || implied_6h_range_pct <= 0.0
    {
        return None;
    }
    let ratio = predicted_6h_range_pct / implied_6h_range_pct;
    if !ratio.is_finite() || ratio <= 0.0 {
        return None;
    }
    let edge = if ratio >= 1.15 {
        VolPricingEdge::CheapIv
    } else if ratio <= 0.85 {
        VolPricingEdge::RichIv
    } else {
        VolPricingEdge::FairIv
    };
    Some((ratio, edge))
}

/// Classify whether options-implied volatility looks cheap, fair, or rich relative to
/// the model's split-conformal 6-hour high-low range prediction interval `[low, high]`.
pub fn classify_vol_pricing_edge_conformal(
    predicted_6h_range_pct: f64,
    range_low_pct: f64,
    range_high_pct: f64,
    implied_6h_range_pct: f64,
) -> Option<(f64, VolPricingEdge)> {
    if !predicted_6h_range_pct.is_finite()
        || !range_low_pct.is_finite()
        || !range_high_pct.is_finite()
        || !implied_6h_range_pct.is_finite()
        || predicted_6h_range_pct <= 0.0
        || range_low_pct <= 0.0
        || range_high_pct <= 0.0
        || implied_6h_range_pct <= 0.0
        || range_low_pct > predicted_6h_range_pct
        || predicted_6h_range_pct > range_high_pct
    {
        return None;
    }
    let ratio = predicted_6h_range_pct / implied_6h_range_pct;
    if !ratio.is_finite() || ratio <= 0.0 {
        return None;
    }
    let edge = if implied_6h_range_pct < range_low_pct {
        VolPricingEdge::CheapIv
    } else if implied_6h_range_pct > range_high_pct {
        VolPricingEdge::RichIv
    } else {
        VolPricingEdge::FairIv
    };
    Some((ratio, edge))
}

/// Discrete single-stock 6-hour volatility regime bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolatilityRegime {
    Low,
    Normal,
    Elevated,
    Extreme,
}

impl VolatilityRegime {
    /// Classify an expected 6-hour high-low percentage range into a discrete regime.
    pub const fn from_range_pct(range_pct: f64) -> Self {
        if range_pct < 2.5 {
            Self::Low
        } else if range_pct < 5.5 {
            Self::Normal
        } else if range_pct < 8.5 {
            Self::Elevated
        } else {
            Self::Extreme
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Normal => "normal",
            Self::Elevated => "elevated",
            Self::Extreme => "extreme",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Low => "LOW VOL",
            Self::Normal => "NORMAL VOL",
            Self::Elevated => "ELEVATED VOL",
            Self::Extreme => "EXTREME VOL",
        }
    }

    pub const fn color(self) -> &'static str {
        match self {
            Self::Low => "sky",
            Self::Normal => "slate",
            Self::Elevated => "amber",
            Self::Extreme => "rose",
        }
    }
}

/// Human-readable factor contributing to an elevated or muted 6-hour volatility forecast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolatilityDriver {
    BaselineVolElevated,
    BaselineVolQuiet,
    PreEarningsCatalyst,
    CatalystTopicActive,
    HighChatterDepth,
    NegativeNewsPressure,
    NewsSocialDivergence,
    SentimentShockExtreme,
}

impl VolatilityDriver {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BaselineVolElevated => "Elevated baseline vol",
            Self::BaselineVolQuiet => "Muted baseline vol",
            Self::PreEarningsCatalyst => "Pre-earnings window",
            Self::CatalystTopicActive => "Catalyst topic active",
            Self::HighChatterDepth => "High chatter depth",
            Self::NegativeNewsPressure => "Negative news pressure",
            Self::NewsSocialDivergence => "News/social divergence",
            Self::SentimentShockExtreme => "Extreme sentiment shock",
        }
    }
}

/// Standardized Ridge weights predicting `log1p(expected_6h_range_pct)` and
/// split-conformal residual half-width (`±conformal_q_log1p`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VolatilityModelWeights {
    pub intercept: f64,
    pub means: [f64; VOL_FEATURE_COUNT],
    pub stds: [f64; VOL_FEATURE_COUNT],
    pub coefs: [f64; VOL_FEATURE_COUNT],
    pub conformal_alpha: f64,
    pub conformal_q_log1p: f64,
}

impl Default for VolatilityModelWeights {
    /// Exact 180-day calibrated HAR-v3 defaults (9,486 bars, OOS R² `0.5614`,
    /// Spearman `0.7572`, 80% conformal empirical coverage `0.7987`).
    /// Re-run `ml-research/analyze.py --export-vol-weights` to override via `VOLATILITY_MODEL_PATH`.
    fn default() -> Self {
        Self {
            intercept: 1.607547,
            means: [
                -4.831934, 0.019358, 0.66382, 3.191455, 32.621461, 0.100511, 0.497866, 0.566386,
                4.279728, -4.977875, -4.813572,
            ],
            stds: [
                0.636508, 0.099227, 0.472401, 3.845293, 56.846883, 0.589637, 0.3334, 0.460131,
                4.025268, 0.753529, 0.626701,
            ],
            coefs: [
                0.136485, 0.013298, 0.04075, 0.02297, 0.032559, -0.021619, 0.006847, -0.012121,
                -0.10669, 0.070088, 0.220463,
            ],
            conformal_alpha: VOL_CONFORMAL_ALPHA_DEFAULT,
            conformal_q_log1p: 0.479168,
        }
    }
}

impl VolatilityModelWeights {
    /// Verify all weights are finite, every standard deviation is strictly positive,
    /// and split-conformal parameters are well-formed.
    pub fn is_valid(&self) -> bool {
        if !self.intercept.is_finite()
            || !self.conformal_alpha.is_finite()
            || self.conformal_alpha <= 0.0
            || self.conformal_alpha >= 1.0
            || !self.conformal_q_log1p.is_finite()
            || self.conformal_q_log1p < 0.0
            || self.conformal_q_log1p > VOL_CONFORMAL_Q_MAX
        {
            return false;
        }
        let mut i = 0;
        while i < VOL_FEATURE_COUNT {
            if !self.means[i].is_finite()
                || !self.stds[i].is_finite()
                || self.stds[i] <= 0.0
                || !self.coefs[i].is_finite()
            {
                return false;
            }
            i += 1;
        }
        true
    }
}

/// Causal per-symbol inputs for [`predict_6h_volatility`].
#[derive(Debug, Clone, Copy)]
pub struct VolatilityForecastInputs {
    pub hourly_volatility: Option<f64>,
    pub days_to_earnings: Option<i32>,
    pub has_catalyst_topic: bool,
    pub price: Option<f64>,
    pub resistance: Option<f64>,
    pub hourly_atr: Option<f64>,
    pub effective_sample_size: f64,
    pub news_sentiment: Option<f64>,
    pub social_sentiment: Option<f64>,
    pub sentiment_z_score: Option<f64>,
    pub et_hour: Option<u32>,
    pub hourly_volatility_6h: Option<f64>,
    pub hourly_volatility_5d: Option<f64>,
}

/// Output of [`predict_6h_volatility`].
#[derive(Debug, Clone, PartialEq)]
pub struct VolatilityForecast {
    pub expected_6h_range_pct: f64,
    pub expected_6h_range_low_pct: f64,
    pub expected_6h_range_high_pct: f64,
    pub conformal_alpha: f64,
    pub expected_6h_move_dollars: Option<f64>,
    pub trailing_expected_6h_pct: Option<f64>,
    pub vol_expansion_ratio: Option<f64>,
    pub regime: VolatilityRegime,
    pub drivers: Vec<VolatilityDriver>,
}

/// Smooth decay feature in `[0.0, 1.0]` capturing imminent earnings (`0..=30` days).
pub fn earnings_proximity_score(days_to_earnings: Option<i32>) -> f64 {
    let Some(days) = days_to_earnings else {
        return 0.0;
    };
    if !(0..=30).contains(&days) {
        return 0.0;
    }
    let raw = 1.0 / (1.0 + (days as f64) / 7.0);
    if !raw.is_finite() || raw < 0.0 {
        0.0
    } else if raw > 1.0 {
        1.0
    } else {
        raw
    }
}

/// Bounded exponential wrapper stubbed under Kani to avoid symbolic transcendental blowup.
#[inline]
pub(crate) fn exp_bounded_vol(x: f64) -> f64 {
    x.exp()
}

/// Bounded natural log wrapper stubbed under Kani to avoid symbolic transcendental blowup.
#[inline]
pub(crate) fn ln_positive_vol(x: f64) -> f64 {
    x.ln()
}

#[inline]
fn clip_symmetric(val: f64, bound: f64) -> f64 {
    if !val.is_finite() {
        0.0
    } else if val > bound {
        bound
    } else if val < -bound {
        -bound
    } else {
        val
    }
}

#[inline]
fn standardize_opt(value: Option<f64>, mean: f64, std: f64) -> f64 {
    match value {
        Some(v) if v.is_finite() && std.is_finite() && std > 0.0 => {
            clip_symmetric((v - mean) / std, VOL_Z_CLIP)
        }
        _ => 0.0,
    }
}

/// Predict the expected 6-hour high-low percentage range and discrete volatility regime.
///
/// Returns `None` if `weights` are invalid or `hourly_volatility` is missing/non-positive.
#[allow(clippy::manual_clamp)]
pub fn predict_6h_volatility(
    inputs: &VolatilityForecastInputs,
    weights: &VolatilityModelWeights,
) -> Option<VolatilityForecast> {
    if !weights.is_valid() {
        return None;
    }
    let hv = inputs
        .hourly_volatility
        .filter(|v| v.is_finite() && *v > 0.0)?;

    let earnings_prox = earnings_proximity_score(inputs.days_to_earnings);
    let catalyst_flag = if inputs.has_catalyst_topic { 1.0 } else { 0.0 };

    let res_dist_atr = match (inputs.price, inputs.resistance, inputs.hourly_atr) {
        (Some(p), Some(r), Some(atr))
            if p.is_finite() && r.is_finite() && atr.is_finite() && atr > 0.0 =>
        {
            Some((r - p) / atr)
        }
        _ => None,
    };

    let n_eff = if inputs.effective_sample_size.is_finite() && inputs.effective_sample_size >= 0.0 {
        Some(inputs.effective_sample_size)
    } else {
        None
    };

    let news_sent = inputs.news_sentiment.filter(|v| v.is_finite());
    let social_sent = inputs.social_sentiment.filter(|v| v.is_finite());
    let abs_div = match (news_sent, social_sent) {
        (Some(ns), Some(ss)) => {
            let diff = ns - ss;
            diff.is_finite().then_some(diff.abs())
        }
        _ => None,
    };
    let abs_z = inputs
        .sentiment_z_score
        .filter(|v| v.is_finite())
        .map(f64::abs);

    let hv_clamped = if hv < VOL_HV_MIN {
        VOL_HV_MIN
    } else if hv > VOL_HV_MAX {
        VOL_HV_MAX
    } else {
        hv
    };
    let log_hv = ln_positive_vol(hv_clamped);
    let et_hour_sq_offset = inputs.et_hour.map(|h| {
        let d = (h as f64) - 12.5;
        d * d
    });
    let log_vol_from_opt = |opt: Option<f64>| -> f64 {
        match opt.filter(|v| v.is_finite() && *v > 0.0) {
            Some(v) => {
                let c = if v < VOL_HV_MIN {
                    VOL_HV_MIN
                } else if v > VOL_HV_MAX {
                    VOL_HV_MAX
                } else {
                    v
                };
                ln_positive_vol(c)
            }
            None => log_hv,
        }
    };
    let log_vol_6h = log_vol_from_opt(inputs.hourly_volatility_6h);
    let log_vol_5d = log_vol_from_opt(inputs.hourly_volatility_5d);

    let z = [
        standardize_opt(Some(log_hv), weights.means[0], weights.stds[0]),
        standardize_opt(Some(earnings_prox), weights.means[1], weights.stds[1]),
        standardize_opt(Some(catalyst_flag), weights.means[2], weights.stds[2]),
        standardize_opt(res_dist_atr, weights.means[3], weights.stds[3]),
        standardize_opt(n_eff, weights.means[4], weights.stds[4]),
        standardize_opt(news_sent, weights.means[5], weights.stds[5]),
        standardize_opt(abs_div, weights.means[6], weights.stds[6]),
        standardize_opt(abs_z, weights.means[7], weights.stds[7]),
        standardize_opt(et_hour_sq_offset, weights.means[8], weights.stds[8]),
        standardize_opt(Some(log_vol_6h), weights.means[9], weights.stds[9]),
        standardize_opt(Some(log_vol_5d), weights.means[10], weights.stds[10]),
    ];

    let mut linear = weights.intercept;
    let mut i = 0;
    while i < VOL_FEATURE_COUNT {
        linear += weights.coefs[i] * z[i];
        i += 1;
    }
    if !linear.is_finite() {
        return None;
    }
    let clamped_log1p = if linear < VOL_LOG1P_MIN {
        VOL_LOG1P_MIN
    } else if linear > VOL_LOG1P_MAX {
        VOL_LOG1P_MAX
    } else {
        linear
    };
    let raw_range_pct = exp_bounded_vol(clamped_log1p) - 1.0;
    if !raw_range_pct.is_finite() || raw_range_pct < 0.0 {
        return None;
    }
    let expected_6h_range_pct = if raw_range_pct < 0.05 {
        0.05
    } else if raw_range_pct > 40.0 {
        40.0
    } else {
        raw_range_pct
    };

    let low_log1p_raw = clamped_log1p - weights.conformal_q_log1p;
    let low_log1p = if !low_log1p_raw.is_finite() || low_log1p_raw < VOL_LOG1P_MIN {
        VOL_LOG1P_MIN
    } else if low_log1p_raw > clamped_log1p {
        clamped_log1p
    } else {
        low_log1p_raw
    };
    let high_log1p_raw = clamped_log1p + weights.conformal_q_log1p;
    let high_log1p = if !high_log1p_raw.is_finite() || high_log1p_raw > VOL_LOG1P_MAX {
        VOL_LOG1P_MAX
    } else if high_log1p_raw < clamped_log1p {
        clamped_log1p
    } else {
        high_log1p_raw
    };
    let raw_low = exp_bounded_vol(low_log1p) - 1.0;
    let expected_6h_range_low_pct = if !raw_low.is_finite() || raw_low < 0.05 {
        0.05
    } else if raw_low > expected_6h_range_pct {
        expected_6h_range_pct
    } else {
        raw_low
    };
    let raw_high = exp_bounded_vol(high_log1p) - 1.0;
    let expected_6h_range_high_pct = if !raw_high.is_finite() || raw_high < expected_6h_range_pct {
        expected_6h_range_pct
    } else if raw_high > 40.0 {
        40.0
    } else {
        raw_high
    };

    let expected_6h_move_dollars = inputs
        .price
        .filter(|p| p.is_finite() && *p > 0.0)
        .map(|p| p * (expected_6h_range_pct / 100.0))
        .filter(|d| d.is_finite() && *d >= 0.0);

    let trailing_expected_6h_pct = {
        let base = hv * sqrt_nonneg(VOL_FORECAST_HORIZON_HOURS) * BROWNIAN_RANGE_FACTOR * 100.0;
        (base.is_finite() && base > 0.0).then_some(base)
    };
    let vol_expansion_ratio = trailing_expected_6h_pct
        .map(|base| expected_6h_range_pct / base)
        .filter(|r| r.is_finite() && *r > 0.0);

    let regime = VolatilityRegime::from_range_pct(expected_6h_range_pct);

    let mut drivers = Vec::new();
    if hv >= 0.014 {
        drivers.push(VolatilityDriver::BaselineVolElevated);
    } else if hv <= 0.005 {
        drivers.push(VolatilityDriver::BaselineVolQuiet);
    }
    if inputs
        .days_to_earnings
        .is_some_and(|d| (0..=14).contains(&d))
    {
        drivers.push(VolatilityDriver::PreEarningsCatalyst);
    }
    if inputs.has_catalyst_topic {
        drivers.push(VolatilityDriver::CatalystTopicActive);
    }
    if n_eff.is_some_and(|ne| ne >= 35.0) {
        drivers.push(VolatilityDriver::HighChatterDepth);
    }
    if news_sent.is_some_and(|ns| ns <= -0.25) {
        drivers.push(VolatilityDriver::NegativeNewsPressure);
    }
    if abs_div.is_some_and(|d| d >= 0.45) {
        drivers.push(VolatilityDriver::NewsSocialDivergence);
    }
    if abs_z.is_some_and(|az| az >= 1.5) {
        drivers.push(VolatilityDriver::SentimentShockExtreme);
    }

    Some(VolatilityForecast {
        expected_6h_range_pct,
        expected_6h_range_low_pct,
        expected_6h_range_high_pct,
        conformal_alpha: weights.conformal_alpha,
        expected_6h_move_dollars,
        trailing_expected_6h_pct,
        vol_expansion_ratio,
        regime,
        drivers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_inputs(hourly_volatility: f64) -> VolatilityForecastInputs {
        VolatilityForecastInputs {
            hourly_volatility: Some(hourly_volatility),
            days_to_earnings: None,
            has_catalyst_topic: false,
            price: Some(100.0),
            resistance: Some(105.0),
            hourly_atr: Some(2.0),
            effective_sample_size: 15.0,
            news_sentiment: Some(0.05),
            social_sentiment: Some(0.05),
            sentiment_z_score: Some(0.2),
            et_hour: Some(12),
            hourly_volatility_6h: Some(hourly_volatility),
            hourly_volatility_5d: Some(hourly_volatility),
        }
    }

    #[test]
    fn default_weights_are_valid_and_missing_vol_returns_none() {
        let w = VolatilityModelWeights::default();
        assert!(w.is_valid());
        let mut inp = base_inputs(0.01);
        inp.hourly_volatility = None;
        assert!(predict_6h_volatility(&inp, &w).is_none());
        inp.hourly_volatility = Some(0.0);
        assert!(predict_6h_volatility(&inp, &w).is_none());
        inp.hourly_volatility = Some(f64::NAN);
        assert!(predict_6h_volatility(&inp, &w).is_none());
    }

    #[test]
    fn forecast_increases_monotonically_with_baseline_vol_and_catalysts() {
        let w = VolatilityModelWeights::default();
        let quiet = predict_6h_volatility(&base_inputs(0.004), &w).unwrap();
        let normal = predict_6h_volatility(&base_inputs(0.010), &w).unwrap();
        let wild = predict_6h_volatility(&base_inputs(0.020), &w).unwrap();

        assert!(quiet.expected_6h_range_pct < normal.expected_6h_range_pct);
        assert!(normal.expected_6h_range_pct < wild.expected_6h_range_pct);
        assert_eq!(quiet.regime, VolatilityRegime::Low);
        assert!(matches!(
            wild.regime,
            VolatilityRegime::Elevated | VolatilityRegime::Extreme
        ));

        let mut catalyst = base_inputs(0.010);
        catalyst.days_to_earnings = Some(2);
        catalyst.has_catalyst_topic = true;
        catalyst.news_sentiment = Some(-0.6);
        let cat_fc = predict_6h_volatility(&catalyst, &w).unwrap();
        assert!(cat_fc.expected_6h_range_pct > normal.expected_6h_range_pct);
        assert!(cat_fc
            .drivers
            .contains(&VolatilityDriver::PreEarningsCatalyst));
        assert!(cat_fc
            .drivers
            .contains(&VolatilityDriver::CatalystTopicActive));
        assert!(cat_fc
            .drivers
            .contains(&VolatilityDriver::NegativeNewsPressure));
    }

    #[test]
    fn handles_non_finite_optional_inputs_gracefully() {
        let w = VolatilityModelWeights::default();
        let inp = VolatilityForecastInputs {
            hourly_volatility: Some(0.01),
            days_to_earnings: Some(-5),
            has_catalyst_topic: false,
            price: Some(f64::NAN),
            resistance: Some(f64::INFINITY),
            hourly_atr: Some(-1.0),
            effective_sample_size: f64::NAN,
            news_sentiment: Some(f64::INFINITY),
            social_sentiment: Some(f64::NEG_INFINITY),
            sentiment_z_score: Some(f64::NAN),
            et_hour: None,
            hourly_volatility_6h: None,
            hourly_volatility_5d: None,
        };
        let fc = predict_6h_volatility(&inp, &w).unwrap();
        assert!(fc.expected_6h_range_pct.is_finite());
        assert!(fc.expected_6h_range_pct >= 0.05 && fc.expected_6h_range_pct <= 40.0);
        assert!(fc.expected_6h_move_dollars.is_none());
    }

    #[test]
    fn calm_stock_scales_smoothly_without_false_expansion_ratio() {
        let w = VolatilityModelWeights::default();
        let mut inp = base_inputs(0.0027);
        inp.et_hour = None; // test session-average calm baseline without midday expansion
        let fc = predict_6h_volatility(&inp, &w).unwrap();
        assert_eq!(fc.regime, VolatilityRegime::Low);
        assert!(
            fc.expected_6h_range_pct < 2.0,
            "expected calm ticker range < 2.0%, got {}",
            fc.expected_6h_range_pct
        );
        let ratio = fc
            .vol_expansion_ratio
            .expect("expected like-for-like expansion ratio");
        assert!(
            ratio < 1.35,
            "expected calm ticker ratio < 1.35x, got {}",
            ratio
        );
    }

    #[test]
    fn implied_6h_range_and_pricing_edge_behave_as_expected() {
        let low = implied_6h_range_pct_from_iv(0.25).unwrap();
        let high = implied_6h_range_pct_from_iv(0.90).unwrap();
        assert!((low - 2.41).abs() < 0.05, "got {low}");
        assert!((high - 8.69).abs() < 0.08, "got {high}");
        assert!(implied_6h_range_pct_from_iv(0.0).is_none());
        assert!(implied_6h_range_pct_from_iv(-0.3).is_none());
        assert!(implied_6h_range_pct_from_iv(f64::NAN).is_none());
        assert!(implied_6h_range_pct_from_iv(12.0).is_none());

        let (r_cheap, e_cheap) = classify_vol_pricing_edge(3.0, 2.4).unwrap();
        assert_eq!(e_cheap, VolPricingEdge::CheapIv);
        assert!(r_cheap >= 1.15);

        let (_, e_fair) = classify_vol_pricing_edge(2.4, 2.4).unwrap();
        assert_eq!(e_fair, VolPricingEdge::FairIv);

        let (r_rich, e_rich) = classify_vol_pricing_edge(1.8, 2.4).unwrap();
        assert_eq!(e_rich, VolPricingEdge::RichIv);
        assert!(r_rich <= 0.85);

        assert!(classify_vol_pricing_edge(0.0, 2.4).is_none());
        assert!(classify_vol_pricing_edge(2.4, f64::INFINITY).is_none());
    }

    #[test]
    fn conformal_bounds_and_session_phase_behave_as_expected() {
        let w = VolatilityModelWeights::default();
        let midday = predict_6h_volatility(&base_inputs(0.010), &w).unwrap();
        let mut open_inp = base_inputs(0.010);
        open_inp.et_hour = Some(9);
        let open_fc = predict_6h_volatility(&open_inp, &w).unwrap();
        let mut close_inp = base_inputs(0.010);
        close_inp.et_hour = Some(16);
        let close_fc = predict_6h_volatility(&close_inp, &w).unwrap();

        assert!(midday.expected_6h_range_pct > open_fc.expected_6h_range_pct);
        assert!(midday.expected_6h_range_pct > close_fc.expected_6h_range_pct);
        assert!(midday.expected_6h_range_low_pct >= 0.05);
        assert!(midday.expected_6h_range_low_pct <= midday.expected_6h_range_pct);
        assert!(midday.expected_6h_range_pct <= midday.expected_6h_range_high_pct);
        assert!(midday.expected_6h_range_high_pct <= 40.0);

        let (_, cheap) = classify_vol_pricing_edge_conformal(
            midday.expected_6h_range_pct,
            midday.expected_6h_range_low_pct,
            midday.expected_6h_range_high_pct,
            midday.expected_6h_range_low_pct * 0.9,
        )
        .unwrap();
        assert_eq!(cheap, VolPricingEdge::CheapIv);

        let (_, fair) = classify_vol_pricing_edge_conformal(
            midday.expected_6h_range_pct,
            midday.expected_6h_range_low_pct,
            midday.expected_6h_range_high_pct,
            midday.expected_6h_range_pct,
        )
        .unwrap();
        assert_eq!(fair, VolPricingEdge::FairIv);

        let (_, rich) = classify_vol_pricing_edge_conformal(
            midday.expected_6h_range_pct,
            midday.expected_6h_range_low_pct,
            midday.expected_6h_range_high_pct,
            midday.expected_6h_range_high_pct * 1.1,
        )
        .unwrap();
        assert_eq!(rich, VolPricingEdge::RichIv);

        assert!(classify_vol_pricing_edge_conformal(3.0, 4.0, 5.0, 3.0).is_none());
        assert!(classify_vol_pricing_edge_conformal(3.0, 2.0, 5.0, f64::NAN).is_none());
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    #[allow(dead_code)]
    fn stub_exp_bounded_vol(x: f64) -> f64 {
        assert!(x.is_finite() && x >= VOL_LOG1P_MIN && x <= VOL_LOG1P_MAX);
        let y: f64 = kani::any();
        kani::assume(y.is_finite() && y >= 1.1 && y <= 37.0);
        y
    }

    #[allow(dead_code)]
    fn stub_sqrt_nonneg_vol(x: f64) -> f64 {
        assert!(x.is_finite() && x >= 0.0);
        let y: f64 = kani::any();
        kani::assume(y.is_finite() && y > 0.0 && y <= 10.0);
        y
    }

    #[allow(dead_code)]
    fn stub_ln_positive_vol(x: f64) -> f64 {
        assert!(x.is_finite() && x >= VOL_HV_MIN && x <= VOL_HV_MAX);
        let y: f64 = kani::any();
        kani::assume(y.is_finite() && y >= -10.0 && y <= 1.0);
        y
    }

    #[kani::proof]
    fn verify_earnings_proximity_score_bounds() {
        let days = if kani::any() { Some(kani::any()) } else { None };
        let s = earnings_proximity_score(days);
        assert!(s.is_finite());
        assert!(s >= 0.0 && s <= 1.0);
        if let Some(d) = days {
            if !(0..=30).contains(&d) {
                assert_eq!(s, 0.0);
            }
        } else {
            assert_eq!(s, 0.0);
        }
    }

    #[kani::proof]
    fn verify_volatility_regime_partition() {
        let r_f32: f32 = kani::any();
        let r = f64::from(r_f32);
        let regime = VolatilityRegime::from_range_pct(r);
        if r.is_finite() {
            if r < 2.5 {
                assert_eq!(regime, VolatilityRegime::Low);
            } else if r < 5.5 {
                assert_eq!(regime, VolatilityRegime::Normal);
            } else if r < 8.5 {
                assert_eq!(regime, VolatilityRegime::Elevated);
            } else {
                assert_eq!(regime, VolatilityRegime::Extreme);
            }
        }
    }

    #[kani::proof]
    #[kani::stub(exp_bounded_vol, stub_exp_bounded_vol)]
    #[kani::stub(sqrt_nonneg, stub_sqrt_nonneg_vol)]
    #[kani::stub(ln_positive_vol, stub_ln_positive_vol)]
    fn verify_predict_6h_volatility_bounds_and_finiteness() {
        let hv_f32: f32 = kani::any();
        let price_f32: f32 = kani::any();
        let ns_f32: f32 = kani::any();
        let ss_f32: f32 = kani::any();
        let z_f32: f32 = kani::any();

        let inputs = VolatilityForecastInputs {
            hourly_volatility: Some(f64::from(hv_f32)),
            days_to_earnings: if kani::any() { Some(kani::any()) } else { None },
            has_catalyst_topic: kani::any(),
            price: if kani::any() {
                Some(f64::from(price_f32))
            } else {
                None
            },
            resistance: None,
            hourly_atr: None,
            effective_sample_size: 10.0,
            news_sentiment: if kani::any() {
                Some(f64::from(ns_f32))
            } else {
                None
            },
            social_sentiment: if kani::any() {
                Some(f64::from(ss_f32))
            } else {
                None
            },
            sentiment_z_score: if kani::any() {
                Some(f64::from(z_f32))
            } else {
                None
            },
            et_hour: if kani::any() { Some(kani::any()) } else { None },
            hourly_volatility_6h: if kani::any() {
                Some(f64::from(hv_f32))
            } else {
                None
            },
            hourly_volatility_5d: if kani::any() {
                Some(f64::from(hv_f32))
            } else {
                None
            },
        };

        let w = VolatilityModelWeights::default();
        if let Some(fc) = predict_6h_volatility(&inputs, &w) {
            assert!(fc.expected_6h_range_pct.is_finite());
            assert!(fc.expected_6h_range_low_pct.is_finite());
            assert!(fc.expected_6h_range_high_pct.is_finite());
            assert!(fc.expected_6h_range_low_pct >= 0.05);
            assert!(fc.expected_6h_range_low_pct <= fc.expected_6h_range_pct);
            assert!(fc.expected_6h_range_pct <= fc.expected_6h_range_high_pct);
            assert!(fc.expected_6h_range_high_pct <= 40.0);
            if let Some(d) = fc.expected_6h_move_dollars {
                assert!(d.is_finite() && d >= 0.0);
            }
            if let Some(r) = fc.vol_expansion_ratio {
                assert!(r.is_finite() && r > 0.0);
            }
        }
    }

    #[kani::proof]
    #[kani::stub(sqrt_nonneg, stub_sqrt_nonneg_vol)]
    fn verify_implied_6h_range_and_pricing_edge() {
        let iv_f32: f32 = kani::any();
        let pred_f32: f32 = kani::any();
        let lo_f32: f32 = kani::any();
        let hi_f32: f32 = kani::any();
        let iv = f64::from(iv_f32);
        let pred = f64::from(pred_f32);
        let lo = f64::from(lo_f32);
        let hi = f64::from(hi_f32);
        if let Some(implied) = implied_6h_range_pct_from_iv(iv) {
            assert!(implied.is_finite() && implied > 0.0);
            if let Some((ratio, edge)) = classify_vol_pricing_edge(pred, implied) {
                assert!(ratio.is_finite() && ratio > 0.0);
                if ratio >= 1.15 {
                    assert_eq!(edge, VolPricingEdge::CheapIv);
                } else if ratio <= 0.85 {
                    assert_eq!(edge, VolPricingEdge::RichIv);
                } else {
                    assert_eq!(edge, VolPricingEdge::FairIv);
                }
            }
            if let Some((ratio, edge)) = classify_vol_pricing_edge_conformal(pred, lo, hi, implied)
            {
                assert!(ratio.is_finite() && ratio > 0.0);
                if implied < lo {
                    assert_eq!(edge, VolPricingEdge::CheapIv);
                } else if implied > hi {
                    assert_eq!(edge, VolPricingEdge::RichIv);
                } else {
                    assert_eq!(edge, VolPricingEdge::FairIv);
                }
            }
        }
    }
}
