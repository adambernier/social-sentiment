//! Ablation matrix, regime/ticker/time-of-day breakdowns, and strictly
//! walk-forward out-of-sample threshold calibration.

use crate::features::{ablated_score_without, DroppedRule, EvaluatedBar};
use crate::stats::{summarize_outcomes, EvalSummary, SignalOutcome};
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use social_sentiment_math::conformal::split_conformal_quantile;
use social_sentiment_math::scoring::{apply_signal_cooldown, ChecklistItem, SignalQuality};
use std::collections::{BTreeMap, HashMap};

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
    pub v3_candidates: Vec<EvalSummary>,
    pub sr_v3_comparison: Vec<EvalSummary>,
    pub predictability_gates: Vec<EvalSummary>,
    pub sec_edgar_slices: Vec<EvalSummary>,
    pub v3_score_bins: Vec<EvalSummary>,
    pub v3_by_symbol: Vec<EvalSummary>,
    pub v3_by_earnings_window: Vec<EvalSummary>,
    pub score_bins: Vec<EvalSummary>,
    pub by_symbol: Vec<EvalSummary>,
    pub by_vix_regime: Vec<EvalSummary>,
    pub by_session_slice: Vec<EvalSummary>,
    pub by_source_mix: Vec<EvalSummary>,
    pub by_topic_group: Vec<EvalSummary>,
    pub walk_forward: WalkForwardSummary,
    pub walk_forward_v3: WalkForwardSummary,
    pub walk_forward_v3_guarded: WalkForwardSummary,
    pub walk_forward_v3_self_audit: WalkForwardSummary,
    pub walk_forward_v3_lead_hard: WalkForwardSummary,
    pub walk_forward_v3_lead_soft: WalkForwardSummary,
    pub walk_forward_v3_no_support: WalkForwardSummary,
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
                days_to_earnings: bar.days_to_earnings,
                days_since_earnings: bar.days_since_earnings,
            });
        }
    }

    outcomes
}

/// Candidate `v3` opportunity score (`0..=100`):
/// drops the falling-knife 3-bar divergence rule and wires the empirically validated
/// Track 2/3/4 factors (cross-channel news+social consensus, 28d sentiment z-score,
/// and hour-of-day RVOL absorption) alongside support/resistance & CI-gated crossover.
pub fn compute_v3_candidate_score(bar: &EvaluatedBar) -> f64 {
    let mut score = 0.0_f64;

    // 1. Price support / resistance structure & CI-gated crossover (from prod_opportunity checklist)
    for &item in &bar.prod_opportunity.items {
        match item {
            ChecklistItem::PriceNearSupport => score += 25.0,
            ChecklistItem::PriceApproachingSupport => score += 15.0,
            ChecklistItem::PriceNearResistance => score -= 15.0,
            ChecklistItem::BullishSentimentCrossoverPositiveSma => score += 25.0,
            ChecklistItem::BullishSentimentCrossoverNegativeSma => score += 10.0,
            ChecklistItem::UndervaluedRelativeToSector => score += 10.0,
            ChecklistItem::FairlyValuedRelativeToSector => score += 5.0,
            // Explicitly drop 3-bar falling-knife divergence and v3-only items (scored below)
            _ => {}
        }
    }

    // 2. Cross-channel News + Social consensus (Track 3.2)
    if bar.news_sentiment.is_some_and(|ns| ns > 0.0)
        && bar.social_sentiment.is_some_and(|ss| ss > 0.0)
    {
        score += 20.0;
    } else if bar.news_sentiment.is_some_and(|ns| ns < -0.10) {
        score -= 15.0;
    }

    // 3. Ticker-relative 28d sentiment shock (Track 2.6)
    if let Some(z) = bar.sentiment_z_score {
        if z >= 1.0 {
            score += 20.0;
        } else if z >= 0.5 {
            score += 10.0;
        }
    }

    // 4. Hour-of-day relative volume absorption (Track 4.1)
    if bar.rvol.is_some_and(|r| r >= 1.2) {
        score += 15.0;
    }

    score.clamp(0.0, 100.0)
}

