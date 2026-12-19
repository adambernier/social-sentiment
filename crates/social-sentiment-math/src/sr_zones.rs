//! Strictly causal (zero-lookahead) Support & Resistance zone engines.
//!
//! Provides three complementary structural models that share the same output type
//! ([`SrSnapshot`]) and preserve the strict zero-lookahead invariant: every snapshot
//! at bar `i` is a pure function of `bars[0..=i]` and regular-session state.
//!
//! 1. [`dc_pivot_zones_series`]: Directional-Change (ATR-reversal) clustered pivot zones
//!    with weighted-average merging, debounced touch counting, and close-based role reversal.
//! 2. [`tpo_kde_zones_series`]: Time-decayed Market Profile (TPO) smoothed with a 3-tap
//!    triangular kernel to extract Value Area (`VAL`/`VAH`), `POC`, and local density peaks.
//! 3. [`prior_session_hl_series`]: Completed prior-day / prior-week high/low levels
//!    (`PDH`/`PDL`/`PWH`/`PWL`) with natural role reversal.

/// Default ATR reversal multiplier (`1.5 * ATR`) to confirm a Directional-Change swing.
pub const DC_REVERSAL_ATR_MULT: f64 = 1.5;

/// Default ATR distance multiplier (`0.75 * ATR`) to merge nearby same-role pivots.
pub const DC_MERGE_ATR_MULT: f64 = 0.75;

/// Default ATR half-width multiplier (`0.5 * ATR`) for zone thickness and proximity padding.
pub const DC_ZONE_HALF_ATR_MULT: f64 = 0.5;

/// Default cap on simultaneously active Directional-Change zones.
pub const DC_MAX_ACTIVE_ZONES: usize = 10;

/// Default trailing regular-session bar window (~10 trading days) for TPO/KDE profiles.
pub const TPO_WINDOW_OPEN_BARS: usize = 70;

/// Minimum regular-session bars (~2 trading days) before emitting TPO/KDE levels.
pub const TPO_MIN_OPEN_BARS: usize = 14;

/// Exponential per-open-bar time decay applied from newest to oldest in TPO/KDE profiles.
pub const TPO_DECAY_PER_BAR: f64 = 0.985;

/// Default histogram resolution for TPO/KDE price-density estimation.
pub const TPO_NUM_BINS: usize = 32;

/// Target cumulative mass fraction (`70%`) for Value Area expansion around `POC`.
pub const TPO_VALUE_AREA_MASS: f64 = 0.70;

/// Nearest causal support and resistance levels (with touch/strength count) at a bar.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SrSnapshot {
    pub support: Option<f64>,
    pub support_touches: u32,
    pub resistance: Option<f64>,
    pub resistance_touches: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZoneRole {
    Support,
    Resistance,
}

#[derive(Debug, Clone, Copy)]
struct ActiveZone {
    role: ZoneRole,
    center: f64,
    weight: u32,
    touches: u32,
    price_inside: bool,
}

#[derive(Debug, Clone, Copy)]
enum DcTrend {
    Empty,
    Init { ext_high: f64, ext_low: f64 },
    Up { ext_high: f64 },
    Down { ext_low: f64 },
}

/// Sanitize a single bar's OHLC tuple into `(low, high, close)` guaranteeing
/// `0.0 < low <= close <= high`, falling back to `close` when `high`/`low` is missing.
#[inline]
fn sanitize_bar(
    high: Option<f64>,
    low: Option<f64>,
    close: Option<f64>,
) -> Option<(f64, f64, f64)> {
    let cl = close.filter(|v| v.is_finite() && *v > 0.0)?;
    let hi = high
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(cl)
        .max(cl);
    let lo = low
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(cl)
        .min(cl);
    if !hi.is_finite() || !lo.is_finite() || lo <= 0.0 || lo > hi {
        return None;
    }
    Some((lo, hi, cl))
}

#[inline]
fn valid_atr(atrs: &[Option<f64>], i: usize) -> Option<f64> {
    atrs.get(i)
        .copied()
        .flatten()
        .filter(|a| a.is_finite() && *a > 0.0)
}

#[inline]
fn clamped_atr_width(
    ref_price: f64,
    atr: Option<f64>,
    mult: f64,
    min_pct: f64,
    max_pct: f64,
    fallback_pct: f64,
) -> f64 {
    match atr {
        Some(a) => {
            let scaled = a * mult;
            let lo = ref_price * min_pct;
            let hi = ref_price * max_pct;
            if scaled.is_finite() && lo.is_finite() && hi.is_finite() && lo <= hi {
                scaled.max(lo).min(hi)
            } else {
                ref_price * fallback_pct
            }
        }
        None => ref_price * fallback_pct,
    }
}

