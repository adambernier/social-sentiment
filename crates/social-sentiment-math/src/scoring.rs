//! Opportunity scoring, options strategy classification, and forward signal evaluation.

use crate::market::SectorRelativeScore;
use crate::timeseries::sqrt_nonneg;
use crate::volatility::{VolPricingEdge, VolatilityRegime};

/// Support proximity band around the support price (`±2.5%`).
pub const SUPPORT_NEAR_BAND: f64 = 0.025;

/// Upper approach band above support (`(2.5%, 5.0%]`).
pub const SUPPORT_APPROACH_MAX: f64 = 0.05;

/// Resistance proximity band (`±2.5%` around resistance) that penalizes buy setups.
pub const RESISTANCE_NEAR_BAND: f64 = 0.025;

/// ATR multiplier for volatility-scaled support/resistance proximity bands (`±1.0 ATR`).
pub const SR_ATR_NEAR_MULT: f64 = 1.0;

/// Minimum ATR-scaled S/R band width as a fraction of the level (`0.5%`).
pub const SR_ATR_MIN_BAND_PCT: f64 = 0.005;

/// Maximum ATR-scaled S/R band width as a fraction of the level (`5.0%`).
pub const SR_ATR_MAX_BAND_PCT: f64 = 0.05;

/// Minimum hourly posts required before sentiment crossover/divergence rules can fire.
pub const MIN_SENTIMENT_POSTS: u64 = 5;

/// Minimum Kish effective sample size (`(sum w)^2 / sum(w^2)`) required for sentiment rules.
pub const MIN_EFFECTIVE_SAMPLE_SIZE: f64 = 3.0;

/// Minimum spread (`sentiment - sentiment_sma`) required to trigger a sentiment crossover.
pub const MIN_CROSSOVER_SPREAD: f64 = 0.05;

/// Forward return threshold (`+0.2%`) required by the legacy fixed-threshold evaluator.
pub const SIGNAL_GOOD_RETURN_MULTIPLIER: f64 = 1.002;

/// Minimum volatility-scaled triple-barrier move (`0.4%`) so flat regimes don't trigger on noise.
pub const TRIPLE_BARRIER_MIN_MOVE: f64 = 0.004;

/// Maximum triple-barrier move cap (`50%`) to stay bounded under extreme outliers.
pub const TRIPLE_BARRIER_MAX_MOVE: f64 = 0.50;

/// Default upper-barrier volatility multiplier (`1.0 * sigma_horizon`).
pub const TRIPLE_BARRIER_UP_MULT: f64 = 1.0;

/// Default lower-barrier volatility multiplier (`1.0 * sigma_horizon`).
pub const TRIPLE_BARRIER_DOWN_MULT: f64 = 1.0;

/// Default triple-barrier horizon in regular-session hours (`6` trading hours ~ 1 session).
pub const TRIPLE_BARRIER_HORIZON_OPEN_BARS: usize = 6;

/// Default minimum spacing in regular-session hours between emitted buy arrows.
pub const SIGNAL_COOLDOWN_OPEN_BARS: usize = 4;

/// Minimum magnitude required on both news & social sentiment for cross-channel consensus.
pub const V3_CONSENSUS_MIN_SENTIMENT: f64 = 0.05;

/// V3 threshold below which negative news penalizes a bullish setup (`news_sentiment < -0.10`).
pub const V3_NEGATIVE_NEWS_THRESHOLD: f64 = -0.10;

/// V3 strong ticker-relative 28d sentiment shock threshold (`z >= 1.0`).
pub const V3_STRONG_SENTIMENT_Z: f64 = 1.0;

/// V3 moderate ticker-relative 28d sentiment shock threshold (`z >= 0.5`).
pub const V3_MODERATE_SENTIMENT_Z: f64 = 0.5;

/// V3 hour-of-day relative volume absorption threshold (`RVOL >= 1.2`).
pub const V3_RVOL_ABSORPTION_THRESHOLD: f64 = 1.2;

/// V3 low-volatility chop regime threshold (`VIX < 18.0`).
pub const V3_LOW_VIX_THRESHOLD: f64 = 18.0;

/// V3 opening-hour whipsaw cutoff in US/Eastern (`et_hour < 11`, i.e. 09:00–10:59 ET).
pub const V3_OPENING_WHIPSAW_END_ET_HOUR: u32 = 11;

/// V3 pre-earnings binary-event guard window in calendar days (`0 <= days_to_earnings <= 3`).
pub const V3_PRE_EARNINGS_GUARD_DAYS: i32 = 3;

/// V3 minimum trailing 28d positive lead correlation (`lag in +1..=+4h`) below which
/// sentiment-driven buy setups incur a `-25` pt penalty (`Option B+`).
pub const V3_MIN_LEAD_CORRELATION: f64 = 0.10;

/// V3 crowded bullish euphoria cutoff (`sentiment_sma > 0.15` incurs `-15` pt penalty).
pub const V3_CROWDED_SENTIMENT_SMA_THRESHOLD: f64 = 0.15;

/// Discrete opportunity classification tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpportunityClass {
    StrongBuy,
    Accumulate,
    HoldNeutral,
    NoSetup,
    CautionOverbought,
}

impl OpportunityClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StrongBuy => "STRONG BUY",
            Self::Accumulate => "ACCUMULATE",
            Self::HoldNeutral => "HOLD / NEUTRAL",
            Self::NoSetup => "NO SETUP / WAIT",
            Self::CautionOverbought => "CAUTION / OVERBOUGHT",
        }
    }

    pub const fn color(self) -> &'static str {
        match self {
            Self::StrongBuy => "emerald",
            Self::Accumulate => "teal",
            Self::HoldNeutral | Self::NoSetup => "slate",
            Self::CautionOverbought => "rose",
        }
    }

    /// Single source of truth for whether an opportunity class triggers a buy signal.
    pub const fn is_buy_signal(self) -> bool {
        matches!(self, Self::StrongBuy | Self::Accumulate)
    }
}

/// Discrete options/equity strategy recommendation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpportunityStrategy {
    LongCallOption,
    LongSharesOrBullCallSpread,
    SellPutCreditSpreads,
    HoldOrSellCoveredCalls,
    StandAside,
    ProtectLongsOrBuyPuts,
    SellCallCreditSpreads,
}

impl OpportunityStrategy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LongCallOption => "Long Call Option (Buy Call)",
            Self::LongSharesOrBullCallSpread => "Long Shares / Bull Call Spread",
            Self::SellPutCreditSpreads => "Sell Put Credit Spreads",
            Self::HoldOrSellCoveredCalls => "Hold / Sell Covered Calls",
            Self::StandAside => "Stand Aside / Wait for Setup",
            Self::ProtectLongsOrBuyPuts => "Protect Longs / Buy Puts",
            Self::SellCallCreditSpreads => "Sell Call Credit Spreads",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::LongCallOption => {
                "Low volatility regime. Buy outright call options to leverage cheap premium."
            }
            Self::LongSharesOrBullCallSpread => {
                "Moderate volatility. Buy shares directly or use bull call debit spreads."
            }
            Self::SellPutCreditSpreads => {
                "High volatility regime. Sell put credit spreads to harvest rich premium."
            }
            Self::HoldOrSellCoveredCalls => {
                "Neutral market stance. Capitalize on range-bound behavior using covered call writing."
            }
            Self::StandAside => {
                "Insufficient bullish conviction or non-leading sentiment regime. Wait for price support and sentiment confirmation."
            }
            Self::ProtectLongsOrBuyPuts => {
                "Price testing resistance without bullish edge. Trim longs or buy puts to hedge downside risk."
            }
            Self::SellCallCreditSpreads => {
                "High volatility at resistance without bullish edge. Defined-risk call credit spreads harvest elevated premium."
            }
        }
    }

    pub const fn is_bullish(self) -> bool {
        matches!(
            self,
            Self::LongCallOption | Self::LongSharesOrBullCallSpread | Self::SellPutCreditSpreads
        )
    }

    pub const fn is_bearish(self) -> bool {
        matches!(
            self,
            Self::ProtectLongsOrBuyPuts | Self::SellCallCreditSpreads
        )
    }
}

/// Typed checklist factor with an exact point weight (`0..=10` scale before ×10 percentage scaling).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChecklistItem {
    PriceNearSupport,
    PriceApproachingSupport,
    PriceNearResistance,
    BullishSentimentCrossoverPositiveSma,
    BullishSentimentCrossoverNegativeSma,
    BullishSentimentDivergence,
    UndervaluedRelativeToSector,
    FairlyValuedRelativeToSector,
    NewsSocialConsensus,
    NegativeNewsContradiction,
    StrongSentimentShock,
    ModerateSentimentShock,
    VolumeAbsorption,
    LowVixRegimePenalty,
    OpeningWhipsawPenalty,
    PreEarningsWindowPenalty,
    NonLeadingSentimentPenalty,
    CrowdedSentimentPenalty,
}

impl ChecklistItem {
    /// Legacy `v1` / `v2` point weight (`×10` gives percentage points).
    pub const fn points(self) -> f64 {
        match self {
            Self::PriceNearSupport | Self::BullishSentimentCrossoverPositiveSma => 3.0,
            Self::PriceApproachingSupport | Self::BullishSentimentCrossoverNegativeSma => 1.5,
            Self::BullishSentimentDivergence | Self::UndervaluedRelativeToSector => 2.0,
            Self::FairlyValuedRelativeToSector => 1.0,
            Self::PriceNearResistance => -2.0,
            Self::NewsSocialConsensus | Self::StrongSentimentShock => 2.0,
            Self::ModerateSentimentShock => 1.0,
            Self::VolumeAbsorption => 1.5,
            Self::NegativeNewsContradiction | Self::CrowdedSentimentPenalty => -1.5,
            Self::LowVixRegimePenalty | Self::OpeningWhipsawPenalty => -1.0,
            Self::PreEarningsWindowPenalty => -2.0,
            Self::NonLeadingSentimentPenalty => -2.5,
        }
    }

    /// Empirically calibrated `v3` weight in exact integer percentage points (`-25..=25`).
    pub const fn points_v3_pct(self) -> i32 {
        match self {
            Self::PriceNearSupport | Self::BullishSentimentCrossoverPositiveSma => 25,
            Self::PriceApproachingSupport | Self::VolumeAbsorption => 15,
            Self::PriceNearResistance
            | Self::NegativeNewsContradiction
            | Self::CrowdedSentimentPenalty => -15,
            Self::NewsSocialConsensus | Self::StrongSentimentShock => 20,
            Self::BullishSentimentCrossoverNegativeSma
            | Self::UndervaluedRelativeToSector
            | Self::ModerateSentimentShock => 10,
            Self::FairlyValuedRelativeToSector => 5,
            Self::LowVixRegimePenalty | Self::OpeningWhipsawPenalty => -10,
            Self::PreEarningsWindowPenalty => -20,
            Self::NonLeadingSentimentPenalty => -25,
            // Retired in v3 after 90-day walk-forward ablation
            Self::BullishSentimentDivergence => 0,
        }
    }

    /// Empirically calibrated `v3` point weight (`×10` gives percentage points).
    pub const fn points_v3(self) -> f64 {
        (self.points_v3_pct() as f64) / 10.0
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PriceNearSupport => "Price near support level",
            Self::PriceApproachingSupport => "Price approaching support level",
            Self::PriceNearResistance => "Price near resistance level (penalty)",
            Self::BullishSentimentCrossoverPositiveSma => {
                "Bullish sentiment crossover (above positive SMA)"
            }
            Self::BullishSentimentCrossoverNegativeSma => {
                "Bullish sentiment crossover (above negative SMA)"
            }
            Self::BullishSentimentDivergence => {
                "Bullish sentiment divergence (price down, sentiment rising)"
            }
            Self::UndervaluedRelativeToSector => "Undervalued relative to sector benchmarks",
            Self::FairlyValuedRelativeToSector => "Fairly valued relative to sector benchmarks",
            Self::NewsSocialConsensus => "News & social cross-channel bullish consensus",
            Self::NegativeNewsContradiction => {
                "Negative news contradicting social chatter (penalty)"
            }
            Self::StrongSentimentShock => "Strong 28d ticker-relative sentiment shock (z >= 1.0)",
            Self::ModerateSentimentShock => {
                "Moderate 28d ticker-relative sentiment shock (z >= 0.5)"
            }
            Self::VolumeAbsorption => "Above-average hour-of-day volume absorption (RVOL >= 1.2)",
            Self::LowVixRegimePenalty => "Low-volatility chop regime (VIX < 18 penalty)",
            Self::OpeningWhipsawPenalty => "Opening-session whipsaw window (09-10 ET penalty)",
            Self::PreEarningsWindowPenalty => "Pre-earnings binary event window (<=3d penalty)",
            Self::NonLeadingSentimentPenalty => {
                "Sentiment not leading price (28d lead r < 0.10 penalty)"
            }
            Self::CrowdedSentimentPenalty => {
                "Crowded bullish euphoria (sentiment SMA > 0.15 penalty)"
            }
        }
    }
}

