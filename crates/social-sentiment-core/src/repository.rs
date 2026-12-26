//! SQLx repositories shared by Rust API, workers, and producers.

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{types::Json, PgPool, Row};

use crate::schemas::{ScoredPost, StockMetrics, StockQuote};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TrackedSymbol {
    pub symbol: String,
    pub keywords: Vec<String>,
    pub future: Option<String>,
    pub sector: Option<String>,
    pub require_uppercase: bool,
    pub require_cashtag: bool,
    pub block_phrases: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GlobalMarketBar {
    pub instrument_key: String,
    pub interval: String,
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    pub session_date: NaiveDate,
    pub open_price: f64,
    pub high_price: f64,
    pub low_price: f64,
    pub close_price: f64,
    pub volume: Option<f64>,
    pub provider: String,
}

#[derive(Clone)]
pub struct Repository {
    pool: PgPool,
}

impl Repository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn active_symbols(&self) -> Result<Vec<TrackedSymbol>, sqlx::Error> {
        let rows = sqlx::query(
            r#"
            SELECT symbol, keywords, future, sector, require_uppercase,
                   require_cashtag, block_phrases
            FROM tracked_symbols
            WHERE is_active
            ORDER BY symbol
            "#,
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| TrackedSymbol {
                symbol: row.get("symbol"),
                keywords: row.get::<Json<Vec<String>>, _>("keywords").0,
                future: row.get("future"),
                sector: row.get("sector"),
                require_uppercase: row.get("require_uppercase"),
                require_cashtag: row.get("require_cashtag"),
                block_phrases: row.get::<Json<Vec<String>>, _>("block_phrases").0,
            })
            .collect())
    }

    pub async fn insert_scored_post(&self, post: &ScoredPost) -> Result<bool, sqlx::Error> {
        post.validate().map_err(sqlx::Error::Protocol)?;
        let result = sqlx::query(
            r#"
            INSERT INTO posts (
                id, symbol, platform, text, timestamp, sentiment, scores,
                topic_id, topic_label, scored_at, engagement
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
            ON CONFLICT (platform, id, symbol) DO NOTHING
            "#,
        )
        .bind(&post.clean.id)
        .bind(&post.clean.symbol)
        .bind(&post.clean.platform)
        .bind(&post.clean.text)
        .bind(post.clean.timestamp)
        .bind(&post.sentiment)
        .bind(Json(&post.scores))
        .bind(post.clean.topic_id)
        .bind(&post.clean.topic_label)
        .bind(post.sentiment_scored_at)
        .bind(post.clean.engagement)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn upsert_quote(&self, quote: &StockQuote) -> Result<(), sqlx::Error> {
        sqlx::query(
            r#"
            INSERT INTO stock_quotes (symbol, timestamp, price, volume, market_session, provider)
            VALUES ($1, $2, $3, $4, $5, $6)
            ON CONFLICT (symbol, timestamp) DO UPDATE SET
                price = EXCLUDED.price,
                volume = EXCLUDED.volume,
                market_session = EXCLUDED.market_session,
                provider = EXCLUDED.provider
            "#,
        )
        .bind(&quote.symbol)
        .bind(quote.timestamp)
        .bind(quote.price)
        .bind(quote.volume)
        .bind(&quote.market_session)
        .bind(&quote.provider)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn upsert_metrics(&self, metrics: &StockMetrics) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let observed_at: DateTime<Utc> = sqlx::query_scalar(
            r#"
            INSERT INTO stock_metrics (
                symbol, pe_ratio, beta, avg_return_1y, inflation_adj_return_1y,
                pe_relative_sector, beta_relative_sector, return_relative_sector
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
            ON CONFLICT (symbol) DO UPDATE SET
                pe_ratio = EXCLUDED.pe_ratio,
                beta = EXCLUDED.beta,
                avg_return_1y = EXCLUDED.avg_return_1y,
                inflation_adj_return_1y = EXCLUDED.inflation_adj_return_1y,
                pe_relative_sector = EXCLUDED.pe_relative_sector,
                beta_relative_sector = EXCLUDED.beta_relative_sector,
                return_relative_sector = EXCLUDED.return_relative_sector,
                updated_at = NOW()
            RETURNING updated_at
            "#,
        )
        .bind(&metrics.symbol)
        .bind(metrics.pe_ratio)
        .bind(metrics.beta)
        .bind(metrics.avg_return_1y)
        .bind(metrics.inflation_adj_return_1y)
        .bind(metrics.pe_relative_sector)
        .bind(metrics.beta_relative_sector)
        .bind(metrics.return_relative_sector)
        .fetch_one(&mut *tx)
        .await?;

        sqlx::query(
            r#"
            INSERT INTO stock_metrics_history (
                symbol, observed_at, pe_ratio, beta, avg_return_1y,
                inflation_adj_return_1y, pe_relative_sector,
                beta_relative_sector, return_relative_sector
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
            ON CONFLICT (symbol, observed_at) DO UPDATE SET
                pe_ratio = EXCLUDED.pe_ratio,
                beta = EXCLUDED.beta,
                avg_return_1y = EXCLUDED.avg_return_1y,
                inflation_adj_return_1y = EXCLUDED.inflation_adj_return_1y,
                pe_relative_sector = EXCLUDED.pe_relative_sector,
                beta_relative_sector = EXCLUDED.beta_relative_sector,
                return_relative_sector = EXCLUDED.return_relative_sector
            "#,
        )
        .bind(&metrics.symbol)
        .bind(observed_at)
        .bind(metrics.pe_ratio)
        .bind(metrics.beta)
        .bind(metrics.avg_return_1y)
        .bind(metrics.inflation_adj_return_1y)
        .bind(metrics.pe_relative_sector)
        .bind(metrics.beta_relative_sector)
        .bind(metrics.return_relative_sector)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(())
    }

    pub async fn upsert_global_bar(&self, bar: &GlobalMarketBar) -> Result<(), sqlx::Error> {
        sqlx::query(
            r#"
            INSERT INTO global_market_bars (
                instrument_key, interval, starts_at, ends_at, session_date,
                open_price, high_price, low_price, close_price, volume, provider
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
            ON CONFLICT (instrument_key, interval, starts_at) DO UPDATE SET
                ends_at = EXCLUDED.ends_at,
                session_date = EXCLUDED.session_date,
                open_price = EXCLUDED.open_price,
                high_price = EXCLUDED.high_price,
                low_price = EXCLUDED.low_price,
                close_price = EXCLUDED.close_price,
                volume = EXCLUDED.volume,
                provider = EXCLUDED.provider,
                fetched_at = NOW()
            "#,
        )
        .bind(&bar.instrument_key)
        .bind(&bar.interval)
        .bind(bar.starts_at)
        .bind(bar.ends_at)
        .bind(bar.session_date)
        .bind(bar.open_price)
        .bind(bar.high_price)
        .bind(bar.low_price)
        .bind(bar.close_price)
        .bind(bar.volume)
        .bind(&bar.provider)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn upsert_earnings_events(&self, events: &[EarningsEvent]) -> anyhow::Result<usize> {
        if events.is_empty() {
            return Ok(0);
        }
        let mut upserted = 0usize;
        for ev in events {
            sqlx::query(
                r#"
                INSERT INTO symbol_earnings_calendar (
                    symbol, report_date, report_hour, quarter, fiscal_year,
                    eps_estimate, eps_actual, revenue_estimate, revenue_actual,
                    source, updated_at
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, NOW())
                ON CONFLICT (symbol, report_date) DO UPDATE SET
                    report_hour = COALESCE(EXCLUDED.report_hour, symbol_earnings_calendar.report_hour),
                    quarter = COALESCE(EXCLUDED.quarter, symbol_earnings_calendar.quarter),
                    fiscal_year = COALESCE(EXCLUDED.fiscal_year, symbol_earnings_calendar.fiscal_year),
                    eps_estimate = COALESCE(EXCLUDED.eps_estimate, symbol_earnings_calendar.eps_estimate),
                    eps_actual = COALESCE(EXCLUDED.eps_actual, symbol_earnings_calendar.eps_actual),
                    revenue_estimate = COALESCE(EXCLUDED.revenue_estimate, symbol_earnings_calendar.revenue_estimate),
                    revenue_actual = COALESCE(EXCLUDED.revenue_actual, symbol_earnings_calendar.revenue_actual),
                    source = EXCLUDED.source,
                    updated_at = NOW()
                "#,
            )
            .bind(&ev.symbol)
            .bind(ev.report_date)
            .bind(&ev.report_hour)
            .bind(ev.quarter)
            .bind(ev.fiscal_year)
            .bind(ev.eps_estimate)
            .bind(ev.eps_actual)
            .bind(ev.revenue_estimate)
            .bind(ev.revenue_actual)
            .bind(&ev.source)
            .execute(&self.pool)
            .await?;
            upserted += 1;
        }
        Ok(upserted)
    }

    /// Return the set of SEC accession numbers already persisted for `symbol` so
    /// periodic syncs can skip re-fetching immutable Form 4 XML documents.
    pub async fn existing_sec_accessions(
        &self,
        symbol: &str,
    ) -> Result<std::collections::HashSet<String>, sqlx::Error> {
        let rows = sqlx::query(
            r#"
            SELECT accession_number
            FROM sec_filings
            WHERE symbol = $1
            "#,
        )
        .bind(symbol)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| r.get::<String, _>("accession_number"))
            .collect())
    }

    pub async fn upsert_sec_filings(&self, filings: &[SecFiling]) -> anyhow::Result<usize> {
        if filings.is_empty() {
            return Ok(0);
        }
        let mut upserted = 0usize;
        for f in filings {
            let shares = f.shares.filter(|v| v.is_finite() && *v >= 0.0);
            let price = f.price_per_share.filter(|v| v.is_finite() && *v >= 0.0);
            let dollar = f.dollar_value.filter(|v| v.is_finite() && *v >= 0.0);
            sqlx::query(
                r#"
                INSERT INTO sec_filings (
                    symbol, accession_number, cik, form_type, filing_date, accepted_at,
                    items, primary_doc, primary_doc_description, filing_url,
                    insider_name, insider_title, is_officer, is_director, is_ten_percent_owner,
                    transaction_code, is_10b5_1, shares, price_per_share, dollar_value,
                    source, updated_at
                )
                VALUES (
                    $1, $2, $3, $4, $5, $6,
                    $7, $8, $9, $10,
                    $11, $12, $13, $14, $15,
                    $16, $17, $18, $19, $20,
                    $21, NOW()
                )
                ON CONFLICT (symbol, accession_number) DO UPDATE SET
                    form_type = EXCLUDED.form_type,
                    filing_date = EXCLUDED.filing_date,
                    accepted_at = EXCLUDED.accepted_at,
                    items = CASE
                        WHEN cardinality(EXCLUDED.items) > 0 THEN EXCLUDED.items
                        ELSE sec_filings.items
                    END,
                    primary_doc = COALESCE(EXCLUDED.primary_doc, sec_filings.primary_doc),
                    primary_doc_description = COALESCE(EXCLUDED.primary_doc_description, sec_filings.primary_doc_description),
                    filing_url = EXCLUDED.filing_url,
                    insider_name = COALESCE(EXCLUDED.insider_name, sec_filings.insider_name),
                    insider_title = COALESCE(EXCLUDED.insider_title, sec_filings.insider_title),
                    is_officer = COALESCE(EXCLUDED.is_officer, sec_filings.is_officer),
                    is_director = COALESCE(EXCLUDED.is_director, sec_filings.is_director),
                    is_ten_percent_owner = COALESCE(EXCLUDED.is_ten_percent_owner, sec_filings.is_ten_percent_owner),
                    transaction_code = COALESCE(EXCLUDED.transaction_code, sec_filings.transaction_code),
                    is_10b5_1 = COALESCE(EXCLUDED.is_10b5_1, sec_filings.is_10b5_1),
                    shares = COALESCE(EXCLUDED.shares, sec_filings.shares),
                    price_per_share = COALESCE(EXCLUDED.price_per_share, sec_filings.price_per_share),
                    dollar_value = COALESCE(EXCLUDED.dollar_value, sec_filings.dollar_value),
                    source = EXCLUDED.source,
                    updated_at = NOW()
                "#,
            )
            .bind(&f.symbol)
            .bind(&f.accession_number)
            .bind(&f.cik)
            .bind(&f.form_type)
            .bind(f.filing_date)
            .bind(f.accepted_at)
            .bind(&f.items)
            .bind(&f.primary_doc)
            .bind(&f.primary_doc_description)
            .bind(&f.filing_url)
            .bind(&f.insider_name)
            .bind(&f.insider_title)
            .bind(f.is_officer)
            .bind(f.is_director)
            .bind(f.is_ten_percent_owner)
            .bind(&f.transaction_code)
            .bind(f.is_10b5_1)
            .bind(shares)
            .bind(price)
            .bind(dollar)
            .bind(&f.source)
            .execute(&self.pool)
            .await?;
            upserted += 1;
        }
        Ok(upserted)
    }

    pub async fn upsert_options_snapshot(&self, snap: &OptionsSnapshot) -> anyhow::Result<()> {
        let underlying_price = snap.underlying_price;
        if !underlying_price.is_finite() || underlying_price <= 0.0 {
            return Ok(());
        }
        let atm_strike = snap.atm_strike.filter(|v| v.is_finite() && *v > 0.0);
        let atm_iv = snap.atm_iv.filter(|v| v.is_finite() && *v > 0.0);
        let implied_6h_range_pct = snap
            .implied_6h_range_pct
            .filter(|v| v.is_finite() && *v > 0.0);
        let put_call_volume_ratio = snap
            .put_call_volume_ratio
            .filter(|v| v.is_finite() && *v >= 0.0);
        let dte_days = snap.dte_days.max(0);

        sqlx::query(
            r#"
            INSERT INTO symbol_options_snapshots (
                symbol, observed_at, expiration_date, dte_days,
                underlying_price, atm_strike, atm_iv, implied_6h_range_pct,
                call_volume, put_volume, call_open_interest, put_open_interest,
                put_call_volume_ratio, source, updated_at
            )
            VALUES (
                $1, $2, $3, $4,
                $5, $6, $7, $8,
                $9, $10, $11, $12,
                $13, $14, NOW()
            )
            ON CONFLICT (symbol, observed_at) DO UPDATE SET
                expiration_date = EXCLUDED.expiration_date,
                dte_days = EXCLUDED.dte_days,
                underlying_price = EXCLUDED.underlying_price,
                atm_strike = COALESCE(EXCLUDED.atm_strike, symbol_options_snapshots.atm_strike),
                atm_iv = COALESCE(EXCLUDED.atm_iv, symbol_options_snapshots.atm_iv),
                implied_6h_range_pct = COALESCE(EXCLUDED.implied_6h_range_pct, symbol_options_snapshots.implied_6h_range_pct),
                call_volume = COALESCE(EXCLUDED.call_volume, symbol_options_snapshots.call_volume),
                put_volume = COALESCE(EXCLUDED.put_volume, symbol_options_snapshots.put_volume),
                call_open_interest = COALESCE(EXCLUDED.call_open_interest, symbol_options_snapshots.call_open_interest),
                put_open_interest = COALESCE(EXCLUDED.put_open_interest, symbol_options_snapshots.put_open_interest),
                put_call_volume_ratio = COALESCE(EXCLUDED.put_call_volume_ratio, symbol_options_snapshots.put_call_volume_ratio),
                source = EXCLUDED.source,
                updated_at = NOW()
            "#,
        )
        .bind(&snap.symbol)
        .bind(snap.observed_at)
        .bind(snap.expiration_date)
        .bind(dte_days)
        .bind(underlying_price)
        .bind(atm_strike)
        .bind(atm_iv)
        .bind(implied_6h_range_pct)
        .bind(snap.call_volume)
        .bind(snap.put_volume)
        .bind(snap.call_open_interest)
        .bind(snap.put_open_interest)
        .bind(put_call_volume_ratio)
        .bind(&snap.source)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

/// Normalized options chain implied volatility snapshot stored in `symbol_options_snapshots`.
#[derive(Debug, Clone, PartialEq)]
pub struct OptionsSnapshot {
    pub symbol: String,
    pub observed_at: DateTime<Utc>,
    pub expiration_date: chrono::NaiveDate,
    pub dte_days: i32,
    pub underlying_price: f64,
    pub atm_strike: Option<f64>,
    pub atm_iv: Option<f64>,
    pub implied_6h_range_pct: Option<f64>,
    pub call_volume: Option<i64>,
    pub put_volume: Option<i64>,
    pub call_open_interest: Option<i64>,
    pub put_open_interest: Option<i64>,
    pub put_call_volume_ratio: Option<f64>,
    pub source: String,
}

/// Normalized per-symbol earnings calendar entry stored in `symbol_earnings_calendar`.
#[derive(Debug, Clone, PartialEq)]
pub struct EarningsEvent {
    pub symbol: String,
    pub report_date: chrono::NaiveDate,
    pub report_hour: Option<String>,
    pub quarter: Option<i16>,
    pub fiscal_year: Option<i16>,
    pub eps_estimate: Option<f64>,
    pub eps_actual: Option<f64>,
    pub revenue_estimate: Option<f64>,
    pub revenue_actual: Option<f64>,
    pub source: String,
}

/// Normalized SEC EDGAR filing stored in `sec_filings`.
#[derive(Debug, Clone, PartialEq)]
pub struct SecFiling {
    pub symbol: String,
    pub accession_number: String,
    pub cik: String,
    pub form_type: String,
    pub filing_date: chrono::NaiveDate,
    pub accepted_at: DateTime<Utc>,
    pub items: Vec<String>,
    pub primary_doc: Option<String>,
    pub primary_doc_description: Option<String>,
    pub filing_url: String,
    pub insider_name: Option<String>,
    pub insider_title: Option<String>,
    pub is_officer: Option<bool>,
    pub is_director: Option<bool>,
    pub is_ten_percent_owner: Option<bool>,
    pub transaction_code: Option<String>,
    pub is_10b5_1: Option<bool>,
    pub shares: Option<f64>,
    pub price_per_share: Option<f64>,
    pub dollar_value: Option<f64>,
    pub source: String,
}
