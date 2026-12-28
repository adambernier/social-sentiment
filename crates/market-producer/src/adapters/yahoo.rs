use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, NaiveTime, TimeDelta, TimeZone, Utc};
use chrono_tz::Tz;
use reqwest::{
    header::{HeaderMap, COOKIE, SET_COOKIE, USER_AGENT},
    Client, Response, StatusCode,
};
use serde_json::Value;
use social_sentiment_core::{
    producer::{AdapterOutcome, ProviderStatus},
    repository::{GlobalMarketBar, OptionsSnapshot},
    schemas::{StockMetrics, StockQuote},
};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::{debug, warn};
use url::Url;

use crate::{
    calculations::{build_metrics, normalize_fx_ohlc},
    DailyClose, FundamentalsProvider, MarketInstrument, QuoteProvider,
};

const YAHOO_BROWSER_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const YAHOO_COOKIE_URL: &str = "https://fc.yahoo.com";
const YAHOO_CRUMB_URL: &str = "https://query1.finance.yahoo.com/v1/test/getcrumb";
const YAHOO_OPTIONS_BASE: &str = "https://query1.finance.yahoo.com/v7/finance/options";
const FINNHUB_METRIC_URL: &str = "https://finnhub.io/api/v1/stock/metric";
const YAHOO_AUTH_TTL: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone)]
struct YahooAuth {
    cookie: String,
    crumb: String,
    fetched_at: Instant,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChartBar {
    pub timestamp: DateTime<Utc>,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: Option<f64>,
}

#[derive(Clone)]
pub struct YahooProvider {
    client: Client,
    chart_base: String,
    summary_base: String,
    options_base: String,
    cookie_url: String,
    crumb_url: String,
    finnhub_metric_url: String,
    finnhub_api_key: Option<String>,
    auth: Arc<Mutex<Option<YahooAuth>>>,
}

impl YahooProvider {
    pub fn new(client: Client) -> Self {
        let finnhub_api_key = std::env::var("FINNHUB_API_KEY")
            .ok()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());
        Self {
            client,
            chart_base: "https://query1.finance.yahoo.com/v8/finance/chart".into(),
            summary_base: "https://query1.finance.yahoo.com/v10/finance/quoteSummary".into(),
            options_base: YAHOO_OPTIONS_BASE.into(),
            cookie_url: YAHOO_COOKIE_URL.into(),
            crumb_url: YAHOO_CRUMB_URL.into(),
            finnhub_metric_url: FINNHUB_METRIC_URL.into(),
            finnhub_api_key,
            auth: Arc::new(Mutex::new(None)),
        }
    }

    pub fn with_bases(client: Client, chart_base: String, summary_base: String) -> Self {
        Self {
            client,
            chart_base,
            summary_base,
            options_base: YAHOO_OPTIONS_BASE.into(),
            cookie_url: YAHOO_COOKIE_URL.into(),
            crumb_url: YAHOO_CRUMB_URL.into(),
            finnhub_metric_url: FINNHUB_METRIC_URL.into(),
            finnhub_api_key: None,
            auth: Arc::new(Mutex::new(None)),
        }
    }

    async fn chart(
        &self,
        symbol: &str,
        interval: &str,
        period1: Option<i64>,
        period2: Option<i64>,
        range: Option<&str>,
    ) -> Result<AdapterOutcome<Value>> {
        let mut url = Url::parse(&self.chart_base)?;
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid Yahoo chart base"))?
            .push(symbol);
        let mut request = self.client.get(url).query(&[
            ("interval", interval),
            ("events", "history"),
            ("includePrePost", "true"),
        ]);
        if let Some(range) = range {
            request = request.query(&[("range", range)]);
        }
        if let (Some(start), Some(end)) = (period1, period2) {
            request = request.query(&[("period1", start), ("period2", end)]);
        }
        parse_http_json(request.send().await?).await
    }

    async fn get_or_refresh_auth(&self, force_refresh: bool) -> Result<Option<YahooAuth>> {
        let mut guard = self.auth.lock().await;
        if !force_refresh {
            if let Some(ref cached) = *guard {
                if cached.fetched_at.elapsed() < YAHOO_AUTH_TTL {
                    return Ok(Some(cached.clone()));
                }
            }
        }

        // Step 1: fc.yahoo.com intentionally returns 404 while issuing the A3/A1 session cookie.
        let cookie_resp = match self
            .client
            .get(&self.cookie_url)
            .header(USER_AGENT, YAHOO_BROWSER_USER_AGENT)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(error) => {
                warn!(%error, "Yahoo cookie handshake request failed");
                return Ok(None);
            }
        };
        let Some(cookie) = extract_cookie_header(cookie_resp.headers()) else {
            warn!(status = %cookie_resp.status(), "Yahoo cookie handshake returned no Set-Cookie headers");
            return Ok(None);
        };

