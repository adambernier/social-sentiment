//! Live-vs-backtest parity auditing for `signal_ledger`.
//!
//! Replays the exact cross-symbol `v3` + Mondrian conformal pipeline over offline
//! PostgreSQL histories and compares frozen live `signal_ledger` records against
//! strictly causal offline replay to catch silent drift (late-arriving posts,
//! quote lag, conformal window shifts, or settlement discrepancies).

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use social_sentiment_math::{
    conformal::{
        evaluate_conformal_signal_tier, mondrian_bad_score_threshold, ConformalSignalTier,
        DEFAULT_MONDRIAN_BAD_ALPHA, DEFAULT_MONDRIAN_MIN_BAD_SAMPLES,
    },
    portfolio::{
        simulate_paper_portfolio, PaperPortfolioConfig, PaperPortfolioSummary, PaperTrade,
    },
    scoring::{apply_signal_cooldown, SignalQuality, SIGNAL_COOLDOWN_OPEN_BARS},
};

use crate::db::SignalLedgerRecord;
use crate::features::EvaluatedBar;

pub const DEFAULT_SCORE_TOLERANCE_PTS: f64 = 0.01;
pub const DEFAULT_PRICE_TOLERANCE_PCT: f64 = 0.10;
pub const DEFAULT_CONFORMAL_WINDOW_DAYS: i64 = 28;

/// Configuration for [`audit_ledger_parity`].
#[derive(Debug, Clone, Copy)]
pub struct LedgerAuditConfig {
    pub score_tolerance_pts: f64,
    pub price_tolerance_pct: f64,
    pub cooldown_bars: usize,
    pub conformal_window_days: i64,
}

impl Default for LedgerAuditConfig {
    fn default() -> Self {
        Self {
            score_tolerance_pts: DEFAULT_SCORE_TOLERANCE_PTS,
            price_tolerance_pct: DEFAULT_PRICE_TOLERANCE_PCT,
            cooldown_bars: SIGNAL_COOLDOWN_OPEN_BARS,
            conformal_window_days: DEFAULT_CONFORMAL_WINDOW_DAYS,
        }
    }
}

/// Serializable mirror of [`PaperPortfolioSummary`] for audit output.
#[derive(Debug, Clone, Serialize)]
pub struct PaperPortfolioAudit {
    pub initial_equity: f64,
    pub final_equity: f64,
    pub total_return_pct: f64,
    pub max_drawdown_pct: f64,
    pub trades_taken: usize,
    pub trades_skipped_capacity: usize,
    pub peak_concurrent: usize,
    pub max_concurrent_positions: usize,
    pub round_trip_cost_bps: f64,
    pub net_profit_factor: Option<f64>,
    pub avg_net_trade_return_pct: Option<f64>,
}

impl From<PaperPortfolioSummary> for PaperPortfolioAudit {
    fn from(s: PaperPortfolioSummary) -> Self {
        Self {
            initial_equity: s.initial_equity,
            final_equity: s.final_equity,
            total_return_pct: s.total_return_pct,
            max_drawdown_pct: s.max_drawdown_pct,
            trades_taken: s.trades_taken,
            trades_skipped_capacity: s.trades_skipped_capacity,
            peak_concurrent: s.peak_concurrent,
            max_concurrent_positions: s.max_concurrent_positions,
            round_trip_cost_bps: s.round_trip_cost_bps,
            net_profit_factor: s.net_profit_factor,
            avg_net_trade_return_pct: s.avg_net_trade_return_pct,
        }
    }
}

/// Aggregate parity counts and maximum observed drift magnitudes.
#[derive(Debug, Clone, Default, Serialize)]
pub struct LedgerParitySummary {
    pub total_rows: usize,
    pub exact_matches: usize,
    pub missing_bars: usize,
    pub emission_mismatches: usize,
    pub score_mismatches: usize,
    pub tier_mismatches: usize,
    pub price_mismatches: usize,
    pub outcome_mismatches: usize,
    pub max_abs_score_delta: f64,
    pub max_abs_price_delta_pct: f64,
    pub max_abs_return_delta_pct: f64,
}