#[inline]
fn zone_half_width(center: f64, atr: Option<f64>) -> f64 {
    clamped_atr_width(center, atr, DC_ZONE_HALF_ATR_MULT, 0.003, 0.03, 0.01)
}

#[inline]
fn merge_dist(pivot: f64, atr: Option<f64>) -> f64 {
    clamped_atr_width(pivot, atr, DC_MERGE_ATR_MULT, 0.005, 0.04, 0.015)
}

#[inline]
fn reversal_theta(close: f64, atr: Option<f64>) -> f64 {
    clamped_atr_width(close, atr, DC_REVERSAL_ATR_MULT, 0.008, 0.08, 0.025)
}

/// Select nearest support (`<= close + pad`) and nearest resistance (`>= close - pad`,
/// and `>= support` when support is present) from candidate `(price, strength)` pairs.
fn select_nearest_candidates(candidates: &[(f64, u32)], close: f64, pad: f64) -> SrSnapshot {
    let mut support: Option<(f64, u32)> = None;
    let sup_limit = close + pad;
    let res_limit = close - pad;

    if sup_limit.is_finite() {
        for &(level, strength) in candidates {
            if !level.is_finite() || level <= 0.0 || level > sup_limit {
                continue;
            }
            match support {
                None => support = Some((level, strength)),
                Some((best, best_s)) if level > best || (level == best && strength > best_s) => {
                    support = Some((level, strength));
                }
                _ => {}
            }
        }
    }

    let mut resistance: Option<(f64, u32)> = None;
    if res_limit.is_finite() {
        let min_res = match support {
            Some((sup, _)) => res_limit.max(sup),
            None => res_limit,
        };
        for &(level, strength) in candidates {
            if !level.is_finite() || level <= 0.0 || level < min_res {
                continue;
            }
            match resistance {
                None => resistance = Some((level, strength)),
                Some((best, best_s)) if level < best || (level == best && strength > best_s) => {
                    resistance = Some((level, strength));
                }
                _ => {}
            }
        }
    }

    SrSnapshot {
        support: support.map(|(p, _)| p),
        support_touches: support.map_or(0, |(_, t)| t),
        resistance: resistance.map(|(p, _)| p),
        resistance_touches: resistance.map_or(0, |(_, t)| t),
    }
}

fn confirm_dc_pivot(
    zones: &mut Vec<ActiveZone>,
    role: ZoneRole,
    level: f64,
    atr: Option<f64>,
    close: f64,
    max_zones: usize,
) {
    if !level.is_finite() || level <= 0.0 {
        return;
    }
    let threshold = merge_dist(level, atr);
    let mut best_match: Option<(usize, f64)> = None;
    for (idx, z) in zones.iter().enumerate() {
        if z.role != role {
            continue;
        }
        let d = (z.center - level).abs();
        if d.is_finite() && d <= threshold {
            match best_match {
                None => best_match = Some((idx, d)),
                Some((_, best_d)) if d < best_d => best_match = Some((idx, d)),
                _ => {}
            }
        }
    }

    if let Some((idx, _)) = best_match {
        let z = &mut zones[idx];
        let old_w = z.weight as f64;
        let new_w_u32 = z.weight.saturating_add(1);
        let new_center = (z.center * old_w + level) / (old_w + 1.0);
        if new_center.is_finite() && new_center > 0.0 {
            z.center = new_center;
            z.weight = new_w_u32;
        }
        z.touches = z.touches.saturating_add(1);
        return;
    }

    zones.push(ActiveZone {
        role,
        center: level,
        weight: 1,
        touches: 1,
        price_inside: false,
    });

    let cap = max_zones.max(1);
    if zones.len() > cap {
        let mut farthest_idx = 0;
        let mut farthest_dist = -1.0_f64;
        for (idx, z) in zones.iter().enumerate() {
            let d = (z.center - close).abs();
            if d > farthest_dist {
                farthest_dist = d;
                farthest_idx = idx;
            }
        }
        zones.remove(farthest_idx);
    }
}