/// Ex-post outcome label for a historical buy signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalQuality {
    Pending,
    Good,
    Bad,
}

impl SignalQuality {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Good => "good",
            Self::Bad => "bad",
        }
    }
}

/// Pure scoring result mapped to `OpportunityResponse` by the API service.
#[derive(Debug, Clone, PartialEq)]
pub struct OpportunityResult {
    pub score: f64,
    pub class: OpportunityClass,
    pub strategy_kind: OpportunityStrategy,
    pub classification: &'static str,
    pub color: &'static str,
    pub strategy: &'static str,
    pub description: &'static str,
    pub items: Vec<ChecklistItem>,
}

impl OpportunityResult {
    /// Human-readable checklist explanations matching `self.items` 1-to-1.
    pub fn checklist_strings(&self) -> Vec<String> {
        self.items
            .iter()
            .map(|item| item.as_str().to_string())
            .collect()
    }
}

/// Pure Rule 1 classifier from signed distance `delta = p - support` and
/// `near_limit = support * SUPPORT_NEAR_BAND` (with `approach_limit = 2.0 * near_limit`).
#[inline]
pub fn classify_support_delta(delta: f64, near_limit: f64) -> Option<ChecklistItem> {
    let approach_limit = near_limit * 2.0;
    if !delta.is_finite()
        || !near_limit.is_finite()
        || near_limit < 0.0
        || !approach_limit.is_finite()
    {
        return None;
    }
    if delta >= -near_limit && delta <= near_limit {
        Some(ChecklistItem::PriceNearSupport)
    } else if delta > near_limit && delta <= approach_limit {
        Some(ChecklistItem::PriceApproachingSupport)
    } else {
        None
    }
}

/// Pure Rule 1 classifier for price proximity to support given a precomputed
/// `near_limit = support * SUPPORT_NEAR_BAND`.
#[inline]
pub fn classify_support_band(p: f64, support: f64, near_limit: f64) -> Option<ChecklistItem> {
    if !p.is_finite() || !support.is_finite() || support <= 0.0 || p <= 0.0 {
        return None;
    }
    classify_support_delta(p - support, near_limit)
}

/// Score a stock opportunity from price/support, sentiment momentum, divergence,
/// and sector-relative valuation.
///
/// - **Rule 1 (Bounded Support Band)**: Uses `rel = (price - support) / support`.
///   Prices within `[-2.5%, +2.5%]` of support receive `+3.0` (`PriceNearSupport`);
///   prices in `(2.5%, 5.0%]` above support receive `+1.5` (`PriceApproachingSupport`);
///   breakdowns strictly below `-2.5%` receive `+0.0` so falling knives do not
///   trigger a bullish support signal.
/// - **Rule 4 (Valuation)**: Accepts [`SectorRelativeScore`], enforcing at compile
///   time that `> 0.0` means undervalued relative to sector benchmarks.
#[allow(clippy::too_many_arguments)]
pub fn compute_opportunity(
    price: Option<f64>,
    support: f64,
    _resistance: f64,
    sentiment: f64,
    sentiment_sma: f64,
    vix_price: Option<f64>,
    pe_relative: Option<SectorRelativeScore>,
    prev_prices: &[f64],
    prev_sentiments: &[f64],
) -> OpportunityResult {
    let mut score: f64 = 0.0;
    let mut items = Vec::with_capacity(4);

    // 1. Price near support (bounded band [-2.5%, +2.5%], approach (2.5%, +5.0%])
    if let Some(p) = price {
        let near_limit = support * SUPPORT_NEAR_BAND;
        if let Some(item) = classify_support_band(p, support, near_limit) {
            score += item.points();
            items.push(item);
        }
    }

    // 2. Sentiment momentum (crossover)
    if sentiment.is_finite() && sentiment_sma.is_finite() && sentiment > sentiment_sma {
        let item = if sentiment_sma > 0.0 {
            ChecklistItem::BullishSentimentCrossoverPositiveSma
        } else {
            ChecklistItem::BullishSentimentCrossoverNegativeSma
        };
        score += item.points();
        items.push(item);
    }

    // 3. Sentiment-price divergence (price down, sentiment up in recent trailing window)
    if prev_prices.len() >= 3 && prev_sentiments.len() >= 3 {
        let first_p = prev_prices[0];
        let last_p = prev_prices[prev_prices.len() - 1];
        let first_s = prev_sentiments[0];
        let last_s = prev_sentiments[prev_sentiments.len() - 1];
        if first_p.is_finite() && last_p.is_finite() && first_s.is_finite() && last_s.is_finite() {
            let price_trend = last_p - first_p;
            let sentiment_trend = last_s - first_s;
            if price_trend < 0.0 && sentiment_trend > 0.1 {
                let item = ChecklistItem::BullishSentimentDivergence;
                score += item.points();
                items.push(item);
            }
        }
    }

    // 4. Valuation vs sector benchmark (positive SectorRelativeScore == undervalued)
    if let Some(pe_rel) = pe_relative {
        let v = pe_rel.value();
        if v.is_finite() {
            if v > 0.0 {
                let item = ChecklistItem::UndervaluedRelativeToSector;
                score += item.points();
                items.push(item);
            } else if v == 0.0 {
                let item = ChecklistItem::FairlyValuedRelativeToSector;
                score += item.points();
                items.push(item);
            }
        }
    }

    let opportunity_pct = (score * 10.0).clamp(0.0, 100.0);

    // Classification
    let class = if opportunity_pct >= 75.0 {
        OpportunityClass::StrongBuy
    } else if opportunity_pct >= 50.0 {
        OpportunityClass::Accumulate
    } else if opportunity_pct >= 30.0 {
        OpportunityClass::HoldNeutral
    } else {
        OpportunityClass::CautionOverbought
    };

    // Strategy Recommendation
    let vix = vix_price.filter(|v| v.is_finite()).unwrap_or(15.0);
    let strategy_kind = match class {
        OpportunityClass::StrongBuy | OpportunityClass::Accumulate => {
            if vix < 15.0 {
                OpportunityStrategy::LongCallOption
            } else if vix <= 22.0 {
                OpportunityStrategy::LongSharesOrBullCallSpread
            } else {
                OpportunityStrategy::SellPutCreditSpreads
            }
        }
        OpportunityClass::HoldNeutral => OpportunityStrategy::HoldOrSellCoveredCalls,
        OpportunityClass::NoSetup => OpportunityStrategy::StandAside,
        OpportunityClass::CautionOverbought => {
            if vix > 22.0 {
                OpportunityStrategy::SellCallCreditSpreads
            } else {
                OpportunityStrategy::ProtectLongsOrBuyPuts
            }
        }
    };

    OpportunityResult {
        score: opportunity_pct,
        class,
        strategy_kind,
        classification: class.as_str(),
        color: class.color(),
        strategy: strategy_kind.as_str(),
        description: strategy_kind.description(),
        items,
    }
}

/// Inputs for the CI/sample-size gated, resistance-aware opportunity scorer.
#[derive(Debug, Clone, Copy)]
pub struct OpportunityInputs<'a> {
    pub price: Option<f64>,
    pub support: Option<f64>,
    pub resistance: Option<f64>,
    pub sentiment: f64,
    pub sentiment_sma: f64,
    pub sample_count: u64,
    pub effective_sample_size: f64,
    pub sample_variance: Option<f64>,
    pub vix_price: Option<f64>,
    pub pe_relative: Option<SectorRelativeScore>,
    pub prev_prices: &'a [f64],
    pub prev_sentiments: &'a [f64],
}

/// Compute the standard error `sqrt(V_n / n)` for a bounded sentiment bucket,
/// returning `0.0` if inputs are missing or invalid.
#[inline]
pub fn sentiment_standard_error(sample_count: u64, sample_variance: Option<f64>) -> f64 {
    if sample_count == 0 {
        return 0.0;
    }
    let Some(var) = sample_variance.filter(|v| v.is_finite() && *v >= 0.0) else {
        return 0.0;
    };
    let ratio = var / (sample_count as f64);
    if !ratio.is_finite() || ratio < 0.0 {
        return 0.0;
    }
    let se = sqrt_nonneg(ratio);
    if se.is_finite() && se >= 0.0 {
        se
    } else {
        0.0
    }
}

/// Compute a bounded half-width around a support or resistance level using hourly ATR
/// when available (`clamped to [0.5%, 5.0%]` of `level`), falling back to `level * fallback_pct`
/// when `atr` is missing or invalid.
#[inline]
pub fn sr_band_width(level: f64, atr: Option<f64>, fallback_pct: f64) -> Option<f64> {
    if !level.is_finite() || level <= 0.0 || !fallback_pct.is_finite() || fallback_pct < 0.0 {
        return None;
    }
    let width = match atr.filter(|a| a.is_finite() && *a >= 0.0) {
        Some(a) => {
            let min_w = level * SR_ATR_MIN_BAND_PCT;
            let max_w = level * SR_ATR_MAX_BAND_PCT;
            let scaled = a * SR_ATR_NEAR_MULT;
            if !min_w.is_finite() || !max_w.is_finite() || !scaled.is_finite() || min_w > max_w {
                return None;
            }
            scaled.max(min_w).min(max_w)
        }
        None => level * fallback_pct,
    };
    (width.is_finite() && width >= 0.0).then_some(width)
}

/// Pure bounded resistance-band classifier: returns `Some(PriceNearResistance)` when
/// `price` is within `[-near_limit, +near_limit]` of `resistance` (and `resistance` exceeds
/// `support` by more than `near_limit` when support is present so tight flat bands do not
/// double-penalize support setups). Clean breakouts strictly above `resistance + near_limit`
/// return `None`.
#[inline]
pub fn classify_resistance_band(
    p: f64,
    support: Option<f64>,
    resistance: Option<f64>,
    near_limit: f64,
) -> Option<ChecklistItem> {
    let res = resistance.filter(|r| r.is_finite() && *r > 0.0)?;
    if !p.is_finite() || p <= 0.0 || !near_limit.is_finite() || near_limit < 0.0 {
        return None;
    }
    if let Some(sup) = support.filter(|s| s.is_finite() && *s > 0.0) {
        let sep = res - sup;
        if !sep.is_finite() || sep <= near_limit {
            return None;
        }
    }
    let delta = p - res;
    if delta.is_finite() && delta >= -near_limit && delta <= near_limit {
        Some(ChecklistItem::PriceNearResistance)
    } else {
        None
    }
}

/// Pure resistance-penalty classifier: returns `Some(PriceNearResistance)` when
/// `price` is within the bounded `[resistance - 2.5%, resistance + 2.5%]` zone
/// (and `resistance` strictly exceeds `support` by more than `2.5%` when support is
/// present so tight flat bands do not double-penalize support setups). Clean breakouts
/// strictly above `resistance * (1 + 2.5%)` are not penalized.
#[inline]
pub fn classify_resistance_penalty(
    p: f64,
    support: Option<f64>,
    resistance: Option<f64>,
) -> Option<ChecklistItem> {
    let res = resistance.filter(|r| r.is_finite() && *r > 0.0)?;
    let near_limit = res * RESISTANCE_NEAR_BAND;
    classify_resistance_band(p, support, Some(res), near_limit)
}

