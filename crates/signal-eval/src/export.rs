//! Zero-dependency CSV exporters for offline ML feature attribution, volatility modeling,
//! and NLP probability calibration (`ml-research/analyze.py` & `feature_attribution.ipynb`).

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Timelike, Utc};
use social_sentiment_math::scoring::apply_signal_cooldown;

use crate::db::CalibrationPostRecord;
use crate::features::EvaluatedBar;

const FEATURES_HEADER: &str = "\
timestamp,symbol,et_hour,price,support_distance_atr,resistance_distance_atr,\
hourly_atr,hourly_volatility,pe_relative,decayed_sentiment,sentiment_sma,\
sentiment_macd_hist,sample_count,effective_sample_size,sentiment_z_score,buzz_z,\
rvol,future_ret_3h_pct,news_sentiment,social_sentiment,news_social_divergence,\
has_news,has_catalyst_topic,catalyst_post_share,earnings_post_share,technical_post_share,\
vix_price,days_to_earnings,days_since_earnings,\
sec_insider_buy_14d,sec_discretionary_sell_14d,sec_scheduled_sell_14d,\
sec_catalyst_8k_3d,sec_dilution_7d,sec_adverse_8k_7d,\
trailing_lead_r,trailing_lag_abs_r,\
prod_v2_score,prod_v3_score,prod_v3_emitted,\
forward_barrier_quality,forward_realized_return_pct,forward_excess_return_pct,\
forward_barrier_pct,forward_resolved_at,forward_realized_range_pct,forward_range_vol_ratio,\
primary_disclosure_sentiment,syndicated_news_sentiment,has_primary_disclosure,stocktwits_native_sentiment,\
forward_range_end_at";

const CALIBRATION_HEADER: &str = "\
timestamp,symbol,platform,source_tier,source_publisher,sentiment,\
p_positive,p_neutral,p_negative,raw_signal,native_sentiment,\
forward_6h_return_pct,forward_barrier_quality";

fn csv_escape(raw: &str) -> String {
    if raw.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", raw.replace('"', "\"\""))
    } else {
        raw.to_string()
    }
}

fn fmt_opt_f64(value: Option<f64>) -> String {
    match value {
        Some(v) if v.is_finite() => format!("{v:.8}"),
        _ => String::new(),
    }
}

fn fmt_opt_i32(value: Option<i32>) -> String {
    value.map(|v| v.to_string()).unwrap_or_default()
}

fn fmt_bool(value: bool) -> &'static str {
    if value {
        "1"
    } else {
        "0"
    }
}

fn floor_hour(ts: DateTime<Utc>) -> DateTime<Utc> {
    ts.with_minute(0)
        .and_then(|v| v.with_second(0))
        .and_then(|v| v.with_nanosecond(0))
        .unwrap_or(ts)
}

fn ensure_parent_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create directory {}", parent.display()))?;
        }
    }
    Ok(())
}

