//! Ablation matrix, regime/ticker/time-of-day breakdowns, and strictly
//! walk-forward out-of-sample threshold calibration.

use crate::features::{ablated_score_without, DroppedRule, EvaluatedBar};
use crate::stats::{summarize_outcomes, EvalSummary, SignalOutcome};
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use social_sentiment_math::scoring::{apply_signal_cooldown, ChecklistItem, SignalQuality};
use std::collections::BTreeMap;

/// Full structured report produced by `signal-eval`.
#[derive(Debug, Clone, Serialize)]
pub struct EvalReport {
    pub eval_start: DateTime<Utc>,
    pub eval_end: DateTime<Utc>,
    pub symbols_evaluated: usize,
    pub total_open_bars: usize,
    pub horizon_bars: usize,
    pub cooldown_bars: usize,
    pub strategies: Vec<EvalSummary>,
    pub score_bins: Vec<EvalSummary>,
    pub by_symbol: Vec<EvalSummary>,
    pub by_vix_regime: Vec<EvalSummary>,
    pub by_session_slice: Vec<EvalSummary>,
    pub by_source_mix: Vec<EvalSummary>,
    pub by_topic_group: Vec<EvalSummary>,
    pub walk_forward: WalkForwardSummary,
}

#[derive(Debug, Clone, Serialize)]
pub struct WalkForwardFold {
    pub fold_index: usize,
    pub train_start: DateTime<Utc>,
    pub train_end: DateTime<Utc>,
    pub test_start: DateTime<Utc>,
    pub test_end: DateTime<Utc>,
    pub chosen_threshold: f64,
    pub train_resolved: usize,
    pub train_hit_rate: Option<f64>,
    pub test_summary: EvalSummary,
}

#[derive(Debug, Clone, Serialize)]
pub struct WalkForwardSummary {
    pub train_days: i64,
    pub test_days: i64,
    pub folds: Vec<WalkForwardFold>,
    pub oos_calibrated: EvalSummary,
    pub oos_fixed_50: EvalSummary,
}

/// Evaluate a boolean trigger predicate (plus effective score for Brier reporting)
/// across all symbol timelines, enforcing regular-session gating & refractory cooldown
/// before clipping to `[eval_start, eval_end]`.
pub fn collect_strategy_outcomes<F>(
    timelines: &[Vec<EvaluatedBar>],
    eval_start: DateTime<Utc>,
    eval_end: DateTime<Utc>,
    cooldown_bars: usize,
    mut predicate: F,
) -> Vec<SignalOutcome>
where
    F: FnMut(&EvaluatedBar) -> Option<f64>,
{
    let mut outcomes = Vec::new();

    for tl in timelines {
        let mut raw_buy = Vec::with_capacity(tl.len());
        let mut scores = Vec::with_capacity(tl.len());
        let mut is_open = Vec::with_capacity(tl.len());

        for bar in tl {
            is_open.push(bar.is_market_open);
            if let Some(score) = predicate(bar) {
                raw_buy.push(true);
                scores.push(score);
            } else {
                raw_buy.push(false);
                scores.push(0.0);
            }
        }

        let emitted = apply_signal_cooldown(&raw_buy, &is_open, cooldown_bars);
        for (i, bar) in tl.iter().enumerate() {
            if !emitted[i] {
                continue;
            }
            if bar.bucket_time < eval_start || bar.bucket_time > eval_end {
                continue;
            }
            let is_good = match bar.forward_barrier.quality {
                SignalQuality::Good => Some(true),
                SignalQuality::Bad => Some(false),
                SignalQuality::Pending => None,
            };
            outcomes.push(SignalOutcome {
                symbol: bar.symbol.clone(),
                timestamp: bar.bucket_time,
                buy_score: scores[i],
                is_good,
                realized_return_pct: bar.forward_barrier.realized_return_pct,
                excess_return_pct: bar.forward_excess_return_pct,
                barrier_pct: bar.forward_barrier.barrier_pct,
                vix_price: bar.vix_price,
                et_hour: bar.et_hour,
                has_news: bar.has_news,
                has_catalyst_topic: bar.has_catalyst_topic,
                effective_sample_size: bar.effective_sample_size,
            });
        }
    }

    outcomes
}

