//! `signal-eval`: Read-only walk-forward signal evaluation & ablation CLI.
//!
//! Runs the exact `social-sentiment-math` signal engine over historical PostgreSQL
//! facts (`hourly_sentiment_facts`, `market_hourly_facts`, `posts`, `stock_quotes`,
//! `stock_metrics_history`) with zero lookahead, producing:
//! - Null baselines (`random_open_bar`, `support_only`)
//! - Production v2 tiers (`score >= 50`, `65`, `75`)
//! - Rule leave-one-out ablations (`no_pe_relative`, `no_divergence`, etc.)
//! - Candidate Track 3 / 4.1 filter experiments (`sentimentZScore`, `NQ=F` trend, `RVOL`, news confirmation)
//! - Slices by score bin, symbol, VIX regime, ET session window, source mix, and topic group
//! - Strictly walk-forward out-of-sample threshold calibration

mod db;
mod eval;
mod export;
mod features;
mod ledger_audit;
mod stats;

use anyhow::{bail, Context, Result};
use chrono::{Duration, Timelike, Utc};
use social_sentiment_math::scoring::{SIGNAL_COOLDOWN_OPEN_BARS, TRIPLE_BARRIER_HORIZON_OPEN_BARS};
use stats::EvalSummary;
use std::env;
use std::fs;
use std::path::PathBuf;

struct CliArgs {
    dsn: Option<String>,
    days: i64,
    symbols: Option<Vec<String>>,
    train_days: i64,
    test_days: i64,
    horizon_bars: usize,
    cooldown_bars: usize,
    json_out: Option<PathBuf>,
    audit_ledger: bool,
    audit_score_tol: f64,
    audit_price_tol_pct: f64,
    export_features: Option<PathBuf>,
    export_calibration: Option<PathBuf>,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            dsn: None,
            days: 90,
            symbols: None,
            train_days: 28,
            test_days: 7,
            horizon_bars: TRIPLE_BARRIER_HORIZON_OPEN_BARS,
            cooldown_bars: SIGNAL_COOLDOWN_OPEN_BARS,
            json_out: None,
            audit_ledger: false,
            audit_score_tol: ledger_audit::DEFAULT_SCORE_TOLERANCE_PTS,
            audit_price_tol_pct: ledger_audit::DEFAULT_PRICE_TOLERANCE_PCT,
            export_features: None,
            export_calibration: None,
        }
    }
}

fn parse_args<I: IntoIterator<Item = String>>(iter: I) -> Result<CliArgs> {
    let mut args = CliArgs::default();
    let mut it = iter.into_iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "-h" | "--help" => {
                print_usage();
                std::process::exit(0);
            }
            "--dsn" => {
                args.dsn = Some(it.next().context("--dsn requires a PostgreSQL URL")?);
            }
            "--days" => {
                let v = it.next().context("--days requires an integer")?;
                args.days = v
                    .parse::<i64>()
                    .context("--days must be a positive integer")?;
                if args.days <= 0 {
                    bail!("--days must be > 0");
                }
            }
            "--symbols" => {
                let v = it
                    .next()
                    .context("--symbols requires a comma-separated list")?;
                let parsed: Vec<String> = v
                    .split(',')
                    .map(|s| s.trim().to_uppercase())
                    .filter(|s| !s.is_empty())
                    .collect();
                if !parsed.is_empty() {
                    args.symbols = Some(parsed);
                }
            }
            "--train-days" => {
                let v = it.next().context("--train-days requires an integer")?;
                args.train_days = v.parse::<i64>().context("--train-days must be > 0")?;
                if args.train_days <= 0 {
                    bail!("--train-days must be > 0");
                }
            }
            "--test-days" => {
                let v = it.next().context("--test-days requires an integer")?;
                args.test_days = v.parse::<i64>().context("--test-days must be > 0")?;
                if args.test_days <= 0 {
                    bail!("--test-days must be > 0");
                }
            }
            "--horizon" => {
                let v = it.next().context("--horizon requires an integer")?;
                args.horizon_bars = v.parse::<usize>().context("--horizon must be > 0")?;
                if args.horizon_bars == 0 {
                    bail!("--horizon must be > 0");
                }
            }
            "--cooldown" => {
                let v = it.next().context("--cooldown requires an integer")?;
                args.cooldown_bars = v.parse::<usize>().context("--cooldown must be >= 0")?;
            }
            "--json" => {
                let v = it.next().context("--json requires a file path")?;
                args.json_out = Some(PathBuf::from(v));
            }
            "--audit-ledger" => {
                args.audit_ledger = true;
            }
            "--audit-score-tol" => {
                let v = it
                    .next()
                    .context("--audit-score-tol requires a non-negative number")?;
                let tol = v
                    .parse::<f64>()
                    .context("--audit-score-tol must be a valid number")?;
                if !tol.is_finite() || tol < 0.0 {
                    bail!("--audit-score-tol must be finite and >= 0");
                }
                args.audit_score_tol = tol;
            }
            "--audit-price-tol-pct" => {
                let v = it
                    .next()
                    .context("--audit-price-tol-pct requires a non-negative number")?;
                let tol = v
                    .parse::<f64>()
                    .context("--audit-price-tol-pct must be a valid number")?;
                if !tol.is_finite() || tol < 0.0 {
                    bail!("--audit-price-tol-pct must be finite and >= 0");
                }
                args.audit_price_tol_pct = tol;
            }
            "--export-features" => {
                let v = it
                    .next()
                    .context("--export-features requires a file path")?;
                args.export_features = Some(PathBuf::from(v));
            }
            "--export-calibration" => {
                let v = it
                    .next()
                    .context("--export-calibration requires a file path")?;
                args.export_calibration = Some(PathBuf::from(v));
            }
            other => bail!("unknown argument: {other} (pass --help for usage)"),
        }
    }
    Ok(args)
}