        // Step 2: exchange cookie for the quoteSummary crumb.
        let crumb_resp = match self
            .client
            .get(&self.crumb_url)
            .header(USER_AGENT, YAHOO_BROWSER_USER_AGENT)
            .header(COOKIE, &cookie)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(error) => {
                warn!(%error, "Yahoo crumb request failed");
                return Ok(None);
            }
        };
        if !crumb_resp.status().is_success() {
            warn!(status = %crumb_resp.status(), "Yahoo crumb request returned non-success status");
            return Ok(None);
        }
        let crumb = crumb_resp.text().await.unwrap_or_default();
        let crumb = crumb.trim().to_string();
        if crumb.is_empty() || crumb.starts_with('<') || crumb.starts_with('{') {
            warn!("Yahoo crumb response was empty or unexpected");
            return Ok(None);
        }

        let auth = YahooAuth {
            cookie,
            crumb,
            fetched_at: Instant::now(),
        };
        *guard = Some(auth.clone());
        Ok(Some(auth))
    }

    async fn fetch_yahoo_quote_summary(
        &self,
        symbol: &str,
        auth: &YahooAuth,
    ) -> Result<(StatusCode, Option<f64>)> {
        let mut url = Url::parse(&self.summary_base)?;
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid Yahoo summary base"))?
            .push(symbol);
        let resp = self
            .client
            .get(url)
            .header(USER_AGENT, YAHOO_BROWSER_USER_AGENT)
            .header(COOKIE, &auth.cookie)
            .query(&[
                ("modules", "summaryDetail,defaultKeyStatistics"),
                ("crumb", auth.crumb.as_str()),
            ])
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            return Ok((status, None));
        }
        let value: Value = resp.json().await?;
        Ok((status, parse_yahoo_pe(&value)))
    }

    async fn fetch_finnhub_pe(&self, symbol: &str, token: &str) -> Result<Option<f64>> {
        let resp = self
            .client
            .get(&self.finnhub_metric_url)
            .query(&[("symbol", symbol), ("metric", "all"), ("token", token)])
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            debug!(symbol, %status, "Finnhub metric fallback returned non-success status");
            return Ok(None);
        }
        let value: Value = resp.json().await?;
        Ok(parse_finnhub_pe(&value))
    }

    async fn trailing_pe(&self, symbol: &str) -> Result<Option<f64>> {
        if let Some(auth) = self.get_or_refresh_auth(false).await? {
            let (status, pe) = self.fetch_yahoo_quote_summary(symbol, &auth).await?;
            if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                if let Some(fresh_auth) = self.get_or_refresh_auth(true).await? {
                    let (retry_status, retry_pe) =
                        self.fetch_yahoo_quote_summary(symbol, &fresh_auth).await?;
                    if retry_pe.is_some() {
                        return Ok(retry_pe);
                    }
                    if !retry_status.is_success() {
                        warn!(symbol, %retry_status, "Yahoo quoteSummary retry failed");
                    }
                }
            } else if pe.is_some() {
                return Ok(pe);
            } else if !status.is_success() {
                warn!(symbol, %status, "Yahoo quoteSummary failed");
            }
        }

        if let Some(token) = self.finnhub_api_key.as_deref() {
            match self.fetch_finnhub_pe(symbol, token).await {
                Ok(Some(pe)) => return Ok(Some(pe)),
                Ok(None) => {}
                Err(error) => warn!(symbol, %error, "Finnhub metric fallback request failed"),
            }
        }
        Ok(None)
    }

    async fn fetch_options_json(
        &self,
        symbol: &str,
        auth: &YahooAuth,
        expiration_ts: Option<i64>,
    ) -> Result<(StatusCode, Option<Value>)> {
        let mut url = Url::parse(&self.options_base)?;
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid Yahoo options base"))?
            .push(symbol);
        let mut req = self
            .client
            .get(url)
            .header(USER_AGENT, YAHOO_BROWSER_USER_AGENT)
            .header(COOKIE, &auth.cookie)
            .query(&[("crumb", auth.crumb.as_str())]);
        if let Some(exp) = expiration_ts {
            req = req.query(&[("date", exp)]);
        }
        let resp = req.send().await?;
        let status = resp.status();
        if !status.is_success() {
            return Ok((status, None));
        }
        let value: Value = resp.json().await?;
        Ok((status, Some(value)))
    }

    pub async fn fetch_options_snapshot(
        &self,
        symbol: &str,
        now: DateTime<Utc>,
    ) -> Result<AdapterOutcome<OptionsSnapshot>> {
        let Some(mut auth) = self.get_or_refresh_auth(false).await? else {
            return Ok(AdapterOutcome::failure(
                ProviderStatus::TransientError,
                None,
            ));
        };
        let (mut status, mut body) = self.fetch_options_json(symbol, &auth, None).await?;
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            let Some(fresh_auth) = self.get_or_refresh_auth(true).await? else {
                return Ok(AdapterOutcome::failure(ProviderStatus::Blocked, None));
            };
            auth = fresh_auth;
            (status, body) = self.fetch_options_json(symbol, &auth, None).await?;
        }
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Ok(AdapterOutcome::failure(ProviderStatus::RateLimited, None));
        }
        if !status.is_success() {
            warn!(symbol, %status, "Yahoo options endpoint returned non-success");
            return Ok(AdapterOutcome::failure(
                ProviderStatus::TransientError,
                None,
            ));
        }
        let Some(root) = body else {
            return Ok(AdapterOutcome::success(Vec::new()));
        };
        let Some((mut snapshot, exp_dates)) = parse_yahoo_options_chain(&root, symbol, now)? else {
            return Ok(AdapterOutcome::success(Vec::new()));
        };

        // Avoid 0-DTE / 1-DTE IV distortion by jumping to the first expiration with >= 2 DTE.
        if snapshot.dte_days < 2 {
            let today = now.date_naive();
            let candidate = exp_dates
                .iter()
                .copied()
                .filter_map(|ts| {
                    let d = Utc.timestamp_opt(ts, 0).single()?.date_naive();
                    let dte = (d - today).num_days();
                    (2..=45).contains(&dte).then_some((dte, ts))
                })
                .min_by_key(|(dte, _)| *dte)
                .map(|(_, ts)| ts)
                .or_else(|| {
                    exp_dates.iter().copied().find(|&ts| {
                        Utc.timestamp_opt(ts, 0)
                            .single()
                            .is_some_and(|dt| (dt.date_naive() - today).num_days() >= 2)
                    })
                });
            if let Some(next_exp) = candidate {
                if let Ok((st2, Some(root2))) =
                    self.fetch_options_json(symbol, &auth, Some(next_exp)).await
                {
                    if st2.is_success() {
                        if let Ok(Some((snap2, _))) = parse_yahoo_options_chain(&root2, symbol, now)
                        {
                            snapshot = snap2;
                        }
                    }
                }
            }
        }
        Ok(AdapterOutcome::success(vec![snapshot]))
    }

    async fn daily_history(&self, symbol: &str) -> Result<AdapterOutcome<DailyClose>> {
        let outcome = self.chart(symbol, "1d", None, None, Some("1y")).await?;
        if !matches!(
            outcome.status,
            ProviderStatus::Success | ProviderStatus::NoData
        ) {
            return Ok(AdapterOutcome::failure(outcome.status, outcome.retry_after));
        }
        if outcome.items.is_empty() {
            return Ok(AdapterOutcome::success(Vec::new()));
        }
        Ok(AdapterOutcome::success(
            parse_chart(&outcome.items[0])?
                .into_iter()
                .map(|bar| DailyClose {
                    date: bar.timestamp.date_naive(),
                    close: bar.close,
                })
                .collect(),
        ))
    }

    pub async fn fetch_global_bars(
        &self,
        instrument: &MarketInstrument,
        interval: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<AdapterOutcome<GlobalMarketBar>> {
        if !matches!(interval, "1h" | "1d") {
            return Ok(AdapterOutcome::failure(
                ProviderStatus::PermanentError,
                None,
            ));
        }
        let Some(symbol) = instrument
            .provider_aliases
            .get("yahoo")
            .and_then(Value::as_str)
        else {
            return Ok(AdapterOutcome::failure(
                ProviderStatus::PermanentError,
                None,
            ));
        };
        let outcome = self
            .chart(
                symbol,
                interval,
                Some(start.timestamp()),
                Some(end.timestamp()),
                None,
            )
            .await?;
        if !matches!(
            outcome.status,
            ProviderStatus::Success | ProviderStatus::NoData
        ) {
            return Ok(AdapterOutcome::failure(outcome.status, outcome.retry_after));
        }
        if outcome.items.is_empty() {
            return Ok(AdapterOutcome::success(Vec::new()));
        }
        let timezone: Tz = instrument
            .timezone
            .parse()
            .context("invalid instrument timezone")?;
        let open_time = session_time(&instrument.session_metadata, "open", NaiveTime::MIN);
        let close_time = session_time(
            &instrument.session_metadata,
            "close",
            NaiveTime::from_hms_opt(23, 59, 0).unwrap(),
        );
        let mut bars = Vec::new();
        for chart in parse_chart(&outcome.items[0])? {
            let local = chart.timestamp.with_timezone(&timezone);
            let session_date = local.date_naive();
            let (starts_at, ends_at) = if interval == "1d" {
                let start_date = if open_time > close_time {
                    session_date - TimeDelta::days(1)
                } else {
                    session_date
                };
                (
                    local_to_utc(timezone, start_date, open_time)?,
                    local_to_utc(timezone, session_date, close_time)?,
                )
            } else {
                (chart.timestamp, chart.timestamp + TimeDelta::hours(1))
            };
            let provider_is_local_per_usd =
                instrument.quote_convention.as_deref() == Some("local_currency_per_usd");
            let (open, high, low, close) = if instrument.asset_class == "fx" {
                normalize_fx_ohlc(
                    chart.open,
                    chart.high,
                    chart.low,
                    chart.close,
                    provider_is_local_per_usd,
                )?
            } else {
                (chart.open, chart.high, chart.low, chart.close)
            };
            bars.push(GlobalMarketBar {
                instrument_key: instrument.instrument_key.clone(),
                interval: interval.into(),
                starts_at,
                ends_at,
                session_date,
                open_price: open,
                high_price: high,
                low_price: low,
                close_price: close,
                volume: chart.volume,
                provider: "yahoo".into(),
            });
        }
        Ok(AdapterOutcome::success(bars))
    }

    pub async fn daily_closes(
        &self,
        symbol: &str,
        range: &str,
    ) -> Result<AdapterOutcome<DailyClose>> {
        let outcome = self.chart(symbol, "1d", None, None, Some(range)).await?;
        if !matches!(
            outcome.status,
            ProviderStatus::Success | ProviderStatus::NoData
        ) {
            return Ok(AdapterOutcome::failure(outcome.status, outcome.retry_after));
        }
        if outcome.items.is_empty() {
            return Ok(AdapterOutcome::success(Vec::new()));
        }
        Ok(AdapterOutcome::success(
            parse_chart(&outcome.items[0])?
                .into_iter()
                .map(|bar| DailyClose {
                    date: bar.timestamp.date_naive(),
                    close: bar.close,
                })
                .collect(),
        ))
    }

    pub async fn fetch_hourly_quotes(
        &self,
        symbol: &str,
        range: &str,
    ) -> Result<AdapterOutcome<ChartBar>> {
        let outcome = self.chart(symbol, "1h", None, None, Some(range)).await?;
        if !matches!(
            outcome.status,
            ProviderStatus::Success | ProviderStatus::NoData
        ) {
            return Ok(AdapterOutcome::failure(outcome.status, outcome.retry_after));
        }
        if outcome.items.is_empty() {
            return Ok(AdapterOutcome::success(Vec::new()));
        }
        if let Some(result) = outcome.items[0].pointer("/chart/result/0") {
            if result.get("timestamp").is_none()
                || result.get("timestamp").is_some_and(|v| v.is_null())
            {
                return Ok(AdapterOutcome::success(Vec::new()));
            }
        }
        Ok(AdapterOutcome::success(parse_chart(&outcome.items[0])?))
    }
}