/// Strictly walk-forward threshold calibration for an arbitrary causal score function.
#[allow(clippy::too_many_arguments)]
pub fn run_walk_forward_with_scorer<S>(
    timelines: &[Vec<EvaluatedBar>],
    eval_start: DateTime<Utc>,
    eval_end: DateTime<Utc>,
    train_days: i64,
    test_days: i64,
    cooldown_bars: usize,
    prefix: &str,
    score_fn: S,
) -> WalkForwardSummary
where
    S: Fn(&EvaluatedBar) -> f64,
{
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
                    let s = score_fn(b);
                    (s >= thr).then_some(s)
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
                let s = score_fn(b);
                (s >= best_threshold).then_some(s)
            });
        let fixed_outcomes =
            collect_strategy_outcomes(timelines, fold_start, test_end, cooldown_bars, |b| {
                let s = score_fn(b);
                (s >= 50.0).then_some(s)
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

    let oos_fixed_50 =
        summarize_outcomes(format!("{prefix}:oos_fixed>=50"), &all_oos_fixed_50, None);
    let oos_calibrated = summarize_outcomes(
        format!("{prefix}:oos_calibrated"),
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

/// Resolved historical `v3` trade record used strictly causally (`resolved_at < t`)
/// for Track 5.2 self-auditing and Mondrian split-conformal abstention.
#[derive(Debug, Clone, Copy)]
struct ResolvedSignal {
    emitted_at: DateTime<Utc>,
    resolved_at: DateTime<Utc>,
    score: f64,
    is_good: bool,
}

/// Build the strictly causal pool of emitted `v3` signals per symbol (with cooldown applied),
/// recording exact `resolved_at` timestamps so calibration at time `t` NEVER sees unresolved trades.
fn build_causal_v3_history(
    timelines: &[Vec<EvaluatedBar>],
    cooldown_bars: usize,
) -> (HashMap<String, Vec<ResolvedSignal>>, Vec<ResolvedSignal>) {
    let mut by_sym: HashMap<String, Vec<ResolvedSignal>> = HashMap::new();
    let mut all = Vec::new();
    for tl in timelines {
        if tl.is_empty() {
            continue;
        }
        let raw_buy: Vec<bool> = tl
            .iter()
            .map(|b| b.prod_v3_opportunity.score >= 50.0)
            .collect();
        let is_open: Vec<bool> = tl.iter().map(|b| b.is_market_open).collect();
        let emitted = apply_signal_cooldown(&raw_buy, &is_open, cooldown_bars);
        for (i, bar) in tl.iter().enumerate() {
            if !emitted[i] {
                continue;
            }
            let (Some(resolved_at), is_good) = (
                bar.forward_resolved_at,
                match bar.forward_barrier.quality {
                    SignalQuality::Good => true,
                    SignalQuality::Bad => false,
                    SignalQuality::Pending => continue,
                },
            ) else {
                continue;
            };
            let rec = ResolvedSignal {
                emitted_at: bar.bucket_time,
                resolved_at,
                score: bar.prod_v3_opportunity.score,
                is_good,
            };
            by_sym.entry(bar.symbol.clone()).or_default().push(rec);
            all.push(rec);
        }
    }
    (by_sym, all)
}

/// Strictly causal per-ticker trailing `window_days` resolved hit rate prior to `now` (`resolved_at < now`).
fn causal_ticker_trailing_hit_rate(
    history: &HashMap<String, Vec<ResolvedSignal>>,
    symbol: &str,
    now: DateTime<Utc>,
    window_days: i64,
    min_resolved: usize,
) -> Option<(f64, usize)> {
    let records = history.get(symbol)?;
    let cutoff = now - Duration::days(window_days);
    let mut total = 0usize;
    let mut good = 0usize;
    for rec in records {
        if rec.emitted_at >= cutoff && rec.resolved_at < now {
            total += 1;
            if rec.is_good {
                good += 1;
            }
        }
    }
    (total >= min_resolved).then_some((good as f64 / total as f64, total))
}

/// Strictly causal Mondrian split-conformal false-positive bound using `split_conformal_quantile`:
/// collects `p_hat = score / 100` of strictly resolved `Bad` signals in `[now - window_days, now)`
/// and returns the minimum `p_hat` threshold (`q_bad`) that bounds `Bad` leakage at level `alpha_bad`.
fn causal_mondrian_bad_threshold(
    all_history: &[ResolvedSignal],
    now: DateTime<Utc>,
    window_days: i64,
    alpha_bad: f64,
    min_bad: usize,
) -> Option<f64> {
    let cutoff = now - Duration::days(window_days);
    let mut bad_p_hats: Vec<f64> = all_history
        .iter()
        .filter(|rec| !rec.is_good && rec.emitted_at >= cutoff && rec.resolved_at < now)
        .map(|rec| (rec.score / 100.0).clamp(0.0, 1.0))
        .collect();
    if bad_p_hats.len() < min_bad {
        return None;
    }
    bad_p_hats.sort_by(f64::total_cmp);
    split_conformal_quantile(&bad_p_hats, alpha_bad)
}

/// Strictly walk-forward threshold calibration for production `v2`.
pub fn run_walk_forward(
    timelines: &[Vec<EvaluatedBar>],
    eval_start: DateTime<Utc>,
    eval_end: DateTime<Utc>,
    train_days: i64,
    test_days: i64,
    cooldown_bars: usize,
) -> WalkForwardSummary {
    run_walk_forward_with_scorer(
        timelines,
        eval_start,
        eval_end,
        train_days,
        test_days,
        cooldown_bars,
        "wf_v2",
        |b| b.prod_opportunity.score,
    )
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

    // 5. Proposed v3 candidate scorer variants (vs prod v2)
    let prod_hr = strategies[2].hit_rate;
    let v3_prod_soft =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            (s >= 50.0).then_some(s)
        });
    let v3_hard_block_pre_earnings =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            let pre_earnings = b.days_to_earnings.is_some_and(|d| (0..=3).contains(&d));
            (s >= 50.0 && !pre_earnings).then_some(s)
        });
    let v3_50 = collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
        let s = compute_v3_candidate_score(b);
        (s >= 50.0).then_some(s)
    });
    let v3_60 = collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
        let s = compute_v3_candidate_score(b);
        (s >= 60.0).then_some(s)
    });
    let v3_70 = collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
        let s = compute_v3_candidate_score(b);
        (s >= 70.0).then_some(s)
    });
    let v3_no_open =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = compute_v3_candidate_score(b);
            (s >= 50.0 && b.et_hour >= 11).then_some(s)
        });
    let v3_vix18 = collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
        let s = compute_v3_candidate_score(b);
        (s >= 50.0 && b.vix_price.is_none_or(|v| v >= 18.0)).then_some(s)
    });
    let v3_vix18_no_open =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = compute_v3_candidate_score(b);
            (s >= 50.0 && b.et_hour >= 11 && b.vix_price.is_none_or(|v| v >= 18.0)).then_some(s)
        });
    let v3_minimal_no_div_confirmed =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let no_div_score = ablated_score_without(&b.prod_opportunity, DroppedRule::Divergence);
            let has_confirm = (b.news_sentiment.is_some_and(|ns| ns > 0.0)
                && b.social_sentiment.is_some_and(|ss| ss > 0.0))
                || b.rvol.is_some_and(|r| r >= 1.2)
                || b.sentiment_z_score.is_some_and(|z| z >= 1.0);
            (no_div_score >= 50.0 && has_confirm).then_some(no_div_score)
        });

    let v3_candidates = vec![
        summarize_outcomes("legacy:v2_score>=50 (ref)", &prod_50_outcomes, prod_hr),
        summarize_outcomes("prod:v3_soft_regime>=50", &v3_prod_soft, prod_hr),
        summarize_outcomes(
            "v3:hard_block_pre_earn",
            &v3_hard_block_pre_earnings,
            prod_hr,
        ),
        summarize_outcomes("v3:core_score>=50", &v3_50, prod_hr),
        summarize_outcomes("v3:core_score>=60", &v3_60, prod_hr),
        summarize_outcomes("v3:core_score>=70", &v3_70, prod_hr),
        summarize_outcomes("v3:core_et>=11", &v3_no_open, prod_hr),
        summarize_outcomes("v3:core_vix>=18", &v3_vix18, prod_hr),
        summarize_outcomes("v3:core_vix>=18+et>=11", &v3_vix18_no_open, prod_hr),
        summarize_outcomes("v3:no_div+confirm", &v3_minimal_no_div_confirmed, prod_hr),
    ];

    let v3_hr = v3_candidates[1].hit_rate;

    // 5a. Lightweight v3 S/R ablations (all non-S/R v3 factors held constant)
    let v3_score_without_support = |b: &EvaluatedBar| -> f64 {
        let pct: i32 = b
            .prod_v3_opportunity
            .items
            .iter()
            .filter(|&&i| {
                !matches!(
                    i,
                    ChecklistItem::PriceNearSupport | ChecklistItem::PriceApproachingSupport
                )
            })
            .map(|i| i.points_v3_pct())
            .sum();
        pct.clamp(0, 100) as f64
    };
    let v3_score_without_resistance = |b: &EvaluatedBar| -> f64 {
        let pct: i32 = b
            .prod_v3_opportunity
            .items
            .iter()
            .filter(|&&i| i != ChecklistItem::PriceNearResistance)
            .map(|i| i.points_v3_pct())
            .sum();
        pct.clamp(0, 100) as f64
    };

    let v3_sr_no_sup =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = v3_score_without_support(b);
            (s >= 50.0).then_some(s)
        });
    let v3_sr_no_res =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = v3_score_without_resistance(b);
            (s >= 50.0).then_some(s)
        });

    let sr_v3_comparison = vec![
        summarize_outcomes("sr:v3_24h_pct (ref)", &v3_prod_soft, v3_hr),
        summarize_outcomes("sr:v3_no_support_bonus", &v3_sr_no_sup, v3_hr),
        summarize_outcomes("sr:v3_no_res_penalty", &v3_sr_no_res, v3_hr),
    ];

    // 5b. Track 3.3 (Causal 28d Lead/Lag) & Track 5.2 (Causal Self-Audit / Conformal Abstention) gates
    let (v3_hist_by_sym, v3_hist_all) = build_causal_v3_history(timelines, cooldown_bars);

    let v3_score_without_lead_penalty = |b: &EvaluatedBar| -> f64 {
        let raw: f64 = b
            .prod_v3_opportunity
            .items
            .iter()
            .filter(|&&i| i != ChecklistItem::NonLeadingSentimentPenalty)
            .map(|i| i.points_v3())
            .sum();
        (raw * 10.0).clamp(0.0, 100.0)
    };
    let v3_score_with_crowded_penalty = |b: &EvaluatedBar| -> f64 {
        let mut s = b.prod_v3_opportunity.score;
        if b.sentiment_sma.is_finite()
            && b.sentiment_sma > social_sentiment_math::scoring::V3_CROWDED_SENTIMENT_SMA_THRESHOLD
        {
            s = (s - 15.0).max(0.0);
        }
        s
    };
    let d2_with_crowded_pen =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = v3_score_with_crowded_penalty(b);
            (s >= 50.0).then_some(s)
        });
    let c3_news_confirmed =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            (s >= 50.0 && b.has_news && b.news_sentiment.is_some_and(|ns| ns > 0.0)).then_some(s)
        });
    let c3_social_only =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            (s >= 50.0 && !b.has_news).then_some(s)
        });
    let c3_no_news_pen10 =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let mut s = b.prod_v3_opportunity.score;
            if !b.has_news {
                s = (s - 10.0).max(0.0);
            }
            (s >= 50.0).then_some(s)
        });
    let c3_primary_disclosure =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            (s >= 50.0 && b.has_primary_disclosure).then_some(s)
        });
    let c3_news_heavy_dir =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = compute_c3_news_heavy_score(b);
            (s >= 50.0).then_some(s)
        });
    let t33_lead_pos =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = v3_score_without_lead_penalty(b);
            (s >= 50.0 && b.trailing_lead_r.is_none_or(|r| r > 0.0)).then_some(s)
        });
    let t33_lead_10 =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = v3_score_without_lead_penalty(b);
            (s >= 50.0 && b.trailing_lead_r.is_some_and(|r| r >= 0.10)).then_some(s)
        });
    let t33_lead_soft_pen15 =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let mut s = v3_score_without_lead_penalty(b);
            if b.trailing_lead_r.is_some_and(|r| r < 0.10) {
                s = (s - 15.0).max(0.0);
            }
            (s >= 50.0).then_some(s)
        });
    let t33_lead_soft_pen25 =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            (s >= 50.0).then_some(s)
        });
    let t33_lead_beats_lag =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            let ok = match (b.trailing_lead_r, b.trailing_lag_abs_r) {
                (Some(lead), Some(lag)) => lead > 0.0 && lead >= lag,
                (Some(lead), None) => lead > 0.0,
                _ => true,
            };
            (s >= 50.0 && ok).then_some(s)
        });

    let t52_self_audit_block =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            if s < 50.0 {
                return None;
            }
            let cold =
                causal_ticker_trailing_hit_rate(&v3_hist_by_sym, &b.symbol, b.bucket_time, 28, 4)
                    .is_some_and(|(hr, _)| hr < 0.35);
            (!cold).then_some(s)
        });
    let t52_self_audit_pen15 =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let mut s = b.prod_v3_opportunity.score;
            let cold =
                causal_ticker_trailing_hit_rate(&v3_hist_by_sym, &b.symbol, b.bucket_time, 28, 4)
                    .is_some_and(|(hr, _)| hr < 0.35);
            if cold {
                s = (s - 15.0).max(0.0);
            }
            (s >= 50.0).then_some(s)
        });
    let t52_mondrian_35 =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            if s < 50.0 {
                return None;
            }
            let p_hat = (s / 100.0).clamp(0.0, 1.0);
            let pass = causal_mondrian_bad_threshold(&v3_hist_all, b.bucket_time, 28, 0.35, 8)
                .is_none_or(|q_bad| p_hat > q_bad);
            pass.then_some(s)
        });
    let t52_mondrian_25 =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            if s < 50.0 {
                return None;
            }
            let p_hat = (s / 100.0).clamp(0.0, 1.0);
            let pass = causal_mondrian_bad_threshold(&v3_hist_all, b.bucket_time, 28, 0.25, 8)
                .is_none_or(|q_bad| p_hat > q_bad);
            pass.then_some(s)
        });
    let t33_t52_combo =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            if s < 50.0 {
                return None;
            }
            let lead_ok = b.trailing_lead_r.is_none_or(|r| r > 0.0);
            let cold =
                causal_ticker_trailing_hit_rate(&v3_hist_by_sym, &b.symbol, b.bucket_time, 28, 4)
                    .is_some_and(|(hr, _)| hr < 0.35);
            (lead_ok && !cold).then_some(s)
        });
    let t33_lead10_conformal_35 =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            if s < 50.0 || !b.trailing_lead_r.is_some_and(|r| r >= 0.10) {
                return None;
            }
            let p_hat = (s / 100.0).clamp(0.0, 1.0);
            let pass = causal_mondrian_bad_threshold(&v3_hist_all, b.bucket_time, 28, 0.35, 8)
                .is_none_or(|q_bad| p_hat > q_bad);
            pass.then_some(s)
        });
    let t33_lead10_conformal_25 =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            if s < 50.0 || !b.trailing_lead_r.is_some_and(|r| r >= 0.10) {
                return None;
            }
            let p_hat = (s / 100.0).clamp(0.0, 1.0);
            let pass = causal_mondrian_bad_threshold(&v3_hist_all, b.bucket_time, 28, 0.25, 8)
                .is_none_or(|q_bad| p_hat > q_bad);
            pass.then_some(s)
        });
    let t33_soft15_conformal_25 =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let mut s = v3_score_without_lead_penalty(b);
            if b.trailing_lead_r.is_some_and(|r| r < 0.10) {
                s = (s - 15.0).max(0.0);
            }
            if s < 50.0 {
                return None;
            }
            let p_hat = (s / 100.0).clamp(0.0, 1.0);
            let pass = causal_mondrian_bad_threshold(&v3_hist_all, b.bucket_time, 28, 0.25, 8)
                .is_none_or(|q_bad| p_hat > q_bad);
            pass.then_some(s)
        });

    let predictability_gates = vec![
        summarize_outcomes("prod:v3_soft_regime (ref)", &v3_prod_soft, v3_hr),
        summarize_outcomes("t33:lead_r>0", &t33_lead_pos, v3_hr),
        summarize_outcomes("t33:lead_r>=0.10 (Opt A)", &t33_lead_10, v3_hr),
        summarize_outcomes("t33:lead_pen15 (Opt B)", &t33_lead_soft_pen15, v3_hr),
        summarize_outcomes("t33:lead_pen25 (Opt B+)", &t33_lead_soft_pen25, v3_hr),
        summarize_outcomes("t33:lead_beats_lag", &t33_lead_beats_lag, v3_hr),
        summarize_outcomes("t52:ticker_audit_block", &t52_self_audit_block, v3_hr),
        summarize_outcomes("t52:ticker_audit_pen15", &t52_self_audit_pen15, v3_hr),
        summarize_outcomes("t52:mondrian_conformal_35", &t52_mondrian_35, v3_hr),
        summarize_outcomes("t52:mondrian_conformal_25", &t52_mondrian_25, v3_hr),
        summarize_outcomes("t33+t52:lead>0+audit_blk", &t33_t52_combo, v3_hr),
        summarize_outcomes("t33+t52:lead10+conf_35", &t33_lead10_conformal_35, v3_hr),
        summarize_outcomes("t33+t52:lead10+conf_25", &t33_lead10_conformal_25, v3_hr),
        summarize_outcomes("t33+t52:pen15+conf_25", &t33_soft15_conformal_25, v3_hr),
        summarize_outcomes("d2:with_crowded_sma_pen15", &d2_with_crowded_pen, v3_hr),
        summarize_outcomes("c3:news_confirmed", &c3_news_confirmed, v3_hr),
        summarize_outcomes("c3:social_only", &c3_social_only, v3_hr),
        summarize_outcomes("c3:no_news_pen10", &c3_no_news_pen10, v3_hr),
        summarize_outcomes("c3:primary_disclosure", &c3_primary_disclosure, v3_hr),
        summarize_outcomes("c3:news_heavy_dir", &c3_news_heavy_dir, v3_hr),
    ];

    // 5c. Track 4.4 SEC EDGAR filing-window slices (strictly causal `accepted_at <= bucket_time`)
    let sec_v3_insider_buy =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            (s >= 50.0 && b.sec_flags.insider_buy_14d).then_some(s)
        });
    let sec_v3_8k_catalyst =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            (s >= 50.0 && b.sec_flags.catalyst_8k_3d).then_some(s)
        });
    let sec_v3_disc_sell =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            (s >= 50.0 && b.sec_flags.discretionary_sell_14d).then_some(s)
        });
    let sec_v3_10b5_1_sell =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            (s >= 50.0 && b.sec_flags.scheduled_sell_14d).then_some(s)
        });
    let sec_v3_dilution =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            (s >= 50.0 && b.sec_flags.dilution_7d).then_some(s)
        });
    let sec_v3_adverse =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            (s >= 50.0 && b.sec_flags.adverse_8k_7d).then_some(s)
        });
    let sec_v3_block_risk =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = b.prod_v3_opportunity.score;
            (s >= 50.0 && !b.sec_flags.dilution_7d && !b.sec_flags.adverse_8k_7d).then_some(s)
        });
    let sec_core_insider_buy =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = compute_v3_candidate_score(b);
            (s >= 50.0 && b.sec_flags.insider_buy_14d).then_some(s)
        });
    let sec_core_8k_catalyst =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = compute_v3_candidate_score(b);
            (s >= 50.0 && b.sec_flags.catalyst_8k_3d).then_some(s)
        });
    let sec_core_dilution =
        collect_strategy_outcomes(timelines, eval_start, eval_end, cooldown_bars, |b| {
            let s = compute_v3_candidate_score(b);
            (s >= 50.0 && b.sec_flags.dilution_7d).then_some(s)
        });

    let sec_edgar_slices = vec![
        summarize_outcomes("prod:v3_soft_regime (ref)", &v3_prod_soft, v3_hr),
        summarize_outcomes("sec:v3+insider_buy_14d", &sec_v3_insider_buy, v3_hr),
        summarize_outcomes("sec:v3+8k_catalyst_3d", &sec_v3_8k_catalyst, v3_hr),
        summarize_outcomes("sec:v3+disc_sell_14d", &sec_v3_disc_sell, v3_hr),
        summarize_outcomes("sec:v3+10b5_1_sell_14d", &sec_v3_10b5_1_sell, v3_hr),
        summarize_outcomes("sec:v3+dilution_7d", &sec_v3_dilution, v3_hr),
        summarize_outcomes("sec:v3+adverse_8k_7d", &sec_v3_adverse, v3_hr),
        summarize_outcomes("sec:v3_block_dilut_adv", &sec_v3_block_risk, v3_hr),
        summarize_outcomes("sec:core+insider_buy_14d", &sec_core_insider_buy, v3_hr),
        summarize_outcomes("sec:core+8k_catalyst_3d", &sec_core_8k_catalyst, v3_hr),
        summarize_outcomes("sec:core+dilution_7d", &sec_core_dilution, v3_hr),
    ];

    let v3_score_bins = slice_outcomes(
        &v3_prod_soft,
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
        v3_hr,
    );
    let v3_by_symbol = slice_outcomes(&v3_prod_soft, |o| o.symbol.clone(), v3_hr);
    let v3_by_earnings_window = slice_outcomes(
        &v3_50,
        |o| {
            if o.days_to_earnings.is_some_and(|d| (0..=3).contains(&d)) {
                "1_pre_earnings (0..=3d)".to_string()
            } else if o.days_since_earnings.is_some_and(|d| (0..=5).contains(&d)) {
                "2_post_earnings (0..=5d)".to_string()
            } else {
                "3_normal_window".to_string()
            }
        },
        v3_candidates[3].hit_rate,
    );

    // 6. Breakdowns on production v2 (`score >= 50`)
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
    let walk_forward_v3 = run_walk_forward_with_scorer(
        timelines,
        eval_start,
        eval_end,
        train_days,
        test_days,
        cooldown_bars,
        "wf_v3_prod",
        |b| b.prod_v3_opportunity.score,
    );
    let walk_forward_v3_guarded = run_walk_forward_with_scorer(
        timelines,
        eval_start,
        eval_end,
        train_days,
        test_days,
        cooldown_bars,
        "wf_v3g",
        |b| {
            if b.et_hour >= 11 && b.vix_price.is_none_or(|v| v >= 18.0) {
                compute_v3_candidate_score(b)
            } else {
                0.0
            }
        },
    );

    let walk_forward_v3_self_audit = run_walk_forward_with_scorer(
        timelines,
        eval_start,
        eval_end,
        train_days,
        test_days,
        cooldown_bars,
        "wf_v3_aud",
        |b| {
            let mut s = b.prod_v3_opportunity.score;
            let cold =
                causal_ticker_trailing_hit_rate(&v3_hist_by_sym, &b.symbol, b.bucket_time, 28, 4)
                    .is_some_and(|(hr, _)| hr < 0.35);
            if cold {
                s = (s - 15.0).max(0.0);
            }
            s
        },
    );

    let walk_forward_v3_lead_hard = run_walk_forward_with_scorer(
        timelines,
        eval_start,
        eval_end,
        train_days,
        test_days,
        cooldown_bars,
        "wf_v3_ldA",
        |b| {
            if b.trailing_lead_r.is_some_and(|r| r >= 0.10) {
                v3_score_without_lead_penalty(b)
            } else {
                0.0
            }
        },
    );
    let walk_forward_v3_lead_soft = run_walk_forward_with_scorer(
        timelines,
        eval_start,
        eval_end,
        train_days,
        test_days,
        cooldown_bars,
        "wf_v3_ldB",
        |b| {
            let mut s = v3_score_without_lead_penalty(b);
            if b.trailing_lead_r.is_some_and(|r| r < 0.10) {
                s = (s - 15.0).max(0.0);
            }
            s
        },
    );

    let walk_forward_v3_no_support = run_walk_forward_with_scorer(
        timelines,
        eval_start,
        eval_end,
        train_days,
        test_days,
        cooldown_bars,
        "wf_v3_nosup",
        v3_score_without_support,
    );

    EvalReport {
        eval_start,
        eval_end,
        symbols_evaluated: timelines.len(),
        total_open_bars,
        horizon_bars,
        cooldown_bars,
        strategies,
        v3_candidates,
        sr_v3_comparison,
        predictability_gates,
        sec_edgar_slices,
        v3_score_bins,
        v3_by_symbol,
        v3_by_earnings_window,
        score_bins,
        by_symbol,
        by_vix_regime,
        by_session_slice,
        by_source_mix,
        by_topic_group,
        walk_forward,
        walk_forward_v3,
        walk_forward_v3_guarded,
        walk_forward_v3_self_audit,
        walk_forward_v3_lead_hard,
        walk_forward_v3_lead_soft,
        walk_forward_v3_no_support,
    }
}