/// CI/sample-size gated and resistance-aware opportunity scorer (`v2`).
///
/// Compared to legacy [`compute_opportunity`]:
/// - Requires `sample_count >= MIN_SENTIMENT_POSTS` and
///   `effective_sample_size >= MIN_EFFECTIVE_SAMPLE_SIZE` before Rules 2 & 3 can fire,
///   eliminating 0-post and single-post false triggers.
/// - Requires `sentiment - sentiment_sma > max(MIN_CROSSOVER_SPREAD, SE)` for Rule 2
///   and `sentiment_trend > max(0.1, 1.5 * SE)` for Rule 3.
/// - Applies `PriceNearResistance` (`-2.0` pts) when price is at or within `2.5%`
///   of trailing resistance.
pub fn compute_opportunity_v2(inputs: &OpportunityInputs<'_>) -> OpportunityResult {
    let mut score: f64 = 0.0;
    let mut items = Vec::with_capacity(5);

    // 1. Price near trailing regular-session support (bounded [-2.5%, +2.5%] / (2.5%, +5.0%])
    if let (Some(p), Some(sup)) = (inputs.price, inputs.support) {
        let near_limit = sup * SUPPORT_NEAR_BAND;
        if let Some(item) = classify_support_band(p, sup, near_limit) {
            score += item.points();
            items.push(item);
        }
    }

    // 1b. Resistance proximity penalty (-2.0 pts when buying right into resistance)
    if let Some(p) = inputs.price {
        if let Some(item) = classify_resistance_penalty(p, inputs.support, inputs.resistance) {
            score += item.points();
            items.push(item);
        }
    }

    let sentiment_sample_ok = inputs.sample_count >= MIN_SENTIMENT_POSTS
        && inputs.effective_sample_size.is_finite()
        && inputs.effective_sample_size >= MIN_EFFECTIVE_SAMPLE_SIZE;
    let se = sentiment_standard_error(inputs.sample_count, inputs.sample_variance);

    // 2. Variance-aware sentiment crossover
    if sentiment_sample_ok && inputs.sentiment.is_finite() && inputs.sentiment_sma.is_finite() {
        let margin = MIN_CROSSOVER_SPREAD.max(se);
        let spread = inputs.sentiment - inputs.sentiment_sma;
        if spread.is_finite() && spread > margin {
            let item = if inputs.sentiment_sma > 0.0 {
                ChecklistItem::BullishSentimentCrossoverPositiveSma
            } else {
                ChecklistItem::BullishSentimentCrossoverNegativeSma
            };
            score += item.points();
            items.push(item);
        }
    }

    // 3. Variance-aware sentiment-price divergence
    if sentiment_sample_ok && inputs.prev_prices.len() >= 3 && inputs.prev_sentiments.len() >= 3 {
        let first_p = inputs.prev_prices[0];
        let last_p = inputs.prev_prices[inputs.prev_prices.len() - 1];
        let first_s = inputs.prev_sentiments[0];
        let last_s = inputs.prev_sentiments[inputs.prev_sentiments.len() - 1];
        if first_p.is_finite() && last_p.is_finite() && first_s.is_finite() && last_s.is_finite() {
            let price_trend = last_p - first_p;
            let sentiment_trend = last_s - first_s;
            let div_margin = 0.1_f64.max(1.5 * se);
            if price_trend < 0.0 && sentiment_trend > div_margin {
                let item = ChecklistItem::BullishSentimentDivergence;
                score += item.points();
                items.push(item);
            }
        }
    }

    // 4. Point-in-time sector-relative valuation
    if let Some(pe_rel) = inputs.pe_relative {
        let v = pe_rel.value();
        if v.is_finite() {
            if v > 0.0 {
                let item = ChecklistItem::UndervaluedRelativeToSector;
                score += item.points();
                items.push(item);
            } else if v == 0.0 {
                let item = ChecklistItem::FairlyValuedRelativeToSector;
                score += item.points();
                items.push(item);
            }
        }
    }

    let opportunity_pct = (score * 10.0).clamp(0.0, 100.0);

    let class = if opportunity_pct >= 75.0 {
        OpportunityClass::StrongBuy
    } else if opportunity_pct >= 50.0 {
        OpportunityClass::Accumulate
    } else if opportunity_pct >= 30.0 {
        OpportunityClass::HoldNeutral
    } else {
        OpportunityClass::CautionOverbought
    };

    let vix = inputs.vix_price.filter(|v| v.is_finite()).unwrap_or(15.0);
    let strategy_kind = match class {
        OpportunityClass::StrongBuy | OpportunityClass::Accumulate => {
            if vix < 15.0 {
                OpportunityStrategy::LongCallOption
            } else if vix <= 22.0 {
                OpportunityStrategy::LongSharesOrBullCallSpread
            } else {
                OpportunityStrategy::SellPutCreditSpreads
            }
        }
        OpportunityClass::HoldNeutral => OpportunityStrategy::HoldOrSellCoveredCalls,
        OpportunityClass::NoSetup => OpportunityStrategy::StandAside,
        OpportunityClass::CautionOverbought => {
            if vix > 22.0 {
                OpportunityStrategy::SellCallCreditSpreads
            } else {
                OpportunityStrategy::ProtectLongsOrBuyPuts
            }
        }
    };

    OpportunityResult {
        score: opportunity_pct,
        class,
        strategy_kind,
        classification: class.as_str(),
        color: class.color(),
        strategy: strategy_kind.as_str(),
        description: strategy_kind.description(),
        items,
    }
}

/// Inputs for the walk-forward validated `v3` multi-factor opportunity scorer.
#[derive(Debug, Clone, Copy)]
pub struct OpportunityV3Inputs {
    pub price: Option<f64>,
    pub support: Option<f64>,
    pub resistance: Option<f64>,
    /// Strictly trailing hourly Average True Range (ATR) for volatility-scaled S/R bands;
    /// `None` falls back to fixed `±2.5%` percentage bands.
    pub atr: Option<f64>,
    pub sentiment: f64,
    pub sentiment_sma: f64,
    pub sample_count: u64,
    pub effective_sample_size: f64,
    pub sample_variance: Option<f64>,
    pub news_sentiment: Option<f64>,
    pub social_sentiment: Option<f64>,
    pub sentiment_z_score: Option<f64>,
    pub rvol: Option<f64>,
    pub vix_price: Option<f64>,
    pub pe_relative: Option<SectorRelativeScore>,
    /// US/Eastern hour (`0..=23`) for opening-session whipsaw penalty; `None` skips session penalty.
    pub et_hour: Option<u32>,
    /// Calendar days until the next scheduled earnings report (`0..=3` triggers pre-earnings penalty).
    pub days_to_earnings: Option<i32>,
    /// Strictly causal trailing 28d max positive lead correlation (`lag in +1..=+4h`); `< 0.10` incurs `-25` penalty.
    pub trailing_lead_r: Option<f64>,
}

/// Walk-forward validated `v3` multi-factor opportunity scorer.
///
/// Compared to [`compute_opportunity_v2`]:
/// - Retires the 3-bar falling-knife divergence rule.
/// - Adds cross-channel News + Social consensus (`+20` / `-15` contradiction penalty).
/// - Adds 28-day ticker-relative sentiment z-score shocks (`+20` / `+10`).
/// - Adds hour-of-day relative volume absorption (`RVOL >= 1.2` -> `+15`).
/// - Applies soft regime penalties (`-10` for `VIX < 18`, `-10` for `09-10 ET`) rather than
///   hard bans so high-conviction multi-factor setups still fire in calm regimes.
pub fn compute_opportunity_v3(inputs: &OpportunityV3Inputs) -> OpportunityResult {
    let mut score_pct: i32 = 0;
    let mut items = Vec::with_capacity(12);
    let mut near_resistance = false;

    // 1. Price support & resistance structure (ATR-scaled bands with fixed % fallback)
    if let (Some(p), Some(sup)) = (inputs.price, inputs.support) {
        if let Some(near_limit) = sr_band_width(sup, inputs.atr, SUPPORT_NEAR_BAND) {
            if let Some(item) = classify_support_band(p, sup, near_limit) {
                score_pct += item.points_v3_pct();
                items.push(item);
            }
        }
    }
    if let (Some(p), Some(res)) = (inputs.price, inputs.resistance) {
        if let Some(near_limit) = sr_band_width(res, inputs.atr, RESISTANCE_NEAR_BAND) {
            if let Some(item) = classify_resistance_band(p, inputs.support, Some(res), near_limit) {
                score_pct += item.points_v3_pct();
                items.push(item);
                near_resistance = true;
            }
        }
    }

    // 2. CI / sample-size gated sentiment crossover
    let sentiment_sample_ok = inputs.sample_count >= MIN_SENTIMENT_POSTS
        && inputs.effective_sample_size.is_finite()
        && inputs.effective_sample_size >= MIN_EFFECTIVE_SAMPLE_SIZE;
    let se = sentiment_standard_error(inputs.sample_count, inputs.sample_variance);

    if sentiment_sample_ok && inputs.sentiment.is_finite() && inputs.sentiment_sma.is_finite() {
        let margin = MIN_CROSSOVER_SPREAD.max(se);
        let spread = inputs.sentiment - inputs.sentiment_sma;
        if spread.is_finite() && spread > margin {
            let item = if inputs.sentiment_sma > 0.0 {
                ChecklistItem::BullishSentimentCrossoverPositiveSma
            } else {
                ChecklistItem::BullishSentimentCrossoverNegativeSma
            };
            score_pct += item.points_v3_pct();
            items.push(item);
        }
    }

    // 3. Cross-channel News + Social consensus (gated on sample size/N_eff + noise floor)
    //    or active negative-news contradiction (always fires as a downside risk guard).
    let news = inputs.news_sentiment.filter(|v| v.is_finite());
    let social = inputs.social_sentiment.filter(|v| v.is_finite());
    if let (Some(ns), Some(ss)) = (news, social) {
        if sentiment_sample_ok && ns > V3_CONSENSUS_MIN_SENTIMENT && ss > V3_CONSENSUS_MIN_SENTIMENT
        {
            let item = ChecklistItem::NewsSocialConsensus;
            score_pct += item.points_v3_pct();
            items.push(item);
        } else if ns < V3_NEGATIVE_NEWS_THRESHOLD {
            let item = ChecklistItem::NegativeNewsContradiction;
            score_pct += item.points_v3_pct();
            items.push(item);
        }
    } else if let Some(ns) = news {
        if ns < V3_NEGATIVE_NEWS_THRESHOLD {
            let item = ChecklistItem::NegativeNewsContradiction;
            score_pct += item.points_v3_pct();
            items.push(item);
        }
    }

    // 4. Ticker-relative 28d sentiment shock (gated on sample size/N_eff)
    if sentiment_sample_ok {
        if let Some(z) = inputs.sentiment_z_score.filter(|v| v.is_finite()) {
            if z >= V3_STRONG_SENTIMENT_Z {
                let item = ChecklistItem::StrongSentimentShock;
                score_pct += item.points_v3_pct();
                items.push(item);
            } else if z >= V3_MODERATE_SENTIMENT_Z {
                let item = ChecklistItem::ModerateSentimentShock;
                score_pct += item.points_v3_pct();
                items.push(item);
            }
        }
    }

    // 5. Hour-of-day relative volume absorption
    if let Some(rvol) = inputs.rvol.filter(|v| v.is_finite()) {
        if rvol >= V3_RVOL_ABSORPTION_THRESHOLD {
            let item = ChecklistItem::VolumeAbsorption;
            score_pct += item.points_v3_pct();
            items.push(item);
        }
    }

    // 6. Point-in-time sector-relative valuation
    if let Some(pe_rel) = inputs.pe_relative {
        let v = pe_rel.value();
        if v.is_finite() {
            if v > 0.0 {
                let item = ChecklistItem::UndervaluedRelativeToSector;
                score_pct += item.points_v3_pct();
                items.push(item);
            } else if v == 0.0 {
                let item = ChecklistItem::FairlyValuedRelativeToSector;
                score_pct += item.points_v3_pct();
                items.push(item);
            }
        }
    }

    // 7. Soft regime penalties (demand stronger conviction in low-VIX chop / opening whipsaw)
    if let Some(vix_val) = inputs.vix_price.filter(|v| v.is_finite() && *v > 0.0) {
        if vix_val < V3_LOW_VIX_THRESHOLD {
            let item = ChecklistItem::LowVixRegimePenalty;
            score_pct += item.points_v3_pct();
            items.push(item);
        }
    }
    if let Some(hr) = inputs.et_hour {
        if hr < V3_OPENING_WHIPSAW_END_ET_HOUR {
            let item = ChecklistItem::OpeningWhipsawPenalty;
            score_pct += item.points_v3_pct();
            items.push(item);
        }
    }

    // 8. Pre-earnings binary event guard (`0 <= days_to_earnings <= 3` -> -20 pts)
    if let Some(days) = inputs.days_to_earnings {
        if (0..=V3_PRE_EARNINGS_GUARD_DAYS).contains(&days) {
            let item = ChecklistItem::PreEarningsWindowPenalty;
            score_pct += item.points_v3_pct();
            items.push(item);
        }
    }

    // 9. Causal 28d lead-correlation predictability guard (`lead_r < 0.10` -> -25 pts)
    if let Some(lead_r) = inputs.trailing_lead_r.filter(|v| v.is_finite()) {
        if lead_r < V3_MIN_LEAD_CORRELATION {
            let item = ChecklistItem::NonLeadingSentimentPenalty;
            score_pct += item.points_v3_pct();
            items.push(item);
        }
    }

    let opportunity_pct = score_pct.clamp(0, 100) as f64;

    let class = if opportunity_pct >= 70.0 {
        OpportunityClass::StrongBuy
    } else if opportunity_pct >= 50.0 {
        OpportunityClass::Accumulate
    } else if opportunity_pct >= 30.0 {
        OpportunityClass::HoldNeutral
    } else if near_resistance {
        OpportunityClass::CautionOverbought
    } else {
        OpportunityClass::NoSetup
    };

    let vix = inputs.vix_price.filter(|v| v.is_finite()).unwrap_or(15.0);
    let strategy_kind = match class {
        OpportunityClass::StrongBuy | OpportunityClass::Accumulate => {
            if vix < 15.0 {
                OpportunityStrategy::LongCallOption
            } else if vix <= 22.0 {
                OpportunityStrategy::LongSharesOrBullCallSpread
            } else {
                OpportunityStrategy::SellPutCreditSpreads
            }
        }
        OpportunityClass::HoldNeutral => OpportunityStrategy::HoldOrSellCoveredCalls,
        OpportunityClass::NoSetup => OpportunityStrategy::StandAside,
        OpportunityClass::CautionOverbought => {
            if vix > 22.0 {
                OpportunityStrategy::SellCallCreditSpreads
            } else {
                OpportunityStrategy::ProtectLongsOrBuyPuts
            }
        }
    };

    OpportunityResult {
        score: opportunity_pct,
        class,
        strategy_kind,
        classification: class.as_str(),
        color: class.color(),
        strategy: strategy_kind.as_str(),
        description: strategy_kind.description(),
        items,
    }
}