#[async_trait]
impl QuoteProvider for YahooProvider {
    fn provider_name(&self) -> &'static str {
        "yahoo"
    }

    async fn fetch_quote(&self, symbol: &str, session: &str) -> Result<AdapterOutcome<StockQuote>> {
        let outcome = self.chart(symbol, "1m", None, None, Some("1d")).await?;
        if !matches!(
            outcome.status,
            ProviderStatus::Success | ProviderStatus::NoData
        ) {
            return Ok(AdapterOutcome::failure(outcome.status, outcome.retry_after));
        }
        if outcome.items.is_empty() {
            return Ok(AdapterOutcome::success(Vec::new()));
        }
        let root = &outcome.items[0];
        if let Some(result) = root.pointer("/chart/result/0") {
            if result.get("timestamp").is_none()
                || result.get("timestamp").is_some_and(|v| v.is_null())
            {
                return Ok(AdapterOutcome::success(Vec::new()));
            }
        }
        let mut bars = parse_chart(root)?;
        let Some(latest) = bars.pop() else {
            return Ok(AdapterOutcome::success(Vec::new()));
        };
        let volume = root
            .pointer("/chart/result/0/meta/regularMarketVolume")
            .and_then(Value::as_i64)
            .or_else(|| latest.volume.map(|volume| volume as i64))
            .unwrap_or(0);
        Ok(AdapterOutcome::success(vec![StockQuote {
            symbol: symbol.into(),
            timestamp: latest.timestamp,
            price: latest.close,
            volume,
            market_session: session.into(),
            provider: "yfinance".into(),
        }]))
    }
}

