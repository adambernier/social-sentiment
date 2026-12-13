//! Statistical summaries (Wilson 95% CI, profit factor, excess return, Brier score)
//! for walk-forward signal evaluation.

use serde::Serialize;

/// 95% z-quantile (`Phi^-1(0.975)`).
pub const Z_95: f64 = 1.959_963_984_540_054;

/// Single resolved (or pending) evaluated signal event.
#[derive(Debug, Clone, Serialize)]
pub struct SignalOutcome {
    pub symbol: String,
    pub timestamp: chrono::DateTime<chrono::Utc>,
    pub buy_score: f64,
    pub is_good: Option<bool>,
    pub realized_return_pct: Option<f64>,
    pub excess_return_pct: Option<f64>,
    pub barrier_pct: Option<f64>,
    pub vix_price: Option<f64>,
    pub et_hour: u32,
    pub has_news: bool,
    pub has_catalyst_topic: bool,
    pub effective_sample_size: f64,
    pub days_to_earnings: Option<i32>,
    pub days_since_earnings: Option<i32>,
}

/// Aggregated out-of-sample evaluation metrics for a strategy variant or slice.
#[derive(Debug, Clone, Serialize)]
pub struct EvalSummary {
    pub label: String,
    pub resolved: usize,
    pub pending: usize,
    pub good: usize,
    pub bad: usize,
    pub hit_rate: Option<f64>,
    pub wilson_low: Option<f64>,
    pub wilson_high: Option<f64>,
    pub lift_vs_baseline: Option<f64>,
    pub avg_return_pct: Option<f64>,
    pub avg_excess_return_pct: Option<f64>,
    pub profit_factor: Option<f64>,
    pub brier_score: Option<f64>,
}

/// Exact Wilson score confidence interval for a binomial proportion (`k / n`).
pub fn wilson_ci_95(good: usize, resolved: usize) -> Option<(f64, f64)> {
    if resolved == 0 || good > resolved {
        return None;
    }
    let n = resolved as f64;
    let p = good as f64 / n;
    let z2 = Z_95 * Z_95;
    let denom = 1.0 + z2 / n;
    let center = (p + z2 / (2.0 * n)) / denom;
    let margin = (Z_95 / denom) * ((p * (1.0 - p) / n) + (z2 / (4.0 * n * n))).sqrt();
    Some((
        (center - margin).clamp(0.0, 1.0),
        (center + margin).clamp(0.0, 1.0),
    ))
}

