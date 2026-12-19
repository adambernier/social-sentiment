//! Leakage-free temporal alignment, MACD, percentile, and correlation math.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MacdPoint {
    pub macd: Option<f64>,
    pub signal: Option<f64>,
    pub hist: Option<f64>,
}

/// Qualitative correlation strength bucket.
pub fn correlation_strength(correlation: Option<f64>) -> Option<&'static str> {
    let val = correlation?;
    if !val.is_finite() {
        return None;
    }
    let absolute = val.abs();
    Some(if absolute < 0.20 {
        "weak"
    } else if absolute < 0.40 {
        "moderate"
    } else {
        "strong"
    })
}

/// Find the `lag`-th strictly later stock close index for a single factor close
/// timestamp (`stock_ends[idx] > factor_end`).
///
/// Precondition: `stock_ends` is sorted in non-decreasing order.
#[inline]
pub fn align_single_factor(factor_end: i64, stock_ends: &[i64], lag: usize) -> Option<usize> {
    let first_later = stock_ends.partition_point(|stock_end| *stock_end <= factor_end);
    let target = first_later.checked_add(lag)?;
    (target < stock_ends.len()).then_some(target)
}

/// Pair each factor close timestamp with the `lag`-th strictly later stock close
/// index (`stock_ends[stock_idx] > factor_ends[factor_idx]`).
///
/// Precondition: `stock_ends` is sorted in non-decreasing order.
pub fn align_lagged_indices(
    factor_ends: &[i64],
    stock_ends: &[i64],
    lag: usize,
) -> Vec<(usize, usize)> {
    let mut pairs = Vec::with_capacity(factor_ends.len());
    for (factor_idx, &factor_end) in factor_ends.iter().enumerate() {
        if let Some(target) = align_single_factor(factor_end, stock_ends, lag) {
            pairs.push((factor_idx, target));
        }
    }
    pairs
}

/// Find `(before_idx, after_idx)` strictly bracketing `occurred_at` in a sorted
/// timestamp slice: `sorted_ends[before_idx] < occurred_at < sorted_ends[after_idx]`.
///
/// Precondition: `sorted_ends` is sorted in non-decreasing order.
pub fn next_close_bracket(sorted_ends: &[i64], occurred_at: i64) -> Option<(usize, usize)> {
    let before_index = sorted_ends.partition_point(|&ts| ts < occurred_at);
    let after_index = sorted_ends.partition_point(|&ts| ts <= occurred_at);
    if before_index == 0 || after_index >= sorted_ends.len() {
        return None;
    }
    Some((before_index - 1, after_index))
}

/// Nearest-rank percentile over a sorted slice, panic-free for all `f64` fractions.
pub fn percentile(sorted: &[f64], fraction: f64) -> f64 {
    if sorted.is_empty() || !fraction.is_finite() {
        return 0.0;
    }
    let clamped = fraction.clamp(0.0, 1.0);
    let max_idx = sorted.len() - 1;
    // `(max_idx as f64) * clamped` is always finite and `>= 0.0`, where `as usize`
    // truncates toward zero identically to `.floor() as usize`.
    let index = ((max_idx as f64) * clamped) as usize;
    sorted[index.min(max_idx)]
}

pub fn sma(seq: &[Option<f64>], i: usize, period: usize) -> Option<f64> {
    if period == 0 || i + 1 < period || i >= seq.len() {
        return None;
    }
    let window = &seq[i + 1 - period..=i];
    let mut sum = 0.0;
    for &val in window {
        match val {
            Some(v) if v.is_finite() => sum += v,
            _ => return None,
        }
    }
    let mean = sum / period as f64;
    mean.is_finite().then_some(mean)
}

/// Compute carry-forward sentiment MACD `(fast SMA - slow SMA, signal SMA, histogram)`.
pub fn compute_sentiment_macd(
    indices: &[Option<f64>],
    fast: usize,
    slow: usize,
    signal: usize,
) -> Vec<MacdPoint> {
    let n = indices.len();
    if n == 0 {
        return Vec::new();
    }

    let mut filled = Vec::with_capacity(n);
    let mut last = None;
    for &v in indices {
        if v.is_some() {
            last = v;
        }
        filled.push(last);
    }

    let mut macd_line = Vec::with_capacity(n);
    for i in 0..n {
        let f = sma(&filled, i, fast);
        let s = sma(&filled, i, slow);
        macd_line.push(match (f, s) {
            (Some(f_val), Some(s_val)) => {
                let diff = f_val - s_val;
                diff.is_finite().then_some(diff)
            }
            _ => None,
        });
    }

    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let sig = sma(&macd_line, i, signal);
        let m = macd_line[i];
        let hist = match (m, sig) {
            (Some(m_val), Some(sig_val)) => {
                let diff = m_val - sig_val;
                diff.is_finite().then_some(diff)
            }
            _ => None,
        };
        out.push(MacdPoint {
            macd: m,
            signal: sig,
            hist,
        });
    }
    out
}