#[async_trait]
impl FundamentalsProvider for YahooProvider {
    async fn fetch_fundamentals(
        &self,
        symbol: &str,
        sector_baseline: &str,
    ) -> Result<AdapterOutcome<StockMetrics>> {
        let stock = self.daily_history(symbol).await?;
        let baseline = self.daily_history(sector_baseline).await?;
        if stock.status == ProviderStatus::RateLimited
            || baseline.status == ProviderStatus::RateLimited
        {
            return Ok(AdapterOutcome::failure(ProviderStatus::RateLimited, None));
        }
        if stock.items.is_empty() || baseline.items.is_empty() {
            return Ok(AdapterOutcome::success(Vec::new()));
        }
        let pe = self.trailing_pe(symbol).await.unwrap_or(None);
        let baseline_pe = self.trailing_pe(sector_baseline).await.unwrap_or(None);
        Ok(AdapterOutcome::success(
            build_metrics(symbol, pe, &stock.items, baseline_pe, &baseline.items)
                .into_iter()
                .collect(),
        ))
    }
}

pub fn parse_chart(root: &Value) -> Result<Vec<ChartBar>> {
    let result = root
        .pointer("/chart/result/0")
        .context("Yahoo chart result missing")?;
    let timestamps = result
        .get("timestamp")
        .and_then(Value::as_array)
        .context("Yahoo timestamps missing")?;
    let quote = result
        .pointer("/indicators/quote/0")
        .context("Yahoo quote arrays missing")?;
    let opens = array(quote, "open")?;
    let highs = array(quote, "high")?;
    let lows = array(quote, "low")?;
    let closes = array(quote, "close")?;
    let volumes = quote.get("volume").and_then(Value::as_array);
    let length = [
        timestamps.len(),
        opens.len(),
        highs.len(),
        lows.len(),
        closes.len(),
    ]
    .into_iter()
    .min()
    .unwrap_or(0);
    let mut bars = Vec::new();
    for index in 0..length {
        let Some(timestamp) = timestamps[index]
            .as_i64()
            .and_then(|seconds| Utc.timestamp_opt(seconds, 0).single())
        else {
            continue;
        };
        let (Some(open), Some(high), Some(low), Some(close)) = (
            opens[index].as_f64(),
            highs[index].as_f64(),
            lows[index].as_f64(),
            closes[index].as_f64(),
        ) else {
            continue;
        };
        if ![open, high, low, close]
            .iter()
            .all(|value| value.is_finite() && *value > 0.0)
            || low > open.min(close)
            || high < open.max(close)
        {
            continue;
        }
        let volume = volumes
            .and_then(|values| values.get(index))
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
            .map(|value| value.max(0.0));
        bars.push(ChartBar {
            timestamp,
            open,
            high,
            low,
            close,
            volume,
        });
    }
    Ok(bars)
}