/// Export regular-session open bars in `[eval_start, eval_end]` with causal features,
/// `prod_v3` emission flags, and forward triple-barrier & realized-range targets.
pub fn export_features_csv(
    path: &Path,
    timelines: &[Vec<EvaluatedBar>],
    eval_start: DateTime<Utc>,
    eval_end: DateTime<Utc>,
    cooldown_bars: usize,
) -> Result<usize> {
    ensure_parent_dir(path)?;
    let file =
        File::create(path).with_context(|| format!("failed to create {}", path.display()))?;
    let mut writer = BufWriter::new(file);
    writeln!(writer, "{FEATURES_HEADER}")?;

    let mut written = 0_usize;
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
            if !bar.is_market_open || bar.bucket_time < eval_start || bar.bucket_time > eval_end {
                continue;
            }
            let Some(price) = bar.price.filter(|p| p.is_finite() && *p > 0.0) else {
                continue;
            };
            let resolved_at = bar
                .forward_resolved_at
                .map(|ts| ts.to_rfc3339())
                .unwrap_or_default();
            let range_end_at = bar
                .forward_range_end_at
                .map(|ts| ts.to_rfc3339())
                .unwrap_or_default();

            writeln!(
                writer,
                "{},{},{},{:.6},{},{},{},{},{},{:.8},{:.8},{},{},{:.8},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{:.4},{:.4},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                bar.bucket_time.to_rfc3339(),
                csv_escape(&bar.symbol),
                bar.et_hour,
                price,
                fmt_opt_f64(bar.support_distance_atr),
                fmt_opt_f64(bar.resistance_distance_atr),
                fmt_opt_f64(bar.hourly_atr),
                fmt_opt_f64(bar.hourly_volatility),
                fmt_opt_f64(bar.pe_relative),
                bar.decayed_sentiment,
                bar.sentiment_sma,
                fmt_opt_f64(bar.sentiment_macd_hist),
                bar.sample_count,
                bar.effective_sample_size,
                fmt_opt_f64(bar.sentiment_z_score),
                fmt_opt_f64(bar.buzz_z),
                fmt_opt_f64(bar.rvol),
                fmt_opt_f64(bar.future_ret_3h_pct),
                fmt_opt_f64(bar.news_sentiment),
                fmt_opt_f64(bar.social_sentiment),
                fmt_opt_f64(bar.news_social_divergence),
                fmt_bool(bar.has_news),
                fmt_bool(bar.has_catalyst_topic),
                fmt_opt_f64(bar.catalyst_post_share),
                fmt_opt_f64(bar.earnings_post_share),
                fmt_opt_f64(bar.technical_post_share),
                fmt_opt_f64(bar.vix_price),
                fmt_opt_i32(bar.days_to_earnings),
                fmt_opt_i32(bar.days_since_earnings),
                fmt_bool(bar.sec_flags.insider_buy_14d),
                fmt_bool(bar.sec_flags.discretionary_sell_14d),
                fmt_bool(bar.sec_flags.scheduled_sell_14d),
                fmt_bool(bar.sec_flags.catalyst_8k_3d),
                fmt_bool(bar.sec_flags.dilution_7d),
                fmt_bool(bar.sec_flags.adverse_8k_7d),
                fmt_opt_f64(bar.trailing_lead_r),
                fmt_opt_f64(bar.trailing_lag_abs_r),
                bar.prod_opportunity.score,
                bar.prod_v3_opportunity.score,
                fmt_bool(emitted[i]),
                bar.forward_barrier.quality.as_str(),
                fmt_opt_f64(bar.forward_barrier.realized_return_pct),
                fmt_opt_f64(bar.forward_excess_return_pct),
                fmt_opt_f64(bar.forward_barrier.barrier_pct),
                resolved_at,
                fmt_opt_f64(bar.forward_realized_range_pct),
                fmt_opt_f64(bar.forward_range_vol_ratio),
                fmt_opt_f64(bar.primary_disclosure_sentiment),
                fmt_opt_f64(bar.syndicated_news_sentiment),
                fmt_bool(bar.has_primary_disclosure),
                fmt_opt_f64(bar.stocktwits_native_sentiment),
                range_end_at,
            )?;
            written += 1;
        }
    }

    writer.flush()?;
    Ok(written)
}