/// Strictly walk-forward threshold calibration:
/// for each sequential test fold `[t, t + test_days)`, choose the threshold in
/// `{50, 55, 60, 65, 70, 75}` with the highest lower-confidence-bound hit rate
/// on `[t - train_days, t)`, then apply that frozen threshold out-of-sample on `[t, t + test_days)`.
pub fn run_walk_forward(
    timelines: &[Vec<EvaluatedBar>],
    eval_start: DateTime<Utc>,
    eval_end: DateTime<Utc>,
    train_days: i64,
    test_days: i64,
    cooldown_bars: usize,
) -> WalkForwardSummary {
    const CANDIDATE_THRESHOLDS: &[f64] = &[50.0, 55.0, 60.0, 65.0, 70.0, 75.0];
    const MIN_TRAIN_SIGNALS: usize = 5;

    let mut folds = Vec::new();
    let mut all_oos_calibrated = Vec::new();
    let mut all_oos_fixed_50 = Vec::new();

    let mut fold_start = eval_start + Duration::days(train_days);
    let mut fold_idx = 1usize;

    while fold_start < eval_end {
        let train_start = fold_start - Duration::days(train_days);
        let train_end = fold_start - Duration::hours(1);
        let test_end = (fold_start + Duration::days(test_days) - Duration::hours(1)).min(eval_end);

        // Calibrate strictly on [train_start, train_end] using Wilson lower bound
        // so small-sample lucky thresholds don't dominate.
        let mut best_threshold = 50.0_f64;
        let mut best_objective = f64::NEG_INFINITY;
        let mut best_train_resolved = 0usize;
        let mut best_train_hr = None;

        for &thr in CANDIDATE_THRESHOLDS {
            let train_outcomes =
                collect_strategy_outcomes(timelines, train_start, train_end, cooldown_bars, |b| {
                    (b.prod_opportunity.score >= thr).then_some(b.prod_opportunity.score)
                });
            let s = summarize_outcomes("train", &train_outcomes, None);
            if s.resolved >= MIN_TRAIN_SIGNALS {
                let obj = s.wilson_low.unwrap_or(0.0);
                if obj > best_objective {
                    best_objective = obj;
                    best_threshold = thr;
                    best_train_resolved = s.resolved;
                    best_train_hr = s.hit_rate;
                }
            }
        }

        // Apply frozen `best_threshold` strictly out-of-sample on [fold_start, test_end].
        let oos_outcomes =
            collect_strategy_outcomes(timelines, fold_start, test_end, cooldown_bars, |b| {
                (b.prod_opportunity.score >= best_threshold).then_some(b.prod_opportunity.score)
            });
        let fixed_outcomes =
            collect_strategy_outcomes(timelines, fold_start, test_end, cooldown_bars, |b| {
                (b.prod_opportunity.score >= 50.0).then_some(b.prod_opportunity.score)
            });

        let fixed_summary = summarize_outcomes("fixed_50", &fixed_outcomes, None);
        let test_summary = summarize_outcomes(
            format!("fold_{fold_idx} (thr>={best_threshold:.0})"),
            &oos_outcomes,
            fixed_summary.hit_rate,
        );

        all_oos_calibrated.extend(oos_outcomes);
        all_oos_fixed_50.extend(fixed_outcomes);

        folds.push(WalkForwardFold {
            fold_index: fold_idx,
            train_start,
            train_end,
            test_start: fold_start,
            test_end,
            chosen_threshold: best_threshold,
            train_resolved: best_train_resolved,
            train_hit_rate: best_train_hr,
            test_summary,
        });

        fold_start += Duration::days(test_days);
        fold_idx += 1;
    }

    let oos_fixed_50 = summarize_outcomes("wf:oos_fixed_score>=50", &all_oos_fixed_50, None);
    let oos_calibrated = summarize_outcomes(
        "wf:oos_calibrated_threshold",
        &all_oos_calibrated,
        oos_fixed_50.hit_rate,
    );

    WalkForwardSummary {
        train_days,
        test_days,
        folds,
        oos_calibrated,
        oos_fixed_50,
    }
}