fn array<'a>(value: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    value
        .get(key)
        .and_then(Value::as_array)
        .with_context(|| format!("Yahoo {key} array missing"))
}

async fn parse_http_json(response: Response) -> Result<AdapterOutcome<Value>> {
    let status = response.status();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs);
    if !status.is_success() {
        let provider_status = match status {
            StatusCode::FORBIDDEN => ProviderStatus::Blocked,
            StatusCode::TOO_MANY_REQUESTS => ProviderStatus::RateLimited,
            status if status.is_server_error() => ProviderStatus::TransientError,
            _ => ProviderStatus::PermanentError,
        };
        return Ok(AdapterOutcome::failure(provider_status, retry_after));
    }
    let value: Value = response.json().await?;
    if value
        .pointer("/chart/error")
        .is_some_and(|error| !error.is_null())
    {
        return Ok(AdapterOutcome::failure(
            ProviderStatus::TransientError,
            None,
        ));
    }
    if value.pointer("/chart/result/0").is_none()
        && value.pointer("/quoteSummary/result/0").is_none()
    {
        return Ok(AdapterOutcome::success(Vec::new()));
    }
    Ok(AdapterOutcome::success(vec![value]))
}

pub(crate) fn extract_cookie_header(headers: &HeaderMap) -> Option<String> {
    let mut pairs = Vec::new();
    for raw in headers.get_all(SET_COOKIE) {
        let Ok(text) = raw.to_str() else {
            continue;
        };
        let Some(pair) = text.split(';').next().map(str::trim) else {
            continue;
        };
        let Some((name, val)) = pair.split_once('=') else {
            continue;
        };
        if !name.trim().is_empty() && !val.trim().is_empty() {
            pairs.push(pair.to_string());
        }
    }
    (!pairs.is_empty()).then(|| pairs.join("; "))
}

pub(crate) fn parse_yahoo_pe(value: &Value) -> Option<f64> {
    [
        "/quoteSummary/result/0/summaryDetail/trailingPE/raw",
        "/quoteSummary/result/0/summaryDetail/forwardPE/raw",
        "/quoteSummary/result/0/defaultKeyStatistics/trailingPE/raw",
        "/quoteSummary/result/0/defaultKeyStatistics/forwardPE/raw",
        "/quoteSummary/result/0/summaryDetail/trailingPE",
    ]
    .into_iter()
    .find_map(|ptr| {
        value
            .pointer(ptr)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
    })
}