/// Track C3 evaluation helper: lets news-tier sentiment drive the directional crossover
/// while preserving social-informed `sentiment_z_score` shocks and overall `sentiment_sma`
/// crowding penalties from `prod_v3_opportunity`.
fn compute_c3_news_heavy_score(b: &EvaluatedBar) -> f64 {
    let mut pct: i32 = 0;
    for &item in &b.prod_v3_opportunity.items {
        if matches!(
            item,
            ChecklistItem::BullishSentimentCrossoverPositiveSma
                | ChecklistItem::BullishSentimentCrossoverNegativeSma
        ) {
            continue;
        }
        pct += item.points_v3_pct();
    }
    if b.has_news
        && b.news_decayed_sentiment.is_finite()
        && b.news_sentiment_sma.is_finite()
        && b.news_decayed_sentiment - b.news_sentiment_sma
            > social_sentiment_math::scoring::MIN_CROSSOVER_SPREAD
    {
        let item = if b.news_sentiment_sma > 0.0 {
            ChecklistItem::BullishSentimentCrossoverPositiveSma
        } else {
            ChecklistItem::BullishSentimentCrossoverNegativeSma
        };
        pct += item.points_v3_pct();
    }
    pct.clamp(0, 100) as f64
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
                    high: Some(100.5 + (phase - 10.0).abs()),
                    low: Some(99.5 + (phase - 10.0).abs()),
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
            earnings_calendar: Vec::new(),
            sec_filings: Vec::new(),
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

    #[test]
    fn c2_channel_splits_and_c3_news_heavy_scorer_behave_cleanly() {
        let mut bar = SentimentBar::default();
        crate::db::accumulate_sentiment(
            &mut bar,
            "sec_edgar",
            "Earnings & Guidance",
            1,
            0,
            0,
            3.0,
            9.0,
            2.4,
            0.8,
            0.64,
            0,
            0,
        );
        crate::db::accumulate_sentiment(
            &mut bar, "finnhub", "Market", 0, 0, 1, 1.8, 3.24, -0.9, -0.5, 0.25, 0, 0,
        );
        crate::db::accumulate_sentiment(
            &mut bar,
            "stocktwits",
            "General",
            3,
            0,
            1,
            4.0,
            4.0,
            1.0,
            0.25,
            0.5,
            3,
            1,
        );
        assert_eq!(bar.primary_disclosure_posts, 1);
        assert!((bar.primary_disclosure_sentiment().unwrap() - 0.8).abs() < 1e-12);
        assert_eq!(bar.syndicated_news_posts, 1);
        assert!((bar.syndicated_news_sentiment().unwrap() - (-0.5)).abs() < 1e-12);
        assert_eq!(bar.news_posts, 2);
        assert!((bar.stocktwits_native_sentiment().unwrap() - 0.5).abs() < 1e-12);

        let mut ev = EvaluatedBar {
            symbol: "NVDA".to_string(),
            bucket_time: Utc.with_ymd_and_hms(2026, 11, 1, 16, 0, 0).unwrap(),
            et_hour: 11,
            is_market_open: true,
            price: Some(100.0),
            support: Some(100.0),
            resistance: Some(115.0),
            hourly_atr: Some(2.0),
            hourly_volatility: Some(0.01),
            support_distance_atr: Some(0.0),
            resistance_distance_atr: Some(7.5),
            pe_relative: None,
            decayed_sentiment: 0.2,
            sentiment_sma: 0.05,
            sentiment_macd_hist: None,
            sample_count: 10,
            effective_sample_size: 8.0,
            sentiment_z_score: Some(1.0),
            buzz_z: Some(0.5),
            rvol: Some(1.3),
            future_ret_3h_pct: None,
            news_sentiment: Some(0.35),
            primary_disclosure_sentiment: Some(0.4),
            syndicated_news_sentiment: Some(0.2),
            social_sentiment: Some(0.1),
            news_social_divergence: Some(0.25),
            has_news: true,
            has_primary_disclosure: true,
            stocktwits_native_sentiment: Some(0.5),
            news_decayed_sentiment: 0.35,
            news_sentiment_sma: 0.10,
            has_catalyst_topic: true,
            catalyst_post_share: Some(0.5),
            earnings_post_share: Some(0.5),
            technical_post_share: Some(0.0),
            vix_price: Some(20.0),
            days_to_earnings: None,
            days_since_earnings: None,
            sec_flags: crate::features::SecWindowFlags::default(),
            trailing_lead_r: Some(0.2),
            trailing_lag_abs_r: None,
            prod_opportunity: social_sentiment_math::scoring::OpportunityResult {
                score: 50.0,
                class: social_sentiment_math::scoring::OpportunityClass::Accumulate,
                strategy_kind:
                    social_sentiment_math::scoring::OpportunityStrategy::LongSharesOrBullCallSpread,
                classification: "ACCUMULATE",
                color: "teal",
                strategy: "",
                description: "",
                items: vec![
                    ChecklistItem::PriceNearSupport,                     // +25
                    ChecklistItem::BullishSentimentCrossoverNegativeSma, // +10 (replaced)
                ],
            },
            prod_v3_opportunity: social_sentiment_math::scoring::OpportunityResult {
                score: 35.0,
                class: social_sentiment_math::scoring::OpportunityClass::HoldNeutral,
                strategy_kind:
                    social_sentiment_math::scoring::OpportunityStrategy::HoldOrSellCoveredCalls,
                classification: "HOLD / NEUTRAL",
                color: "slate",
                strategy: "",
                description: "",
                items: vec![
                    ChecklistItem::PriceNearSupport,                     // +25
                    ChecklistItem::BullishSentimentCrossoverNegativeSma, // +10 (replaced by +25 positive news SMA crossover)
                ],
            },
            forward_barrier: social_sentiment_math::scoring::BarrierEvaluation {
                quality: social_sentiment_math::scoring::SignalQuality::Pending,
                barrier_pct: Some(2.0),
                realized_return_pct: None,
                bars_observed: 0,
            },
            forward_resolved_at: None,
            forward_excess_return_pct: None,
            forward_realized_range_pct: None,
            forward_range_end_at: None,
            forward_range_vol_ratio: None,
        };
        assert_eq!(compute_c3_news_heavy_score(&ev), 50.0);
        ev.has_news = false;
        assert_eq!(compute_c3_news_heavy_score(&ev), 25.0);
    }

    #[test]
    fn v3_candidate_score_drops_divergence_and_rewards_consensus_shock_and_rvol() {
        use social_sentiment_math::scoring::{
            BarrierEvaluation, OpportunityClass, OpportunityResult, OpportunityStrategy,
        };

        let make_bar = |items: Vec<ChecklistItem>,
                        news: Option<f64>,
                        social: Option<f64>,
                        sent_z: Option<f64>,
                        rvol: Option<f64>| EvaluatedBar {
            symbol: "NVDA".to_string(),
            bucket_time: Utc.with_ymd_and_hms(2026, 11, 1, 16, 0, 0).unwrap(),
            et_hour: 11,
            is_market_open: true,
            price: Some(100.0),
            support: Some(100.0),
            resistance: Some(110.0),
            hourly_atr: Some(2.0),
            hourly_volatility: Some(0.01),
            support_distance_atr: Some(0.0),
            resistance_distance_atr: Some(5.0),
            pe_relative: Some(0.1),
            decayed_sentiment: 0.3,
            sentiment_sma: 0.1,
            sentiment_macd_hist: Some(0.02),
            sample_count: 10,
            effective_sample_size: 10.0,
            sentiment_z_score: sent_z,
            buzz_z: Some(1.0),
            rvol,
            future_ret_3h_pct: Some(0.1),
            news_sentiment: news,
            primary_disclosure_sentiment: None,
            syndicated_news_sentiment: news,
            social_sentiment: social,
            news_social_divergence: match (news, social) {
                (Some(n), Some(s)) => Some(n - s),
                _ => None,
            },
            has_news: news.is_some(),
            has_primary_disclosure: false,
            stocktwits_native_sentiment: None,
            news_decayed_sentiment: news.unwrap_or(0.0),
            news_sentiment_sma: 0.0,
            has_catalyst_topic: true,
            catalyst_post_share: Some(0.5),
            earnings_post_share: Some(0.1),
            technical_post_share: Some(0.2),
            vix_price: Some(20.0),
            days_to_earnings: None,
            days_since_earnings: None,
            sec_flags: crate::features::SecWindowFlags::default(),
            trailing_lead_r: None,
            trailing_lag_abs_r: None,
            prod_opportunity: OpportunityResult {
                score: 50.0,
                class: OpportunityClass::Accumulate,
                strategy_kind: OpportunityStrategy::LongSharesOrBullCallSpread,
                classification: "ACCUMULATE",
                color: "teal",
                strategy: "",
                description: "",
                items: items.clone(),
            },
            prod_v3_opportunity: OpportunityResult {
                score: 50.0,
                class: OpportunityClass::Accumulate,
                strategy_kind: OpportunityStrategy::LongSharesOrBullCallSpread,
                classification: "ACCUMULATE",
                color: "teal",
                strategy: "",
                description: "",
                items,
            },
            forward_barrier: BarrierEvaluation {
                quality: SignalQuality::Pending,
                realized_return_pct: None,
                barrier_pct: None,
                bars_observed: 0,
            },
            forward_resolved_at: None,
            forward_excess_return_pct: None,
            forward_realized_range_pct: None,
            forward_range_end_at: None,
            forward_range_vol_ratio: None,
        };

        // Support + divergence alone drops divergence -> 25 (no longer triggers >= 50)
        let div_only = make_bar(
            vec![
                ChecklistItem::PriceNearSupport,
                ChecklistItem::BullishSentimentDivergence,
            ],
            None,
            None,
            None,
            None,
        );
        assert_eq!(compute_v3_candidate_score(&div_only), 25.0);

        // Support (+25) + news>0&social>0 (+20) + sent_z>=1.0 (+20) + rvol>=1.2 (+15) = 80
        let full = make_bar(
            vec![ChecklistItem::PriceNearSupport],
            Some(0.25),
            Some(0.30),
            Some(1.2),
            Some(1.4),
        );
        assert_eq!(compute_v3_candidate_score(&full), 80.0);

        // Negative news (-15) penalizes support (+25) -> 10
        let neg_news = make_bar(
            vec![ChecklistItem::PriceNearSupport],
            Some(-0.25),
            Some(0.40),
            None,
            None,
        );
        assert_eq!(compute_v3_candidate_score(&neg_news), 10.0);
    }
}