/// Run the complete baseline, ablation, candidate-filter, breakdown, and walk-forward suite.
pub fn evaluate_all(
    timelines: &[Vec<EvaluatedBar>],
    eval_start: DateTime<Utc>,
    eval_end: DateTime<Utc>,
    horizon_bars: usize,
    cooldown_bars: usize,
    train_days: i64,
    test_days: i64,
) -> EvalReport {
    let total_open_bars = timelines
        .iter()
        .flat_map(|tl| tl.iter())
        .filter(|b| b.is_market_open && b.bucket_time >= eval_start && b.bucket_time <= eval_end)
        .count();

    // 1. Null baselines
    let random_outcomes =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            b.price.map(|_| 50.0)
        });
    let support_only_outcomes =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            b.prod_opportunity
                .items
                .contains(&ChecklistItem::PriceNearSupport)
                .then_some(50.0)
        });
    let support_summary = summarize_outcomes("baseline:support_only", &support_only_outcomes, None);
    let base_hr = support_summary.hit_rate;
    let random_summary = summarize_outcomes("baseline:random_open_bar", &random_outcomes, base_hr);

    // 2. Production v2 & score thresholds
    let prod_50_outcomes =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            (b.prod_opportunity.score >= 50.0).then_some(b.prod_opportunity.score)
        });
    let prod_65_outcomes =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            (b.prod_opportunity.score >= 65.0).then_some(b.prod_opportunity.score)
        });
    let prod_75_outcomes =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            (b.prod_opportunity.score >= 75.0).then_some(b.prod_opportunity.score)
        });

    // 3. Rule leave-one-out ablations (same >=50 cutoff, 1 rule dropped)
    let ablate = |dropped: DroppedRule| {
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = ablated_score_without(&b.prod_opportunity, dropped);
            (s >= 50.0).then_some(s)
        })
    };
    let no_pe = ablate(DroppedRule::PeRelative);
    let no_div = ablate(DroppedRule::Divergence);
    let no_res = ablate(DroppedRule::ResistancePenalty);
    let no_sup = ablate(DroppedRule::Support);
    let no_cross = ablate(DroppedRule::Crossover);

    // 4. Candidate Track 3 & 4.1 filters on top of prod v2 (>=50)
    let cand_sent_z =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            (b.prod_opportunity.score >= 50.0 && b.sentiment_z_score.is_some_and(|z| z >= 1.0))
                .then_some(b.prod_opportunity.score)
        });
    let cand_buzz_z =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            (b.prod_opportunity.score >= 50.0 && b.buzz_z.is_some_and(|z| z >= 0.5))
                .then_some(b.prod_opportunity.score)
        });
    let cand_nq_trend =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            (b.prod_opportunity.score >= 50.0 && b.future_ret_3h_pct.is_none_or(|r| r >= -0.5))
                .then_some(b.prod_opportunity.score)
        });
    let cand_rvol =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            (b.prod_opportunity.score >= 50.0 && b.rvol.is_some_and(|r| r >= 1.2))
                .then_some(b.prod_opportunity.score)
        });
    let cand_news_nonneg =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            (b.prod_opportunity.score >= 50.0 && b.news_sentiment.is_none_or(|ns| ns >= -0.05))
                .then_some(b.prod_opportunity.score)
        });
    let cand_news_confirmed =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            (b.prod_opportunity.score >= 50.0 && b.news_sentiment.is_some_and(|ns| ns > 0.0))
                .then_some(b.prod_opportunity.score)
        });
    let cand_news_and_social_pos =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            (b.prod_opportunity.score >= 50.0
                && b.news_sentiment.is_some_and(|ns| ns > 0.0)
                && b.social_sentiment.is_some_and(|ss| ss > 0.0))
            .then_some(b.prod_opportunity.score)
        });
    let cand_neff_8 =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            (b.prod_opportunity.score >= 50.0 && b.effective_sample_size >= 8.0)
                .then_some(b.prod_opportunity.score)
        });
    let cand_catalyst =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            (b.prod_opportunity.score >= 50.0 && b.has_catalyst_topic)
                .then_some(b.prod_opportunity.score)
        });
    let cand_combo =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            (b.prod_opportunity.score >= 50.0
                && b.future_ret_3h_pct.is_none_or(|r| r >= -0.5)
                && b.sentiment_z_score.is_some_and(|z| z >= 0.5))
            .then_some(b.prod_opportunity.score)
        });

    let strategies = vec![
        random_summary,
        support_summary,
        summarize_outcomes("prod:v2_score>=50", &prod_50_outcomes, base_hr),
        summarize_outcomes("prod:v2_score>=65", &prod_65_outcomes, base_hr),
        summarize_outcomes("prod:v2_score>=75", &prod_75_outcomes, base_hr),
        summarize_outcomes("ablation:no_pe_relative", &no_pe, base_hr),
        summarize_outcomes("ablation:no_divergence", &no_div, base_hr),
        summarize_outcomes("ablation:no_resistance_pen", &no_res, base_hr),
        summarize_outcomes("ablation:no_support_rule", &no_sup, base_hr),
        summarize_outcomes("ablation:no_crossover_rule", &no_cross, base_hr),
        summarize_outcomes("cand:sent_z>=1.0", &cand_sent_z, base_hr),
        summarize_outcomes("cand:buzz_z>=0.5", &cand_buzz_z, base_hr),
        summarize_outcomes("cand:nq_3h>=-0.5%", &cand_nq_trend, base_hr),
        summarize_outcomes("cand:rvol>=1.2", &cand_rvol, base_hr),
        summarize_outcomes("cand:news_non_neg", &cand_news_nonneg, base_hr),
        summarize_outcomes("cand:news_confirmed>0", &cand_news_confirmed, base_hr),
        summarize_outcomes("cand:news>0+social>0", &cand_news_and_social_pos, base_hr),
        summarize_outcomes("cand:n_eff>=8", &cand_neff_8, base_hr),
        summarize_outcomes("cand:catalyst_topic", &cand_catalyst, base_hr),
        summarize_outcomes("cand:nq>=-0.5%+sent_z>=0.5", &cand_combo, base_hr),
    ];

    // 5. Breakdowns on production v2 (`score >= 50`)
    let prod_hr = strategies[2].hit_rate;
    let score_bins = slice_outcomes(
        &prod_50_outcomes,
        |o| {
            if o.buy_score < 60.0 {
                "50..59".to_string()
            } else if o.buy_score < 70.0 {
                "60..69".to_string()
            } else if o.buy_score < 80.0 {
                "70..79".to_string()
            } else {
                "80..100".to_string()
            }
        },
        prod_hr,
    );

    let by_symbol = slice_outcomes(&prod_50_outcomes, |o| o.symbol.clone(), prod_hr);

    let by_vix_regime = slice_outcomes(
        &prod_50_outcomes,
        |o| match o.vix_price {
            Some(v) if v < 18.0 => "1_low_vix (<18)".to_string(),
            Some(v) if v <= 25.0 => "2_mid_vix (18-25)".to_string(),
            Some(_) => "3_high_vix (>25)".to_string(),
            None => "4_vix_unknown".to_string(),
        },
        prod_hr,
    );

    let by_session_slice = slice_outcomes(
        &prod_50_outcomes,
        |o| match o.et_hour {
            9..=10 => "1_open (09-10 ET)".to_string(),
            11..=13 => "2_midday (11-13 ET)".to_string(),
            _ => "3_afternoon (14-16 ET)".to_string(),
        },
        prod_hr,
    );

    let by_source_mix = slice_outcomes(
        &prod_50_outcomes,
        |o| {
            if o.has_news {
                "1_news_present".to_string()
            } else {
                "2_social_only".to_string()
            }
        },
        prod_hr,
    );

    let by_topic_group = slice_outcomes(
        &prod_50_outcomes,
        |o| {
            if o.has_catalyst_topic {
                "1_catalyst_topic".to_string()
            } else {
                "2_non_catalyst".to_string()
            }
        },
        prod_hr,
    );

    let walk_forward = run_walk_forward(
        timelines,
        eval_start,
        eval_end,
        train_days,
        test_days,
        cooldown_bars,
    );

    EvalReport {
        eval_start,
        eval_end,
        symbols_evaluated: timelines.len(),
        total_open_bars,
        horizon_bars,
        cooldown_bars,
        strategies,
        score_bins,
        by_symbol,
        by_vix_regime,
        by_session_slice,
        by_source_mix,
        by_topic_group,
        walk_forward,
    }
}