fn print_usage() {
    println!(
        "Usage: signal-eval [OPTIONS]\n\
         \n\
         Options:\n\
           --dsn <URL>           PostgreSQL DSN (defaults to DATABASE_DSN env var)\n\
           --days <N>            Evaluation lookback in days (default: 90)\n\
           --symbols <CSV>       Comma-separated tickers to evaluate (default: all active)\n\
           --train-days <N>      Walk-forward trailing calibration window in days (default: 28)\n\
           --test-days <N>       Walk-forward OOS test fold width in days (default: 7)\n\
           --horizon <N>         Triple-barrier horizon in regular-session hours (default: 6)\n\
           --cooldown <N>        Refractory cooldown in regular-session hours (default: 4)\n\
           --audit-ledger        Audit live signal_ledger rows against offline replay\n\
           --audit-score-tol <F> Score drift tolerance in points (default: 0.01)\n\
           --audit-price-tol-pct <F> Entry price drift tolerance in % (default: 0.10)\n\
           --export-features <PATH> Export regular-session causal features & targets to CSV\n\
           --export-calibration <PATH> Export scored posts & forward 6h returns to CSV\n\
           --json <PATH>         Write full JSON report to PATH"
    );
}

fn fmt_pct(v: Option<f64>) -> String {
    match v {
        Some(x) if x.is_finite() => format!("{:>6.1}%", x * 100.0),
        _ => "     - ".to_string(),
    }
}

fn fmt_signed_pct_pts(v: Option<f64>) -> String {
    match v {
        Some(x) if x.is_finite() => format!("{:>+6.1}pp", x * 100.0),
        _ => "      - ".to_string(),
    }
}

fn fmt_ret(v: Option<f64>) -> String {
    match v {
        Some(x) if x.is_finite() => format!("{:>+6.2}%", x),
        _ => "     - ".to_string(),
    }
}

fn fmt_ci(lo: Option<f64>, hi: Option<f64>) -> String {
    match (lo, hi) {
        (Some(l), Some(h)) => format!("[{:>4.1}%,{:>4.1}%]", l * 100.0, h * 100.0),
        _ => "      -      ".to_string(),
    }
}

fn fmt_pf(v: Option<f64>) -> String {
    match v {
        Some(x) if x.is_infinite() => "   inf".to_string(),
        Some(x) if x.is_finite() => format!("{:>6.2}", x),
        _ => "     -".to_string(),
    }
}