/// Directional-Change (ATR-reversal) clustered S/R zones with weighted-average merging,
/// debounced touch counting, and close-based role reversal.
///
/// Strictly zero-lookahead: a swing extreme is only promoted into an active zone on the
/// bar where price actually reverses away from it by `>= 1.5 * ATR`.
pub fn dc_pivot_zones_series(
    highs: &[Option<f64>],
    lows: &[Option<f64>],
    closes: &[Option<f64>],
    is_open: &[bool],
    atrs: &[Option<f64>],
    max_zones: usize,
) -> Vec<SrSnapshot> {
    let n = closes.len().min(is_open.len());
    let mut out = Vec::with_capacity(n);
    let mut zones: Vec<ActiveZone> = Vec::with_capacity(max_zones.max(1) + 1);
    let mut trend = DcTrend::Empty;
    let mut last_snapshot = SrSnapshot::default();

    for i in 0..n {
        if !is_open[i] {
            out.push(last_snapshot);
            continue;
        }
        let Some((lo, hi, close)) = sanitize_bar(
            highs.get(i).copied().flatten(),
            lows.get(i).copied().flatten(),
            closes[i],
        ) else {
            out.push(last_snapshot);
            continue;
        };

        let atr = valid_atr(atrs, i);

        // 1. Update existing active zones: debounced touch counting + close-based role flip.
        for z in &mut zones {
            let half = zone_half_width(z.center, atr);
            let upper = z.center + half;
            let lower = z.center - half;
            let in_zone = hi >= lower && lo <= upper;
            if in_zone && !z.price_inside {
                z.touches = z.touches.saturating_add(1);
            }
            z.price_inside = in_zone;

            match z.role {
                ZoneRole::Resistance if close > upper => {
                    z.role = ZoneRole::Support;
                    z.touches = 1;
                    z.price_inside = false;
                }
                ZoneRole::Support if close < lower => {
                    z.role = ZoneRole::Resistance;
                    z.touches = 1;
                    z.price_inside = false;
                }
                _ => {}
            }
        }

        // 2. Causal Directional-Change FSM (confirms swing extremes on ATR reversal).
        let theta = reversal_theta(close, atr);
        match trend {
            DcTrend::Empty => {
                trend = DcTrend::Init {
                    ext_high: hi,
                    ext_low: lo,
                };
            }
            DcTrend::Init {
                mut ext_high,
                mut ext_low,
            } => {
                ext_high = ext_high.max(hi);
                ext_low = ext_low.min(lo);
                if ext_high - lo >= theta {
                    confirm_dc_pivot(
                        &mut zones,
                        ZoneRole::Resistance,
                        ext_high,
                        atr,
                        close,
                        max_zones,
                    );
                    trend = DcTrend::Down { ext_low: lo };
                } else if hi - ext_low >= theta {
                    confirm_dc_pivot(
                        &mut zones,
                        ZoneRole::Support,
                        ext_low,
                        atr,
                        close,
                        max_zones,
                    );
                    trend = DcTrend::Up { ext_high: hi };
                } else {
                    trend = DcTrend::Init { ext_high, ext_low };
                }
            }
            DcTrend::Up { mut ext_high } => {
                ext_high = ext_high.max(hi);
                if ext_high - lo >= theta {
                    confirm_dc_pivot(
                        &mut zones,
                        ZoneRole::Resistance,
                        ext_high,
                        atr,
                        close,
                        max_zones,
                    );
                    trend = DcTrend::Down { ext_low: lo };
                } else {
                    trend = DcTrend::Up { ext_high };
                }
            }
            DcTrend::Down { mut ext_low } => {
                ext_low = ext_low.min(lo);
                if hi - ext_low >= theta {
                    confirm_dc_pivot(
                        &mut zones,
                        ZoneRole::Support,
                        ext_low,
                        atr,
                        close,
                        max_zones,
                    );
                    trend = DcTrend::Up { ext_high: hi };
                } else {
                    trend = DcTrend::Down { ext_low };
                }
            }
        }

        // 3. Extract nearest active support and resistance relative to current close.
        let pad = zone_half_width(close, atr);
        let sup_limit = close + pad;
        let res_limit = close - pad;

        let mut support: Option<(f64, u32)> = None;
        for z in &zones {
            if z.role != ZoneRole::Support || z.center > sup_limit {
                continue;
            }
            match support {
                None => support = Some((z.center, z.touches)),
                Some((best, best_t))
                    if z.center > best || (z.center == best && z.touches > best_t) =>
                {
                    support = Some((z.center, z.touches));
                }
                _ => {}
            }
        }

        let min_res = match support {
            Some((sup, _)) => res_limit.max(sup),
            None => res_limit,
        };
        let mut resistance: Option<(f64, u32)> = None;
        for z in &zones {
            if z.role != ZoneRole::Resistance || z.center < min_res {
                continue;
            }
            match resistance {
                None => resistance = Some((z.center, z.touches)),
                Some((best, best_t))
                    if z.center < best || (z.center == best && z.touches > best_t) =>
                {
                    resistance = Some((z.center, z.touches));
                }
                _ => {}
            }
        }

        last_snapshot = SrSnapshot {
            support: support.map(|(p, _)| p),
            support_touches: support.map_or(0, |(_, t)| t),
            resistance: resistance.map(|(p, _)| p),
            resistance_touches: resistance.map_or(0, |(_, t)| t),
        };
        out.push(last_snapshot);
    }

    out
}