fn slice_outcomes<F>(
    outcomes: &[SignalOutcome],
    key_fn: F,
    ref_hit_rate: Option<f64>,
) -> Vec<EvalSummary>
where
    F: Fn(&SignalOutcome) -> String,
{
    let mut grouped: BTreeMap<String, Vec<SignalOutcome>> = BTreeMap::new();
    for o in outcomes {
        grouped.entry(key_fn(o)).or_default().push(o.clone());
    }
    grouped
        .into_iter()
        .map(|(k, v)| summarize_outcomes(k, &v, ref_hit_rate))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::{build_symbol_timeline, MarketBar, SentimentBar, SymbolHistory};
    use chrono::TimeZone;
    use std::collections::HashMap;

    #[test]
    fn walk_forward_folds_are_strictly_causal_and_non_overlapping() {
        let start = Utc.with_ymd_and_hms(2026, 8, 1, 14, 0, 0).unwrap();
        let end = start + Duration::days(50);
        let mut market = HashMap::new();
        let mut sentiment = HashMap::new();

        let mut cur = start;
        let mut step = 0_i64;
        while cur <= end {
            let phase = (step % 20) as f64;
            market.insert(
                cur,
                MarketBar {
                    price: Some(100.0 + (phase - 10.0).abs()),
                    volume: Some(1000.0),
                    is_market_open: true,
                },
            );
            sentiment.insert(
                cur,
                SentimentBar {
                    positive_count: 8,
                    neutral_count: 1,
                    negative_count: 1,
                    total_weighted: 10.0,
                    total_weight_sq: 11.0,
                    weighted_signal: if phase < 10.0 { -2.0 } else { 7.0 },
                    unweighted_signal_sum: if phase < 10.0 { -2.0 } else { 7.0 },
                    unweighted_signal_sq_sum: 7.0,
                    ..Default::default()
                },
            );
            cur += Duration::hours(1);
            step += 1;
        }

        let hist = SymbolHistory {
            symbol: "NVDA".to_string(),
            start_hour: start,
            end_hour: end,
            market,
            future_market: HashMap::new(),
            sentiment,
            pe_history: Vec::new(),
            vix_history: Vec::new(),
        };
        let tl = build_symbol_timeline(&hist, 6);
        let wf = run_walk_forward(&[tl], start + Duration::days(5), end, 21, 7, 4);

        assert!(!wf.folds.is_empty());
        for pair in wf.folds.windows(2) {
            assert!(pair[0].train_end < pair[0].test_start);
            assert!(pair[0].test_end < pair[1].test_start);
            assert!(pair[1].train_end < pair[1].test_start);
        }
    }
}