fn fmt_brier(v: Option<f64>) -> String {
    match v {
        Some(x) if x.is_finite() => format!("{:>6.3}", x),
        _ => "     -".to_string(),
    }
}

fn print_summary_table(title: &str, lift_header: &str, rows: &[EvalSummary]) {
    println!("\n=== {title} ===");
    println!(
        "{:<28} {:>6} {:>5} {:>5} {:>7} {:>13} {:>8} {:>7} {:>7} {:>6} {:>6}",
        "Variant / Slice",
        "Reslv",
        "Good",
        "Bad",
        "Hit%",
        "95% Wilson CI",
        lift_header,
        "AvgRet",
        "ExNQ=F",
        "PF",
        "Brier"
    );
    println!("{}", "-".repeat(110));
    for r in rows {
        println!(
            "{:<28} {:>6} {:>5} {:>5} {} {} {} {} {} {} {}",
            r.label,
            r.resolved,
            r.good,
            r.bad,
            fmt_pct(r.hit_rate),
            fmt_ci(r.wilson_low, r.wilson_high),
            fmt_signed_pct_pts(r.lift_vs_baseline),
            fmt_ret(r.avg_return_pct),
            fmt_ret(r.avg_excess_return_pct),
            fmt_pf(r.profit_factor),
            fmt_brier(r.brier_score),
        );
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = parse_args(env::args().skip(1))?;
    let dsn = args
        .dsn
        .clone()
        .or_else(|| env::var("DATABASE_DSN").ok())
        .context("DATABASE_DSN env var or --dsn flag is required")?;

    let now = Utc::now();
    let eval_end = now
        .with_minute(0)
        .and_then(|v| v.with_second(0))
        .and_then(|v| v.with_nanosecond(0))
        .unwrap_or(now);
    let eval_start = eval_end - Duration::days(args.days);

    let pool = db::connect_read_only(&dsn).await?;
    if args.audit_ledger {
        return run_ledger_audit_mode(&pool, &args, eval_start, eval_end).await;
    }
    let tracked = db::load_tracked_symbols(&pool, args.symbols.as_deref()).await?;
    if tracked.is_empty() {
        bail!("no matching active symbols found in tracked_symbols");
    }

    let histories = db::load_histories(&pool, &tracked, eval_start, eval_end).await?;
    let timelines: Vec<_> = histories
        .iter()
        .map(|h| features::build_symbol_timeline(h, args.horizon_bars))
        .collect();

    if let Some(ref path) = args.export_features {
        let rows = export::export_features_csv(
            path,
            &timelines,
            eval_start,
            eval_end,
            args.cooldown_bars,
        )?;
        println!("Exported {rows} feature rows to {}", path.display());
    }
    if let Some(ref path) = args.export_calibration {
        let posts = db::load_calibration_posts(&pool, &tracked, eval_start, eval_end).await?;
        let rows = export::export_calibration_csv(path, &posts, &timelines)?;
        println!(
            "Exported {rows} calibration post rows to {}",
            path.display()
        );
    }

    let report = eval::evaluate_all(
        &timelines,
        eval_start,
        eval_end,
        args.horizon_bars,
        args.cooldown_bars,
        args.train_days,
        args.test_days,
    );

    println!(
        "Signal Evaluation Report | {} .. {} UTC",
        report.eval_start.format("%Y-%m-%d %H:%M"),
        report.eval_end.format("%Y-%m-%d %H:%M"),
    );
    println!(
        "Symbols: {} | Regular-Session Bars: {} | Triple-Barrier Horizon: {}h | Cooldown: {}h",
        report.symbols_evaluated, report.total_open_bars, report.horizon_bars, report.cooldown_bars
    );

    print_summary_table(
        "Baselines, Production v2, Rule Ablations & Candidate Filters (Lift vs Support-Only)",
        "vsSup",
        &report.strategies,
    );
    print_summary_table(
        "Proposed v3 Candidate Scorer Variants (Lift vs Production v2)",
        "vsProd",
        &report.v3_candidates,
    );
    print_summary_table(
        "v3 S/R Ablation (Lift vs Live v3 24h Percentile)",
        "vsV3",
        &report.sr_v3_comparison,
    );
    print_summary_table(
        "Track 3.3 (Lead/Lag) & Track 5.2 (Self-Audit / Conformal) Gates (Lift vs Live v3)",
        "vsV3",
        &report.predictability_gates,
    );
    print_summary_table(
        "Track 4.4 SEC EDGAR Filing Windows (Lift vs Live v3)",
        "vsV3",
        &report.sec_edgar_slices,
    );
    print_summary_table(
        "Proposed v3 (`score >= 50`) Calibration by Score Bin (Lift vs v3 Overall)",
        "vsV3",
        &report.v3_score_bins,
    );
    print_summary_table(
        "Production v3 by Ticker (Lift vs v3 Overall)",
        "vsV3",
        &report.v3_by_symbol,
    );
    print_summary_table(
        "v3 Core by Earnings Window (Pre 0..=3d vs Post 0..=5d vs Normal)",
        "vsCore",
        &report.v3_by_earnings_window,
    );
    print_summary_table(
        "Production v2 (`score >= 50`) Calibration by Score Bin (Lift vs Prod Overall)",
        "vsProd",
        &report.score_bins,
    );
    print_summary_table(
        "Production v2 by VIX Regime",
        "vsProd",
        &report.by_vix_regime,
    );
    print_summary_table(
        "Production v2 by ET Session Window",
        "vsProd",
        &report.by_session_slice,
    );
    print_summary_table(
        "Production v2 by Source Mix (News vs Social-Only)",
        "vsProd",
        &report.by_source_mix,
    );
    print_summary_table(
        "Production v2 by Topic Group",
        "vsProd",
        &report.by_topic_group,
    );
    print_summary_table("Production v2 by Ticker", "vsProd", &report.by_symbol);

    println!(
        "\n=== Walk-Forward Out-of-Sample Head-to-Head (train={}d, test={}d, folds={}) ===",
        report.walk_forward.train_days,
        report.walk_forward.test_days,
        report.walk_forward.folds.len()
    );
    let wf_rows = vec![
        report.walk_forward.oos_fixed_50.clone(),
        report.walk_forward.oos_calibrated.clone(),
        report.walk_forward_v3.oos_fixed_50.clone(),
        report.walk_forward_v3.oos_calibrated.clone(),
        report.walk_forward_v3_lead_hard.oos_fixed_50.clone(),
        report.walk_forward_v3_lead_soft.oos_fixed_50.clone(),
        report.walk_forward_v3_self_audit.oos_fixed_50.clone(),
        report.walk_forward_v3_guarded.oos_fixed_50.clone(),
        report.walk_forward_v3_guarded.oos_calibrated.clone(),
        report.walk_forward_v3_no_support.oos_fixed_50.clone(),
    ];
    print_summary_table(
        "Walk-Forward OOS Aggregate (v2 vs v3 vs v3-Guarded)",
        "vsFix",
        &wf_rows,
    );

    if !report.walk_forward_v3.folds.is_empty() {
        println!("\nPer-Fold Walk-Forward Decisions (v3 Core):");
        for f in &report.walk_forward_v3.folds {
            println!(
                "  Fold {:>2} [{}..{}]: chosen>={:>2.0} (train n={:>3}, hr={}) -> OOS n={:>3}, hr={}, avgRet={}",
                f.fold_index,
                f.test_start.format("%Y-%m-%d"),
                f.test_end.format("%Y-%m-%d"),
                f.chosen_threshold,
                f.train_resolved,
                fmt_pct(f.train_hit_rate),
                f.test_summary.resolved,
                fmt_pct(f.test_summary.hit_rate),
                fmt_ret(f.test_summary.avg_return_pct),
            );
        }
    }

    if let Some(path) = args.json_out {
        let json = serde_json::to_string_pretty(&report)?;
        fs::write(&path, json).with_context(|| format!("failed to write {}", path.display()))?;
        println!("\nWrote JSON report to {}", path.display());
    }

    Ok(())
}

async fn run_ledger_audit_mode(
    pool: &sqlx::PgPool,
    args: &CliArgs,
    eval_start: chrono::DateTime<Utc>,
    eval_end: chrono::DateTime<Utc>,
) -> Result<()> {
    let ledger_rows =
        db::load_signal_ledger_rows(pool, eval_start, eval_end, args.symbols.as_deref()).await?;
    let cfg = ledger_audit::LedgerAuditConfig {
        score_tolerance_pts: args.audit_score_tol,
        price_tolerance_pct: args.audit_price_tol_pct,
        cooldown_bars: args.cooldown_bars,
        conformal_window_days: ledger_audit::DEFAULT_CONFORMAL_WINDOW_DAYS,
    };

    if ledger_rows.is_empty() {
        let empty = ledger_audit::audit_ledger_parity(&[], &[], cfg);
        println!(
            "Signal Ledger Parity Audit | {} .. {} UTC",
            eval_start.format("%Y-%m-%d %H:%M"),
            eval_end.format("%Y-%m-%d %H:%M"),
        );
        println!("No signal_ledger rows found in the requested window.");
        if let Some(path) = &args.json_out {
            let json = serde_json::to_string_pretty(&empty)?;
            fs::write(path, json).with_context(|| format!("failed to write {}", path.display()))?;
            println!("Wrote JSON audit report to {}", path.display());
        }
        return Ok(());
    }

    // Load ALL active tracked symbols so cross-symbol Mondrian q_bad matches live production.
    let all_tracked = db::load_tracked_symbols(pool, None).await?;
    if all_tracked.is_empty() {
        bail!("no active symbols found in tracked_symbols");
    }
    let earliest_bucket = ledger_rows
        .iter()
        .map(|r| r.bucket_hour)
        .min()
        .unwrap_or(eval_start);
    let replay_start = earliest_bucket - Duration::days(cfg.conformal_window_days);
    let histories = db::load_histories(pool, &all_tracked, replay_start, eval_end).await?;
    let timelines: Vec<_> = histories
        .iter()
        .map(|h| features::build_symbol_timeline(h, args.horizon_bars))
        .collect();

    let report = ledger_audit::audit_ledger_parity(&ledger_rows, &timelines, cfg);
    let s = &report.summary;

    println!(
        "Signal Ledger Parity Audit | {} .. {} UTC",
        eval_start.format("%Y-%m-%d %H:%M"),
        eval_end.format("%Y-%m-%d %H:%M"),
    );
    println!(
        "Rows: {} | Exact: {} | Missing: {} | NotEmitted: {} | ScoreDrift: {} | TierDrift: {} | PriceDrift: {} | OutcomeDrift: {}",
        s.total_rows,
        s.exact_matches,
        s.missing_bars,
        s.emission_mismatches,
        s.score_mismatches,
        s.tier_mismatches,
        s.price_mismatches,
        s.outcome_mismatches
    );
    println!(
        "Max |ΔScore|: {:.3} pts (tol {:.3}) | Max |ΔPrice|: {:.3}% (tol {:.3}%) | Max |ΔRet|: {:.3}%",
        s.max_abs_score_delta,
        report.score_tolerance_pts,
        s.max_abs_price_delta_pct,
        report.price_tolerance_pct,
        s.max_abs_return_delta_pct
    );

    println!("\n=== Live Paper Portfolio (Settled signal_ledger Rows) ===");
    for (label, pf) in [
        ("All Buy Tiers", &report.portfolio_all),
        ("High Conviction", &report.portfolio_high_conviction),
    ] {
        println!(
            "  {:<16} Equity ${:>9.2} ({:>+6.2}%) | MaxDD {:>5.2}% | Taken {:>3} / Skipped {:>3} (peak {}/{}) | NetPF {} | AvgNet {}",
            label,
            pf.final_equity,
            pf.total_return_pct,
            pf.max_drawdown_pct,
            pf.trades_taken,
            pf.trades_skipped_capacity,
            pf.peak_concurrent,
            pf.max_concurrent_positions,
            fmt_pf(pf.net_profit_factor),
            fmt_ret(pf.avg_net_trade_return_pct),
        );
    }

    let drifted: Vec<_> = report
        .rows
        .iter()
        .filter(|r| !r.drift_flags.is_empty())
        .collect();
    if drifted.is_empty() {
        println!(
            "\nAll {} ledger rows matched offline replay within tolerance.",
            s.total_rows
        );
    } else {
        println!("\n=== Drifted Ledger Rows ({}) ===", drifted.len());
        println!(
            "{:>5} {:<7} {:<16} {:>6} {:>6} {:>8} {:<15} {:<15} Flags",
            "ID", "Symbol", "Bucket UTC", "Live", "Replay", "ΔPrice%", "LiveTier", "ReplayTier"
        );
        println!("{}", "-".repeat(110));
        for r in drifted {
            let r_score = r
                .replay_score
                .map(|v| format!("{v:>5.1}"))
                .unwrap_or_else(|| "   - ".to_string());
            let d_price = r
                .entry_price_delta_pct
                .map(|v| format!("{v:>+7.3}%"))
                .unwrap_or_else(|| "     -  ".to_string());
            let r_tier = r.replay_tier.as_deref().unwrap_or("-");
            println!(
                "{:>5} {:<7} {:<16} {:>6.1} {:>6} {:>8} {:<15} {:<15} {}",
                r.id,
                r.symbol,
                r.bucket_hour.format("%Y-%m-%d %H:%M"),
                r.live_score,
                r_score,
                d_price,
                r.live_tier,
                r_tier,
                r.drift_flags.join(",")
            );
        }
    }

    if let Some(path) = &args.json_out {
        let json = serde_json::to_string_pretty(&report)?;
        fs::write(path, json).with_context(|| format!("failed to write {}", path.display()))?;
        println!("\nWrote JSON audit report to {}", path.display());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_supports_all_flags_and_defaults() {
        let d = parse_args(Vec::<String>::new()).unwrap();
        assert_eq!(d.days, 90);
        assert_eq!(d.train_days, 28);
        assert_eq!(d.test_days, 7);
        assert_eq!(d.horizon_bars, TRIPLE_BARRIER_HORIZON_OPEN_BARS);
        assert_eq!(d.cooldown_bars, SIGNAL_COOLDOWN_OPEN_BARS);

        let custom = parse_args(
            [
                "--days",
                "45",
                "--symbols",
                "nvda, amd ",
                "--train-days",
                "14",
                "--test-days",
                "5",
                "--horizon",
                "8",
                "--cooldown",
                "3",
                "--json",
                "/tmp/out.json",
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap();
        assert_eq!(custom.days, 45);
        assert_eq!(
            custom.symbols,
            Some(vec!["NVDA".to_string(), "AMD".to_string()])
        );
        assert_eq!(custom.train_days, 14);
        assert_eq!(custom.test_days, 5);
        assert_eq!(custom.horizon_bars, 8);
        assert_eq!(custom.cooldown_bars, 3);
        assert_eq!(custom.json_out, Some(PathBuf::from("/tmp/out.json")));
        assert!(!custom.audit_ledger);

        let audit = parse_args(
            [
                "--audit-ledger",
                "--audit-score-tol",
                "0.5",
                "--audit-price-tol-pct",
                "0.25",
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap();
        assert!(audit.audit_ledger);
        assert!((audit.audit_score_tol - 0.5).abs() < 1e-9);
        assert!((audit.audit_price_tol_pct - 0.25).abs() < 1e-9);

        let exp = parse_args(
            [
                "--export-features",
                "/tmp/f.csv",
                "--export-calibration",
                "/tmp/c.csv",
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap();
        assert_eq!(exp.export_features, Some(PathBuf::from("/tmp/f.csv")));
        assert_eq!(exp.export_calibration, Some(PathBuf::from("/tmp/c.csv")));
    }

    #[test]
    fn parse_args_rejects_invalid_values() {
        assert!(parse_args(["--days", "0"].into_iter().map(String::from)).is_err());
        assert!(parse_args(["--audit-score-tol", "-0.1"].into_iter().map(String::from)).is_err());
        assert!(parse_args(
            ["--audit-price-tol-pct", "NaN"]
                .into_iter()
                .map(String::from)
        )
        .is_err());
        assert!(parse_args(["--unknown"].into_iter().map(String::from)).is_err());
    }
}