pub(crate) fn parse_finnhub_pe(value: &Value) -> Option<f64> {
    [
        "/metric/peTTM",
        "/metric/peBasicExclExtraTTM",
        "/metric/peNormalizedAnnual",
        "/metric/peAnnual",
    ]
    .into_iter()
    .find_map(|ptr| {
        value
            .pointer(ptr)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
    })
}

/// Extract ATM implied volatility, Brownian-scaled implied 6h range %, and put/call flow
/// from a Yahoo Finance `/v7/finance/options/{symbol}` response payload.
pub fn parse_yahoo_options_chain(
    root: &Value,
    symbol: &str,
    now: DateTime<Utc>,
) -> Result<Option<(OptionsSnapshot, Vec<i64>)>> {
    let Some(result) = root.pointer("/optionChain/result/0") else {
        return Ok(None);
    };
    let underlying_price = [
        "/quote/regularMarketPrice",
        "/quote/postMarketPrice",
        "/quote/preMarketPrice",
    ]
    .into_iter()
    .find_map(|ptr| {
        result
            .pointer(ptr)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
    });
    let Some(underlying_price) = underlying_price else {
        return Ok(None);
    };

    let exp_dates: Vec<i64> = result
        .get("expirationDates")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();

    let Some(chain) = result.pointer("/options/0") else {
        return Ok(None);
    };
    let Some(exp_ts) = chain.get("expirationDate").and_then(Value::as_i64) else {
        return Ok(None);
    };
    let Some(exp_dt) = Utc.timestamp_opt(exp_ts, 0).single() else {
        return Ok(None);
    };
    let expiration_date = exp_dt.date_naive();
    let dte_days = (expiration_date - now.date_naive()).num_days().max(0) as i32;

    let calls = chain
        .get("calls")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let puts = chain
        .get("puts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let (call_vol, call_oi) = sum_option_activity(calls);
    let (put_vol, put_oi) = sum_option_activity(puts);
    let put_call_volume_ratio = (call_vol > 0).then_some(put_vol as f64 / call_vol as f64);

    let best_call = nearest_atm_contract(calls, underlying_price);
    let best_put = nearest_atm_contract(puts, underlying_price);

    let (atm_strike, atm_iv) = match (best_call, best_put) {
        (Some((cs, civ)), Some((ps, piv))) => {
            let strike = if (cs - underlying_price).abs() <= (ps - underlying_price).abs() {
                cs
            } else {
                ps
            };
            (Some(strike), Some((civ + piv) * 0.5))
        }
        (Some((cs, civ)), None) => (Some(cs), Some(civ)),
        (None, Some((ps, piv))) => (Some(ps), Some(piv)),
        (None, None) => (None, None),
    };

    let implied_6h_range_pct =
        atm_iv.and_then(social_sentiment_math::volatility::implied_6h_range_pct_from_iv);

    Ok(Some((
        OptionsSnapshot {
            symbol: symbol.trim().to_ascii_uppercase(),
            observed_at: now,
            expiration_date,
            dte_days,
            underlying_price,
            atm_strike,
            atm_iv,
            implied_6h_range_pct,
            call_volume: (call_vol > 0).then_some(call_vol),
            put_volume: (put_vol > 0).then_some(put_vol),
            call_open_interest: (call_oi > 0).then_some(call_oi),
            put_open_interest: (put_oi > 0).then_some(put_oi),
            put_call_volume_ratio,
            source: "yahoo-options".to_owned(),
        },
        exp_dates,
    )))
}

fn sum_option_activity(contracts: &[Value]) -> (i64, i64) {
    let mut vol = 0_i64;
    let mut oi = 0_i64;
    for c in contracts {
        if let Some(v) = c.get("volume").and_then(Value::as_i64).filter(|v| *v > 0) {
            vol = vol.saturating_add(v);
        }
        if let Some(o) = c
            .get("openInterest")
            .and_then(Value::as_i64)
            .filter(|v| *v > 0)
        {
            oi = oi.saturating_add(o);
        }
    }
    (vol, oi)
}

fn nearest_atm_contract(contracts: &[Value], spot: f64) -> Option<(f64, f64)> {
    let mut best_active: Option<(f64, f64, f64)> = None;
    let mut best_any: Option<(f64, f64, f64)> = None;
    for c in contracts {
        let Some(strike) = c
            .get("strike")
            .and_then(Value::as_f64)
            .filter(|s| s.is_finite() && *s > 0.0)
        else {
            continue;
        };
        let dist_frac = (strike - spot).abs() / spot;
        if dist_frac > 0.15 {
            continue;
        }
        let Some(iv) = c
            .get("impliedVolatility")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.01 && *v < 5.0)
        else {
            continue;
        };
        let active = c.get("bid").and_then(Value::as_f64).unwrap_or(0.0) > 0.0
            || c.get("ask").and_then(Value::as_f64).unwrap_or(0.0) > 0.0
            || c.get("volume").and_then(Value::as_i64).unwrap_or(0) > 0
            || c.get("openInterest").and_then(Value::as_i64).unwrap_or(0) > 0;
        let dist = (strike - spot).abs();
        if best_any.is_none_or(|(d, _, _)| dist < d) {
            best_any = Some((dist, strike, iv));
        }
        if active && best_active.is_none_or(|(d, _, _)| dist < d) {
            best_active = Some((dist, strike, iv));
        }
    }
    best_active.or(best_any).map(|(_, s, iv)| (s, iv))
}