/// Export scored posts joined causally to the first regular-session bar at or after the
/// post's UTC hour (within 24h) for offline Platt/temperature calibration.
pub fn export_calibration_csv(
    path: &Path,
    posts: &[CalibrationPostRecord],
    timelines: &[Vec<EvaluatedBar>],
) -> Result<usize> {
    ensure_parent_dir(path)?;
    let mut open_bars_by_sym: HashMap<&str, Vec<&EvaluatedBar>> = HashMap::new();
    for tl in timelines {
        if tl.is_empty() {
            continue;
        }
        let open_bars: Vec<&EvaluatedBar> = tl
            .iter()
            .filter(|b| b.is_market_open && b.price.is_some_and(|p| p.is_finite() && p > 0.0))
            .collect();
        if !open_bars.is_empty() {
            open_bars_by_sym.insert(tl[0].symbol.as_str(), open_bars);
        }
    }

    let file =
        File::create(path).with_context(|| format!("failed to create {}", path.display()))?;
    let mut writer = BufWriter::new(file);
    writeln!(writer, "{CALIBRATION_HEADER}")?;

    let max_delay = Duration::hours(24);
    let mut written = 0_usize;
    for post in posts {
        let post_hour = floor_hour(post.timestamp);
        let matched = open_bars_by_sym.get(post.symbol.as_str()).and_then(|bars| {
            let idx = bars.partition_point(|b| b.bucket_time < post_hour);
            bars.get(idx)
                .copied()
                .filter(|b| b.bucket_time - post_hour <= max_delay)
        });
        let raw_signal = post.p_positive - post.p_negative;
        let tier = post.source_tier.map(|t| t.to_string()).unwrap_or_default();
        let publisher = post
            .source_publisher
            .as_deref()
            .map(csv_escape)
            .unwrap_or_default();
        let native = post
            .native_sentiment
            .as_deref()
            .map(csv_escape)
            .unwrap_or_default();
        let fwd_ret = matched.and_then(|b| b.forward_barrier.realized_return_pct);
        let fwd_q = matched
            .map(|b| b.forward_barrier.quality.as_str())
            .unwrap_or("");

        writeln!(
            writer,
            "{},{},{},{},{},{},{:.8},{:.8},{:.8},{:.8},{},{},{}",
            post.timestamp.to_rfc3339(),
            csv_escape(&post.symbol),
            csv_escape(&post.platform),
            tier,
            publisher,
            csv_escape(&post.sentiment),
            post.p_positive,
            post.p_neutral,
            post.p_negative,
            raw_signal,
            native,
            fmt_opt_f64(fwd_ret),
            fwd_q,
        )?;
        written += 1;
    }

    writer.flush()?;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::SecWindowFlags;
    use social_sentiment_math::scoring::{
        BarrierEvaluation, OpportunityClass, OpportunityResult, OpportunityStrategy, SignalQuality,
    };

    fn ts(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn make_bar(
        symbol: &str,
        bucket_time: DateTime<Utc>,
        is_market_open: bool,
        score_v3: f64,
        ret_pct: Option<f64>,
    ) -> EvaluatedBar {
        let class = if score_v3 >= 50.0 {
            OpportunityClass::Accumulate
        } else {
            OpportunityClass::NoSetup
        };
        let opp = OpportunityResult {
            score: score_v3,
            class,
            strategy_kind: OpportunityStrategy::StandAside,
            classification: class.as_str(),
            color: class.color(),
            strategy: OpportunityStrategy::StandAside.as_str(),
            description: OpportunityStrategy::StandAside.description(),
            items: Vec::new(),
        };
        EvaluatedBar {
            symbol: symbol.to_string(),
            bucket_time,
            et_hour: 11,
            is_market_open,
            price: Some(100.0),
            support: Some(98.0),
            resistance: Some(105.0),
            hourly_atr: Some(2.0),
            hourly_volatility: Some(0.015),
            support_distance_atr: Some(1.0),
            resistance_distance_atr: Some(2.5),
            pe_relative: Some(f64::NAN),
            decayed_sentiment: 0.25,
            sentiment_sma: 0.10,
            sentiment_macd_hist: Some(0.03),
            sample_count: 12,
            effective_sample_size: 8.5,
            sentiment_z_score: Some(1.2),
            buzz_z: Some(0.8),
            rvol: Some(1.4),
            future_ret_3h_pct: Some(0.5),
            news_sentiment: Some(0.3),
            primary_disclosure_sentiment: Some(0.4),
            syndicated_news_sentiment: Some(0.2),
            social_sentiment: Some(0.2),
            news_social_divergence: Some(0.1),
            has_news: true,
            has_primary_disclosure: true,
            stocktwits_native_sentiment: Some(0.5),
            news_decayed_sentiment: 0.3,
            news_sentiment_sma: 0.1,
            has_catalyst_topic: true,
            catalyst_post_share: Some(0.5),
            earnings_post_share: Some(0.25),
            technical_post_share: Some(0.0),
            vix_price: Some(19.5),
            days_to_earnings: Some(10),
            days_since_earnings: Some(80),
            sec_flags: SecWindowFlags::default(),
            trailing_lead_r: Some(0.18),
            trailing_lag_abs_r: Some(0.06),
            prod_opportunity: opp.clone(),
            prod_v3_opportunity: opp,
            forward_barrier: BarrierEvaluation {
                quality: if ret_pct.is_some_and(|r| r > 0.0) {
                    SignalQuality::Good
                } else {
                    SignalQuality::Pending
                },
                barrier_pct: Some(2.0),
                realized_return_pct: ret_pct,
                bars_observed: 3,
            },
            forward_resolved_at: ret_pct.map(|_| bucket_time + Duration::hours(3)),
            forward_excess_return_pct: ret_pct,
            forward_realized_range_pct: Some(3.2),
            forward_range_end_at: Some(bucket_time + Duration::hours(6)),
            forward_range_vol_ratio: Some(0.87),
        }
    }

    #[test]
    fn csv_escape_quotes_commas_and_quotes() {
        assert_eq!(csv_escape("Reuters"), "Reuters");
        assert_eq!(csv_escape("Foo, Inc."), "\"Foo, Inc.\"");
        assert_eq!(csv_escape("A \"B\" C"), "\"A \"\"B\"\" C\"");
    }

    #[test]
    fn exports_aligned_features_and_respects_cooldown_and_nan() {
        let t0 = ts("2026-12-10T15:00:00Z");
        let t1 = t0 + Duration::hours(1);
        let t2 = t0 + Duration::hours(2); // closed bar must be skipped
        let tl = vec![
            make_bar("NVDA", t0, true, 65.0, Some(2.1)),
            make_bar("NVDA", t1, true, 70.0, Some(1.5)), // cooled down
            make_bar("NVDA", t2, false, 70.0, None),
        ];

        let out_path =
            std::env::temp_dir().join(format!("signal_eval_features_{}.csv", std::process::id()));
        let count = export_features_csv(&out_path, &[tl], t0, t2, 4).unwrap();
        assert_eq!(count, 2);

        let content = fs::read_to_string(&out_path).unwrap();
        let _ = fs::remove_file(&out_path);
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 3);
        let header_cols = lines[0].split(',').count();
        let row0_cols: Vec<&str> = lines[1].split(',').collect();
        let row1_cols: Vec<&str> = lines[2].split(',').collect();
        assert_eq!(row0_cols.len(), header_cols);
        assert_eq!(row1_cols.len(), header_cols);

        let col_idx = |name: &str| lines[0].split(',').position(|c| c == name).unwrap();
        assert_eq!(row0_cols[col_idx("pe_relative")], ""); // NaN omitted
        assert_eq!(row0_cols[col_idx("prod_v3_emitted")], "1");
        assert_eq!(row1_cols[col_idx("prod_v3_emitted")], "0"); // suppressed by cooldown
        assert_eq!(row0_cols[col_idx("has_primary_disclosure")], "1");
        assert_eq!(
            row0_cols[col_idx("primary_disclosure_sentiment")],
            "0.40000000"
        );
        assert_eq!(
            row0_cols[col_idx("stocktwits_native_sentiment")],
            "0.50000000"
        );
    }

    #[test]
    fn exports_calibration_csv_and_joins_next_open_bar_return() {
        let t_open = ts("2026-12-10T15:00:00Z");
        let tl = vec![make_bar("AMD", t_open, true, 55.0, Some(1.8))];
        let posts = vec![CalibrationPostRecord {
            timestamp: ts("2026-12-10T14:30:00Z"),
            symbol: "AMD".to_string(),
            platform: "finnhub".to_string(),
            source_tier: Some(1),
            source_publisher: Some("Reuters, Wire".to_string()),
            sentiment: "positive".to_string(),
            p_positive: 0.85,
            p_neutral: 0.10,
            p_negative: 0.05,
            native_sentiment: None,
        }];

        let out_path =
            std::env::temp_dir().join(format!("signal_eval_cal_{}.csv", std::process::id()));
        let count = export_calibration_csv(&out_path, &posts, &[tl]).unwrap();
        assert_eq!(count, 1);

        let content = fs::read_to_string(&out_path).unwrap();
        let _ = fs::remove_file(&out_path);
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[1].contains("\"Reuters, Wire\""));
        assert!(lines[1].contains("1.80000000,good"));
    }
}