/// Per-row comparison between a frozen `signal_ledger` emission and offline replay.
#[derive(Debug, Clone, Serialize)]
pub struct LedgerRowDiff {
    pub id: i64,
    pub symbol: String,
    pub bucket_hour: DateTime<Utc>,
    pub bar_found: bool,
    pub replay_emitted: bool,
    pub live_score: f64,
    pub replay_score: Option<f64>,
    pub score_delta: Option<f64>,
    pub live_entry_price: f64,
    pub replay_entry_price: Option<f64>,
    pub entry_price_delta_pct: Option<f64>,
    pub live_tier: String,
    pub replay_tier: Option<String>,
    pub live_status: String,
    pub replay_status: Option<String>,
    pub return_delta_pct: Option<f64>,
    pub sentiment_z_delta: Option<f64>,
    pub rvol_delta: Option<f64>,
    pub vix_delta: Option<f64>,
    pub lead_r_delta: Option<f64>,
    pub drift_flags: Vec<String>,
}

/// Full live-vs-backtest parity audit report.
#[derive(Debug, Clone, Serialize)]
pub struct LedgerAuditReport {
    pub score_tolerance_pts: f64,
    pub price_tolerance_pct: f64,
    pub conformal_window_days: i64,
    pub summary: LedgerParitySummary,
    pub portfolio_all: PaperPortfolioAudit,
    pub portfolio_high_conviction: PaperPortfolioAudit,
    pub rows: Vec<LedgerRowDiff>,
}

#[derive(Debug, Clone, Copy)]
struct ReplayResolvedEvent {
    resolved_at: DateTime<Utc>,
    score: f64,
    is_good: bool,
}

fn ledger_tier_str(tier: ConformalSignalTier) -> &'static str {
    match tier {
        ConformalSignalTier::HighConviction => "high_conviction",
        ConformalSignalTier::Standard => "standard_buy",
        ConformalSignalTier::Abstain => "abstain",
    }
}

fn opt_delta(live: Option<f64>, replay: Option<f64>) -> Option<f64> {
    match (live, replay) {
        (Some(l), Some(r)) if l.is_finite() && r.is_finite() => Some(r - l),
        _ => None,
    }
}

fn build_replay_trades(rows: &[SignalLedgerRecord], hc_only: bool) -> Vec<PaperTrade> {
    rows.iter()
        .filter(|r| !hc_only || r.conformal_tier == "high_conviction")
        .filter(|r| r.status == "good" || r.status == "bad")
        .filter_map(|r| {
            let ret = r.realized_return_pct.filter(|v| v.is_finite())?;
            let entry_ts = r.bucket_hour.timestamp();
            let exit_ts = r
                .resolved_at
                .map(|t| t.timestamp())
                .unwrap_or(entry_ts)
                .max(entry_ts);
            Some(PaperTrade {
                id: r.id,
                entry_ts,
                exit_ts,
                realized_return_pct: ret,
            })
        })
        .collect()
}