fn session_time(
    metadata: &serde_json::Map<String, Value>,
    key: &str,
    fallback: NaiveTime,
) -> NaiveTime {
    metadata
        .get(key)
        .and_then(Value::as_str)
        .and_then(|value| NaiveTime::parse_from_str(value, "%H:%M").ok())
        .unwrap_or(fallback)
}

fn local_to_utc(timezone: Tz, date: NaiveDate, time: NaiveTime) -> Result<DateTime<Utc>> {
    timezone
        .from_local_datetime(&date.and_time(time))
        .single()
        .map(|value| value.with_timezone(&Utc))
        .context("ambiguous or nonexistent instrument session time")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chart_parser_skips_non_finite_or_incomplete_rows() {
        let fixture: Value = serde_json::from_str(
            r#"{
          "chart":{"result":[{"timestamp":[1,2,3],"indicators":{"quote":[{
            "open":[10.0,null,4.0],"high":[12.0,4.0,3.0],"low":[9.0,2.0,2.0],
            "close":[11.0,3.0,4.0],"volume":[100,200,-4]
          }]}}],"error":null}}
        "#,
        )
        .unwrap();
        let bars = parse_chart(&fixture).unwrap();
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].volume, Some(100.0));
    }

    #[tokio::test]
    async fn fetch_hourly_quotes_parses_http_response() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await.unwrap();
            let body = r#"{"chart":{"result":[{"timestamp":[1700000000],"indicators":{"quote":[{"open":[10.0],"high":[12.0],"low":[9.0],"close":[11.0],"volume":[100]}]}}],"error":null}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let client = Client::builder().build().unwrap();
        let yahoo = YahooProvider::with_bases(
            client,
            format!("http://127.0.0.1:{port}/chart"),
            format!("http://127.0.0.1:{port}/summary"),
        );

        let outcome = yahoo.fetch_hourly_quotes("AAPL", "1mo").await.unwrap();
        assert_eq!(outcome.status, ProviderStatus::Success);
        assert_eq!(outcome.items.len(), 1);
        assert_eq!(outcome.items[0].close, 11.0);
        assert_eq!(outcome.items[0].volume, Some(100.0));

        server.await.unwrap();
    }

    #[test]
    fn extract_cookie_header_collects_and_joins_set_cookie_pairs() {
        let mut headers = HeaderMap::new();
        headers.append(
            SET_COOKIE,
            "A3=d=abc123; Path=/; Domain=.yahoo.com; HttpOnly"
                .parse()
                .unwrap(),
        );
        headers.append(
            SET_COOKIE,
            "B=xyz789; Expires=Wed, 01 Jan 2030 00:00:00 GMT"
                .parse()
                .unwrap(),
        );
        headers.append(SET_COOKIE, "empty=; Path=/".parse().unwrap());
        headers.append(SET_COOKIE, "malformed".parse().unwrap());

        assert_eq!(
            extract_cookie_header(&headers).as_deref(),
            Some("A3=d=abc123; B=xyz789")
        );
        assert_eq!(extract_cookie_header(&HeaderMap::new()), None);
    }

    #[test]
    fn parse_yahoo_pe_checks_trailing_forward_and_key_stats_and_rejects_nonpositive() {
        let trailing: Value = serde_json::from_str(
            r#"{"quoteSummary":{"result":[{"summaryDetail":{"trailingPE":{"raw":42.5}}}]}}"#,
        )
        .unwrap();
        assert_eq!(parse_yahoo_pe(&trailing), Some(42.5));

        let forward: Value = serde_json::from_str(
            r#"{"quoteSummary":{"result":[{"summaryDetail":{"trailingPE":{"raw":-3.0},"forwardPE":{"raw":28.1}}}]}}"#,
        )
        .unwrap();
        assert_eq!(parse_yahoo_pe(&forward), Some(28.1));

        let key_stats: Value = serde_json::from_str(
            r#"{"quoteSummary":{"result":[{"defaultKeyStatistics":{"forwardPE":{"raw":19.4}}}]}}"#,
        )
        .unwrap();
        assert_eq!(parse_yahoo_pe(&key_stats), Some(19.4));

        let numeric: Value = serde_json::from_str(
            r#"{"quoteSummary":{"result":[{"summaryDetail":{"trailingPE":31.2}}]}}"#,
        )
        .unwrap();
        assert_eq!(parse_yahoo_pe(&numeric), Some(31.2));

        let zero: Value = serde_json::from_str(
            r#"{"quoteSummary":{"result":[{"summaryDetail":{"trailingPE":{"raw":0.0}}}]}}"#,
        )
        .unwrap();
        assert_eq!(parse_yahoo_pe(&zero), None);
    }

    #[test]
    fn parse_finnhub_pe_checks_ttm_and_annual_fallbacks() {
        let ttm: Value =
            serde_json::from_str(r#"{"metric":{"peTTM":35.6,"peAnnual":40.0}}"#).unwrap();
        assert_eq!(parse_finnhub_pe(&ttm), Some(35.6));

        let fallback: Value =
            serde_json::from_str(r#"{"metric":{"peTTM":null,"peNormalizedAnnual":22.8}}"#).unwrap();
        assert_eq!(parse_finnhub_pe(&fallback), Some(22.8));

        let neg: Value = serde_json::from_str(r#"{"metric":{"peTTM":-12.3}}"#).unwrap();
        assert_eq!(parse_finnhub_pe(&neg), None);
    }

    #[test]
    fn parse_yahoo_options_chain_computes_atm_iv_range_and_pc_ratio() {
        let now = Utc.with_ymd_and_hms(2026, 12, 24, 15, 0, 0).unwrap();
        let exp_ts = Utc
            .with_ymd_and_hms(2027, 1, 15, 0, 0, 0)
            .unwrap()
            .timestamp();
        let root: Value = serde_json::from_value(serde_json::json!({
            "optionChain": {
                "result": [{
                    "quote": { "regularMarketPrice": 100.0 },
                    "expirationDates": [exp_ts],
                    "options": [{
                        "expirationDate": exp_ts,
                        "calls": [
                            { "strike": 95.0, "impliedVolatility": 0.40, "bid": 6.0, "ask": 6.2, "volume": 200, "openInterest": 500 },
                            { "strike": 100.0, "impliedVolatility": 0.30, "bid": 3.0, "ask": 3.2, "volume": 300, "openInterest": 800 },
                            { "strike": 140.0, "impliedVolatility": 0.90, "bid": 0.1, "ask": 0.2, "volume": 100, "openInterest": 200 }
                        ],
                        "puts": [
                            { "strike": 101.0, "impliedVolatility": 0.34, "bid": 3.1, "ask": 3.3, "volume": 400, "openInterest": 900 },
                            { "strike": 90.0, "impliedVolatility": 0.50, "bid": 1.0, "ask": 1.2, "volume": 200, "openInterest": 600 }
                        ]
                    }]
                }]
            }
        }))
        .unwrap();

        let (snap, exps) = parse_yahoo_options_chain(&root, "nvda", now)
            .unwrap()
            .expect("expected snapshot");
        assert_eq!(exps, vec![exp_ts]);
        assert_eq!(snap.symbol, "NVDA");
        assert_eq!(snap.dte_days, 22);
        assert_eq!(snap.atm_strike, Some(100.0));
        let iv = snap.atm_iv.unwrap();
        assert!(
            (iv - 0.32).abs() < 1e-9,
            "expected avg(0.30, 0.34), got {iv}"
        );
        assert!(snap.implied_6h_range_pct.unwrap() > 2.5);
        assert_eq!(snap.call_volume, Some(600));
        assert_eq!(snap.put_volume, Some(600));
        assert!((snap.put_call_volume_ratio.unwrap() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn parse_yahoo_options_chain_falls_back_when_off_hours_quotes_zero_and_handles_empty() {
        let now = Utc.with_ymd_and_hms(2026, 12, 24, 2, 0, 0).unwrap();
        let exp_ts = Utc
            .with_ymd_and_hms(2027, 1, 2, 0, 0, 0)
            .unwrap()
            .timestamp();
        let off_hours: Value = serde_json::from_value(serde_json::json!({
            "optionChain": {
                "result": [{
                    "quote": { "postMarketPrice": 50.0 },
                    "expirationDates": [exp_ts],
                    "options": [{
                        "expirationDate": exp_ts,
                        "calls": [
                            { "strike": 50.0, "impliedVolatility": 0.45, "bid": 0.0, "ask": 0.0, "volume": 0, "openInterest": 0 }
                        ],
                        "puts": []
                    }]
                }]
            }
        }))
        .unwrap();
        let (snap, _) = parse_yahoo_options_chain(&off_hours, "ASTS", now)
            .unwrap()
            .expect("expected off-hours fallback snapshot");
        assert_eq!(snap.atm_iv, Some(0.45));
        assert_eq!(snap.put_call_volume_ratio, None);

        let empty: Value = serde_json::from_str(r#"{"optionChain":{"result":[]}}"#).unwrap();
        assert!(parse_yahoo_options_chain(&empty, "ASTS", now)
            .unwrap()
            .is_none());
    }
}