/// Refine an options/equity strategy recommendation using single-stock 6-hour
/// predicted volatility regime alongside market-wide `VIX`.
pub fn refine_strategy_with_volatility(
    class: OpportunityClass,
    vix_price: Option<f64>,
    vol_regime: Option<VolatilityRegime>,
) -> OpportunityStrategy {
    refine_strategy_with_volatility_and_iv(class, vix_price, vol_regime, None)
}

/// Select an options/equity strategy using directional signal class, macro VIX,
/// predicted single-stock 6h volatility regime, and optional options IV pricing edge.
pub fn refine_strategy_with_volatility_and_iv(
    class: OpportunityClass,
    vix_price: Option<f64>,
    vol_regime: Option<VolatilityRegime>,
    iv_edge: Option<VolPricingEdge>,
) -> OpportunityStrategy {
    let vix = vix_price.filter(|v| v.is_finite()).unwrap_or(15.0);
    let high_single_stock = matches!(
        vol_regime,
        Some(VolatilityRegime::Elevated | VolatilityRegime::Extreme)
    );
    let low_single_stock = matches!(vol_regime, Some(VolatilityRegime::Low));

    match class {
        OpportunityClass::StrongBuy | OpportunityClass::Accumulate => match iv_edge {
            Some(VolPricingEdge::RichIv) => OpportunityStrategy::SellPutCreditSpreads,
            Some(VolPricingEdge::CheapIv) => {
                if high_single_stock {
                    OpportunityStrategy::LongSharesOrBullCallSpread
                } else {
                    OpportunityStrategy::LongCallOption
                }
            }
            None | Some(VolPricingEdge::FairIv) => {
                if high_single_stock || vix > 22.0 {
                    OpportunityStrategy::SellPutCreditSpreads
                } else if (low_single_stock && vix < 18.0) || (vol_regime.is_none() && vix < 15.0) {
                    OpportunityStrategy::LongCallOption
                } else {
                    OpportunityStrategy::LongSharesOrBullCallSpread
                }
            }
        },
        OpportunityClass::HoldNeutral => OpportunityStrategy::HoldOrSellCoveredCalls,
        OpportunityClass::NoSetup => OpportunityStrategy::StandAside,
        OpportunityClass::CautionOverbought => match iv_edge {
            Some(VolPricingEdge::RichIv) => OpportunityStrategy::SellCallCreditSpreads,
            Some(VolPricingEdge::CheapIv) => OpportunityStrategy::ProtectLongsOrBuyPuts,
            None | Some(VolPricingEdge::FairIv) => {
                if high_single_stock || vix > 22.0 {
                    OpportunityStrategy::SellCallCreditSpreads
                } else {
                    OpportunityStrategy::ProtectLongsOrBuyPuts
                }
            }
        },
    }
}

/// Filter raw buy signals so arrows only emit during regular market sessions
/// (`is_open[i] == true`) with at least `cooldown_open_bars` regular-session bars
/// separating consecutive emitted signals.
pub fn apply_signal_cooldown(
    raw_signals: &[bool],
    is_open: &[bool],
    cooldown_open_bars: usize,
) -> Vec<bool> {
    let n = raw_signals.len().min(is_open.len());
    let mut emitted = Vec::with_capacity(n);
    let mut open_since_last: Option<usize> = None;

    for i in 0..n {
        if !is_open[i] {
            emitted.push(false);
            continue;
        }
        if let Some(ref mut count) = open_since_last {
            *count = count.saturating_add(1);
        }
        let cooldown_ready = open_since_last.is_none_or(|c| c >= cooldown_open_bars);
        if raw_signals[i] && cooldown_ready {
            emitted.push(true);
            open_since_last = Some(0);
        } else {
            emitted.push(false);
        }
    }
    emitted
}

/// Outcome of a volatility-scaled triple-barrier forward signal evaluation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BarrierEvaluation {
    pub quality: SignalQuality,
    /// Realized percentage return (`(exit - entry) / entry * 100`) at barrier hit or expiry.
    pub realized_return_pct: Option<f64>,
    /// Symmetric/upper target move percentage (`up_move * 100`) used for the upper barrier.
    pub barrier_pct: Option<f64>,
    /// Number of forward regular-session bars inspected (up to `horizon_bars`).
    pub bars_observed: usize,
}

/// Evaluate ex-post quality of a buy signal using a path-aware, volatility-scaled
/// triple-barrier rule over strictly forward regular-session prices.
///
/// - Upper barrier: `curr * (1 + up_move)`, where `up_move = clamp(k_up * sigma_1h * sqrt(horizon), min_move, TRIPLE_BARRIER_MAX_MOVE)`.
/// - Lower barrier: `curr * (1 - down_move)`, where `down_move = clamp(k_down * sigma_1h * sqrt(horizon), min_move, TRIPLE_BARRIER_MAX_MOVE)`.
/// - Vertical barrier (`horizon_bars` reached without touching upper/lower): labeled `Good`
///   if the closing price finishes strictly above entry by at least `min_move` (net of spread/noise),
///   otherwise `Bad` (standard López de Prado triple-barrier labeling).
/// - Returns `Pending` if fewer than `horizon_bars` forward prices exist and neither barrier has triggered.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_triple_barrier(
    buy_signal: bool,
    curr_price: Option<f64>,
    hourly_volatility: Option<f64>,
    horizon_bars: usize,
    k_up: f64,
    k_down: f64,
    min_move: f64,
    forward_open_prices: &[f64],
) -> BarrierEvaluation {
    let pending_empty = BarrierEvaluation {
        quality: SignalQuality::Pending,
        realized_return_pct: None,
        barrier_pct: None,
        bars_observed: 0,
    };
    if !buy_signal || horizon_bars == 0 {
        return pending_empty;
    }
    let Some(curr) = curr_price.filter(|p| p.is_finite() && *p > 0.0) else {
        return pending_empty;
    };

    let floor_move = if min_move.is_finite() && min_move > 0.0 {
        min_move.clamp(1e-6, TRIPLE_BARRIER_MAX_MOVE)
    } else {
        TRIPLE_BARRIER_MIN_MOVE
    };
    let sigma_1h = hourly_volatility
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(0.0);
    let sigma_h = sigma_1h * sqrt_nonneg(horizon_bars as f64);

    let up_move = if k_up.is_finite() && k_up > 0.0 && sigma_h.is_finite() {
        (k_up * sigma_h).clamp(floor_move, TRIPLE_BARRIER_MAX_MOVE)
    } else {
        floor_move
    };
    let down_move = if k_down.is_finite() && k_down > 0.0 && sigma_h.is_finite() {
        (k_down * sigma_h).clamp(floor_move, TRIPLE_BARRIER_MAX_MOVE)
    } else {
        floor_move
    };

    let upper_price = curr * (1.0 + up_move);
    let lower_price = curr * (1.0 - down_move);
    let expiry_good_price = curr * (1.0 + floor_move);
    if !upper_price.is_finite() || !lower_price.is_finite() || !expiry_good_price.is_finite() {
        return pending_empty;
    }

    let barrier_pct = Some(up_move * 100.0);
    let mut observed = 0usize;
    let mut last_price: Option<f64> = None;

    for &fp in forward_open_prices {
        if !fp.is_finite() || fp <= 0.0 {
            continue;
        }
        observed += 1;
        last_price = Some(fp);
        let ret_pct = ((fp - curr) / curr) * 100.0;
        let ret_opt = ret_pct.is_finite().then_some(ret_pct);

        if fp >= upper_price && fp > curr {
            return BarrierEvaluation {
                quality: SignalQuality::Good,
                realized_return_pct: ret_opt,
                barrier_pct,
                bars_observed: observed,
            };
        }
        if fp <= lower_price {
            return BarrierEvaluation {
                quality: SignalQuality::Bad,
                realized_return_pct: ret_opt,
                barrier_pct,
                bars_observed: observed,
            };
        }
        if observed >= horizon_bars {
            let quality = if fp >= expiry_good_price && fp > curr {
                SignalQuality::Good
            } else {
                SignalQuality::Bad
            };
            return BarrierEvaluation {
                quality,
                realized_return_pct: ret_opt,
                barrier_pct,
                bars_observed: observed,
            };
        }
    }

    let mtm_ret = last_price
        .map(|p| ((p - curr) / curr) * 100.0)
        .filter(|r| r.is_finite());
    BarrierEvaluation {
        quality: SignalQuality::Pending,
        realized_return_pct: mtm_ret,
        barrier_pct,
        bars_observed: observed,
    }
}

/// Evaluate ex-post quality of a buy signal against strictly forward prices using
/// an explicit target threshold.
pub fn evaluate_signal_quality_with_threshold(
    buy_signal: bool,
    curr_price: Option<f64>,
    threshold: f64,
    forward_prices: &[f64],
) -> SignalQuality {
    if !buy_signal {
        return SignalQuality::Pending;
    }
    if !matches!(curr_price, Some(p) if p.is_finite() && p > 0.0) {
        return SignalQuality::Pending;
    }

    let mut max_forward: Option<f64> = None;
    for &fp in forward_prices {
        if !fp.is_finite() {
            continue;
        }
        max_forward = Some(match max_forward {
            Some(prev) if prev >= fp => prev,
            _ => fp,
        });
    }

    let Some(best_forward) = max_forward else {
        return SignalQuality::Pending;
    };
    if !threshold.is_finite() {
        return SignalQuality::Bad;
    }
    if best_forward > threshold {
        SignalQuality::Good
    } else {
        SignalQuality::Bad
    }
}