/// Square root restricted to finite non-negative inputs (`x >= 0.0`).
#[inline]
pub fn sqrt_nonneg(x: f64) -> f64 {
    debug_assert!(x.is_finite() && x >= 0.0);
    x.sqrt()
}

/// Compute Pearson correlation (clamped to `[-1.0, 1.0]`) and OLS beta (`cov / var_x`).
pub fn pearson_and_beta(
    pairs: &[(f64, f64)],
    minimum_samples: usize,
) -> (Option<f64>, Option<f64>) {
    if pairs.len() < minimum_samples.max(2) {
        return (None, None);
    }
    if pairs.iter().any(|(x, y)| !x.is_finite() || !y.is_finite()) {
        return (None, None);
    }

    let count = pairs.len() as f64;
    let factor_mean = pairs.iter().map(|(factor, _)| factor).sum::<f64>() / count;
    let stock_mean = pairs.iter().map(|(_, stock)| stock).sum::<f64>() / count;
    if !factor_mean.is_finite() || !stock_mean.is_finite() {
        return (None, None);
    }

    let factor_ss = pairs
        .iter()
        .map(|(factor, _)| (factor - factor_mean).powi(2))
        .sum::<f64>();
    let stock_ss = pairs
        .iter()
        .map(|(_, stock)| (stock - stock_mean).powi(2))
        .sum::<f64>();
    if !factor_ss.is_finite() || !stock_ss.is_finite() || factor_ss <= 0.0 || stock_ss <= 0.0 {
        return (None, None);
    }

    let covariance = pairs
        .iter()
        .map(|(factor, stock)| (factor - factor_mean) * (stock - stock_mean))
        .sum::<f64>();
    if !covariance.is_finite() {
        return (None, None);
    }

    let prod = factor_ss * stock_ss;
    let correlation = if prod.is_finite() && prod > 0.0 {
        let denom = sqrt_nonneg(prod);
        if denom.is_finite() && denom > f64::EPSILON {
            let r = covariance / denom;
            r.is_finite().then_some(r.clamp(-1.0, 1.0))
        } else {
            None
        }
    } else {
        None
    };

    let beta_val = covariance / factor_ss;
    let beta = beta_val.is_finite().then_some(beta_val);

    (correlation, beta)
}

/// Default exponential hourly decay factor for empty sentiment buckets
/// (`0.5^(1/6)` => 6-hour half-life toward neutral `0.0`).
pub const SENTIMENT_HOURLY_DECAY: f64 = 0.8908987181403393;

