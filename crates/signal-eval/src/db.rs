//! Read-only PostgreSQL loader for `signal-eval`.
//!
//! Fetches unified cold + hot market bars, unified cold + hot sentiment aggregates
//! (preserving news vs. social and catalyst-topic splits), primary futures (`NQ=F`, etc.),
//! historical VIX, and point-in-time `stock_metrics_history` snapshots.

use crate::features::{
    is_catalyst_topic, MarketBar, SecFilingRecord, SentimentBar, SymbolHistory,
    BASELINE_Z_WINDOW_HOURS, SIGNAL_WARMUP_HOURS,
};
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Timelike, Utc};
use social_sentiment_math::market::SectorRelativeScore;
use sqlx::{postgres::PgPoolOptions, PgPool, Row};
use std::collections::{HashMap, HashSet};

/// Active tracked symbol metadata from `tracked_symbols`.
#[derive(Debug, Clone)]
pub struct TrackedSymbolInfo {
    pub symbol: String,
    pub future: Option<String>,
}

pub async fn connect_read_only(dsn: &str) -> Result<PgPool> {
    PgPoolOptions::new()
        .max_connections(4)
        .connect(dsn)
        .await
        .context("failed to connect to PostgreSQL")
}

/// Resolve active tracked symbols (excluding benchmark/index tickers starting with `^` or ending with `=F`),
/// optionally filtered to a user-provided allowlist.
pub async fn load_tracked_symbols(
    pool: &PgPool,
    filter: Option<&[String]>,
) -> Result<Vec<TrackedSymbolInfo>> {
    let rows = sqlx::query(
        r#"
        SELECT symbol, future
        FROM tracked_symbols
        WHERE is_active = TRUE
        ORDER BY symbol ASC
        "#,
    )
    .fetch_all(pool)
    .await
    .context("failed to query tracked_symbols")?;

    let filter_set: Option<HashSet<String>> = filter.map(|list| {
        list.iter()
            .map(|s| s.trim().to_uppercase())
            .filter(|s| !s.is_empty())
            .collect()
    });

    let mut out = Vec::new();
    for row in rows {
        let sym: String = row.get("symbol");
        if sym.starts_with('^') || sym.ends_with("=F") {
            continue;
        }
        if let Some(ref allowed) = filter_set {
            if !allowed.contains(&sym.to_uppercase()) {
                continue;
            }
        }
        let future: Option<String> = row.get("future");
        out.push(TrackedSymbolInfo {
            symbol: sym,
            future,
        });
    }
    Ok(out)
}