/// Summarize a collection of signal outcomes, optionally computing hit-rate lift
/// relative to a reference baseline hit rate (e.g., support-only).
pub fn summarize_outcomes(
    label: impl Into<String>,
    outcomes: &[SignalOutcome],
    baseline_hit_rate: Option<f64>,
) -> EvalSummary {
    let mut resolved = 0usize;
    let mut pending = 0usize;
    let mut good = 0usize;
    let mut bad = 0usize;

    let mut ret_sum = 0.0_f64;
    let mut ret_cnt = 0usize;
    let mut excess_sum = 0.0_f64;
    let mut excess_cnt = 0usize;
    let mut gross_wins = 0.0_f64;
    let mut gross_losses = 0.0_f64;
    let mut brier_sum = 0.0_f64;

    for o in outcomes {
        match o.is_good {
            Some(hit) => {
                resolved += 1;
                if hit {
                    good += 1;
                } else {
                    bad += 1;
                }
                let p_hat = (o.buy_score / 100.0).clamp(0.0, 1.0);
                let y = if hit { 1.0 } else { 0.0 };
                brier_sum += (p_hat - y) * (p_hat - y);

                if let Some(r) = o.realized_return_pct.filter(|v| v.is_finite()) {
                    ret_sum += r;
                    ret_cnt += 1;
                    if r > 0.0 {
                        gross_wins += r;
                    } else if r < 0.0 {
                        gross_losses += -r;
                    }
                }
                if let Some(ex) = o.excess_return_pct.filter(|v| v.is_finite()) {
                    excess_sum += ex;
                    excess_cnt += 1;
                }
            }
            None => {
                pending += 1;
            }
        }
    }

    let hit_rate = (resolved > 0).then_some(good as f64 / resolved as f64);
    let (wilson_low, wilson_high) = wilson_ci_95(good, resolved).unzip();
    let lift_vs_baseline = match (hit_rate, baseline_hit_rate) {
        (Some(hr), Some(base)) => Some(hr - base),
        _ => None,
    };
    let avg_return_pct = (ret_cnt > 0).then_some(ret_sum / ret_cnt as f64);
    let avg_excess_return_pct = (excess_cnt > 0).then_some(excess_sum / excess_cnt as f64);
    let profit_factor = if gross_losses > 0.0 {
        Some(gross_wins / gross_losses)
    } else if gross_wins > 0.0 {
        Some(f64::INFINITY)
    } else {
        None
    };
    let brier_score = (resolved > 0).then_some(brier_sum / resolved as f64);

    EvalSummary {
        label: label.into(),
        resolved,
        pending,
        good,
        bad,
        hit_rate,
        wilson_low,
        wilson_high,
        lift_vs_baseline,
        avg_return_pct,
        avg_excess_return_pct,
        profit_factor,
        brier_score,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn sample_outcome(
        hit: Option<bool>,
        score: f64,
        ret: Option<f64>,
        ex: Option<f64>,
    ) -> SignalOutcome {
        SignalOutcome {
            symbol: "NVDA".to_string(),
            timestamp: Utc::now(),
            buy_score: score,
            is_good: hit,
            realized_return_pct: ret,
            excess_return_pct: ex,
            barrier_pct: Some(1.0),
            vix_price: Some(17.5),
            et_hour: 10,
            has_news: true,
            has_catalyst_topic: false,
            effective_sample_size: 12.0,
            days_to_earnings: None,
            days_since_earnings: None,
        }
    }

    #[test]
    fn wilson_ci_stays_within_unit_interval_and_brackets_proportion() {
        assert_eq!(wilson_ci_95(0, 0), None);
        let (lo, hi) = wilson_ci_95(6, 10).unwrap();
        assert!(lo > 0.0 && lo < 0.6 && hi > 0.6 && hi < 1.0);
        let (lo_all, hi_all) = wilson_ci_95(20, 20).unwrap();
        assert!(lo_all > 0.8 && (hi_all - 1.0).abs() < 1e-12);
    }

    #[test]
    fn summarize_outcomes_computes_precision_lift_pf_and_brier() {
        let outcomes = vec![
            sample_outcome(Some(true), 80.0, Some(1.5), Some(1.0)),
            sample_outcome(Some(true), 60.0, Some(0.9), Some(0.4)),
            sample_outcome(Some(false), 60.0, Some(-1.2), Some(-1.5)),
            sample_outcome(None, 70.0, None, None),
        ];
        let s = summarize_outcomes("test", &outcomes, Some(0.50));
        assert_eq!(s.resolved, 3);
        assert_eq!(s.pending, 1);
        assert_eq!(s.good, 2);
        assert_eq!(s.bad, 1);
        assert!((s.hit_rate.unwrap() - 2.0 / 3.0).abs() < 1e-12);
        assert!((s.lift_vs_baseline.unwrap() - (2.0 / 3.0 - 0.5)).abs() < 1e-12);
        assert!((s.avg_return_pct.unwrap() - 0.4).abs() < 1e-12);
        assert!((s.avg_excess_return_pct.unwrap() - (-0.1 / 3.0)).abs() < 1e-12);
        assert!((s.profit_factor.unwrap() - 2.0).abs() < 1e-12);
        let expected_brier =
            ((0.8 - 1.0_f64).powi(2) + (0.6 - 1.0_f64).powi(2) + 0.6_f64.powi(2)) / 3.0;
        assert!((s.brier_score.unwrap() - expected_brier).abs() < 1e-12);
    }
}