/// Carry forward bounded sentiment (`[-1, 1]`) across empty hours with exponential
/// decay toward `0.0`, preventing 0-post hours from snapping abruptly to `0.0` and
/// triggering phantom crossovers or divergences.
pub fn decayed_sentiment_series(raw: &[Option<f64>], decay_factor: f64) -> Vec<f64> {
    let decay = if decay_factor.is_finite() {
        decay_factor.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let mut out = Vec::with_capacity(raw.len());
    let mut state = 0.0;
    for &entry in raw {
        state = match entry {
            Some(v) if v.is_finite() => v.clamp(-1.0, 1.0),
            _ => (state * decay).clamp(-1.0, 1.0),
        };
        out.push(state);
    }
    out
}

/// Simple return `(curr - prev) / prev` for strictly positive finite prices.
#[inline]
pub fn simple_return(prev: f64, curr: f64) -> Option<f64> {
    if !prev.is_finite() || !curr.is_finite() || prev <= 0.0 || curr <= 0.0 {
        return None;
    }
    let r = (curr - prev) / prev;
    r.is_finite().then_some(r)
}

/// Sort a slice of finite floats in ascending order using insertion sort
/// (fast for small trailing windows like `<= 24` bars and compact for CBMC).
#[inline]
fn sort_finite_asc(values: &mut [f64]) {
    for i in 1..values.len() {
        let mut j = i;
        while j > 0 && values[j] < values[j - 1] {
            values.swap(j, j - 1);
            j -= 1;
        }
    }
}

/// Compute `(support, resistance)` as the 5th and 95th nearest-rank percentiles
/// of a non-empty slice of finite positive prices.
pub fn support_resistance_band(values: &[f64]) -> Option<(f64, f64)> {
    if values.is_empty() || values.iter().any(|v| !v.is_finite() || *v <= 0.0) {
        return None;
    }
    let mut sorted = values.to_vec();
    sort_finite_asc(&mut sorted);
    let sup = percentile(&sorted, 0.05);
    let res = percentile(&sorted, 0.95);
    Some((sup, res))
}

/// Compute strictly trailing (zero-lookahead) 5th/95th percentile support and resistance
/// over up to `window_open_bars` regular-session hourly prices.
///
/// Returns `None` at index `i` until at least `min_bars` (clamped `>= 1`) finite positive
/// regular-session prices exist in `0..=i`, never falling back to future/global prices.
pub fn trailing_trading_support_resistance(
    prices: &[Option<f64>],
    is_open: &[bool],
    window_open_bars: usize,
    min_bars: usize,
) -> Vec<Option<(f64, f64)>> {
    let n = prices.len().min(is_open.len());
    let mut out = Vec::with_capacity(n);
    if window_open_bars == 0 {
        out.resize(n, None);
        return out;
    }
    let req = min_bars.max(1);
    let mut open_prices: Vec<f64> = Vec::with_capacity(n);

    for i in 0..n {
        if is_open[i] {
            if let Some(p) = prices[i].filter(|v| v.is_finite() && *v > 0.0) {
                open_prices.push(p);
            }
        }
        if open_prices.len() < req {
            out.push(None);
            continue;
        }
        let start = open_prices.len().saturating_sub(window_open_bars);
        out.push(support_resistance_band(&open_prices[start..]));
    }
    out
}

/// Compute strictly trailing sample standard deviation of consecutive regular-session
/// hourly simple returns `(p_t - p_{t-1}) / p_{t-1}` over up to `window_open_bars` returns.
///
/// Returns `None` until at least `min_returns.max(2)` finite returns exist in `0..=i`.
pub fn rolling_hourly_volatility(
    prices: &[Option<f64>],
    is_open: &[bool],
    window_open_bars: usize,
    min_returns: usize,
) -> Vec<Option<f64>> {
    let n = prices.len().min(is_open.len());
    let mut out = Vec::with_capacity(n);
    if window_open_bars < 2 {
        out.resize(n, None);
        return out;
    }
    let req = min_returns.max(2);
    let mut returns: Vec<f64> = Vec::with_capacity(n);
    let mut prev_open_price: Option<f64> = None;

    for i in 0..n {
        if is_open[i] {
            if let Some(p) = prices[i].filter(|v| v.is_finite() && *v > 0.0) {
                if let Some(prev) = prev_open_price {
                    if let Some(r) = simple_return(prev, p) {
                        returns.push(r);
                    }
                }
                prev_open_price = Some(p);
            } else {
                prev_open_price = None;
            }
        } else {
            // Reset across closed/overnight/weekend bars so multi-hour gaps
            // do not inflate intraday 1-hour volatility.
            prev_open_price = None;
        }
        if returns.len() < req {
            out.push(None);
            continue;
        }
        let start = returns.len().saturating_sub(window_open_bars);
        let slice = &returns[start..];
        let count = slice.len() as f64;
        let mean = slice.iter().sum::<f64>() / count;
        if !mean.is_finite() {
            out.push(None);
            continue;
        }
        let ss = slice.iter().map(|r| (r - mean) * (r - mean)).sum::<f64>();
        let var = ss / (count - 1.0);
        if var.is_finite() && var >= 0.0 {
            let sd = sqrt_nonneg(var);
            out.push(sd.is_finite().then_some(sd));
        } else {
            out.push(None);
        }
    }
    out
}

/// Default trailing regular-session hourly bar count for SMA Average True Range (ATR).
pub const DEFAULT_ATR_OPEN_BARS: usize = 14;

/// Minimum regular-session true-range observations before emitting hourly ATR.
pub const DEFAULT_ATR_MIN_BARS: usize = 4;

/// Compute single-bar True Range from finite positive OHLC bounds and an optional
/// previous regular-session close.
#[inline]
pub fn true_range(high: f64, low: f64, prev_close: Option<f64>) -> Option<f64> {
    if !high.is_finite() || !low.is_finite() || high <= 0.0 || low <= 0.0 || low > high {
        return None;
    }
    let hl = high - low;
    let tr = match prev_close.filter(|pc| pc.is_finite() && *pc > 0.0) {
        Some(pc) => hl.max((high - pc).abs()).max((low - pc).abs()),
        None => hl,
    };
    (tr.is_finite() && tr >= 0.0).then_some(tr)
}

/// Compute strictly trailing (zero-lookahead) fixed-window SMA Average True Range (ATR)
/// over regular-session hourly OHLC bars.
///
/// Resets `prev_open_close` across closed/overnight/weekend bars so multi-hour gaps do not
/// inflate intraday hourly ATR, and uses a fixed trailing SMA rather than a recursive EMA
/// so results remain bit-for-bit invariant across display-window switches.
///
/// Returns `None` at index `i` until at least `min_bars.max(1)` valid regular-session
/// true-range samples exist in `0..=i`.
pub fn rolling_hourly_atr(
    highs: &[Option<f64>],
    lows: &[Option<f64>],
    closes: &[Option<f64>],
    is_open: &[bool],
    window_open_bars: usize,
    min_bars: usize,
) -> Vec<Option<f64>> {
    let n = closes.len().min(is_open.len());
    let mut out = Vec::with_capacity(n);
    if window_open_bars == 0 {
        out.resize(n, None);
        return out;
    }
    let req = min_bars.max(1);
    let mut tr_samples: Vec<f64> = Vec::with_capacity(n);
    let mut prev_open_close: Option<f64> = None;

    for i in 0..n {
        if is_open[i] {
            if let Some(close) = closes[i].filter(|v| v.is_finite() && *v > 0.0) {
                let hi = highs
                    .get(i)
                    .copied()
                    .flatten()
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .unwrap_or(close)
                    .max(close);
                let lo = lows
                    .get(i)
                    .copied()
                    .flatten()
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .unwrap_or(close)
                    .min(close);
                if let Some(tr) = true_range(hi, lo, prev_open_close) {
                    tr_samples.push(tr);
                }
                prev_open_close = Some(close);
            } else {
                prev_open_close = None;
            }
        } else {
            prev_open_close = None;
        }
        if tr_samples.len() < req {
            out.push(None);
            continue;
        }
        let start = tr_samples.len().saturating_sub(window_open_bars);
        let slice = &tr_samples[start..];
        let sum: f64 = slice.iter().sum();
        let mean = sum / (slice.len() as f64);
        out.push(mean.is_finite().then_some(mean));
    }
    out
}

/// Pearson correlation with minimum 3 observations (used by API correlation sweeps).
pub fn pearson(pairs: &[(f64, f64)]) -> Option<f64> {
    pearson_and_beta(pairs, 3).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alignment_never_looks_backward() {
        let factors = [10, 20, 30];
        let stocks = [5, 10, 15, 25, 35];
        assert_eq!(
            align_lagged_indices(&factors, &stocks, 0),
            vec![(0, 2), (1, 3), (2, 4)]
        );
        assert_eq!(
            align_lagged_indices(&factors, &stocks, 1),
            vec![(0, 3), (1, 4)]
        );
    }

    #[test]
    fn bracket_strictly_surrounds_event() {
        let closes = [100, 200, 300];
        assert_eq!(next_close_bracket(&closes, 150), Some((0, 1)));
        assert_eq!(next_close_bracket(&closes, 200), Some((0, 2)));
        assert_eq!(next_close_bracket(&closes, 100), None);
        assert_eq!(next_close_bracket(&closes, 300), None);
    }

    #[test]
    fn percentile_clamps_out_of_range_fractions() {
        let sorted = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(percentile(&sorted, 0.5), 2.0);
        assert_eq!(percentile(&sorted, 1.5), 4.0);
        assert_eq!(percentile(&sorted, -0.5), 1.0);
        assert_eq!(percentile(&sorted, f64::NAN), 0.0);
    }

    #[test]
    fn macd_handles_zero_period_without_panic() {
        let res = compute_sentiment_macd(&[Some(0.1), Some(0.2)], 0, 0, 0);
        assert_eq!(res.len(), 2);
        assert!(res
            .iter()
            .all(|p| p.macd.is_none() && p.signal.is_none() && p.hist.is_none()));
    }

    #[test]
    fn decayed_sentiment_decays_smoothly_without_zero_snap() {
        let raw = [Some(-0.4), None, None, Some(0.6)];
        let decayed = decayed_sentiment_series(&raw, 0.5);
        assert_eq!(decayed.len(), 4);
        assert!((decayed[0] - (-0.4)).abs() < 1e-12);
        assert!((decayed[1] - (-0.2)).abs() < 1e-12);
        assert!((decayed[2] - (-0.1)).abs() < 1e-12);
        assert!((decayed[3] - 0.6).abs() < 1e-12);
    }

    #[test]
    fn trailing_trading_sr_ignores_closed_hours_and_never_looks_ahead() {
        // Two closed hours followed by three open hours and one closed hour
        let prices = [
            Some(50.0),
            Some(200.0),
            Some(100.0),
            Some(110.0),
            Some(105.0),
            Some(500.0),
        ];
        let open = [false, false, true, true, true, false];
        let sr = trailing_trading_support_resistance(&prices, &open, 24, 2);
        assert_eq!(sr[0], None);
        assert_eq!(sr[1], None);
        assert_eq!(sr[2], None); // only 1 open bar so far
        assert_eq!(sr[3], Some((100.0, 100.0))); // nearest-rank over [100, 110]
        assert_eq!(sr[4], Some((100.0, 105.0))); // nearest-rank over [100, 105, 110]
        assert_eq!(sr[5], sr[4]); // closed bar at 500.0 is ignored
    }

    #[test]
    fn rolling_hourly_volatility_computes_open_return_stddev() {
        // Overnight gap across closed bar (100 -> 102) must NOT be counted as an intraday 1h return.
        // Adjacent intraday returns: 102 -> 100 (-1.9608%), 100 -> 104 (+4.0%).
        let prices = [
            Some(100.0),
            Some(999.0),
            Some(102.0),
            Some(100.0),
            Some(104.0),
        ];
        let open = [true, false, true, true, true];
        let vol = rolling_hourly_volatility(&prices, &open, 24, 2);
        assert_eq!(vol[0], None);
        assert_eq!(vol[1], None);
        assert_eq!(vol[2], None); // 0 intraday returns so far (reset across closed bar)
        assert_eq!(vol[3], None); // only 1 intraday return so far (102 -> 100)
        assert!(vol[4].is_some_and(|v| v > 0.03 && v < 0.05));
    }

    #[test]
    fn true_range_handles_gaps_and_invalid_inputs() {
        assert_eq!(true_range(105.0, 100.0, None), Some(5.0));
        // Gap up from 98 -> max(105-100=5, |105-98|=7, |100-98|=2) = 7
        assert_eq!(true_range(105.0, 100.0, Some(98.0)), Some(7.0));
        // Gap down from 110 -> max(105-100=5, |105-110|=5, |100-110|=10) = 10
        assert_eq!(true_range(105.0, 100.0, Some(110.0)), Some(10.0));
        // Invalid domains rejected
        assert_eq!(true_range(99.0, 100.0, None), None);
        assert_eq!(true_range(0.0, 0.0, None), None);
        assert_eq!(true_range(f64::NAN, 100.0, Some(100.0)), None);
        assert_eq!(true_range(105.0, -1.0, None), None);
        // Invalid prev_close falls back to high - low
        assert_eq!(true_range(105.0, 100.0, Some(f64::NAN)), Some(5.0));
    }

    #[test]
    fn rolling_hourly_atr_ignores_closed_hours_resets_across_gaps_and_is_zero_lookahead() {
        // Bar 0: open 100..102 (close 101) -> TR = 2.0
        // Bar 1: closed 50..500 -> ignored, resets prev_open_close
        // Bar 2: open 120..124 (close 122) -> gap from 101 must NOT inflate TR; TR = 4.0
        // Bar 3: open 122..126 (close 125) -> prev_open_close = 122 -> TR = 4.0
        // Bar 4: open 100..300 (close 250) -> must NOT affect bars 0..=3
        let highs = [
            Some(102.0),
            Some(500.0),
            Some(124.0),
            Some(126.0),
            Some(300.0),
        ];
        let lows = [
            Some(100.0),
            Some(50.0),
            Some(120.0),
            Some(122.0),
            Some(100.0),
        ];
        let closes = [
            Some(101.0),
            Some(200.0),
            Some(122.0),
            Some(125.0),
            Some(250.0),
        ];
        let open = [true, false, true, true, true];

        let atr = rolling_hourly_atr(&highs, &lows, &closes, &open, 2, 2);
        assert_eq!(atr.len(), 5);
        assert_eq!(atr[0], None); // only 1 TR sample
        assert_eq!(atr[1], None); // closed bar ignored
        assert_eq!(atr[2], Some(3.0)); // mean([2.0, 4.0]) = 3.0
        assert_eq!(atr[3], Some(4.0)); // rolling window of 2: mean([4.0, 4.0]) = 4.0

        // Perturb bar 4 and verify bars 0..=3 are unchanged
        let highs_b = [
            Some(102.0),
            Some(500.0),
            Some(124.0),
            Some(126.0),
            Some(999.0),
        ];
        let atr_b = rolling_hourly_atr(&highs_b, &lows, &closes, &open, 2, 2);
        assert_eq!(&atr[..4], &atr_b[..4]);
    }

    #[test]
    fn rolling_hourly_atr_falls_back_to_close_when_high_low_missing() {
        let highs = [None, None];
        let lows = [None, None];
        let closes = [Some(100.0), Some(103.0)];
        let open = [true, true];
        let atr = rolling_hourly_atr(&highs, &lows, &closes, &open, 14, 2);
        assert_eq!(atr[0], None);
        // Bar 0: TR = 0.0 (close=high=low=100), Bar 1: TR = |103-100| = 3.0 -> mean = 1.5
        assert_eq!(atr[1], Some(1.5));
    }

    #[test]
    fn sqrt_nonneg_satisfies_kani_stub_contract() {
        assert_eq!(sqrt_nonneg(0.0), 0.0);
        for x in [1e-12_f64, 0.25, 1.0, 4.0, 1e6, 1e100] {
            let y = sqrt_nonneg(x);
            assert!(y.is_finite() && y >= 0.0);
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_align_single_factor_strictly_prevents_lookahead() {
        let factor_end: i64 = kani::any();
        let stocks: [i64; 6] = [
            kani::any(),
            kani::any(),
            kani::any(),
            kani::any(),
            kani::any(),
            kani::any(),
        ];
        let lag: usize = kani::any();

        // Precondition: stock timestamps are sorted non-decreasingly.
        kani::assume(
            stocks[0] <= stocks[1]
                && stocks[1] <= stocks[2]
                && stocks[2] <= stocks[3]
                && stocks[3] <= stocks[4]
                && stocks[4] <= stocks[5],
        );

        if let Some(si) = align_single_factor(factor_end, &stocks, lag) {
            assert!(si < stocks.len());
            // Zero-lookahead theorem: stock close is strictly after factor close.
            assert!(factor_end < stocks[si]);
        }
    }

    #[kani::proof]
    fn verify_next_close_bracket_strictly_brackets_event() {
        let closes: [i64; 4] = [kani::any(), kani::any(), kani::any(), kani::any()];
        let occurred_at: i64 = kani::any();

        kani::assume(closes[0] <= closes[1] && closes[1] <= closes[2] && closes[2] <= closes[3]);

        if let Some((bi, ai)) = next_close_bracket(&closes, occurred_at) {
            assert!(bi < ai);
            assert!(ai < closes.len());
            assert!(closes[bi] < occurred_at);
            assert!(occurred_at < closes[ai]);
        }
    }

    #[kani::proof]
    fn verify_percentile_panic_free_and_within_range() {
        let sorted: [f64; 4] = [kani::any(), kani::any(), kani::any(), kani::any()];
        let fraction: f64 = kani::any();

        kani::assume(sorted.iter().all(|v| v.is_finite()));
        kani::assume(sorted[0] <= sorted[1] && sorted[1] <= sorted[2] && sorted[2] <= sorted[3]);

        let result = percentile(&sorted, fraction);
        if fraction.is_finite() {
            assert!(result >= sorted[0] && result <= sorted[3]);
        } else {
            assert_eq!(result, 0.0);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_sma_panic_free_and_finite() {
        let seq: [Option<f64>; 4] = [
            if kani::any() { Some(kani::any()) } else { None },
            if kani::any() { Some(kani::any()) } else { None },
            if kani::any() { Some(kani::any()) } else { None },
            if kani::any() { Some(kani::any()) } else { None },
        ];
        let i: usize = kani::any();
        let period: usize = kani::any();
        kani::assume(i <= 5 && period <= 5);

        if let Some(mean) = sma(&seq, i, period) {
            assert!(period > 0 && i < seq.len() && i + 1 >= period);
            assert!(mean.is_finite());
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_sentiment_macd_structural_invariant() {
        let indices: [Option<f64>; 4] = [
            if kani::any() { Some(kani::any()) } else { None },
            if kani::any() { Some(kani::any()) } else { None },
            if kani::any() { Some(kani::any()) } else { None },
            if kani::any() { Some(kani::any()) } else { None },
        ];

        let out = compute_sentiment_macd(&indices, 2, 3, 2);
        assert_eq!(out.len(), indices.len());
        for pt in out {
            if let Some(m) = pt.macd {
                assert!(m.is_finite());
            }
            if let Some(s) = pt.signal {
                assert!(s.is_finite());
            }
            if let Some(h) = pt.hist {
                assert!(h.is_finite());
                assert!(pt.macd.is_some() && pt.signal.is_some());
            }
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
    #[kani::unwind(5)]
    fn verify_pearson_and_beta_rejects_short_or_non_finite() {
        let pairs: [(f64, f64); 2] = [(kani::any(), kani::any()), (kani::any(), kani::any())];
        // Fewer than minimum_samples (3) always returns (None, None).
        assert_eq!(pearson_and_beta(&pairs, 3), (None, None));

        // Any non-finite entry always returns (None, None).
        let bad = [(f64::NAN, 1.0), (2.0, 3.0), (4.0, 5.0)];
        assert_eq!(pearson_and_beta(&bad, 3), (None, None));
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn verify_decayed_sentiment_series_bounded_and_finite() {
        let raw: [Option<f64>; 4] = [
            if kani::any() { Some(kani::any()) } else { None },
            if kani::any() { Some(kani::any()) } else { None },
            if kani::any() { Some(kani::any()) } else { None },
            if kani::any() { Some(kani::any()) } else { None },
        ];
        let decay: f64 = kani::any();

        let out = decayed_sentiment_series(&raw, decay);
        assert_eq!(out.len(), raw.len());
        for v in out {
            assert!(v.is_finite());
            assert!((-1.0..=1.0).contains(&v));
        }
    }

    #[allow(dead_code)]
    fn stub_support_resistance_band(values: &[f64]) -> Option<(f64, f64)> {
        // Sound O(1) contract for slices of length <= 2 used by the zero-lookahead proof
        // (full multi-element ordering is discharged by `verify_support_resistance_band_ordered_and_bounded`).
        match values {
            [a] if a.is_finite() && *a > 0.0 => Some((*a, *a)),
            [a, b] if a.is_finite() && b.is_finite() && *a > 0.0 && *b > 0.0 => {
                if a <= b {
                    Some((*a, *b))
                } else {
                    Some((*b, *a))
                }
            }
            _ => None,
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn verify_support_resistance_band_ordered_and_bounded() {
        let a = f64::from(kani::any::<f32>());
        let b = f64::from(kani::any::<f32>());
        let c = f64::from(kani::any::<f32>());
        let vals = [a, b, c];
        let res = support_resistance_band(&vals);
        if vals.iter().any(|v| !v.is_finite() || *v <= 0.0) {
            assert_eq!(res, None);
        } else {
            let (sup, resist) = res.expect("valid positive finite slice");
            assert!(sup.is_finite() && resist.is_finite());
            assert!(sup > 0.0 && sup <= resist);
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    #[kani::stub(support_resistance_band, stub_support_resistance_band)]
    fn verify_trailing_trading_sr_ordered_and_zero_lookahead() {
        let p0_u: u8 = kani::any();
        let p1_u: u8 = kani::any();
        let p2_u: u8 = kani::any();
        let open: [bool; 3] = [kani::any(), kani::any(), kani::any()];

        let prices = [
            Some(f64::from(p0_u)),
            Some(f64::from(p1_u)),
            Some(f64::from(p2_u)),
        ];

        let sr = trailing_trading_support_resistance(&prices, &open, 2, 2);
        assert_eq!(sr.len(), 3);
        // Bar 0 can never have 2 open bars (zero-lookahead into future bars 1..3).
        assert_eq!(sr[0], None);
        // Bar 1 can emit iff both bar 0 and bar 1 are open positive prices, independent of bar 2.
        let bar0_ok = open[0] && p0_u > 0;
        let bar1_ok = open[1] && p1_u > 0;
        if bar0_ok && bar1_ok {
            let (lo, hi) = if p0_u <= p1_u {
                (f64::from(p0_u), f64::from(p1_u))
            } else {
                (f64::from(p1_u), f64::from(p0_u))
            };
            assert_eq!(sr[1], Some((lo, hi)));
        } else {
            assert_eq!(sr[1], None);
        }

        if let Some((sup, res)) = sr[2] {
            assert!(sup.is_finite() && sup > 0.0);
            assert!(res.is_finite() && res > 0.0);
            assert!(sup <= res);
        }
    }

    #[allow(dead_code)]
    fn stub_simple_return(prev: f64, curr: f64) -> Option<f64> {
        if !prev.is_finite() || !curr.is_finite() || prev <= 0.0 || curr <= 0.0 {
            return None;
        }
        if kani::any() {
            let r: f32 = kani::any();
            kani::assume(r.is_finite());
            Some(f64::from(r))
        } else {
            None
        }
    }

    #[kani::proof]
    fn verify_simple_return_finite_and_domain_safe() {
        let prev = f64::from(kani::any::<f32>());
        let curr = f64::from(kani::any::<f32>());
        let res = simple_return(prev, curr);
        if !prev.is_finite() || !curr.is_finite() || prev <= 0.0 || curr <= 0.0 {
            assert_eq!(res, None);
        } else if let Some(r) = res {
            assert!(r.is_finite());
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    #[kani::stub(sqrt_nonneg, stub_sqrt_nonneg)]
    #[kani::stub(simple_return, stub_simple_return)]
    fn verify_rolling_hourly_volatility_nonneg_and_zero_lookahead() {
        let p0: f32 = kani::any();
        let p1: f32 = kani::any();
        let p2: f32 = kani::any();
        let open = [true, true, true];
        let prices = [
            Some(f64::from(p0)),
            Some(f64::from(p1)),
            Some(f64::from(p2)),
        ];
        let vol = rolling_hourly_volatility(&prices, &open, 2, 2);
        assert_eq!(vol.len(), 3);
        assert_eq!(vol[0], None);
        assert_eq!(vol[1], None);
        if let Some(v) = vol[2] {
            assert!(v.is_finite() && v >= 0.0);
        }
    }

    #[kani::proof]
    fn verify_true_range_nonneg_and_domain_safe() {
        let high = f64::from(kani::any::<f32>());
        let low = f64::from(kani::any::<f32>());
        let prev_close = if kani::any() {
            Some(f64::from(kani::any::<f32>()))
        } else {
            None
        };
        let res = true_range(high, low, prev_close);
        if !high.is_finite() || !low.is_finite() || high <= 0.0 || low <= 0.0 || low > high {
            assert_eq!(res, None);
        } else if let Some(tr) = res {
            assert!(tr.is_finite() && tr >= 0.0);
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn verify_rolling_hourly_atr_nonneg_and_zero_lookahead() {
        let c0: u8 = kani::any();
        let r0: u8 = kani::any();
        let c1: u8 = kani::any();
        let r1: u8 = kani::any();
        let c2: u8 = kani::any();
        let r2: u8 = kani::any();
        let open: [bool; 3] = [kani::any(), kani::any(), kani::any()];

        let make_bar = |c: u8, r: u8| -> (f64, f64, f64) {
            let cf = f64::from(c) + 1.0;
            let rf = f64::from(r);
            let lo = (cf - rf).max(0.5);
            let hi = cf + rf;
            (hi, lo, cf)
        };

        let (h0, l0, cl0) = make_bar(c0, r0);
        let (h1, l1, cl1) = make_bar(c1, r1);
        let (h2, l2, cl2) = make_bar(c2, r2);

        let atr = rolling_hourly_atr(
            &[Some(h0), Some(h1), Some(h2)],
            &[Some(l0), Some(l1), Some(l2)],
            &[Some(cl0), Some(cl1), Some(cl2)],
            &open,
            2,
            2,
        );

        assert_eq!(atr.len(), 3);
        assert_eq!(atr[0], None);
        // Zero-lookahead: bar 1 depends solely on bars 0..=1, never on bar 2.
        if open[0] && open[1] {
            let tr0 = true_range(h0, l0, None).expect("valid bar 0");
            let tr1 = true_range(h1, l1, Some(cl0)).expect("valid bar 1");
            let expected = (tr0 + tr1) / 2.0;
            assert_eq!(atr[1], Some(expected));
        } else {
            assert_eq!(atr[1], None);
        }
        if let Some(v) = atr[2] {
            assert!(v.is_finite() && v >= 0.0);
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    #[kani::stub(sqrt_nonneg, stub_sqrt_nonneg)]
    fn verify_pearson_and_beta_bounds_and_domain_safety() {
        let x0: f32 = kani::any();
        let y0: f32 = kani::any();
        let x1: f32 = kani::any();
        let y1: f32 = kani::any();
        let pairs = [
            (f64::from(x0), f64::from(y0)),
            (f64::from(x1), f64::from(y1)),
        ];

        let (r_opt, beta_opt) = pearson_and_beta(&pairs, 2);
        if let Some(r) = r_opt {
            assert!(r.is_finite());
            assert!((-1.0..=1.0).contains(&r));
        }
        if let Some(b) = beta_opt {
            assert!(b.is_finite());
        }
    }
}