/// Audit frozen `signal_ledger` rows against strictly causal offline replay timelines.
pub fn audit_ledger_parity(
    ledger_rows: &[SignalLedgerRecord],
    timelines: &[Vec<EvaluatedBar>],
    config: LedgerAuditConfig,
) -> LedgerAuditReport {
    let mut bar_index: HashMap<(&str, DateTime<Utc>), (&EvaluatedBar, bool)> = HashMap::new();
    let mut resolved_events: Vec<ReplayResolvedEvent> = Vec::new();

    for tl in timelines {
        if tl.is_empty() {
            continue;
        }
        let raw_buy: Vec<bool> = tl
            .iter()
            .map(|b| b.prod_v3_opportunity.score >= 50.0)
            .collect();
        let is_open: Vec<bool> = tl.iter().map(|b| b.is_market_open).collect();
        let emitted = apply_signal_cooldown(&raw_buy, &is_open, config.cooldown_bars);
        for (i, bar) in tl.iter().enumerate() {
            bar_index.insert((bar.symbol.as_str(), bar.bucket_time), (bar, emitted[i]));
            if emitted[i] {
                if let Some(resolved_at) = bar.forward_resolved_at {
                    match bar.forward_barrier.quality {
                        SignalQuality::Good => resolved_events.push(ReplayResolvedEvent {
                            resolved_at,
                            score: bar.prod_v3_opportunity.score,
                            is_good: true,
                        }),
                        SignalQuality::Bad => resolved_events.push(ReplayResolvedEvent {
                            resolved_at,
                            score: bar.prod_v3_opportunity.score,
                            is_good: false,
                        }),
                        SignalQuality::Pending => {}
                    }
                }
            }
        }
    }
    resolved_events.sort_by_key(|e| e.resolved_at);

    let mut summary = LedgerParitySummary {
        total_rows: ledger_rows.len(),
        ..LedgerParitySummary::default()
    };
    let mut diffs = Vec::with_capacity(ledger_rows.len());

    for row in ledger_rows {
        let Some(&(bar, replay_emitted)) = bar_index.get(&(row.symbol.as_str(), row.bucket_hour))
        else {
            summary.missing_bars += 1;
            diffs.push(LedgerRowDiff {
                id: row.id,
                symbol: row.symbol.clone(),
                bucket_hour: row.bucket_hour,
                bar_found: false,
                replay_emitted: false,
                live_score: row.score,
                replay_score: None,
                score_delta: None,
                live_entry_price: row.entry_price,
                replay_entry_price: None,
                entry_price_delta_pct: None,
                live_tier: row.conformal_tier.clone(),
                replay_tier: None,
                live_status: row.status.clone(),
                replay_status: None,
                return_delta_pct: None,
                sentiment_z_delta: None,
                rvol_delta: None,
                vix_delta: None,
                lead_r_delta: None,
                drift_flags: vec!["missing_bar".to_string()],
            });
            continue;
        };

        // Strictly causal Mondrian false-alarm ceiling `q_bad` matching `conformal_cal.rs::q_bad_at`.
        let window_start = row.bucket_hour - Duration::days(config.conformal_window_days);
        let end_idx = resolved_events.partition_point(|e| e.resolved_at < row.bucket_hour);
        let start_idx =
            resolved_events[..end_idx].partition_point(|e| e.resolved_at < window_start);
        let mut bad_scores: Vec<f64> = resolved_events[start_idx..end_idx]
            .iter()
            .filter(|e| !e.is_good)
            .map(|e| (e.score / 100.0).clamp(0.0, 1.0))
            .collect();
        bad_scores.sort_by(f64::total_cmp);
        let q_bad = mondrian_bad_score_threshold(
            &bad_scores,
            DEFAULT_MONDRIAN_BAD_ALPHA,
            DEFAULT_MONDRIAN_MIN_BAD_SAMPLES,
        );
        let replay_score = bar.prod_v3_opportunity.score;
        let replay_tier = evaluate_conformal_signal_tier(replay_score, bar.trailing_lead_r, q_bad);
        let replay_tier_str = ledger_tier_str(replay_tier);
        let replay_status = bar.forward_barrier.quality.as_str().to_string();

        let mut flags = Vec::new();
        if !replay_emitted {
            summary.emission_mismatches += 1;
            flags.push("not_emitted_in_replay".to_string());
        }

        let score_delta = replay_score - row.score;
        let abs_score = score_delta.abs();
        if abs_score > summary.max_abs_score_delta {
            summary.max_abs_score_delta = abs_score;
        }
        if abs_score > config.score_tolerance_pts {
            summary.score_mismatches += 1;
            flags.push("score_drift".to_string());
        }

        let entry_price_delta_pct = bar.price.and_then(|rp| {
            (row.entry_price.is_finite() && row.entry_price > 0.0 && rp.is_finite())
                .then_some(((rp - row.entry_price) / row.entry_price) * 100.0)
        });
        if let Some(pd) = entry_price_delta_pct {
            let abs_pd = pd.abs();
            if abs_pd > summary.max_abs_price_delta_pct {
                summary.max_abs_price_delta_pct = abs_pd;
            }
            if abs_pd > config.price_tolerance_pct {
                summary.price_mismatches += 1;
                flags.push("price_drift".to_string());
            }
        } else {
            summary.price_mismatches += 1;
            flags.push("price_drift".to_string());
        }

        if replay_tier_str != row.conformal_tier {
            summary.tier_mismatches += 1;
            flags.push("tier_drift".to_string());
        }

        let live_terminal = row.status == "good" || row.status == "bad";
        let replay_terminal = matches!(
            bar.forward_barrier.quality,
            SignalQuality::Good | SignalQuality::Bad
        );
        if live_terminal && replay_terminal && replay_status != row.status {
            summary.outcome_mismatches += 1;
            flags.push("outcome_drift".to_string());
        }

        let return_delta_pct = opt_delta(
            row.realized_return_pct,
            bar.forward_barrier.realized_return_pct,
        );
        if let Some(rd) = return_delta_pct {
            let abs_rd = rd.abs();
            if abs_rd > summary.max_abs_return_delta_pct {
                summary.max_abs_return_delta_pct = abs_rd;
            }
        }

        if flags.is_empty() {
            summary.exact_matches += 1;
        }

        diffs.push(LedgerRowDiff {
            id: row.id,
            symbol: row.symbol.clone(),
            bucket_hour: row.bucket_hour,
            bar_found: true,
            replay_emitted,
            live_score: row.score,
            replay_score: Some(replay_score),
            score_delta: Some(score_delta),
            live_entry_price: row.entry_price,
            replay_entry_price: bar.price,
            entry_price_delta_pct,
            live_tier: row.conformal_tier.clone(),
            replay_tier: Some(replay_tier_str.to_string()),
            live_status: row.status.clone(),
            replay_status: Some(replay_status),
            return_delta_pct,
            sentiment_z_delta: opt_delta(row.sentiment_z_score, bar.sentiment_z_score),
            rvol_delta: opt_delta(row.rvol, bar.rvol),
            vix_delta: opt_delta(row.vix_price, bar.vix_price),
            lead_r_delta: opt_delta(row.trailing_lead_r, bar.trailing_lead_r),
            drift_flags: flags,
        });
    }

    let pf_cfg = PaperPortfolioConfig::default();
    let portfolio_all =
        simulate_paper_portfolio(&build_replay_trades(ledger_rows, false), pf_cfg).into();
    let portfolio_high_conviction =
        simulate_paper_portfolio(&build_replay_trades(ledger_rows, true), pf_cfg).into();

    LedgerAuditReport {
        score_tolerance_pts: config.score_tolerance_pts,
        price_tolerance_pct: config.price_tolerance_pct,
        conformal_window_days: config.conformal_window_days,
        summary,
        portfolio_all,
        portfolio_high_conviction,
        rows: diffs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::SecWindowFlags;
    use social_sentiment_math::scoring::{
        BarrierEvaluation, OpportunityClass, OpportunityResult, OpportunityStrategy,
    };

    fn ts(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn make_bar(
        symbol: &str,
        bucket_hour: DateTime<Utc>,
        price: f64,
        score: f64,
        quality: SignalQuality,
        realized_return_pct: Option<f64>,
    ) -> EvaluatedBar {
        let class = if score >= 50.0 {
            OpportunityClass::Accumulate
        } else {
            OpportunityClass::NoSetup
        };
        let strategy_kind = OpportunityStrategy::StandAside;
        let opp = OpportunityResult {
            score,
            class,
            strategy_kind,
            classification: class.as_str(),
            color: class.color(),
            strategy: strategy_kind.as_str(),
            description: strategy_kind.description(),
            items: Vec::new(),
        };
        EvaluatedBar {
            symbol: symbol.to_string(),
            bucket_time: bucket_hour,
            et_hour: 11,
            is_market_open: true,
            price: Some(price),
            support: Some(price * 0.99),
            resistance: Some(price * 1.05),
            hourly_atr: Some(price * 0.015),
            hourly_volatility: Some(0.01),
            support_distance_atr: Some(0.67),
            resistance_distance_atr: Some(3.33),
            pe_relative: Some(0.1),
            decayed_sentiment: 0.2,
            sentiment_sma: 0.05,
            sentiment_macd_hist: Some(0.01),
            sample_count: 10,
            effective_sample_size: 10.0,
            sentiment_z_score: Some(1.1),
            buzz_z: Some(0.5),
            rvol: Some(1.3),
            future_ret_3h_pct: Some(0.2),
            news_sentiment: Some(0.15),
            primary_disclosure_sentiment: None,
            syndicated_news_sentiment: Some(0.15),
            social_sentiment: Some(0.25),
            news_social_divergence: Some(-0.10),
            has_news: true,
            has_primary_disclosure: false,
            stocktwits_native_sentiment: None,
            news_decayed_sentiment: 0.15,
            news_sentiment_sma: 0.05,
            has_catalyst_topic: false,
            catalyst_post_share: Some(0.0),
            earnings_post_share: Some(0.0),
            technical_post_share: Some(0.2),
            vix_price: Some(20.0),
            days_to_earnings: None,
            days_since_earnings: None,
            sec_flags: SecWindowFlags::default(),
            trailing_lead_r: Some(0.22),
            trailing_lag_abs_r: Some(0.05),
            prod_opportunity: opp.clone(),
            prod_v3_opportunity: opp,
            forward_barrier: BarrierEvaluation {
                quality,
                barrier_pct: Some(2.0),
                realized_return_pct,
                bars_observed: 4,
            },
            forward_resolved_at: (quality != SignalQuality::Pending)
                .then_some(bucket_hour + Duration::hours(4)),
            forward_excess_return_pct: realized_return_pct,
            forward_realized_range_pct: Some(2.5),
            forward_range_end_at: Some(bucket_hour + Duration::hours(6)),
            forward_range_vol_ratio: Some(1.02),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn make_ledger_row(
        id: i64,
        symbol: &str,
        bucket_hour: DateTime<Utc>,
        price: f64,
        score: f64,
        tier: &str,
        status: &str,
        realized_return_pct: Option<f64>,
    ) -> SignalLedgerRecord {
        SignalLedgerRecord {
            id,
            symbol: symbol.to_string(),
            bucket_hour,
            model_version: "v3".to_string(),
            entry_price: price,
            score,
            conformal_tier: tier.to_string(),
            conformal_threshold_pct: None,
            calibrated_hit_prob: None,
            sentiment_z_score: Some(1.1),
            rvol: Some(1.3),
            vix_price: Some(20.0),
            trailing_lead_r: Some(0.22),
            days_to_earnings: None,
            status: status.to_string(),
            resolved_at: (status == "good" || status == "bad")
                .then_some(bucket_hour + Duration::hours(4)),
            exit_price: realized_return_pct.map(|r| price * (1.0 + r / 100.0)),
            realized_return_pct,
            horizon_bars: 6,
        }
    }

    #[test]
    fn empty_ledger_produces_zero_counts_and_default_equity() {
        let report = audit_ledger_parity(&[], &[], LedgerAuditConfig::default());
        assert_eq!(report.summary.total_rows, 0);
        assert_eq!(report.summary.exact_matches, 0);
        assert_eq!(report.portfolio_all.final_equity, 10_000.0);
        assert_eq!(report.portfolio_high_conviction.final_equity, 10_000.0);
    }

    #[test]
    fn exact_match_and_drift_flags_are_classified_accurately() {
        let t1 = ts("2026-12-19T15:00:00Z");
        let t2 = ts("2026-12-20T15:00:00Z");
        let t3 = ts("2026-12-21T15:00:00Z");
        let t4 = ts("2026-12-22T15:00:00Z");

        let timeline = vec![
            make_bar("NVDA", t1, 130.0, 65.0, SignalQuality::Good, Some(2.5)),
            make_bar("NVDA", t2, 131.0, 70.0, SignalQuality::Bad, Some(-2.0)),
            make_bar("NVDA", t3, 132.5, 60.0, SignalQuality::Good, Some(1.5)),
        ];

        let ledger = vec![
            // Exact match
            make_ledger_row(
                1,
                "NVDA",
                t1,
                130.0,
                65.0,
                "standard_buy",
                "good",
                Some(2.5),
            ),
            // Score + price + tier + outcome drift
            make_ledger_row(
                2,
                "NVDA",
                t2,
                130.0,
                60.0,
                "high_conviction",
                "good",
                Some(2.0),
            ),
            // Missing bar
            make_ledger_row(3, "AMD", t4, 120.0, 55.0, "standard_buy", "pending", None),
        ];

        let report = audit_ledger_parity(&ledger, &[timeline], LedgerAuditConfig::default());
        assert_eq!(report.summary.total_rows, 3);
        assert_eq!(report.summary.exact_matches, 1);
        assert_eq!(report.summary.missing_bars, 1);
        assert_eq!(report.summary.score_mismatches, 1);
        assert_eq!(report.summary.price_mismatches, 1);
        assert_eq!(report.summary.tier_mismatches, 1);
        assert_eq!(report.summary.outcome_mismatches, 1);
        assert!(report.rows[0].drift_flags.is_empty());
        assert!(report.rows[1]
            .drift_flags
            .contains(&"score_drift".to_string()));
        assert!(report.rows[1]
            .drift_flags
            .contains(&"price_drift".to_string()));
        assert!(report.rows[1]
            .drift_flags
            .contains(&"tier_drift".to_string()));
        assert!(report.rows[1]
            .drift_flags
            .contains(&"outcome_drift".to_string()));
        assert_eq!(report.rows[2].drift_flags, vec!["missing_bar".to_string()]);
        assert_eq!(report.portfolio_all.trades_taken, 2);
        assert_eq!(report.portfolio_high_conviction.trades_taken, 1);
    }

    #[test]
    fn detects_emission_mismatch_when_replay_below_threshold_or_cooled_down() {
        let t1 = ts("2026-12-19T15:00:00Z");
        let timeline = vec![make_bar(
            "INTC",
            t1,
            24.0,
            40.0,
            SignalQuality::Pending,
            None,
        )];
        let ledger = vec![make_ledger_row(
            1,
            "INTC",
            t1,
            24.0,
            55.0,
            "standard_buy",
            "pending",
            None,
        )];
        let report = audit_ledger_parity(&ledger, &[timeline], LedgerAuditConfig::default());
        assert_eq!(report.summary.emission_mismatches, 1);
        assert!(report.rows[0]
            .drift_flags
            .contains(&"not_emitted_in_replay".to_string()));
        assert!(report.rows[0]
            .drift_flags
            .contains(&"score_drift".to_string()));
    }
}