/// Evaluate ex-post quality of a buy signal against strictly forward prices.
///
/// Returns `Pending` when `buy_signal` is false, `curr_price` is missing/non-positive/non-finite,
/// or no finite forward prices are available. Otherwise returns `Good` iff the maximum
/// finite forward price strictly exceeds `curr_price * SIGNAL_GOOD_RETURN_MULTIPLIER`.
pub fn evaluate_signal_quality(
    buy_signal: bool,
    curr_price: Option<f64>,
    forward_prices: &[f64],
) -> SignalQuality {
    let threshold = curr_price
        .filter(|p| p.is_finite() && *p > 0.0)
        .map_or(f64::NAN, |curr| curr * SIGNAL_GOOD_RETURN_MULTIPLIER);
    evaluate_signal_quality_with_threshold(buy_signal, curr_price, threshold, forward_prices)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undervalued_pe_increases_opportunity_score() {
        let cheap_rel = SectorRelativeScore::lower_is_better(Some(10.0), Some(20.0));
        let expensive_rel = SectorRelativeScore::lower_is_better(Some(30.0), Some(20.0));
        assert!(cheap_rel.value() > 0.0);
        assert!(expensive_rel.value() < 0.0);

        let cheap_opp = compute_opportunity(
            Some(101.0),
            100.0,
            120.0,
            0.5,
            0.2,
            Some(14.0),
            Some(cheap_rel),
            &[105.0, 103.0, 101.0],
            &[0.1, 0.3, 0.5],
        );
        let expensive_opp = compute_opportunity(
            Some(101.0),
            100.0,
            120.0,
            0.5,
            0.2,
            Some(14.0),
            Some(expensive_rel),
            &[105.0, 103.0, 101.0],
            &[0.1, 0.3, 0.5],
        );

        assert_eq!(cheap_opp.score, 100.0);
        assert_eq!(expensive_opp.score, 80.0);
        assert!(cheap_opp.score > expensive_opp.score);
    }

    #[test]
    fn support_band_allows_minor_dip_but_rejects_breakdown() {
        // 1% below 5th-percentile support -> still near support (+30)
        let mild_dip =
            compute_opportunity(Some(99.0), 100.0, 120.0, 0.0, 0.0, None, None, &[], &[]);
        assert_eq!(mild_dip.score, 30.0);
        assert_eq!(mild_dip.items, vec![ChecklistItem::PriceNearSupport]);

        // 10% below support -> support broken (0)
        let breakdown =
            compute_opportunity(Some(90.0), 100.0, 120.0, 0.0, 0.0, None, None, &[], &[]);
        assert_eq!(breakdown.score, 0.0);
        assert!(breakdown.items.is_empty());

        // 4% above support -> approaching support (+15)
        let approach =
            compute_opportunity(Some(104.0), 100.0, 120.0, 0.0, 0.0, None, None, &[], &[]);
        assert_eq!(approach.score, 15.0);
        assert_eq!(approach.items, vec![ChecklistItem::PriceApproachingSupport]);
    }

    #[test]
    fn v2_blocks_zero_and_low_sample_crossovers_and_penalizes_resistance() {
        // 0 posts -> crossover & divergence must be gated off
        let empty = compute_opportunity_v2(&OpportunityInputs {
            price: Some(101.0),
            support: Some(100.0),
            resistance: Some(120.0),
            sentiment: 0.5,
            sentiment_sma: 0.1,
            sample_count: 0,
            effective_sample_size: 0.0,
            sample_variance: None,
            vix_price: Some(14.0),
            pe_relative: None,
            prev_prices: &[105.0, 103.0, 101.0],
            prev_sentiments: &[0.0, 0.2, 0.5],
        });
        assert_eq!(empty.score, 30.0); // only PriceNearSupport
        assert_eq!(empty.items, vec![ChecklistItem::PriceNearSupport]);

        // High-consensus sufficient sample passes crossover + divergence
        let valid = compute_opportunity_v2(&OpportunityInputs {
            price: Some(101.0),
            support: Some(100.0),
            resistance: Some(120.0),
            sentiment: 0.5,
            sentiment_sma: 0.1,
            sample_count: 20,
            effective_sample_size: 12.0,
            sample_variance: Some(0.08),
            vix_price: Some(14.0),
            pe_relative: None,
            prev_prices: &[105.0, 103.0, 101.0],
            prev_sentiments: &[0.0, 0.2, 0.5],
        });
        assert_eq!(valid.score, 80.0);
        assert!(valid.class.is_buy_signal());

        // Buying directly into resistance receives the -20 pt penalty
        let at_resistance = compute_opportunity_v2(&OpportunityInputs {
            price: Some(119.0),
            support: Some(100.0),
            resistance: Some(120.0),
            sentiment: 0.5,
            sentiment_sma: 0.1,
            sample_count: 20,
            effective_sample_size: 12.0,
            sample_variance: Some(0.08),
            vix_price: Some(14.0),
            pe_relative: SectorRelativeScore::from_stored(0.5),
            prev_prices: &[121.0, 120.0, 119.0],
            prev_sentiments: &[0.0, 0.2, 0.5],
        });
        assert!(at_resistance
            .items
            .contains(&ChecklistItem::PriceNearResistance));
        // 30 (crossover) + 20 (divergence) + 20 (PE) - 20 (resistance) = 50
        assert_eq!(at_resistance.score, 50.0);
    }

    #[test]
    fn v3_rewards_consensus_shock_and_rvol_and_applies_soft_regime_penalties() {
        // Support (+25) + news/social consensus (+20) + strong shock (+20) + RVOL (+15) = 80 -> StrongBuy
        let strong = compute_opportunity_v3(&OpportunityV3Inputs {
            price: Some(100.0),
            support: Some(100.0),
            resistance: Some(115.0),
            atr: None,
            sentiment: 0.1,
            sentiment_sma: 0.1,
            sample_count: 12,
            effective_sample_size: 8.0,
            sample_variance: Some(0.05),
            news_sentiment: Some(0.25),
            social_sentiment: Some(0.30),
            sentiment_z_score: Some(1.2),
            rvol: Some(1.4),
            vix_price: Some(21.0),
            pe_relative: None,
            et_hour: Some(13),
            days_to_earnings: Some(15),
            trailing_lead_r: Some(0.18),
        });
        assert_eq!(strong.score, 80.0);
        assert_eq!(strong.class, OpportunityClass::StrongBuy);
        assert!(strong.items.contains(&ChecklistItem::NewsSocialConsensus));
        assert!(strong.items.contains(&ChecklistItem::StrongSentimentShock));
        assert!(strong.items.contains(&ChecklistItem::VolumeAbsorption));
        assert!(!strong
            .items
            .contains(&ChecklistItem::PreEarningsWindowPenalty));
        assert!(!strong
            .items
            .contains(&ChecklistItem::NonLeadingSentimentPenalty));
        assert!(!strong
            .items
            .contains(&ChecklistItem::CrowdedSentimentPenalty));

        // Same setup in low-VIX (<18, -10), opening whipsaw (10 ET, -10), pre-earnings (<=3d, -20),
        // and non-leading sentiment (lead_r = 0.04 < 0.10, -25) -> 15
        let penalized = compute_opportunity_v3(&OpportunityV3Inputs {
            price: Some(100.0),
            support: Some(100.0),
            resistance: Some(115.0),
            atr: None,
            sentiment: 0.1,
            sentiment_sma: 0.1,
            sample_count: 12,
            effective_sample_size: 8.0,
            sample_variance: Some(0.05),
            news_sentiment: Some(0.25),
            social_sentiment: Some(0.30),
            sentiment_z_score: Some(1.2),
            rvol: Some(1.4),
            vix_price: Some(15.0),
            pe_relative: None,
            et_hour: Some(10),
            days_to_earnings: Some(2),
            trailing_lead_r: Some(0.04),
        });
        assert_eq!(penalized.score, 15.0);
        // Not near resistance -> Stand Aside instead of false "Overbought / Sell Call Spreads"
        assert_eq!(penalized.class, OpportunityClass::NoSetup);
        assert_eq!(penalized.strategy_kind, OpportunityStrategy::StandAside);
        assert!(penalized
            .items
            .contains(&ChecklistItem::PreEarningsWindowPenalty));
        assert!(penalized
            .items
            .contains(&ChecklistItem::NonLeadingSentimentPenalty));
        assert!(penalized
            .items
            .contains(&ChecklistItem::LowVixRegimePenalty));
        assert!(penalized
            .items
            .contains(&ChecklistItem::OpeningWhipsawPenalty));

        // Testing resistance without bullish edge + elevated VIX -> true CautionOverbought
        let overbought = compute_opportunity_v3(&OpportunityV3Inputs {
            price: Some(114.0),
            support: Some(100.0),
            resistance: Some(115.0),
            atr: None,
            sentiment: -0.1,
            sentiment_sma: 0.0,
            sample_count: 10,
            effective_sample_size: 8.0,
            sample_variance: Some(0.05),
            news_sentiment: None,
            social_sentiment: None,
            sentiment_z_score: None,
            rvol: None,
            vix_price: Some(24.0),
            pe_relative: None,
            et_hour: Some(13),
            days_to_earnings: None,
            trailing_lead_r: Some(0.15),
        });
        assert_eq!(overbought.score, 0.0);
        assert_eq!(overbought.class, OpportunityClass::CautionOverbought);
        assert_eq!(
            overbought.strategy_kind,
            OpportunityStrategy::SellCallCreditSpreads
        );
    }

    #[test]
    fn v3_applies_crowded_sentiment_sma_penalty_strictly_above_threshold() {
        let base = OpportunityV3Inputs {
            price: Some(100.0),
            support: Some(100.0),
            resistance: Some(115.0),
            atr: None,
            sentiment: 0.15,
            sentiment_sma: V3_CROWDED_SENTIMENT_SMA_THRESHOLD,
            sample_count: 12,
            effective_sample_size: 8.0,
            sample_variance: Some(0.05),
            news_sentiment: Some(0.25),
            social_sentiment: Some(0.30),
            sentiment_z_score: Some(1.2),
            rvol: Some(1.4),
            vix_price: Some(21.0),
            pe_relative: None,
            et_hour: Some(13),
            days_to_earnings: Some(15),
            trailing_lead_r: Some(0.18),
        };

        // Exact boundary `0.15`, above `0.15`, and non-finite SMAs must NOT trigger the retired penalty
        let at_bound = compute_opportunity_v3(&base);
        assert_eq!(at_bound.score, 80.0);
        assert!(!at_bound
            .items
            .contains(&ChecklistItem::CrowdedSentimentPenalty));

        for sma in [0.151, 0.25, f64::NAN, f64::INFINITY] {
            let res = compute_opportunity_v3(&OpportunityV3Inputs {
                sentiment: if sma.is_finite() { sma } else { 0.15 },
                sentiment_sma: sma,
                ..base
            });
            assert_eq!(res.score, 80.0);
            assert!(!res.items.contains(&ChecklistItem::CrowdedSentimentPenalty));
        }
    }

    #[test]
    fn v3_gates_consensus_and_sentiment_shock_on_sample_size_and_noise_floor() {
        // Low post count / N_eff must NOT trigger NewsSocialConsensus or SentimentShock.
        let low_sample = compute_opportunity_v3(&OpportunityV3Inputs {
            price: Some(100.0),
            support: Some(100.0),
            resistance: Some(115.0),
            atr: None,
            sentiment: 0.5,
            sentiment_sma: 0.1,
            sample_count: 2,
            effective_sample_size: 1.5,
            sample_variance: Some(0.05),
            news_sentiment: Some(0.30),
            social_sentiment: Some(0.40),
            sentiment_z_score: Some(2.0),
            rvol: None,
            vix_price: Some(21.0),
            pe_relative: None,
            et_hour: Some(13),
            days_to_earnings: Some(15),
            trailing_lead_r: Some(0.18),
        });
        assert!(!low_sample
            .items
            .contains(&ChecklistItem::NewsSocialConsensus));
        assert!(!low_sample
            .items
            .contains(&ChecklistItem::StrongSentimentShock));
        assert!(!low_sample
            .items
            .contains(&ChecklistItem::ModerateSentimentShock));

        // Even with sufficient sample size, sub-0.05 sentiment noise must NOT award consensus.
        let tiny_consensus = compute_opportunity_v3(&OpportunityV3Inputs {
            price: Some(100.0),
            support: Some(100.0),
            resistance: Some(115.0),
            atr: None,
            sentiment: 0.1,
            sentiment_sma: 0.1,
            sample_count: 12,
            effective_sample_size: 8.0,
            sample_variance: Some(0.05),
            news_sentiment: Some(0.02),
            social_sentiment: Some(0.30),
            sentiment_z_score: None,
            rvol: None,
            vix_price: Some(21.0),
            pe_relative: None,
            et_hour: Some(13),
            days_to_earnings: Some(15),
            trailing_lead_r: Some(0.18),
        });
        assert!(!tiny_consensus
            .items
            .contains(&ChecklistItem::NewsSocialConsensus));

        // Negative-news contradiction remains active even on low sample counts as a risk guard.
        let bear_news_low_sample = compute_opportunity_v3(&OpportunityV3Inputs {
            price: Some(100.0),
            support: Some(100.0),
            resistance: Some(115.0),
            atr: None,
            sentiment: -0.3,
            sentiment_sma: 0.0,
            sample_count: 2,
            effective_sample_size: 1.5,
            sample_variance: None,
            news_sentiment: Some(-0.4),
            social_sentiment: None,
            sentiment_z_score: None,
            rvol: None,
            vix_price: Some(21.0),
            pe_relative: None,
            et_hour: Some(13),
            days_to_earnings: Some(15),
            trailing_lead_r: Some(0.18),
        });
        assert!(bear_news_low_sample
            .items
            .contains(&ChecklistItem::NegativeNewsContradiction));
    }

    #[test]
    fn sr_band_width_scales_with_atr_clamps_bounds_and_falls_back_when_none() {
        // Fallback to percentage when ATR is missing or invalid
        assert_eq!(sr_band_width(100.0, None, 0.025), Some(2.5));
        assert_eq!(sr_band_width(100.0, Some(f64::NAN), 0.025), Some(2.5));
        assert_eq!(sr_band_width(100.0, Some(-1.0), 0.025), Some(2.5));
        // Invalid level / fallback_pct rejected
        assert_eq!(sr_band_width(0.0, Some(1.0), 0.025), None);
        assert_eq!(sr_band_width(100.0, Some(1.0), -0.1), None);
        // Normal ATR scaling within [0.5%, 5.0%]
        assert_eq!(sr_band_width(100.0, Some(1.2), 0.025), Some(1.2));
        // Floor clamp at 0.5%
        assert_eq!(sr_band_width(100.0, Some(0.1), 0.025), Some(0.5));
        // Ceiling clamp at 5.0%
        assert_eq!(sr_band_width(100.0, Some(12.0), 0.025), Some(5.0));
    }

    #[test]
    fn resistance_band_penalizes_at_resistance_but_allows_clean_breakout() {
        // Fixed 2.5% fallback around 115.0 => [112.125, 117.875]
        assert_eq!(
            classify_resistance_penalty(114.0, Some(100.0), Some(115.0)),
            Some(ChecklistItem::PriceNearResistance)
        );
        assert_eq!(
            classify_resistance_penalty(117.0, Some(100.0), Some(115.0)),
            Some(ChecklistItem::PriceNearResistance)
        );
        // Clean breakout strictly above 115.0 * 1.025 = 117.875 must NOT be penalized
        assert_eq!(
            classify_resistance_penalty(118.0, Some(100.0), Some(115.0)),
            None
        );

        let breakout = compute_opportunity_v3(&OpportunityV3Inputs {
            price: Some(118.0),
            support: Some(100.0),
            resistance: Some(115.0),
            atr: None,
            sentiment: -0.1,
            sentiment_sma: 0.0,
            sample_count: 10,
            effective_sample_size: 8.0,
            sample_variance: Some(0.05),
            news_sentiment: None,
            social_sentiment: None,
            sentiment_z_score: None,
            rvol: None,
            vix_price: Some(24.0),
            pe_relative: None,
            et_hour: Some(13),
            days_to_earnings: None,
            trailing_lead_r: Some(0.15),
        });
        assert!(!breakout.items.contains(&ChecklistItem::PriceNearResistance));
        assert_eq!(breakout.class, OpportunityClass::NoSetup);
    }

    #[test]
    fn v3_uses_atr_scaled_support_and_resistance_bands() {
        let base = OpportunityV3Inputs {
            price: Some(101.8),
            support: Some(100.0),
            resistance: Some(120.0),
            atr: Some(1.0), // ±1.0 near, (1.0, 2.0] approach
            sentiment: 0.0,
            sentiment_sma: 0.0,
            sample_count: 0,
            effective_sample_size: 0.0,
            sample_variance: None,
            news_sentiment: None,
            social_sentiment: None,
            sentiment_z_score: None,
            rvol: None,
            vix_price: Some(20.0),
            pe_relative: None,
            et_hour: Some(13),
            days_to_earnings: None,
            trailing_lead_r: None,
        };
        // With tight ATR=1.0, +1.8 above support is approaching (+15), not near (+25)
        let tight = compute_opportunity_v3(&base);
        assert_eq!(tight.items, vec![ChecklistItem::PriceApproachingSupport]);

        // With wide ATR=2.0, +1.8 above support is inside the ±2.0 near band (+25)
        let wide = compute_opportunity_v3(&OpportunityV3Inputs {
            atr: Some(2.0),
            ..base
        });
        assert_eq!(wide.items, vec![ChecklistItem::PriceNearSupport]);

        // Resistance breakout with tight ATR=1.0: 121.5 > 120.0 + 1.0 => not penalized
        let res_breakout = compute_opportunity_v3(&OpportunityV3Inputs {
            price: Some(121.5),
            atr: Some(1.0),
            ..base
        });
        assert!(!res_breakout
            .items
            .contains(&ChecklistItem::PriceNearResistance));

        // Same price with wide ATR=2.0: 121.5 <= 120.0 + 2.0 => still inside resistance zone
        let res_inside = compute_opportunity_v3(&OpportunityV3Inputs {
            price: Some(121.5),
            atr: Some(2.0),
            ..base
        });
        assert!(res_inside
            .items
            .contains(&ChecklistItem::PriceNearResistance));
    }

    #[test]
    fn cooldown_enforces_open_session_and_spacing() {
        // Closed bar at index 0 ignored; emits at open bar index 1, suppresses next 3 open bars, emits again at index 6
        let raw = [true, true, true, true, true, true, true];
        let open = [false, true, true, false, true, true, true];
        let emitted = apply_signal_cooldown(&raw, &open, 4);
        assert_eq!(emitted, vec![false, true, false, false, false, false, true]);
    }

    #[test]
    fn triple_barrier_is_path_aware_and_volatility_scaled() {
        // 1% hourly vol over 4 bars => sigma_h = 2%, barriers at 102 and 98.
        // Path drops to 97.5 first, then bounces to 105 -> stopped out -> Bad!
        let stopped = evaluate_triple_barrier(
            true,
            Some(100.0),
            Some(0.01),
            4,
            1.0,
            1.0,
            TRIPLE_BARRIER_MIN_MOVE,
            &[97.5, 105.0],
        );
        assert_eq!(stopped.quality, SignalQuality::Bad);
        assert_eq!(stopped.bars_observed, 1);

        // Path rises to 102.5 first -> Good!
        let hit = evaluate_triple_barrier(
            true,
            Some(100.0),
            Some(0.01),
            4,
            1.0,
            1.0,
            TRIPLE_BARRIER_MIN_MOVE,
            &[101.0, 102.5, 97.0],
        );
        assert_eq!(hit.quality, SignalQuality::Good);
        assert_eq!(hit.bars_observed, 2);

        // Only 2 of 4 bars observed, neither barrier touched -> Pending
        let pending = evaluate_triple_barrier(
            true,
            Some(100.0),
            Some(0.01),
            4,
            1.0,
            1.0,
            TRIPLE_BARRIER_MIN_MOVE,
            &[100.5, 99.5],
        );
        assert_eq!(pending.quality, SignalQuality::Pending);
        assert_eq!(pending.bars_observed, 2);

        // All 4 bars observed inside band: finishing +1.0% (>= min_move 0.4%) -> Good
        let expired_pos = evaluate_triple_barrier(
            true,
            Some(100.0),
            Some(0.01),
            4,
            1.0,
            1.0,
            TRIPLE_BARRIER_MIN_MOVE,
            &[100.5, 99.5, 100.8, 101.0],
        );
        assert_eq!(expired_pos.quality, SignalQuality::Good);
        assert_eq!(expired_pos.bars_observed, 4);

        // All 4 bars observed inside band: finishing flat/noise (+0.2% < 0.4%) -> Bad
        let expired_flat = evaluate_triple_barrier(
            true,
            Some(100.0),
            Some(0.01),
            4,
            1.0,
            1.0,
            TRIPLE_BARRIER_MIN_MOVE,
            &[100.5, 99.5, 100.3, 100.2],
        );
        assert_eq!(expired_flat.quality, SignalQuality::Bad);
        assert_eq!(expired_flat.bars_observed, 4);
    }

    #[test]
    fn evaluates_signal_quality_cleanly() {
        assert_eq!(
            evaluate_signal_quality(false, Some(100.0), &[105.0]),
            SignalQuality::Pending
        );
        assert_eq!(
            evaluate_signal_quality(true, Some(100.0), &[]),
            SignalQuality::Pending
        );
        assert_eq!(
            evaluate_signal_quality(true, Some(100.0), &[100.1, 100.3]),
            SignalQuality::Good
        );
        assert_eq!(
            evaluate_signal_quality(true, Some(100.0), &[99.5, 100.2]),
            SignalQuality::Bad
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_opportunity_score_bounds_accounting_and_strategy_matrix() {
        let price = if kani::any() { Some(kani::any()) } else { None };
        let support: f64 = kani::any();
        let resistance: f64 = kani::any();
        let sentiment: f64 = kani::any();
        let sentiment_sma: f64 = kani::any();
        let vix = if kani::any() { Some(kani::any()) } else { None };
        let pe_rel = if kani::any() {
            SectorRelativeScore::from_stored(kani::any())
        } else {
            None
        };
        let prev_prices: [f64; 3] = [kani::any(), kani::any(), kani::any()];
        let prev_sentiments: [f64; 3] = [kani::any(), kani::any(), kani::any()];

        let res = compute_opportunity(
            price,
            support,
            resistance,
            sentiment,
            sentiment_sma,
            vix,
            pe_rel,
            &prev_prices,
            &prev_sentiments,
        );

        // 1. Score bounds and checklist structural invariants.
        assert!(res.score.is_finite());
        assert!(res.score >= 0.0 && res.score <= 100.0);
        assert!(res.items.len() <= 4);

        // 2. Exact score <-> checklist accounting invariant.
        let mut item_points = 0.0;
        for &item in &res.items {
            item_points += item.points();
        }
        assert_eq!(res.score, item_points * 10.0);
        assert_eq!(res.score == 0.0, res.items.is_empty());

        // 3. Classification boundaries & buy-signal consistency.
        assert_eq!(res.class.is_buy_signal(), res.score >= 50.0);
        if res.score >= 75.0 {
            assert_eq!(res.class, OpportunityClass::StrongBuy);
        } else if res.score >= 50.0 {
            assert_eq!(res.class, OpportunityClass::Accumulate);
        } else if res.score >= 30.0 {
            assert_eq!(res.class, OpportunityClass::HoldNeutral);
        } else {
            assert_eq!(res.class, OpportunityClass::CautionOverbought);
        }

        // 4. Complete (OpportunityClass x VIX) -> OpportunityStrategy safety matrix.
        let eff_vix = vix.filter(|v| v.is_finite()).unwrap_or(15.0);
        match res.class {
            OpportunityClass::StrongBuy | OpportunityClass::Accumulate => {
                assert!(res.strategy_kind.is_bullish());
                assert!(!res.strategy_kind.is_bearish());
                if eff_vix < 15.0 {
                    assert_eq!(res.strategy_kind, OpportunityStrategy::LongCallOption);
                } else if eff_vix <= 22.0 {
                    assert_eq!(
                        res.strategy_kind,
                        OpportunityStrategy::LongSharesOrBullCallSpread
                    );
                } else {
                    assert_eq!(res.strategy_kind, OpportunityStrategy::SellPutCreditSpreads);
                }
            }
            OpportunityClass::HoldNeutral => {
                assert_eq!(
                    res.strategy_kind,
                    OpportunityStrategy::HoldOrSellCoveredCalls
                );
                assert!(!res.strategy_kind.is_bullish() && !res.strategy_kind.is_bearish());
            }
            OpportunityClass::NoSetup => {
                unreachable!("legacy v1 never emits NoSetup");
            }
            OpportunityClass::CautionOverbought => {
                assert!(res.strategy_kind.is_bearish());
                assert!(!res.strategy_kind.is_bullish());
                if eff_vix > 22.0 {
                    assert_eq!(
                        res.strategy_kind,
                        OpportunityStrategy::SellCallCreditSpreads
                    );
                } else {
                    assert_eq!(
                        res.strategy_kind,
                        OpportunityStrategy::ProtectLongsOrBuyPuts
                    );
                }
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_all_classes_and_strategies_are_reachable() {
        // Discrete input grid covering each rule branch to prove zero dead branches
        // across all 4 OpportunityClass and all 6 OpportunityStrategy variants.
        let price = if kani::any() {
            Some(100.0)
        } else {
            Some(120.0)
        };
        let sentiment = if kani::any() { 0.5 } else { -0.5 };
        let sentiment_sma = if kani::any() { 0.2 } else { 0.0 };
        let vix = match kani::any::<u8>() % 3 {
            0 => Some(12.0),
            1 => Some(18.0),
            _ => Some(28.0),
        };
        let pe_rel = if kani::any() {
            SectorRelativeScore::from_stored(0.5)
        } else {
            None
        };
        let prev_prices = if kani::any() {
            [105.0, 102.0, 100.0]
        } else {
            [100.0, 102.0, 105.0]
        };
        let prev_sentiments = [0.0, 0.2, 0.5];

        let res = compute_opportunity(
            price,
            100.0,
            120.0,
            sentiment,
            sentiment_sma,
            vix,
            pe_rel,
            &prev_prices,
            &prev_sentiments,
        );

        kani::cover!(res.class == OpportunityClass::StrongBuy);
        kani::cover!(res.class == OpportunityClass::Accumulate);
        kani::cover!(res.class == OpportunityClass::HoldNeutral);
        kani::cover!(res.class == OpportunityClass::CautionOverbought);

        kani::cover!(res.strategy_kind == OpportunityStrategy::LongCallOption);
        kani::cover!(res.strategy_kind == OpportunityStrategy::LongSharesOrBullCallSpread);
        kani::cover!(res.strategy_kind == OpportunityStrategy::SellPutCreditSpreads);
        kani::cover!(res.strategy_kind == OpportunityStrategy::HoldOrSellCoveredCalls);
        kani::cover!(res.strategy_kind == OpportunityStrategy::ProtectLongsOrBuyPuts);
        kani::cover!(res.strategy_kind == OpportunityStrategy::SellCallCreditSpreads);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_end_to_end_pe_monotonicity() {
        let sector_pe: f64 = kani::any();
        let pe_cheap: f64 = kani::any();
        let pe_expensive: f64 = kani::any();

        kani::assume(sector_pe.is_finite() && sector_pe > 1e-3 && sector_pe < 1e4);
        kani::assume(pe_cheap.is_finite() && pe_cheap > 0.0 && pe_cheap < 1e4);
        kani::assume(pe_expensive.is_finite() && pe_expensive > 0.0 && pe_expensive < 1e4);
        kani::assume(pe_cheap <= pe_expensive);

        let rel_cheap = SectorRelativeScore::lower_is_better(Some(pe_cheap), Some(sector_pe));
        let rel_expensive =
            SectorRelativeScore::lower_is_better(Some(pe_expensive), Some(sector_pe));

        let sentiment: f64 = kani::any();
        let sentiment_sma: f64 = kani::any();

        let opp_cheap = compute_opportunity(
            Some(100.0),
            99.0,
            120.0,
            sentiment,
            sentiment_sma,
            Some(15.0),
            Some(rel_cheap),
            &[],
            &[],
        );
        let opp_expensive = compute_opportunity(
            Some(100.0),
            99.0,
            120.0,
            sentiment,
            sentiment_sma,
            Some(15.0),
            Some(rel_expensive),
            &[],
            &[],
        );

        assert!(opp_cheap.score >= opp_expensive.score);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_sentiment_monotonicity() {
        let s1: f64 = kani::any();
        let s2: f64 = kani::any();
        let sma: f64 = kani::any();
        kani::assume(s1.is_finite() && s2.is_finite() && sma.is_finite());
        kani::assume(s1 <= s2);

        let opp1 = compute_opportunity(None, 0.0, 0.0, s1, sma, None, None, &[], &[]);
        let opp2 = compute_opportunity(None, 0.0, 0.0, s2, sma, None, None, &[], &[]);
        assert!(opp2.score >= opp1.score);
    }

    #[kani::proof]
    fn verify_price_support_above_monotonicity() {
        let near_limit: f64 = kani::any();
        let delta_near: f64 = kani::any();
        let delta_far: f64 = kani::any();

        kani::assume(near_limit.is_finite() && near_limit >= 0.0 && near_limit < 1e5);
        kani::assume(delta_near.is_finite() && delta_far.is_finite());
        // Above support (delta >= 0), moving closer to support (smaller delta)
        // never lowers the Rule 1 score. By IEEE-754 subtraction monotonicity,
        // `support <= p_near <= p_far ==> 0 <= p_near - support <= p_far - support`.
        kani::assume(0.0 <= delta_near && delta_near <= delta_far);

        let pts_near =
            classify_support_delta(delta_near, near_limit).map_or(0.0, ChecklistItem::points);
        let pts_far =
            classify_support_delta(delta_far, near_limit).map_or(0.0, ChecklistItem::points);
        assert!(pts_near >= pts_far);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_price_support_breakdown_protection() {
        let support: f64 = kani::any();
        let p_broken: f64 = kani::any();

        kani::assume(support.is_finite() && support > 1e-3 && support < 1e5);
        // Severe breakdown (> 2.5% below support) must never earn a support bonus.
        kani::assume(p_broken.is_finite() && p_broken > 0.0 && p_broken < support * 0.974);

        let opp_broken =
            compute_opportunity(Some(p_broken), support, 0.0, 0.0, 0.0, None, None, &[], &[]);
        assert_eq!(opp_broken.score, 0.0);
        assert!(opp_broken.items.is_empty());
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_divergence_rule_monotonicity_and_nan_safety() {
        let p_start: f64 = kani::any();
        let p_end_strong: f64 = kani::any();
        let p_end_weak: f64 = kani::any();
        let s_start: f64 = kani::any();
        let s_end_strong: f64 = kani::any();
        let s_end_weak: f64 = kani::any();

        // Non-finite history entry must fail closed (0 points).
        let opp_nan = compute_opportunity(
            None,
            0.0,
            0.0,
            0.0,
            0.0,
            None,
            None,
            &[100.0, 99.0, f64::NAN],
            &[0.0, 0.2, 0.5],
        );
        assert_eq!(opp_nan.score, 0.0);

        // Stronger price drop (p_end_strong <= p_end_weak) and larger sentiment rise
        // (s_end_strong >= s_end_weak) must never produce a lower score.
        kani::assume(p_start.is_finite() && p_start.abs() < 1e6);
        kani::assume(p_end_strong.is_finite() && p_end_strong.abs() < 1e6);
        kani::assume(p_end_weak.is_finite() && p_end_weak.abs() < 1e6);
        kani::assume(s_start.is_finite() && s_start.abs() < 1e6);
        kani::assume(s_end_strong.is_finite() && s_end_strong.abs() < 1e6);
        kani::assume(s_end_weak.is_finite() && s_end_weak.abs() < 1e6);
        kani::assume(p_end_strong <= p_end_weak);
        kani::assume(s_end_strong >= s_end_weak);

        let opp_strong = compute_opportunity(
            None,
            0.0,
            0.0,
            0.0,
            0.0,
            None,
            None,
            &[p_start, 0.0, p_end_strong],
            &[s_start, 0.0, s_end_strong],
        );
        let opp_weak = compute_opportunity(
            None,
            0.0,
            0.0,
            0.0,
            0.0,
            None,
            None,
            &[p_start, 0.0, p_end_weak],
            &[s_start, 0.0, s_end_weak],
        );
        assert!(opp_strong.score >= opp_weak.score);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn verify_evaluate_signal_quality_safety() {
        let buy_signal: bool = kani::any();
        let curr_price = if kani::any() { Some(kani::any()) } else { None };
        let fp1: f64 = kani::any();
        let fp2: f64 = kani::any();

        let q = evaluate_signal_quality(buy_signal, curr_price, &[fp1, fp2]);

        let valid_curr = matches!(curr_price, Some(p) if p.is_finite() && p > 0.0);
        let any_finite_fp = fp1.is_finite() || fp2.is_finite();
        if !buy_signal || !valid_curr || !any_finite_fp {
            assert_eq!(q, SignalQuality::Pending);
            return;
        }

        let curr = curr_price.unwrap();
        if q == SignalQuality::Good {
            assert!(
                (fp1.is_finite() && fp1 > curr) || (fp2.is_finite() && fp2 > curr),
                "Good signal must have a forward price strictly above entry"
            );
        }
    }

    #[allow(dead_code)]
    fn stub_sqrt_nonneg(x: f64) -> f64 {
        assert!(
            x.is_finite() && x >= 0.0,
            "sqrt_nonneg requires finite non-negative input"
        );
        if x == 0.0 {
            0.0
        } else {
            let y: f64 = kani::any();
            kani::assume(y.is_finite() && y > 0.0);
            y
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    #[kani::stub(sqrt_nonneg, stub_sqrt_nonneg)]
    fn verify_opportunity_v2_bounds_accounting_and_zero_post_gating() {
        let price = if kani::any() { Some(kani::any()) } else { None };
        let support = if kani::any() { Some(kani::any()) } else { None };
        let resistance = if kani::any() { Some(kani::any()) } else { None };
        let sentiment: f64 = kani::any();
        let sentiment_sma: f64 = kani::any();
        let sample_count: u64 = kani::any();
        let eff_n_f32: f32 = kani::any();
        let var_opt = if kani::any() {
            Some(f64::from(kani::any::<f32>()))
        } else {
            None
        };
        let vix = if kani::any() { Some(kani::any()) } else { None };
        let pe_rel = if kani::any() {
            SectorRelativeScore::from_stored(kani::any())
        } else {
            None
        };
        let prev_prices: [f64; 3] = [kani::any(), kani::any(), kani::any()];
        let prev_sentiments: [f64; 3] = [kani::any(), kani::any(), kani::any()];

        let res = compute_opportunity_v2(&OpportunityInputs {
            price,
            support,
            resistance,
            sentiment,
            sentiment_sma,
            sample_count,
            effective_sample_size: f64::from(eff_n_f32),
            sample_variance: var_opt,
            vix_price: vix,
            pe_relative: pe_rel,
            prev_prices: &prev_prices,
            prev_sentiments: &prev_sentiments,
        });

        assert!(res.score.is_finite());
        assert!(res.score >= 0.0 && res.score <= 100.0);
        assert!(res.items.len() <= 5);
        assert_eq!(res.class.is_buy_signal(), res.score >= 50.0);

        // Exact score <-> clamped checklist accounting invariant.
        let mut pts = 0.0;
        for &item in &res.items {
            pts += item.points();
        }
        assert_eq!(res.score, (pts * 10.0).clamp(0.0, 100.0));

        // Zero-post / low-sample invariant: neither crossover nor divergence can fire.
        if sample_count < MIN_SENTIMENT_POSTS {
            for &item in &res.items {
                assert!(item != ChecklistItem::BullishSentimentCrossoverPositiveSma);
                assert!(item != ChecklistItem::BullishSentimentCrossoverNegativeSma);
                assert!(item != ChecklistItem::BullishSentimentDivergence);
            }
        }
    }

    #[kani::proof]
    fn verify_sr_band_width_bounded_and_finite() {
        let level: f64 = kani::any();
        let atr = if kani::any() { Some(kani::any()) } else { None };
        let fallback_case: u8 = kani::any();
        kani::assume(fallback_case < 5);
        let fallback_pct = match fallback_case {
            0 => 0.0,
            1 => SUPPORT_NEAR_BAND,
            2 => -0.01,
            3 => f64::NAN,
            _ => f64::INFINITY,
        };
        let res = sr_band_width(level, atr, fallback_pct);
        if !level.is_finite() || level <= 0.0 || !fallback_pct.is_finite() || fallback_pct < 0.0 {
            assert_eq!(res, None);
        } else if let Some(w) = res {
            assert!(w.is_finite() && w >= 0.0);
        }
    }

    #[kani::proof]
    fn verify_sr_band_width_clamp_bounds() {
        let level_int: u8 = kani::any();
        kani::assume(level_int > 0);
        let atr_int: u8 = kani::any();
        let level = f64::from(level_int);
        let atr = f64::from(atr_int);
        let w = sr_band_width(level, Some(atr), SUPPORT_NEAR_BAND).expect("valid bounded inputs");
        assert!(w.is_finite());
        assert!(w >= level * SR_ATR_MIN_BAND_PCT);
        assert!(w <= level * SR_ATR_MAX_BAND_PCT);
    }

    #[kani::proof]
    fn verify_classify_resistance_band_bounded_and_breakout_safe() {
        let p = f64::from(kani::any::<f32>());
        let support = if kani::any() {
            Some(f64::from(kani::any::<f32>()))
        } else {
            None
        };
        let resistance = if kani::any() {
            Some(f64::from(kani::any::<f32>()))
        } else {
            None
        };
        let near_limit = f64::from(kani::any::<f32>());

        let res = classify_resistance_band(p, support, resistance, near_limit);
        if let Some(item) = res {
            assert_eq!(item, ChecklistItem::PriceNearResistance);
            let r = resistance.expect("Some resistance required");
            assert!(r.is_finite() && r > 0.0);
            assert!(p.is_finite() && p > 0.0);
            assert!(near_limit.is_finite() && near_limit >= 0.0);
            let delta = p - r;
            assert!(delta.is_finite() && delta >= -near_limit && delta <= near_limit);
            if let Some(sup) = support.filter(|s| s.is_finite() && *s > 0.0) {
                assert!((r - sup).is_finite() && (r - sup) > near_limit);
            }
        }
        // Clean breakouts strictly above `r + near_limit` must never be penalized.
        if let Some(r) = resistance.filter(|v| v.is_finite() && *v > 0.0) {
            if p.is_finite() && p > 0.0 && near_limit.is_finite() && near_limit >= 0.0 {
                let upper = r + near_limit;
                if upper.is_finite() && p > upper {
                    assert_eq!(res, None);
                }
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(7)]
    #[kani::stub(sqrt_nonneg, stub_sqrt_nonneg)]
    fn verify_compute_opportunity_v3_core_and_gating() {
        let price = if kani::any() { Some(kani::any()) } else { None };
        let support = if kani::any() { Some(kani::any()) } else { None };
        let resistance = if kani::any() { Some(kani::any()) } else { None };
        let atr = if kani::any() { Some(kani::any()) } else { None };
        let sentiment: f64 = kani::any();
        let sentiment_sma: f64 = kani::any();
        let sample_count: u64 = kani::any();
        let effective_sample_size = f64::from(kani::any::<f32>());
        let sample_variance = if kani::any() {
            Some(f64::from(kani::any::<f32>()))
        } else {
            None
        };
        let news_sentiment = if kani::any() { Some(kani::any()) } else { None };
        let social_sentiment = if kani::any() { Some(kani::any()) } else { None };

        let res = compute_opportunity_v3(&OpportunityV3Inputs {
            price,
            support,
            resistance,
            atr,
            sentiment,
            sentiment_sma,
            sample_count,
            effective_sample_size,
            sample_variance,
            news_sentiment,
            social_sentiment,
            sentiment_z_score: None,
            rvol: None,
            vix_price: None,
            pe_relative: None,
            et_hour: None,
            days_to_earnings: None,
            trailing_lead_r: None,
        });

        assert!(res.score.is_finite() && res.score >= 0.0 && res.score <= 100.0);
        assert!(res.items.len() <= 5);
        assert_eq!(res.class.is_buy_signal(), res.score >= 50.0);

        let low_sample = sample_count < MIN_SENTIMENT_POSTS
            || !effective_sample_size.is_finite()
            || effective_sample_size < MIN_EFFECTIVE_SAMPLE_SIZE;
        let mut expected_pct_int: i32 = 0;
        let mut saw_near_resistance = false;
        for &item in &res.items {
            expected_pct_int += item.points_v3_pct();
            assert!(item != ChecklistItem::BullishSentimentDivergence);
            assert!(item != ChecklistItem::CrowdedSentimentPenalty);
            if item == ChecklistItem::PriceNearResistance {
                saw_near_resistance = true;
            }
            if low_sample {
                assert!(item != ChecklistItem::BullishSentimentCrossoverPositiveSma);
                assert!(item != ChecklistItem::BullishSentimentCrossoverNegativeSma);
            }
        }
        assert_eq!(res.score, expected_pct_int.clamp(0, 100) as f64);
        if res.class == OpportunityClass::CautionOverbought {
            assert!(saw_near_resistance && res.score < 30.0);
        }
        if res.strategy_kind.is_bearish() {
            assert_eq!(res.class, OpportunityClass::CautionOverbought);
            assert!(saw_near_resistance);
        }
    }

    #[kani::proof]
    #[kani::unwind(8)]
    #[kani::stub(sqrt_nonneg, stub_sqrt_nonneg)]
    fn verify_compute_opportunity_v3_shocks_and_valuation() {
        let strong_core: bool = kani::any();
        let (
            price,
            support,
            resistance,
            sentiment,
            sentiment_sma,
            sample_count,
            eff_n,
            news,
            social,
        ) = if strong_core {
            (
                Some(100.0),
                Some(100.0),
                Some(120.0),
                0.5,
                0.1,
                10_u64,
                8.0,
                Some(0.3),
                Some(0.3),
            )
        } else {
            (None, None, None, 0.0, 0.0, 0_u64, 0.0, None, None)
        };

        let sentiment_z_score = if kani::any() { Some(kani::any()) } else { None };
        let rvol = if kani::any() { Some(kani::any()) } else { None };
        let pe_relative = if kani::any() {
            SectorRelativeScore::from_stored(kani::any())
        } else {
            None
        };

        let res = compute_opportunity_v3(&OpportunityV3Inputs {
            price,
            support,
            resistance,
            atr: None,
            sentiment,
            sentiment_sma,
            sample_count,
            effective_sample_size: eff_n,
            sample_variance: None,
            news_sentiment: news,
            social_sentiment: social,
            sentiment_z_score,
            rvol,
            vix_price: None,
            pe_relative,
            et_hour: None,
            days_to_earnings: None,
            trailing_lead_r: None,
        });

        assert!(res.score.is_finite() && res.score >= 0.0 && res.score <= 100.0);
        assert!(res.items.len() <= 6);
        assert_eq!(res.class.is_buy_signal(), res.score >= 50.0);

        let mut expected_pct_int: i32 = 0;
        for &item in &res.items {
            expected_pct_int += item.points_v3_pct();
            assert!(item != ChecklistItem::BullishSentimentDivergence);
        }
        assert_eq!(res.score, expected_pct_int.clamp(0, 100) as f64);
    }

    #[kani::proof]
    #[kani::unwind(9)]
    #[kani::stub(sqrt_nonneg, stub_sqrt_nonneg)]
    fn verify_compute_opportunity_v3_regime_and_guards() {
        let strong_core: bool = kani::any();
        let (
            price,
            support,
            resistance,
            sentiment,
            sentiment_sma,
            sample_count,
            eff_n,
            news,
            social,
        ) = if strong_core {
            (
                Some(100.0),
                Some(100.0),
                Some(120.0),
                0.5,
                0.1,
                10_u64,
                8.0,
                Some(0.3),
                Some(0.3),
            )
        } else {
            (None, None, None, 0.0, 0.0, 0_u64, 0.0, None, None)
        };

        let vix_price = if kani::any() { Some(kani::any()) } else { None };
        let et_hour = if kani::any() {
            Some(kani::any::<u32>() % 24)
        } else {
            None
        };
        let days_to_earnings = if kani::any() {
            Some(kani::any::<i32>())
        } else {
            None
        };
        let trailing_lead_r = if kani::any() { Some(kani::any()) } else { None };

        let res = compute_opportunity_v3(&OpportunityV3Inputs {
            price,
            support,
            resistance,
            atr: None,
            sentiment,
            sentiment_sma,
            sample_count,
            effective_sample_size: eff_n,
            sample_variance: None,
            news_sentiment: news,
            social_sentiment: social,
            sentiment_z_score: None,
            rvol: None,
            vix_price,
            pe_relative: None,
            et_hour,
            days_to_earnings,
            trailing_lead_r,
        });

        assert!(res.score.is_finite() && res.score >= 0.0 && res.score <= 100.0);
        assert!(res.items.len() <= 7);
        assert_eq!(res.class.is_buy_signal(), res.score >= 50.0);

        let mut expected_pct_int: i32 = 0;
        let mut saw_pre_earnings = false;
        let mut saw_non_leading = false;
        for &item in &res.items {
            expected_pct_int += item.points_v3_pct();
            assert!(item != ChecklistItem::BullishSentimentDivergence);
            if item == ChecklistItem::PreEarningsWindowPenalty {
                saw_pre_earnings = true;
            }
            if item == ChecklistItem::NonLeadingSentimentPenalty {
                saw_non_leading = true;
            }
        }
        assert_eq!(res.score, expected_pct_int.clamp(0, 100) as f64);

        let expect_pre_earnings =
            matches!(days_to_earnings, Some(d) if (0..=V3_PRE_EARNINGS_GUARD_DAYS).contains(&d));
        assert_eq!(saw_pre_earnings, expect_pre_earnings);

        let expect_non_leading =
            matches!(trailing_lead_r, Some(r) if r.is_finite() && r < V3_MIN_LEAD_CORRELATION);
        assert_eq!(saw_non_leading, expect_non_leading);
    }

    #[kani::proof]
    #[kani::unwind(7)]
    fn verify_apply_signal_cooldown_enforces_open_and_spacing() {
        let raw: [bool; 6] = [
            kani::any(),
            kani::any(),
            kani::any(),
            kani::any(),
            kani::any(),
            kani::any(),
        ];
        let open: [bool; 6] = [
            kani::any(),
            kani::any(),
            kani::any(),
            kani::any(),
            kani::any(),
            kani::any(),
        ];
        let cooldown: usize = kani::any();
        kani::assume(cooldown <= 4);

        let emitted = apply_signal_cooldown(&raw, &open, cooldown);
        assert_eq!(emitted.len(), 6);

        let mut prev_emit: Option<usize> = None;
        for i in 0..6 {
            if emitted[i] {
                assert!(raw[i] && open[i]);
                if let Some(prev) = prev_emit {
                    let mut open_between = 0usize;
                    for j in (prev + 1)..=i {
                        if open[j] {
                            open_between += 1;
                        }
                    }
                    assert!(open_between >= cooldown);
                }
                prev_emit = Some(i);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    #[kani::stub(sqrt_nonneg, stub_sqrt_nonneg)]
    fn verify_triple_barrier_safety_and_path_awareness() {
        let buy_signal: bool = kani::any();
        let curr_opt = if kani::any() {
            Some(f64::from(kani::any::<f32>()))
        } else {
            None
        };
        let vol_opt = if kani::any() {
            Some(f64::from(kani::any::<f32>()))
        } else {
            None
        };
        let fp1 = f64::from(kani::any::<f32>());
        let fp2 = f64::from(kani::any::<f32>());

        let eval = evaluate_triple_barrier(
            buy_signal,
            curr_opt,
            vol_opt,
            2,
            TRIPLE_BARRIER_UP_MULT,
            TRIPLE_BARRIER_DOWN_MULT,
            TRIPLE_BARRIER_MIN_MOVE,
            &[fp1, fp2],
        );

        assert!(eval.bars_observed <= 2);
        if let Some(ret) = eval.realized_return_pct {
            assert!(ret.is_finite());
        }
        if let Some(bp) = eval.barrier_pct {
            assert!(bp.is_finite() && bp > 0.0);
        }

        let valid_curr = matches!(curr_opt, Some(p) if p.is_finite() && p > 0.0);
        if !buy_signal || !valid_curr {
            assert_eq!(eval.quality, SignalQuality::Pending);
            assert_eq!(eval.bars_observed, 0);
            return;
        }
        let curr = curr_opt.unwrap();
        if eval.quality == SignalQuality::Good {
            // A Good signal must have hit a strictly positive forward price above entry.
            assert!((fp1.is_finite() && fp1 > curr) || (fp2.is_finite() && fp2 > curr));
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn verify_evaluate_signal_quality_monotonicity() {
        let curr: f64 = kani::any();
        let threshold: f64 = kani::any();
        let fp1: f64 = kani::any();
        let fp2: f64 = kani::any();
        let fp2_higher: f64 = kani::any();

        kani::assume(curr.is_finite() && curr > 0.0);
        kani::assume(fp2.is_finite() && fp2_higher.is_finite() && fp2_higher >= fp2);

        let q = evaluate_signal_quality_with_threshold(true, Some(curr), threshold, &[fp1, fp2]);
        let q_higher =
            evaluate_signal_quality_with_threshold(true, Some(curr), threshold, &[fp1, fp2_higher]);
        if q == SignalQuality::Good {
            assert_eq!(q_higher, SignalQuality::Good);
        }
    }

    #[kani::proof]
    fn verify_refine_strategy_preserves_directional_polarity() {
        let class = match kani::any::<u8>() % 5 {
            0 => OpportunityClass::StrongBuy,
            1 => OpportunityClass::Accumulate,
            2 => OpportunityClass::HoldNeutral,
            3 => OpportunityClass::NoSetup,
            _ => OpportunityClass::CautionOverbought,
        };
        let vix = if kani::any() { Some(kani::any()) } else { None };
        let regime = match kani::any::<u8>() % 5 {
            0 => Some(VolatilityRegime::Low),
            1 => Some(VolatilityRegime::Normal),
            2 => Some(VolatilityRegime::Elevated),
            3 => Some(VolatilityRegime::Extreme),
            _ => None,
        };
        let iv_edge = match kani::any::<u8>() % 4 {
            0 => Some(VolPricingEdge::CheapIv),
            1 => Some(VolPricingEdge::FairIv),
            2 => Some(VolPricingEdge::RichIv),
            _ => None,
        };
        let strat = refine_strategy_with_volatility_and_iv(class, vix, regime, iv_edge);
        match class {
            OpportunityClass::StrongBuy | OpportunityClass::Accumulate => {
                assert!(strat.is_bullish());
            }
            OpportunityClass::CautionOverbought => {
                assert!(strat.is_bearish());
            }
            OpportunityClass::HoldNeutral => {
                assert_eq!(strat, OpportunityStrategy::HoldOrSellCoveredCalls);
            }
            OpportunityClass::NoSetup => {
                assert_eq!(strat, OpportunityStrategy::StandAside);
            }
        }
    }
}

#[cfg(test)]
mod iv_strategy_tests {
    use super::*;

    #[test]
    fn iv_pricing_edge_refines_bullish_and_bearish_strategies() {
        assert_eq!(
            refine_strategy_with_volatility_and_iv(
                OpportunityClass::StrongBuy,
                Some(15.0),
                Some(VolatilityRegime::Normal),
                Some(VolPricingEdge::RichIv),
            ),
            OpportunityStrategy::SellPutCreditSpreads
        );
        assert_eq!(
            refine_strategy_with_volatility_and_iv(
                OpportunityClass::Accumulate,
                Some(20.0),
                Some(VolatilityRegime::Normal),
                Some(VolPricingEdge::CheapIv),
            ),
            OpportunityStrategy::LongCallOption
        );
        assert_eq!(
            refine_strategy_with_volatility_and_iv(
                OpportunityClass::StrongBuy,
                Some(20.0),
                Some(VolatilityRegime::Elevated),
                Some(VolPricingEdge::CheapIv),
            ),
            OpportunityStrategy::LongSharesOrBullCallSpread
        );
        assert_eq!(
            refine_strategy_with_volatility_and_iv(
                OpportunityClass::CautionOverbought,
                Some(16.0),
                Some(VolatilityRegime::Normal),
                Some(VolPricingEdge::RichIv),
            ),
            OpportunityStrategy::SellCallCreditSpreads
        );
        assert_eq!(
            refine_strategy_with_volatility_and_iv(
                OpportunityClass::CautionOverbought,
                Some(28.0),
                Some(VolatilityRegime::Elevated),
                Some(VolPricingEdge::CheapIv),
            ),
            OpportunityStrategy::ProtectLongsOrBuyPuts
        );
    }
}