/// Time-decayed Market Profile (TPO) smoothed with a 3-tap triangular kernel (`[0.25, 0.5, 0.25]`),
/// exposing configurable window, decay, and bin count for compact formal verification.
#[allow(clippy::too_many_arguments)]
pub fn tpo_kde_zones_series_with_bins(
    highs: &[Option<f64>],
    lows: &[Option<f64>],
    closes: &[Option<f64>],
    is_open: &[bool],
    atrs: &[Option<f64>],
    window_open_bars: usize,
    min_bars: usize,
    decay_per_bar: f64,
    num_bins: usize,
) -> Vec<SrSnapshot> {
    let n = closes.len().min(is_open.len());
    let mut out = Vec::with_capacity(n);
    if window_open_bars == 0 || num_bins == 0 {
        out.resize(n, SrSnapshot::default());
        return out;
    }

    let req = min_bars.max(1);
    let decay = if decay_per_bar.is_finite() {
        decay_per_bar.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let mut open_bars: Vec<(f64, f64)> = Vec::with_capacity(n);
    let mut last_snapshot = SrSnapshot::default();

    for i in 0..n {
        if !is_open[i] {
            out.push(last_snapshot);
            continue;
        }
        let Some((lo, hi, close)) = sanitize_bar(
            highs.get(i).copied().flatten(),
            lows.get(i).copied().flatten(),
            closes[i],
        ) else {
            out.push(last_snapshot);
            continue;
        };

        open_bars.push((lo, hi));
        if open_bars.len() < req {
            out.push(SrSnapshot::default());
            continue;
        }

        let start = open_bars.len().saturating_sub(window_open_bars);
        let slice = &open_bars[start..];

        let mut min_lo = slice[0].0;
        let mut max_hi = slice[0].1;
        for &(b_lo, b_hi) in &slice[1..] {
            if b_lo < min_lo {
                min_lo = b_lo;
            }
            if b_hi > max_hi {
                max_hi = b_hi;
            }
        }

        if !min_lo.is_finite() || !max_hi.is_finite() || min_lo <= 0.0 || max_hi <= min_lo {
            last_snapshot =
                if min_lo.is_finite() && min_lo > 0.0 && max_hi.is_finite() && max_hi >= min_lo {
                    SrSnapshot {
                        support: Some(min_lo),
                        support_touches: 1,
                        resistance: Some(max_hi),
                        resistance_touches: 1,
                    }
                } else {
                    SrSnapshot::default()
                };
            out.push(last_snapshot);
            continue;
        }

        let range = max_hi - min_lo;
        let step = range / (num_bins as f64);
        if !step.is_finite() || step <= 0.0 {
            out.push(last_snapshot);
            continue;
        }

        // Deposit exponentially time-decayed TPO mass from newest bar to oldest.
        let mut bins = vec![0.0_f64; num_bins];
        let mut w = 1.0_f64;
        for &(b_lo, b_hi) in slice.iter().rev() {
            let lo_idx = (((b_lo - min_lo) / step) as usize).min(num_bins - 1);
            let hi_idx = (((b_hi - min_lo) / step) as usize).min(num_bins - 1);
            let span_count = (hi_idx - lo_idx + 1) as f64;
            let mass = w / span_count;
            if mass.is_finite() && mass > 0.0 {
                for bin in &mut bins[lo_idx..=hi_idx] {
                    *bin += mass;
                }
            }
            w *= decay;
        }

        // Smooth with a 3-tap triangular kernel `[0.25, 0.5, 0.25]`.
        let mut smooth = vec![0.0_f64; num_bins];
        if num_bins == 1 {
            smooth[0] = bins[0];
        } else {
            for b in 0..num_bins {
                smooth[b] = if b == 0 {
                    0.75 * bins[0] + 0.25 * bins[1]
                } else if b + 1 == num_bins {
                    0.25 * bins[b - 1] + 0.75 * bins[b]
                } else {
                    0.25 * bins[b - 1] + 0.5 * bins[b] + 0.25 * bins[b + 1]
                };
            }
        }

        let mut total_mass = 0.0_f64;
        let mut poc_idx = 0_usize;
        let mut poc_mass = -1.0_f64;
        for (b, &m) in smooth.iter().enumerate() {
            total_mass += m;
            if m > poc_mass {
                poc_mass = m;
                poc_idx = b;
            }
        }

        if !total_mass.is_finite() || total_mass <= 0.0 {
            out.push(SrSnapshot::default());
            continue;
        }

        // Greedy Value Area expansion around POC to cover 70% of smoothed mass.
        let target_mass = total_mass * TPO_VALUE_AREA_MASS;
        let mut va_lo = poc_idx;
        let mut va_hi = poc_idx;
        let mut acc = smooth[poc_idx];
        while acc < target_mass && (va_lo > 0 || va_hi + 1 < num_bins) {
            let left_mass = if va_lo > 0 { smooth[va_lo - 1] } else { -1.0 };
            let right_mass = if va_hi + 1 < num_bins {
                smooth[va_hi + 1]
            } else {
                -1.0
            };
            if right_mass >= left_mass && va_hi + 1 < num_bins {
                va_hi += 1;
                acc += smooth[va_hi];
            } else if va_lo > 0 {
                va_lo -= 1;
                acc += smooth[va_lo];
            } else {
                break;
            }
        }

        let bin_center = |idx: usize| -> f64 { min_lo + ((idx as f64) + 0.5) * step };
        let mean_mass = total_mass / (num_bins as f64);

        let mut candidates: Vec<(f64, u32)> = Vec::with_capacity(num_bins + 3);
        candidates.push((bin_center(va_lo), 1));
        candidates.push((bin_center(va_hi), 1));
        candidates.push((bin_center(poc_idx), 2));
        if num_bins >= 3 {
            for b in 1..(num_bins - 1) {
                if smooth[b] >= smooth[b - 1] && smooth[b] >= smooth[b + 1] && smooth[b] > mean_mass
                {
                    let strength = if smooth[b] >= 1.5 * mean_mass { 2 } else { 1 };
                    candidates.push((bin_center(b), strength));
                }
            }
        }

        let atr = valid_atr(atrs, i);
        let pad = zone_half_width(close, atr);
        last_snapshot = select_nearest_candidates(&candidates, close, pad);
        out.push(last_snapshot);
    }

    out
}

/// Time-decayed Market Profile (TPO) / triangular-KDE S/R zones using default parameters.
pub fn tpo_kde_zones_series(
    highs: &[Option<f64>],
    lows: &[Option<f64>],
    closes: &[Option<f64>],
    is_open: &[bool],
    atrs: &[Option<f64>],
) -> Vec<SrSnapshot> {
    tpo_kde_zones_series_with_bins(
        highs,
        lows,
        closes,
        is_open,
        atrs,
        TPO_WINDOW_OPEN_BARS,
        TPO_MIN_OPEN_BARS,
        TPO_DECAY_PER_BAR,
        TPO_NUM_BINS,
    )
}

/// Completed prior-day / prior-week high/low levels (`PDH`/`PDL`/`PWH`/`PWL`) with natural
/// role reversal when price closes above a prior high or below a prior low.
///
/// `session_days` identifies the trading calendar day for each bar (e.g. ET ordinal day).
/// Strictly zero-lookahead: never exposes the current in-progress day's high/low.
pub fn prior_session_hl_series(
    highs: &[Option<f64>],
    lows: &[Option<f64>],
    closes: &[Option<f64>],
    is_open: &[bool],
    atrs: &[Option<f64>],
    session_days: &[i64],
) -> Vec<SrSnapshot> {
    let n = closes.len().min(is_open.len()).min(session_days.len());
    let mut out = Vec::with_capacity(n);
    let mut curr_day: Option<i64> = None;
    let mut curr_hi = 0.0_f64;
    let mut curr_lo = 0.0_f64;
    let mut completed_days: Vec<(f64, f64)> = Vec::with_capacity(6);
    let mut last_snapshot = SrSnapshot::default();

    for i in 0..n {
        if !is_open[i] {
            out.push(last_snapshot);
            continue;
        }
        let Some((lo, hi, close)) = sanitize_bar(
            highs.get(i).copied().flatten(),
            lows.get(i).copied().flatten(),
            closes[i],
        ) else {
            out.push(last_snapshot);
            continue;
        };

        let day = session_days[i];
        match curr_day {
            None => {
                curr_day = Some(day);
                curr_hi = hi;
                curr_lo = lo;
            }
            Some(d) if d != day => {
                completed_days.push((curr_hi, curr_lo));
                if completed_days.len() > 5 {
                    completed_days.remove(0);
                }
                curr_day = Some(day);
                curr_hi = hi;
                curr_lo = lo;
            }
            Some(_) => {
                if hi > curr_hi {
                    curr_hi = hi;
                }
                if lo < curr_lo {
                    curr_lo = lo;
                }
            }
        }

        if completed_days.is_empty() {
            last_snapshot = SrSnapshot::default();
            out.push(last_snapshot);
            continue;
        }

        let mut candidates: Vec<(f64, u32)> = Vec::with_capacity(4);
        if let Some(&(pdh, pdl)) = completed_days.last() {
            candidates.push((pdh, 1));
            candidates.push((pdl, 1));
        }
        if completed_days.len() >= 2 {
            let mut pwh = completed_days[0].0;
            let mut pwl = completed_days[0].1;
            for &(d_hi, d_lo) in &completed_days[1..] {
                if d_hi > pwh {
                    pwh = d_hi;
                }
                if d_lo < pwl {
                    pwl = d_lo;
                }
            }
            candidates.push((pwh, 2));
            candidates.push((pwl, 2));
        }

        let atr = valid_atr(atrs, i);
        let pad = zone_half_width(close, atr);
        last_snapshot = select_nearest_candidates(&candidates, close, pad);
        out.push(last_snapshot);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dc_pivot_zones_confirms_reversals_merges_touches_flips_role_and_is_zero_lookahead() {
        // ATR = 1.5 -> theta = 2.25, half = 0.75, merge_dist = 1.125.
        let highs = [
            Some(100.5), // Bar 0: Init [99.0, 100.5]
            Some(99.5),  // Bar 1: confirms Resistance at 100.5
            Some(101.0), // Bar 2: confirms Support at 98.0 (touches=1)
            Some(100.0), // Bar 3: fresh touch on Support 98.0 (touches=2) & merges Res ~100.75
            Some(102.0), // Bar 4: close 101.8 flips Res 100.75 -> Sup (1x) & merges Sup ~98.1
            Some(97.0),  // Bar 5: close 95.5 flips all Support -> Resistance (1x)
            Some(200.0), // Bar 6: future perturbation bar
        ];
        let lows = [
            Some(99.0),
            Some(98.0),
            Some(99.0),
            Some(98.2),
            Some(99.5),
            Some(95.0),
            Some(50.0),
        ];
        let closes = [
            Some(100.0),
            Some(98.5),
            Some(100.5),
            Some(99.0),
            Some(101.8),
            Some(95.5),
            Some(190.0),
        ];
        let open = [true; 7];
        let atrs = [Some(1.5); 7];

        let out_a = dc_pivot_zones_series(&highs, &lows, &closes, &open, &atrs, 10);
        // Before reversal confirmation, no support zone exists yet.
        assert_eq!(out_a[0].support, None);
        assert_eq!(out_a[1].support, None);
        assert!(out_a[1]
            .resistance
            .is_some_and(|r| (r - 100.5).abs() < 0.01));
        // After reversal confirmation at bar 2, support near 98.0 is visible with 1 touch.
        assert!(out_a[2].support.is_some_and(|s| (s - 98.0).abs() < 0.01));
        assert_eq!(out_a[2].support_touches, 1);
        // Bar 3 freshly enters Support 98.0 zone (touch count increments).
        assert!(out_a[3].support_touches >= 2);
        // Bar 4 closes above merged Resistance ~100.75 -> flips to Support with reset touches=1.
        assert!(out_a[4].support.is_some_and(|s| (s - 100.75).abs() < 0.05));
        assert_eq!(out_a[4].support_touches, 1);
        // Bar 5 closes cleanly below both zones -> flips Support to Resistance (touches=1).
        assert_eq!(out_a[5].support, None);
        assert!(out_a[5].resistance.is_some_and(|r| (r - 98.1).abs() < 0.1));
        assert_eq!(out_a[5].resistance_touches, 1);

        // Zero-lookahead: perturbing bar 6 must not affect bars 0..6.
        let mut highs_b = highs;
        highs_b[6] = Some(999.0);
        let out_b = dc_pivot_zones_series(&highs_b, &lows, &closes, &open, &atrs, 10);
        assert_eq!(&out_a[..6], &out_b[..6]);
    }

    #[test]
    fn tpo_kde_zones_extracts_value_area_avoids_falling_knife_and_is_zero_lookahead() {
        // 14 bars consolidating around 100..104, followed by a sharp drop to 85 (below VAL).
        let mut highs = vec![Some(103.0); 14];
        let mut lows = vec![Some(100.0); 14];
        let mut closes = vec![Some(101.5); 14];
        highs.push(Some(86.0));
        lows.push(Some(84.0));
        closes.push(Some(85.0));
        // Add bar 15 for lookahead check.
        highs.push(Some(150.0));
        lows.push(Some(140.0));
        closes.push(Some(145.0));
        let open = vec![true; 16];
        let atrs = vec![Some(1.0); 16];

        let out_a = tpo_kde_zones_series(&highs, &lows, &closes, &open, &atrs);
        assert_eq!(out_a[12], SrSnapshot::default()); // < 14 open bars
                                                      // Inside consolidation range, both support and resistance exist and are ordered.
        let s13 = out_a[13];
        assert!(s13.support.is_some() && s13.resistance.is_some());
        assert!(s13.support.unwrap() <= s13.resistance.unwrap());
        // Sharp breakdown below Value Area leaves no falling-knife support below 85.
        assert_eq!(out_a[14].support, None);
        assert!(out_a[14].resistance.is_some_and(|r| r > 85.0));

        // Perturbing bar 15 must leave bars 0..15 unchanged.
        let mut closes_b = closes;
        closes_b[15] = Some(10.0);
        let out_b = tpo_kde_zones_series(&highs, &lows, &closes_b, &open, &atrs);
        assert_eq!(&out_a[..15], &out_b[..15]);
    }

    #[test]
    fn prior_session_hl_uses_only_completed_days_flips_pdh_to_support_and_is_zero_lookahead() {
        let highs = [
            Some(102.0),
            Some(104.0),
            Some(103.0),
            Some(108.0),
            Some(200.0),
        ];
        let lows = [
            Some(99.0),
            Some(100.0),
            Some(100.0),
            Some(105.0),
            Some(50.0),
        ];
        let closes = [
            Some(101.0),
            Some(103.0),
            Some(101.5),
            Some(107.0),
            Some(190.0),
        ];
        let open = [true; 5];
        let atrs = [Some(1.0); 5];
        let days = [1, 1, 2, 2, 3];

        let out_a = prior_session_hl_series(&highs, &lows, &closes, &open, &atrs, &days);
        // Day 1 has no completed prior day yet.
        assert_eq!(out_a[0], SrSnapshot::default());
        assert_eq!(out_a[1], SrSnapshot::default());
        // Day 2 inside Day 1 range (99..104): support = 99, resistance = 104.
        assert_eq!(out_a[2].support, Some(99.0));
        assert_eq!(out_a[2].resistance, Some(104.0));
        // Day 2 breaking out above PDH (104): PDH flips into support, no overhead resistance.
        assert_eq!(out_a[3].support, Some(104.0));
        assert_eq!(out_a[3].resistance, None);

        // Zero-lookahead: perturbing Day 3 must not affect Days 1..=2.
        let mut highs_b = highs;
        highs_b[4] = Some(999.0);
        let out_b = prior_session_hl_series(&highs_b, &lows, &closes, &open, &atrs, &days);
        assert_eq!(&out_a[..4], &out_b[..4]);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn make_u8_bar(c: u8, r: u8) -> (Option<f64>, Option<f64>, Option<f64>) {
        let cf = f64::from(c) + 1.0;
        let rf = f64::from(r);
        let lo = (cf - rf).max(0.5);
        let hi = cf + rf;
        (Some(hi), Some(lo), Some(cf))
    }

    fn assert_snapshot_valid(snap: SrSnapshot) {
        if let Some(s) = snap.support {
            assert!(s.is_finite() && s > 0.0);
            assert!(snap.support_touches >= 1);
        }
        if let Some(r) = snap.resistance {
            assert!(r.is_finite() && r > 0.0);
            assert!(snap.resistance_touches >= 1);
        }
        if let (Some(s), Some(r)) = (snap.support, snap.resistance) {
            assert!(s <= r);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_dc_pivot_zones_zero_lookahead_and_finite() {
        let (h0, l0, cl0) = make_u8_bar(kani::any(), kani::any());
        let (h1, l1, cl1) = make_u8_bar(kani::any(), kani::any());
        let c2: u8 = kani::any();
        let r2: u8 = kani::any();
        let c2_alt: u8 = kani::any();
        let (h2, l2, cl2) = make_u8_bar(c2, r2);
        let (h2b, l2b, cl2b) = make_u8_bar(c2_alt, r2);
        let open = [true, true, true];
        let atrs = [Some(1.0), Some(1.0), Some(1.0)];

        let out_a = dc_pivot_zones_series(
            &[h0, h1, h2],
            &[l0, l1, l2],
            &[cl0, cl1, cl2],
            &open,
            &atrs,
            2,
        );
        let out_b = dc_pivot_zones_series(
            &[h0, h1, h2b],
            &[l0, l1, l2b],
            &[cl0, cl1, cl2b],
            &open,
            &atrs,
            2,
        );

        assert_eq!(out_a.len(), 3);
        assert_eq!(out_a[0], out_b[0]);
        assert_eq!(out_a[1], out_b[1]);
        for snap in out_a {
            assert_snapshot_valid(snap);
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn verify_tpo_kde_zones_zero_lookahead_and_ordered() {
        let c0: u8 = kani::any::<u8>() & 0x0f;
        let r0: u8 = kani::any::<u8>() & 0x07;
        let c1: u8 = kani::any::<u8>() & 0x0f;
        let r1: u8 = kani::any::<u8>() & 0x07;
        let c2: u8 = kani::any::<u8>() & 0x0f;
        let r2: u8 = kani::any::<u8>() & 0x07;
        let c2_alt: u8 = kani::any::<u8>() & 0x0f;
        let (h0, l0, cl0) = make_u8_bar(c0, r0);
        let (h1, l1, cl1) = make_u8_bar(c1, r1);
        let (h2, l2, cl2) = make_u8_bar(c2, r2);
        let (h2b, l2b, cl2b) = make_u8_bar(c2_alt, r2);
        let open = [true, true, true];
        let atrs = [Some(1.0), Some(1.0), Some(1.0)];

        let out_a = tpo_kde_zones_series_with_bins(
            &[h0, h1, h2],
            &[l0, l1, l2],
            &[cl0, cl1, cl2],
            &open,
            &atrs,
            2,
            2,
            0.95,
            4,
        );
        let out_b = tpo_kde_zones_series_with_bins(
            &[h0, h1, h2b],
            &[l0, l1, l2b],
            &[cl0, cl1, cl2b],
            &open,
            &atrs,
            2,
            2,
            0.95,
            4,
        );

        assert_eq!(out_a.len(), 3);
        assert_eq!(out_a[0], out_b[0]);
        assert_eq!(out_a[1], out_b[1]);
        for snap in out_a {
            assert_snapshot_valid(snap);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_prior_session_hl_zero_lookahead_and_completed_only() {
        let (h0, l0, cl0) = make_u8_bar(kani::any(), kani::any());
        let (h1, l1, cl1) = make_u8_bar(kani::any(), kani::any());
        let c2: u8 = kani::any();
        let r2: u8 = kani::any();
        let c2_alt: u8 = kani::any();
        let (h2, l2, cl2) = make_u8_bar(c2, r2);
        let (h2b, l2b, cl2b) = make_u8_bar(c2_alt, r2);
        let open = [true, true, true];
        let atrs = [Some(1.0), Some(1.0), Some(1.0)];
        let days = [1, 1, 2];

        let out_a = prior_session_hl_series(
            &[h0, h1, h2],
            &[l0, l1, l2],
            &[cl0, cl1, cl2],
            &open,
            &atrs,
            &days,
        );
        let out_b = prior_session_hl_series(
            &[h0, h1, h2b],
            &[l0, l1, l2b],
            &[cl0, cl1, cl2b],
            &open,
            &atrs,
            &days,
        );

        assert_eq!(out_a.len(), 3);
        assert_eq!(out_a[0], SrSnapshot::default());
        assert_eq!(out_a[1], SrSnapshot::default());
        assert_eq!(out_a[0], out_b[0]);
        assert_eq!(out_a[1], out_b[1]);
        assert_snapshot_valid(out_a[2]);
    }
}