/// Load complete histories for all requested symbols in a single batch of SQL queries.
///
/// Pulls extra warmup (`max(SIGNAL_WARMUP_HOURS, BASELINE_Z_WINDOW_HOURS)`) before `eval_start`
/// so trailing 28d z-scores, RVOL, SMA, S/R, and volatility are fully warmed up on day 1 of
/// `[eval_start, eval_end]`.
pub async fn load_histories(
    pool: &PgPool,
    symbols: &[TrackedSymbolInfo],
    eval_start: DateTime<Utc>,
    eval_end: DateTime<Utc>,
) -> Result<Vec<SymbolHistory>> {
    if symbols.is_empty() {
        return Ok(Vec::new());
    }

    let warmup_hours = SIGNAL_WARMUP_HOURS.max(BASELINE_Z_WINDOW_HOURS as i64);
    let fetch_start = floor_hour(eval_start - Duration::hours(warmup_hours));
    let end_hour = floor_hour(eval_end);

    let sym_names: Vec<String> = symbols.iter().map(|s| s.symbol.clone()).collect();
    let mut market_symbols_set: HashSet<String> = sym_names.iter().cloned().collect();
    for s in symbols {
        if let Some(ref f) = s.future {
            market_symbols_set.insert(f.clone());
        }
    }
    let market_symbols: Vec<String> = market_symbols_set.into_iter().collect();

    // 1. Unified cold (`market_hourly_facts`) + hot (`stock_quotes`) market bars
    let market_rows = sqlx::query(
        r#"
        WITH hourly_sources AS (
            SELECT
                symbol,
                bucket_hour,
                high_price,
                low_price,
                close_price,
                last_volume::DOUBLE PRECISION AS volume,
                had_regular_session AS is_market_open,
                last_observed_at
            FROM market_hourly_facts
            WHERE symbol = ANY($1) AND bucket_hour >= $2 AND bucket_hour <= $3

            UNION ALL

            SELECT
                symbol,
                date_trunc('hour', timestamp, 'UTC') AS bucket_hour,
                MAX(price) AS high_price,
                MIN(price) AS low_price,
                (array_agg(price ORDER BY timestamp DESC))[1] AS close_price,
                (array_agg(volume ORDER BY timestamp DESC))[1]::DOUBLE PRECISION AS volume,
                bool_or(market_session = 'regular') AS is_market_open,
                MAX(timestamp) AS last_observed_at
            FROM stock_quotes
            WHERE symbol = ANY($1) AND timestamp >= $2 AND timestamp <= ($3 + INTERVAL '1 hour')
            GROUP BY symbol, date_trunc('hour', timestamp, 'UTC')
        )
        SELECT
            symbol,
            bucket_hour,
            MAX(high_price) AS high_price,
            MIN(low_price) AS low_price,
            (array_agg(close_price ORDER BY last_observed_at DESC))[1] AS price,
            (array_agg(volume ORDER BY last_observed_at DESC))[1] AS volume,
            bool_or(is_market_open) AS is_market_open
        FROM hourly_sources
        GROUP BY symbol, bucket_hour
        ORDER BY symbol, bucket_hour
        "#,
    )
    .bind(&market_symbols)
    .bind(fetch_start)
    .bind(end_hour)
    .fetch_all(pool)
    .await
    .context("failed to query hourly market bars")?;

    let mut market_by_sym: HashMap<String, HashMap<DateTime<Utc>, MarketBar>> = HashMap::new();
    for row in market_rows {
        let sym: String = row.get("symbol");
        let hour: DateTime<Utc> = row.get("bucket_hour");
        let price: Option<f64> = row.get("price");
        let high: Option<f64> = row.get("high_price");
        let low: Option<f64> = row.get("low_price");
        let volume: Option<f64> = row.get("volume");
        let is_open: bool = row.get("is_market_open");
        market_by_sym.entry(sym).or_default().insert(
            hour,
            MarketBar {
                price,
                high,
                low,
                volume,
                is_market_open: is_open,
            },
        );
    }

    // 2. Historical VIX series (matches `api-service` lookup)
    let vix_rows = sqlx::query(
        r#"
        WITH vix_window AS (
            SELECT
                COALESCE(last_observed_at, bucket_hour + INTERVAL '59 minutes') AS observed_at,
                close_price AS price
            FROM market_hourly_facts
            WHERE symbol = '^VIX' AND bucket_hour >= $1 - INTERVAL '14 days'
            UNION ALL
            SELECT timestamp AS observed_at, price
            FROM stock_quotes
            WHERE symbol = '^VIX' AND timestamp >= $1 - INTERVAL '14 days'
        )
        SELECT observed_at, price
        FROM vix_window
        WHERE price IS NOT NULL AND price > 0
        ORDER BY observed_at ASC
        "#,
    )
    .bind(fetch_start)
    .fetch_all(pool)
    .await
    .context("failed to query VIX history")?;

    let vix_history: Vec<(DateTime<Utc>, f64)> = vix_rows
        .into_iter()
        .filter_map(|row| {
            let ts: DateTime<Utc> = row.get("observed_at");
            let price: f64 = row.get("price");
            (price.is_finite() && price > 0.0).then_some((ts, price))
        })
        .collect();

    // 3. Point-in-time `stock_metrics_history`
    let pe_rows = sqlx::query(
        r#"
        SELECT symbol, observed_at, pe_relative_sector
        FROM stock_metrics_history
        WHERE symbol = ANY($1)
          AND pe_relative_sector IS NOT NULL
        ORDER BY symbol, observed_at ASC
        "#,
    )
    .bind(&sym_names)
    .fetch_all(pool)
    .await
    .context("failed to query stock_metrics_history")?;

    let mut pe_by_sym: HashMap<String, Vec<(DateTime<Utc>, SectorRelativeScore)>> = HashMap::new();
    for row in pe_rows {
        let sym: String = row.get("symbol");
        let ts: DateTime<Utc> = row.get("observed_at");
        let raw: Option<f64> = row.get("pe_relative_sector");
        if let Some(score) = raw.and_then(SectorRelativeScore::from_stored) {
            pe_by_sym.entry(sym).or_default().push((ts, score));
        }
    }

    // 4. Cold-tier canonical sentiment (`hourly_sentiment_facts`) by (symbol, hour, platform, topic)
    let cold_fact_rows = sqlx::query(
        r#"
        SELECT
            symbol,
            bucket_hour,
            platform,
            COALESCE(topic_label, 'Unassigned') AS topic_label,
            positive_count::BIGINT AS positive_count,
            neutral_count::BIGINT AS neutral_count,
            negative_count::BIGINT AS negative_count,
            weight_sum::DOUBLE PRECISION AS weight_sum,
            CASE
                WHEN weight_sq_sum > 0.0 THEN weight_sq_sum
                WHEN weight_sum > 0.0 AND post_count > 0 THEN
                    (2.0 * weight_sum * weight_sum) / GREATEST(post_count, 1)::DOUBLE PRECISION
                ELSE 0.0
            END::DOUBLE PRECISION AS weight_sq_sum,
            weighted_signal_sum::DOUBLE PRECISION AS weighted_signal_sum,
            signal_sum::DOUBLE PRECISION AS signal_sum,
            signal_sq_sum::DOUBLE PRECISION AS signal_sq_sum
        FROM hourly_sentiment_facts
        WHERE symbol = ANY($1) AND bucket_hour >= $2 AND bucket_hour <= $3
        "#,
    )
    .bind(&sym_names)
    .bind(fetch_start)
    .bind(end_hour)
    .fetch_all(pool)
    .await
    .context("failed to query hourly_sentiment_facts")?;

    let mut sent_by_sym: HashMap<String, HashMap<DateTime<Utc>, SentimentBar>> = HashMap::new();
    let mut canonical_hours: HashSet<(String, DateTime<Utc>)> = HashSet::new();

    for row in cold_fact_rows {
        let sym: String = row.get("symbol");
        let hour: DateTime<Utc> = row.get("bucket_hour");
        let platform: String = row.get("platform");
        let topic: String = row.get("topic_label");
        let pos: i64 = row.get("positive_count");
        let neu: i64 = row.get("neutral_count");
        let neg: i64 = row.get("negative_count");
        let w: f64 = row.get("weight_sum");
        let w_sq: f64 = row.get("weight_sq_sum");
        let ws: f64 = row.get("weighted_signal_sum");
        let ss: f64 = row.get("signal_sum");
        let ssq: f64 = row.get("signal_sq_sum");

        canonical_hours.insert((sym.clone(), hour));
        let bar = sent_by_sym.entry(sym).or_default().entry(hour).or_default();
        accumulate_sentiment(
            bar, &platform, &topic, pos, neu, neg, w, w_sq, ws, ss, ssq, 0, 0,
        );
    }

    // 5. Legacy fallback (`hourly_sentiment_agg`) ONLY for (symbol, hour) absent from canonical facts
    let legacy_rows = sqlx::query(
        r#"
        SELECT
            symbol,
            bucket_hour,
            positive_count::BIGINT AS positive_count,
            neutral_count::BIGINT AS neutral_count,
            negative_count::BIGINT AS negative_count,
            total_weighted::DOUBLE PRECISION AS weight_sum,
            CASE
                WHEN total_weighted > 0.0
                     AND (positive_count + neutral_count + negative_count) > 0
                THEN (2.0 * total_weighted * total_weighted)
                     / GREATEST(positive_count + neutral_count + negative_count, 1)::DOUBLE PRECISION
                ELSE 0.0
            END::DOUBLE PRECISION AS weight_sq_sum,
            (positive_weighted - negative_weighted)::DOUBLE PRECISION AS weighted_signal_sum,
            (positive_count - negative_count)::DOUBLE PRECISION AS signal_sum,
            (positive_count + negative_count)::DOUBLE PRECISION AS signal_sq_sum
        FROM hourly_sentiment_agg
        WHERE symbol = ANY($1) AND bucket_hour >= $2 AND bucket_hour <= $3
        "#,
    )
    .bind(&sym_names)
    .bind(fetch_start)
    .bind(end_hour)
    .fetch_all(pool)
    .await
    .context("failed to query hourly_sentiment_agg")?;

    for row in legacy_rows {
        let sym: String = row.get("symbol");
        let hour: DateTime<Utc> = row.get("bucket_hour");
        if canonical_hours.contains(&(sym.clone(), hour)) {
            continue;
        }
        let pos: i64 = row.get("positive_count");
        let neu: i64 = row.get("neutral_count");
        let neg: i64 = row.get("negative_count");
        let w: f64 = row.get("weight_sum");
        let w_sq: f64 = row.get("weight_sq_sum");
        let ws: f64 = row.get("weighted_signal_sum");
        let ss: f64 = row.get("signal_sum");
        let ssq: f64 = row.get("signal_sq_sum");

        let bar = sent_by_sym.entry(sym).or_default().entry(hour).or_default();
        accumulate_sentiment(
            bar,
            "legacy",
            "Unassigned",
            pos,
            neu,
            neg,
            w,
            w_sq,
            ws,
            ss,
            ssq,
            0,
            0,
        );
    }

    // 6. Hot-tier `posts` (exact weighting formula matching `HOT_POSTS_HOURLY_SQL`)
    let hot_rows = sqlx::query(
        r#"
        SELECT
            p.symbol,
            date_trunc('hour', p.timestamp, 'UTC') AS bucket_hour,
            p.platform,
            COALESCE(p.topic_label, 'Unassigned') AS topic_label,
            COUNT(*) FILTER (WHERE p.sentiment = 'positive')::BIGINT AS positive_count,
            COUNT(*) FILTER (WHERE p.sentiment NOT IN ('positive', 'negative'))::BIGINT AS neutral_count,
            COUNT(*) FILTER (WHERE p.sentiment = 'negative')::BIGINT AS negative_count,
            COALESCE(SUM(derived.weight), 0.0)::DOUBLE PRECISION AS weight_sum,
            COALESCE(SUM(derived.weight * derived.weight), 0.0)::DOUBLE PRECISION AS weight_sq_sum,
            COALESCE(SUM(derived.weight * derived.signal), 0.0)::DOUBLE PRECISION AS weighted_signal_sum,
            COALESCE(SUM(derived.signal), 0.0)::DOUBLE PRECISION AS signal_sum,
            COALESCE(SUM(derived.signal * derived.signal), 0.0)::DOUBLE PRECISION AS signal_sq_sum,
            COUNT(*) FILTER (WHERE p.platform = 'stocktwits' AND p.native_sentiment = 'positive')::BIGINT AS native_pos_count,
            COUNT(*) FILTER (WHERE p.platform = 'stocktwits' AND p.native_sentiment = 'negative')::BIGINT AS native_neg_count
        FROM posts AS p
        CROSS JOIN LATERAL (
            SELECT
                CASE
                    WHEN p.platform IN ('finnhub', 'alpaca', 'press_wire', 'yahoo_rss', 'sec_edgar') THEN
                        CASE p.source_tier
                            WHEN 1 THEN 3.0
                            WHEN 2 THEN 1.8
                            ELSE 1.0
                        END
                    ELSE LEAST(LN(GREATEST(COALESCE(p.engagement, 1), 0) + 1.0), LN(501.0))
                END AS weight,
                COALESCE(
                    (p.scores ->> 'positive')::DOUBLE PRECISION,
                    CASE WHEN p.sentiment = 'positive' THEN 1.0 ELSE 0.0 END
                ) - COALESCE(
                    (p.scores ->> 'negative')::DOUBLE PRECISION,
                    CASE WHEN p.sentiment = 'negative' THEN 1.0 ELSE 0.0 END
                ) AS signal
        ) AS derived
        WHERE p.symbol = ANY($1)
          AND p.timestamp >= $2
          AND p.timestamp < ($3 + INTERVAL '1 hour')
        GROUP BY p.symbol, date_trunc('hour', p.timestamp, 'UTC'), p.platform, COALESCE(p.topic_label, 'Unassigned')
        "#,
    )
    .bind(&sym_names)
    .bind(fetch_start)
    .bind(end_hour)
    .fetch_all(pool)
    .await
    .context("failed to query hot-tier posts")?;

    for row in hot_rows {
        let sym: String = row.get("symbol");
        let hour: DateTime<Utc> = row.get("bucket_hour");
        let platform: String = row.get("platform");
        let topic: String = row.get("topic_label");
        let pos: i64 = row.get("positive_count");
        let neu: i64 = row.get("neutral_count");
        let neg: i64 = row.get("negative_count");
        let w: f64 = row.get("weight_sum");
        let w_sq: f64 = row.get("weight_sq_sum");
        let ws: f64 = row.get("weighted_signal_sum");
        let ss: f64 = row.get("signal_sum");
        let ssq: f64 = row.get("signal_sq_sum");
        let native_pos: i64 = row.get("native_pos_count");
        let native_neg: i64 = row.get("native_neg_count");

        let bar = sent_by_sym.entry(sym).or_default().entry(hour).or_default();
        accumulate_sentiment(
            bar, &platform, &topic, pos, neu, neg, w, w_sq, ws, ss, ssq, native_pos, native_neg,
        );
    }

    // 7. Per-symbol earnings calendar (past + upcoming dates from `symbol_earnings_calendar`)
    let earnings_rows = sqlx::query(
        r#"
        SELECT symbol, report_date, report_hour
        FROM symbol_earnings_calendar
        WHERE symbol = ANY($1)
        ORDER BY symbol, report_date ASC
        "#,
    )
    .bind(&sym_names)
    .fetch_all(pool)
    .await
    .context("failed to query symbol_earnings_calendar")?;

    let mut earnings_by_sym: HashMap<String, Vec<(chrono::NaiveDate, Option<String>)>> =
        HashMap::new();
    for row in earnings_rows {
        let sym: String = row.get("symbol");
        let report_date: chrono::NaiveDate = row.get("report_date");
        let report_hour: Option<String> = row.get("report_hour");
        earnings_by_sym
            .entry(sym)
            .or_default()
            .push((report_date, report_hour));
    }

    // 8. Per-symbol SEC EDGAR filings (`sec_filings`, sorted ascending by exact `accepted_at`)
    let sec_rows = sqlx::query(
        r#"
        SELECT symbol, accepted_at, form_type, items, transaction_code, is_10b5_1
        FROM sec_filings
        WHERE symbol = ANY($1)
          AND accepted_at >= $2 - INTERVAL '14 days'
          AND accepted_at <= ($3 + INTERVAL '1 hour')
        ORDER BY symbol, accepted_at ASC
        "#,
    )
    .bind(&sym_names)
    .bind(fetch_start)
    .bind(end_hour)
    .fetch_all(pool)
    .await
    .context("failed to query sec_filings")?;

    let mut sec_by_sym: HashMap<String, Vec<SecFilingRecord>> = HashMap::new();
    for row in sec_rows {
        let sym: String = row.get("symbol");
        sec_by_sym.entry(sym).or_default().push(SecFilingRecord {
            accepted_at: row.get("accepted_at"),
            form_type: row.get("form_type"),
            items: row.get("items"),
            transaction_code: row.get("transaction_code"),
            is_10b5_1: row.get("is_10b5_1"),
        });
    }

    let mut histories = Vec::with_capacity(symbols.len());
    for info in symbols {
        let market = market_by_sym.get(&info.symbol).cloned().unwrap_or_default();
        let future_market = info
            .future
            .as_ref()
            .and_then(|f| market_by_sym.get(f))
            .cloned()
            .unwrap_or_default();
        let sentiment = sent_by_sym.remove(&info.symbol).unwrap_or_default();
        let pe_history = pe_by_sym.remove(&info.symbol).unwrap_or_default();
        let earnings_calendar = earnings_by_sym.remove(&info.symbol).unwrap_or_default();
        let sec_filings = sec_by_sym.remove(&info.symbol).unwrap_or_default();

        histories.push(SymbolHistory {
            symbol: info.symbol.clone(),
            start_hour: fetch_start,
            end_hour,
            market,
            future_market,
            sentiment,
            pe_history,
            vix_history: vix_history.clone(),
            earnings_calendar,
            sec_filings,
        });
    }

    Ok(histories)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn accumulate_sentiment(
    bar: &mut SentimentBar,
    platform: &str,
    topic: &str,
    pos: i64,
    neu: i64,
    neg: i64,
    weight_sum: f64,
    weight_sq_sum: f64,
    weighted_signal_sum: f64,
    signal_sum: f64,
    signal_sq_sum: f64,
    native_pos: i64,
    native_neg: i64,
) {
    let posts = (pos + neu + neg).max(0);
    bar.positive_count += pos;
    bar.neutral_count += neu;
    bar.negative_count += neg;
    bar.total_weighted += weight_sum;
    bar.total_weight_sq += weight_sq_sum;
    bar.weighted_signal += weighted_signal_sum;
    bar.unweighted_signal_sum += signal_sum;
    bar.unweighted_signal_sq_sum += signal_sq_sum;

    if matches!(
        platform,
        "finnhub" | "alpaca" | "press_wire" | "yahoo_rss" | "sec_edgar"
    ) {
        bar.news_posts += posts;
        bar.news_total_weighted += weight_sum;
        bar.news_weighted_signal += weighted_signal_sum;
        if matches!(platform, "press_wire" | "sec_edgar") {
            bar.primary_disclosure_posts += posts;
            bar.primary_disclosure_total_weighted += weight_sum;
            bar.primary_disclosure_weighted_signal += weighted_signal_sum;
        } else if matches!(platform, "finnhub" | "alpaca" | "yahoo_rss") {
            bar.syndicated_news_posts += posts;
            bar.syndicated_news_total_weighted += weight_sum;
            bar.syndicated_news_weighted_signal += weighted_signal_sum;
        }
    } else if matches!(platform, "bluesky" | "stocktwits" | "reddit") {
        bar.social_posts += posts;
        bar.social_total_weighted += weight_sum;
        bar.social_weighted_signal += weighted_signal_sum;
        if platform == "stocktwits" {
            bar.stocktwits_native_positive += native_pos.max(0);
            bar.stocktwits_native_negative += native_neg.max(0);
        }
    }

    if is_catalyst_topic(topic) {
        bar.catalyst_posts += posts;
    }
    match topic {
        "Earnings & Guidance" => bar.earnings_posts += posts,
        "M&A & Partnerships" => bar.ma_posts += posts,
        "Macro & Regulation" => bar.macro_posts += posts,
        "Product & Tech" => bar.product_posts += posts,
        "Management & Insider" => bar.management_posts += posts,
        "Technical Analysis" => bar.technical_posts += posts,
        _ => {}
    }
}

/// Scored post record loaded for offline NLP probability calibration (`Platt` / `Temperature`).
#[derive(Debug, Clone)]
pub struct CalibrationPostRecord {
    pub timestamp: DateTime<Utc>,
    pub symbol: String,
    pub platform: String,
    pub source_tier: Option<i16>,
    pub source_publisher: Option<String>,
    pub sentiment: String,
    pub p_positive: f64,
    pub p_neutral: f64,
    pub p_negative: f64,
    pub native_sentiment: Option<String>,
}

/// Load scored hot-tier posts within `[eval_start, eval_end]` for offline NLP calibration.
pub async fn load_calibration_posts(
    pool: &PgPool,
    symbols: &[TrackedSymbolInfo],
    eval_start: DateTime<Utc>,
    eval_end: DateTime<Utc>,
) -> Result<Vec<CalibrationPostRecord>> {
    if symbols.is_empty() {
        return Ok(Vec::new());
    }
    let sym_names: Vec<String> = symbols.iter().map(|s| s.symbol.clone()).collect();
    let rows = sqlx::query(
        r#"
        SELECT
            timestamp,
            symbol,
            platform,
            source_tier,
            source_publisher,
            sentiment,
            COALESCE(
                (scores ->> 'positive')::DOUBLE PRECISION,
                CASE WHEN sentiment = 'positive' THEN 1.0 ELSE 0.0 END
            ) AS p_positive,
            COALESCE(
                (scores ->> 'neutral')::DOUBLE PRECISION,
                CASE WHEN sentiment NOT IN ('positive', 'negative') THEN 1.0 ELSE 0.0 END
            ) AS p_neutral,
            COALESCE(
                (scores ->> 'negative')::DOUBLE PRECISION,
                CASE WHEN sentiment = 'negative' THEN 1.0 ELSE 0.0 END
            ) AS p_negative,
            native_sentiment
        FROM posts
        WHERE symbol = ANY($1)
          AND timestamp >= $2
          AND timestamp <= $3
        ORDER BY timestamp ASC
        "#,
    )
    .bind(&sym_names)
    .bind(eval_start)
    .bind(eval_end)
    .fetch_all(pool)
    .await
    .context("failed to query posts for NLP calibration export")?;

    Ok(rows
        .into_iter()
        .map(|r| CalibrationPostRecord {
            timestamp: r.get("timestamp"),
            symbol: r.get("symbol"),
            platform: r.get("platform"),
            source_tier: r.get("source_tier"),
            source_publisher: r.get("source_publisher"),
            sentiment: r.get("sentiment"),
            p_positive: r.get("p_positive"),
            p_neutral: r.get("p_neutral"),
            p_negative: r.get("p_negative"),
            native_sentiment: r.get("native_sentiment"),
        })
        .collect())
}

fn floor_hour(ts: DateTime<Utc>) -> DateTime<Utc> {
    ts.with_minute(0)
        .and_then(|v| v.with_second(0))
        .and_then(|v| v.with_nanosecond(0))
        .unwrap_or(ts)
}

/// Frozen live row loaded from `signal_ledger` for offline replay parity auditing.
#[derive(Debug, Clone)]
pub struct SignalLedgerRecord {
    pub id: i64,
    pub symbol: String,
    pub bucket_hour: DateTime<Utc>,
    #[allow(dead_code)]
    pub model_version: String,
    pub entry_price: f64,
    pub score: f64,
    pub conformal_tier: String,
    #[allow(dead_code)]
    pub conformal_threshold_pct: Option<f64>,
    #[allow(dead_code)]
    pub calibrated_hit_prob: Option<f64>,
    pub sentiment_z_score: Option<f64>,
    pub rvol: Option<f64>,
    pub vix_price: Option<f64>,
    pub trailing_lead_r: Option<f64>,
    #[allow(dead_code)]
    pub days_to_earnings: Option<i32>,
    pub status: String,
    pub resolved_at: Option<DateTime<Utc>>,
    #[allow(dead_code)]
    pub exit_price: Option<f64>,
    pub realized_return_pct: Option<f64>,
    #[allow(dead_code)]
    pub horizon_bars: i32,
}

/// Load `signal_ledger` rows within `[eval_start, eval_end]`, optionally filtered to `symbols`.
pub async fn load_signal_ledger_rows(
    pool: &PgPool,
    eval_start: DateTime<Utc>,
    eval_end: DateTime<Utc>,
    symbols: Option<&[String]>,
) -> Result<Vec<SignalLedgerRecord>> {
    let filter_syms: Option<Vec<String>> = symbols.map(|list| {
        list.iter()
            .map(|s| s.trim().to_uppercase())
            .filter(|s| !s.is_empty())
            .collect()
    });
    let rows = sqlx::query(
        r#"
        SELECT
            id,
            symbol,
            bucket_hour,
            model_version,
            entry_price,
            score,
            conformal_tier,
            conformal_threshold_pct,
            calibrated_hit_prob,
            sentiment_z_score,
            rvol,
            vix_price,
            trailing_lead_r,
            days_to_earnings,
            status,
            resolved_at,
            exit_price,
            realized_return_pct,
            horizon_bars
        FROM signal_ledger
        WHERE bucket_hour >= $1
          AND bucket_hour <= $2
          AND ($3::text[] IS NULL OR symbol = ANY($3))
        ORDER BY bucket_hour ASC, id ASC
        "#,
    )
    .bind(eval_start)
    .bind(eval_end)
    .bind(filter_syms)
    .fetch_all(pool)
    .await
    .context("failed to query signal_ledger (ensure migration 0013_signal_ledger is applied)")?;

    Ok(rows
        .into_iter()
        .map(|r| SignalLedgerRecord {
            id: r.get("id"),
            symbol: r.get("symbol"),
            bucket_hour: r.get("bucket_hour"),
            model_version: r.get("model_version"),
            entry_price: r.get("entry_price"),
            score: r.get("score"),
            conformal_tier: r.get("conformal_tier"),
            conformal_threshold_pct: r.get("conformal_threshold_pct"),
            calibrated_hit_prob: r.get("calibrated_hit_prob"),
            sentiment_z_score: r.get("sentiment_z_score"),
            rvol: r.get("rvol"),
            vix_price: r.get("vix_price"),
            trailing_lead_r: r.get("trailing_lead_r"),
            days_to_earnings: r.get("days_to_earnings"),
            status: r.get("status"),
            resolved_at: r.get("resolved_at"),
            exit_price: r.get("exit_price"),
            realized_return_pct: r.get("realized_return_pct"),
            horizon_bars: r.get("horizon_bars"),
        })
        .collect())
}
