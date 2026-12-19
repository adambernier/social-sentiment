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
mod features;
mod stats;

use anyhow::{bail, Context, Result};
use chrono::{Duration, Timelike, Utc};
use social_sentiment_math::scoring::{SIGNAL_COOLDOWN_OPEN_BARS, TRIPLE_BARRIER_HORIZON_OPEN_BARS};
use stats::EvalSummary;
use std::env;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliArgs {
    dsn: Option<String>,
    days: i64,
    symbols: Option<Vec<String>>,
    train_days: i64,
    test_days: i64,
    horizon_bars: usize,
    cooldown_bars: usize,
    json_out: Option<PathBuf>,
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
    let tracked = db::load_tracked_symbols(&pool, args.symbols.as_deref()).await?;
    if tracked.is_empty() {
        bail!("no matching active symbols found in tracked_symbols");
    }

    let histories = db::load_histories(&pool, &tracked, eval_start, eval_end).await?;
    let timelines: Vec<_> = histories
        .iter()
        .map(|h| features::build_symbol_timeline(h, args.horizon_bars))
        .collect();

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
        "Standalone S/R Support-Only Baselines (Lift vs Random Open Bar)",
        "vsRnd",
        &report.sr_standalone_baselines,
    );
    print_summary_table(
        "v3 S/R Model Comparison (Lift vs Live v3 24h Percentile)",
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
        report.walk_forward_v3_dc.oos_fixed_50.clone(),
        report.walk_forward_v3_tpo.oos_fixed_50.clone(),
        report.walk_forward_v3_prior_hl.oos_fixed_50.clone(),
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
    }

    #[test]
    fn parse_args_rejects_invalid_values() {
        assert!(parse_args(["--days", "0"].into_iter().map(String::from)).is_err());
        assert!(parse_args(["--unknown"].into_iter().map(String::from)).is_err());
    }
}
