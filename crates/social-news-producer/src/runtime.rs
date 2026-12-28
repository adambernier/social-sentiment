use std::{env, sync::Arc, time::Duration};

use anyhow::{bail, Context, Result};
use chrono::{Days, Utc};
use reqwest::{Client, Response, StatusCode};
use social_sentiment_core::{
    config::Config,
    observability::{
        increment_ingested, increment_provider_request, increment_rate_limit,
        initialize_rate_limit, start_metrics_server,
    },
    polling::{PerSymbolBackoff, RateLimiter},
    producer::{
        AdapterOutcome, BoundedCursor, ConfirmedPublisher, ProviderStatus, RawPostPublisher,
        TrackedSymbolRegistry,
    },
    repository::Repository,
    runtime::shutdown_signal,
    schemas::RawPost,
    symbols::SymbolConfig,
};
use sqlx::postgres::PgPoolOptions;
use tokio::time::Instant;
use tracing::{error, info, warn};

use crate::{adapters, publish_then_commit, PendingUnit};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Bluesky,
    Stocktwits,
    Finnhub,
    Alpaca,
}

impl Provider {
    fn name(self) -> &'static str {
        match self {
            Self::Bluesky => "bluesky",
            Self::Stocktwits => "stocktwits",
            Self::Finnhub => "finnhub",
            Self::Alpaca => "alpaca",
        }
    }

    fn env_prefix(self) -> &'static str {
        match self {
            Self::Bluesky => "BLUESKY",
            Self::Stocktwits => "STOCKTWITS",
            Self::Finnhub => "FINNHUB",
            Self::Alpaca => "ALPACA",
        }
    }

    fn metrics_port(self) -> u16 {
        match self {
            Self::Bluesky => 8001,
            Self::Finnhub => 8002,
            Self::Alpaca => 8003,
            Self::Stocktwits => 8006,
        }
    }

    fn rate_per_minute(self) -> f64 {
        let default = match self {
            Self::Bluesky => 30,
            Self::Stocktwits => 60,
            Self::Finnhub => 55,
            Self::Alpaca => 150,
        };
        env_u64(&format!("{}_RATE_PER_MIN", self.env_prefix()), default) as f64
    }
}

struct State {
    cursor: BoundedCursor<String, String>,
    limiter: Arc<RateLimiter>,
    backoff: PerSymbolBackoff,
}

pub async fn run(provider: Provider) -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    validate_credentials(provider)?;
    let config = Config::from_env();
    initialize_rate_limit(provider.name());
    if provider == Provider::Finnhub && env::var("FINNHUB_API_KEY").unwrap_or_default().is_empty() {
        let _metrics = start_metrics_server(provider.metrics_port(), provider.name());
        error!("FINNHUB_API_KEY is not set; producer is idling without provider requests");
        shutdown_signal().await;
        return Ok(());
    }
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_lazy(&config.database_dsn)?;
    let earnings_repo = Repository::new(pool.clone());
    let sec_repo = Repository::new(pool.clone());
    let registry = TrackedSymbolRegistry::new(Repository::new(pool));
    if let Err(error) = registry.refresh().await {
        warn!(%error, "initial symbol refresh failed; retry loop will recover");
    }
    let refresh_task = registry.spawn_refresh_loop(Duration::from_secs(60));
    let _metrics = start_metrics_server(provider.metrics_port(), provider.name());
    let poll_interval = Duration::from_secs(env_u64(
        &format!("{}_POLL_INTERVAL", provider.env_prefix()),
        900,
    ));
    let maximum_backoff = Duration::from_secs(env_u64(
        &format!("{}_MAX_BACKOFF", provider.env_prefix()),
        3_600,
    ));
    let mut state = State {
        cursor: BoundedCursor::new(2_000),
        limiter: Arc::new(RateLimiter::new(
            provider.rate_per_minute(),
            Duration::from_secs(60),
        )),
        backoff: PerSymbolBackoff::new(poll_interval, maximum_backoff),
    };
    let client = build_client()?;
    let (extra_tx, mut extra_rx) = tokio::sync::mpsc::channel::<Vec<RawPost>>(256);
    let earnings_task = if provider == Provider::Finnhub {
        Some(spawn_finnhub_earnings_sync(
            client.clone(),
            earnings_repo,
            Arc::clone(&state.limiter),
        ))
    } else {
        None
    };
    let sec_edgar_task = if provider == Provider::Finnhub && sec_edgar_enabled() {
        Some(spawn_sec_edgar_sync(sec_repo, extra_tx.clone()))
    } else {
        None
    };
    let press_wire_task = if provider == Provider::Finnhub && press_wire_enabled() {
        Some(spawn_press_wire_sync(registry.clone(), extra_tx.clone()))
    } else {
        None
    };
    drop(extra_tx);

    info!(provider = provider.name(), "native producer started");
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    loop {
        let publisher = match ConfirmedPublisher::connect(
            &config.rabbit_url(),
            &config.queue_raw_posts,
        )
        .await
        {
            Ok(publisher) => publisher,
            Err(error) => {
                warn!(%error, "RabbitMQ connection failed; retrying");
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_secs(10)) => continue,
                    () = &mut shutdown => break,
                }
            }
        };
        let result = tokio::select! {
            result = run_session(provider, &client, &registry, &publisher, &mut state, &mut extra_rx, poll_interval, maximum_backoff) => Some(result),
            () = &mut shutdown => None,
        };
        match result {
            None => break,
            Some(Ok(())) => bail!("producer session stopped unexpectedly"),
            Some(Err(error)) => {
                error!(%error, "producer session failed; reconnecting");
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_secs(10)) => {},
                    () = &mut shutdown => break,
                }
            }
        }
    }
    refresh_task.abort();
    if let Some(task) = earnings_task {
        task.abort();
    }
    if let Some(task) = sec_edgar_task {
        task.abort();
    }
    if let Some(task) = press_wire_task {
        task.abort();
    }
    info!(provider = provider.name(), "producer stopped");
    Ok(())
}

/// Periodically sync historical (120d lookback) + upcoming (90d lookahead) earnings calendar
/// entries from Finnhub `/api/v1/calendar/earnings` into `symbol_earnings_calendar`.
fn spawn_finnhub_earnings_sync(
    client: Client,
    repo: Repository,
    limiter: Arc<RateLimiter>,
) -> tokio::task::JoinHandle<()> {
    let interval = Duration::from_secs(env_u64("FINNHUB_EARNINGS_POLL_INTERVAL", 21_600));
    tokio::spawn(async move {
        loop {
            sync_finnhub_earnings_once(&client, &repo, &limiter).await;
            tokio::time::sleep(interval).await;
        }
    })
}

async fn sync_finnhub_earnings_once(
    client: &Client,
    repo: &Repository,
    limiter: &Arc<RateLimiter>,
) {
    let token = env::var("FINNHUB_API_KEY").unwrap_or_default();
    if token.is_empty() {
        return;
    }
    let symbols = match repo.active_symbols().await {
        Ok(rows) => rows,
        Err(error) => {
            warn!(%error, "earnings sync failed to load active_symbols");
            return;
        }
    };

    let today = Utc::now().date_naive();
    let from = (today - chrono::Duration::days(120))
        .format("%Y-%m-%d")
        .to_string();
    let to = (today + chrono::Duration::days(90))
        .format("%Y-%m-%d")
        .to_string();

    let mut total_upserted = 0usize;
    for row in symbols {
        if row.symbol.starts_with('^') || row.symbol.ends_with("=F") {
            continue;
        }
        limiter.acquire().await;
        let url = format!(
            "https://finnhub.io/api/v1/calendar/earnings?from={from}&to={to}&symbol={}&token={token}",
            row.symbol
        );
        match client.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                Ok(body) => {
                    match adapters::finnhub::parse_earnings_calendar(&body, Some(&row.symbol)) {
                        Ok(events) => match repo.upsert_earnings_events(&events).await {
                            Ok(n) => total_upserted += n,
                            Err(error) => warn!(
                                symbol = %row.symbol,
                                %error,
                                "failed to upsert earnings calendar events"
                            ),
                        },
                        Err(error) => warn!(
                            symbol = %row.symbol,
                            %error,
                            "failed to parse Finnhub earnings calendar payload"
                        ),
                    }
                }
                Err(error) => warn!(symbol = %row.symbol, %error, "failed reading earnings body"),
            },
            Ok(resp) => {
                warn!(
                    symbol = %row.symbol,
                    status = %resp.status(),
                    "Finnhub earnings calendar request returned non-success"
                );
            }
            Err(error) => {
                warn!(symbol = %row.symbol, %error, "Finnhub earnings calendar request failed");
            }
        }
    }
    info!(
        events_upserted = total_upserted,
        from = %from,
        to = %to,
        "completed Finnhub earnings calendar sync"
    );
}

fn sec_edgar_enabled() -> bool {
    !matches!(
        env::var("SEC_EDGAR_ENABLED")
            .unwrap_or_else(|_| "true".to_owned())
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "0" | "false" | "no" | "off"
    )
}

fn sec_edgar_user_agent() -> String {
    let custom = env::var("SEC_EDGAR_USER_AGENT").unwrap_or_default();
    if !custom.trim().is_empty() {
        return custom.trim().to_owned();
    }
    let email = env::var("ACME_EMAIL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "admin@social-sentiment.local".to_owned());
    format!("SocialSentiment/1.0 ({email})")
}

fn sec_edgar_news_enabled() -> bool {
    !matches!(
        env::var("SEC_EDGAR_NEWS_ENABLED")
            .unwrap_or_else(|_| "true".to_owned())
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "0" | "false" | "no" | "off"
    )
}

fn press_wire_enabled() -> bool {
    !matches!(
        env::var("PRESS_WIRE_ENABLED")
            .unwrap_or_else(|_| "true".to_owned())
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "0" | "false" | "no" | "off"
    )
}

fn press_wire_rss_urls() -> Vec<String> {
    let custom = env::var("PRESS_WIRE_RSS_URLS").unwrap_or_default();
    let urls: Vec<String> = custom
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if urls.is_empty() {
        adapters::press_wire::default_general_rss_urls()
    } else {
        urls
    }
}

fn spawn_press_wire_sync(
    registry: TrackedSymbolRegistry,
    extra_tx: tokio::sync::mpsc::Sender<Vec<RawPost>>,
) -> tokio::task::JoinHandle<()> {
    let interval = Duration::from_secs(env_u64("PRESS_WIRE_POLL_INTERVAL", 900));
    let general_urls = press_wire_rss_urls();
    tokio::spawn(async move {
        let client = match Client::builder()
            .user_agent("Mozilla/5.0 (compatible; SocialSentiment/1.0)")
            .timeout(Duration::from_secs(20))
            .build()
        {
            Ok(c) => c,
            Err(error) => {
                warn!(%error, "failed to build press wire HTTP client");
                return;
            }
        };
        let limiter = Arc::new(RateLimiter::new(60.0, Duration::from_secs(60)));
        let mut cursor: BoundedCursor<String, String> = BoundedCursor::new(4_000);
        info!(
            general_feeds = general_urls.len(),
            poll_interval_seconds = interval.as_secs(),
            "press wire RSS background sync started"
        );
        loop {
            let symbols = registry.snapshot().await;
            let mut batch: Vec<RawPost> = Vec::new();
            let mut pending_cursor_ids: Vec<String> = Vec::new();
            let now = Utc::now();

            for url in &general_urls {
                limiter.acquire().await;
                match client.get(url).send().await {
                    Ok(resp) if resp.status().is_success() => {
                        if let Ok(xml) = resp.text().await {
                            let parsed = adapters::press_wire::parse_rss_feed(
                                &xml,
                                url,
                                &symbols,
                                None,
                                |id| cursor.contains_key(&id.to_owned()),
                                now,
                            );
                            for post in parsed {
                                pending_cursor_ids.push(post.id.clone());
                                batch.push(post);
                            }
                        }
                    }
                    Ok(resp) => {
                        tracing::debug!(url, status = %resp.status(), "press wire RSS feed returned non-success");
                    }
                    Err(error) => {
                        tracing::debug!(url, %error, "press wire RSS feed request failed");
                    }
                }
            }

            for sym in &symbols {
                if sym.symbol.starts_with('^') || sym.symbol.ends_with("=F") {
                    continue;
                }
                let url = adapters::press_wire::yahoo_symbol_rss_url(&sym.symbol);
                limiter.acquire().await;
                match client.get(&url).send().await {
                    Ok(resp) if resp.status().is_success() => {
                        if let Ok(xml) = resp.text().await {
                            let parsed = adapters::press_wire::parse_rss_feed(
                                &xml,
                                &url,
                                &symbols,
                                Some(sym),
                                |id| cursor.contains_key(&id.to_owned()),
                                now,
                            );
                            for post in parsed {
                                pending_cursor_ids.push(post.id.clone());
                                batch.push(post);
                            }
                        }
                    }
                    Ok(resp) => {
                        tracing::debug!(symbol = %sym.symbol, status = %resp.status(), "symbol RSS feed returned non-success");
                    }
                    Err(error) => {
                        tracing::debug!(symbol = %sym.symbol, %error, "symbol RSS feed request failed");
                    }
                }
            }

            if !batch.is_empty() {
                let count = batch.len();
                if let Err(error) = extra_tx.send(batch).await {
                    warn!(%error, "press wire channel closed; stopping RSS task");
                    return;
                }
                for id in pending_cursor_ids {
                    cursor.commit(id.clone(), id);
                }
                info!(published = count, "queued press wire RSS news items");
            }
            tokio::time::sleep(interval).await;
        }
    })
}

/// Periodically sync SEC EDGAR filings (Form 4, 8-K, 6-K, 424B5, S-3) into `sec_filings`,
/// automatically backfilling `SEC_EDGAR_LOOKBACK_DAYS` (default 180d) on startup while
/// staying well below SEC's 10 req/sec fair-access ceiling.
fn spawn_sec_edgar_sync(
    repo: Repository,
    extra_tx: tokio::sync::mpsc::Sender<Vec<RawPost>>,
) -> tokio::task::JoinHandle<()> {
    let interval = Duration::from_secs(env_u64("SEC_EDGAR_POLL_INTERVAL", 1_800));
    let lookback_days = env_u64("SEC_EDGAR_LOOKBACK_DAYS", 180) as i64;
    let news_lookback_days = env_u64("SEC_EDGAR_NEWS_LOOKBACK_DAYS", 7) as i64;
    let news_enabled = sec_edgar_news_enabled();
    let max_form4_xml = env_u64("SEC_EDGAR_MAX_FORM4_XML_PER_SYMBOL", 60) as usize;
    let user_agent = sec_edgar_user_agent();
    tokio::spawn(async move {
        let client = match Client::builder()
            .user_agent(user_agent.clone())
            .timeout(Duration::from_secs(30))
            .build()
        {
            Ok(c) => c,
            Err(error) => {
                warn!(%error, "failed to build SEC EDGAR HTTP client");
                return;
            }
        };
        // Conservative 4 req/sec (240/min), well below SEC EDGAR's 10 req/sec fair-access limit.
        let limiter = Arc::new(RateLimiter::new(240.0, Duration::from_secs(60)));
        info!(
            user_agent = %user_agent,
            lookback_days,
            news_enabled,
            news_lookback_days,
            poll_interval_seconds = interval.as_secs(),
            "SEC EDGAR background sync started"
        );
        loop {
            sync_sec_edgar_once(
                &client,
                &repo,
                &limiter,
                lookback_days,
                max_form4_xml,
                news_enabled,
                news_lookback_days,
                &extra_tx,
            )
            .await;
            tokio::time::sleep(interval).await;
        }
    })
}

#[allow(clippy::too_many_arguments)]
async fn sync_sec_edgar_once(
    client: &Client,
    repo: &Repository,
    limiter: &Arc<RateLimiter>,
    lookback_days: i64,
    max_form4_xml_per_symbol: usize,
    news_enabled: bool,
    news_lookback_days: i64,
    extra_tx: &tokio::sync::mpsc::Sender<Vec<RawPost>>,
) {
    let symbols = match repo.active_symbols().await {
        Ok(rows) => rows,
        Err(error) => {
            warn!(%error, "SEC EDGAR sync failed to load active_symbols");
            return;
        }
    };

    limiter.acquire().await;
    let cik_map = match client
        .get(adapters::sec_edgar::SEC_COMPANY_TICKERS_URL)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => match resp.bytes().await {
            Ok(bytes) => match adapters::sec_edgar::parse_company_tickers(&bytes) {
                Ok(map) => map,
                Err(error) => {
                    warn!(%error, "failed to parse SEC company_tickers.json");
                    return;
                }
            },
            Err(error) => {
                warn!(%error, "failed reading SEC company_tickers.json body");
                return;
            }
        },
        Ok(resp) => {
            warn!(
                status = %resp.status(),
                "SEC company_tickers.json returned non-success"
            );
            return;
        }
        Err(error) => {
            warn!(%error, "SEC company_tickers.json request failed");
            return;
        }
    };

    let cutoff = Utc::now() - chrono::Duration::days(lookback_days);
    let mut total_upserted = 0usize;
    let mut total_form4_xml = 0usize;
    let mut symbols_matched = 0usize;

    for row in symbols {
        if row.symbol.starts_with('^') || row.symbol.ends_with("=F") {
            continue;
        }
        let sym_upper = row.symbol.trim().to_ascii_uppercase();
        let Some(cik10) = cik_map.get(&sym_upper) else {
            // Expected for ETFs (SMH, QQQI, SPCX) which do not file Form 4 / 8-K.
            continue;
        };
        symbols_matched += 1;

        let existing = match repo.existing_sec_accessions(&sym_upper).await {
            Ok(set) => set,
            Err(error) => {
                warn!(symbol = %sym_upper, %error, "failed loading existing SEC accessions");
                std::collections::HashSet::new()
            }
        };

        limiter.acquire().await;
        let sub_url = adapters::sec_edgar::submissions_url(cik10);
        let mut filings = match client.get(&sub_url).send().await {
            Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                Ok(bytes) => {
                    match adapters::sec_edgar::parse_submissions(&bytes, &sym_upper, cik10, cutoff)
                    {
                        Ok(list) => list,
                        Err(error) => {
                            warn!(symbol = %sym_upper, %error, "failed parsing SEC submissions JSON");
                            continue;
                        }
                    }
                }
                Err(error) => {
                    warn!(symbol = %sym_upper, %error, "failed reading SEC submissions body");
                    continue;
                }
            },
            Ok(resp) => {
                warn!(
                    symbol = %sym_upper,
                    status = %resp.status(),
                    "SEC submissions endpoint returned non-success"
                );
                continue;
            }
            Err(error) => {
                warn!(symbol = %sym_upper, %error, "SEC submissions request failed");
                continue;
            }
        };

        // Keep only filings not yet persisted in `sec_filings` so periodic syncs never
        // re-download immutable Form 4 XML documents.
        filings.retain(|f| !existing.contains(&f.accession_number));
        if filings.is_empty() {
            continue;
        }

        let mut form4_fetched = 0usize;
        let news_cutoff = Utc::now() - chrono::Duration::days(news_lookback_days);
        let mut news_posts: Vec<RawPost> = Vec::new();
        for filing in &mut filings {
            if news_enabled
                && filing.accepted_at >= news_cutoff
                && adapters::sec_edgar::is_material_8k_for_news(filing)
            {
                let mut doc_name = filing.primary_doc.clone();
                limiter.acquire().await;
                let idx_url =
                    adapters::sec_edgar::filing_index_json_url(cik10, &filing.accession_number);
                if let Ok(resp) = client.get(&idx_url).send().await {
                    if resp.status().is_success() {
                        if let Ok(bytes) = resp.bytes().await {
                            if let Some(ex99) = adapters::sec_edgar::select_exhibit_99_1_doc(&bytes)
                            {
                                doc_name = Some(ex99);
                            }
                        }
                    }
                }
                if let Some(ref target_doc) = doc_name {
                    let doc_url = adapters::sec_edgar::archive_document_url(
                        cik10,
                        &filing.accession_number,
                        target_doc,
                    );
                    limiter.acquire().await;
                    if let Ok(resp) = client.get(&doc_url).send().await {
                        if resp.status().is_success() {
                            if let Ok(body) = resp.bytes().await {
                                let slice = &body[..body.len().min(131_072)];
                                let text = String::from_utf8_lossy(slice);
                                if let Some((headline, summary)) =
                                    adapters::sec_edgar::extract_sec_exhibit_summary(
                                        &text,
                                        &filing.symbol,
                                        &filing.form_type,
                                        &filing.items,
                                    )
                                {
                                    news_posts.push(adapters::sec_edgar::build_sec_8k_raw_post(
                                        filing,
                                        &doc_url,
                                        headline,
                                        summary,
                                        Utc::now(),
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            if !adapters::sec_edgar::is_form4(&filing.form_type)
                || form4_fetched >= max_form4_xml_per_symbol
            {
                continue;
            }
            let Some(ref primary_doc) = filing.primary_doc else {
                continue;
            };
            let raw_doc = adapters::sec_edgar::raw_xml_document_path(primary_doc);
            if !raw_doc.to_ascii_lowercase().ends_with(".xml") {
                continue;
            }
            let xml_url = adapters::sec_edgar::archive_document_url(
                cik10,
                &filing.accession_number,
                &raw_doc,
            );
            limiter.acquire().await;
            match client.get(&xml_url).send().await {
                Ok(resp) if resp.status().is_success() => match resp.text().await {
                    Ok(xml) => {
                        let details = adapters::sec_edgar::parse_form4_xml(&xml);
                        adapters::sec_edgar::apply_form4_details(filing, details);
                        form4_fetched += 1;
                        total_form4_xml += 1;
                    }
                    Err(error) => {
                        warn!(
                            symbol = %sym_upper,
                            accession = %filing.accession_number,
                            %error,
                            "failed reading Form 4 XML body"
                        );
                    }
                },
                Ok(resp) => {
                    warn!(
                        symbol = %sym_upper,
                        accession = %filing.accession_number,
                        status = %resp.status(),
                        "Form 4 XML fetch returned non-success"
                    );
                }
                Err(error) => {
                    warn!(
                        symbol = %sym_upper,
                        accession = %filing.accession_number,
                        %error,
                        "Form 4 XML fetch failed"
                    );
                }
            }
        }

        if !news_posts.is_empty() {
            if let Err(error) = extra_tx.send(news_posts).await {
                warn!(
                    symbol = %sym_upper,
                    %error,
                    "failed to enqueue SEC 8-K news posts; skipping accession upsert so next cycle retries"
                );
                continue;
            }
        }
        match repo.upsert_sec_filings(&filings).await {
            Ok(n) => total_upserted += n,
            Err(error) => warn!(
                symbol = %sym_upper,
                %error,
                "failed to upsert SEC filings"
            ),
        }
    }

    info!(
        symbols_matched,
        filings_upserted = total_upserted,
        form4_xml_parsed = total_form4_xml,
        lookback_days,
        "completed SEC EDGAR sync"
    );
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    provider: Provider,
    client: &Client,
    registry: &TrackedSymbolRegistry,
    publisher: &dyn RawPostPublisher,
    state: &mut State,
    extra_rx: &mut tokio::sync::mpsc::Receiver<Vec<RawPost>>,
    poll_interval: Duration,
    maximum_backoff: Duration,
) -> Result<()> {
    let mut cycle_backoff = poll_interval;
    loop {
        let symbols = registry.snapshot().await;
        let outcomes = poll(provider, client, &symbols, state).await?;
        let mut worst = ProviderStatus::NoData;
        let mut retry_after = None;
        for outcome in outcomes {
            record_outcome(provider, outcome.status);
            let cycle_status = if matches!(
                provider,
                Provider::Stocktwits | Provider::Finnhub | Provider::Alpaca
            ) && outcome.status == ProviderStatus::RateLimited
            {
                ProviderStatus::Success
            } else {
                outcome.status
            };
            worst = merge_status(worst, cycle_status);
            retry_after = retry_after.or(outcome.retry_after);
            if let Some(detail) = &outcome.detail {
                warn!(provider = provider.name(), %detail, "provider response rejected");
            }
            for mut unit in outcome.items {
                for post in &mut unit.posts {
                    let tracked_matches = symbols
                        .iter()
                        .filter(|s| s.matcher().matches(&post.text))
                        .count();
                    post.matched_symbol_count = tracked_matches
                        .max(usize::from(post.matched_symbol_count))
                        .clamp(1, 255) as u8;
                }
                let labels = unit
                    .posts
                    .iter()
                    .map(|post| (post.platform.clone(), post.symbol.clone()))
                    .collect::<Vec<_>>();
                publish_then_commit(publisher, &mut state.cursor, unit).await?;
                for (platform, symbol) in labels {
                    increment_ingested(&platform, &symbol, 1);
                }
            }
        }
        while let Ok(extra_batch) = extra_rx.try_recv() {
            publish_extra_batch(publisher, &symbols, extra_batch).await?;
        }
        let delay = match worst {
            ProviderStatus::RateLimited | ProviderStatus::Blocked => {
                cycle_backoff = (cycle_backoff * 2).min(maximum_backoff);
                retry_after.unwrap_or(cycle_backoff).min(maximum_backoff)
            }
            _ => {
                cycle_backoff = poll_interval;
                poll_interval
            }
        };
        info!(
            provider = provider.name(),
            delay_seconds = delay.as_secs(),
            "poll complete"
        );
        let sleep = tokio::time::sleep(delay);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                () = &mut sleep => break,
                maybe_batch = extra_rx.recv() => {
                    match maybe_batch {
                        Some(batch) => {
                            let syms = registry.snapshot().await;
                            publish_extra_batch(publisher, &syms, batch).await?;
                        }
                        None => {
                            (&mut sleep).await;
                            break;
                        }
                    }
                }
            }
        }
    }
}

async fn publish_extra_batch(
    publisher: &dyn RawPostPublisher,
    symbols: &[SymbolConfig],
    mut batch: Vec<RawPost>,
) -> Result<()> {
    for post in &mut batch {
        let tracked_matches = symbols
            .iter()
            .filter(|s| s.matcher().matches(&post.text))
            .count();
        post.matched_symbol_count = tracked_matches
            .max(usize::from(post.matched_symbol_count))
            .clamp(1, 255) as u8;
        publisher.publish(post).await?;
        increment_ingested(&post.platform, &post.symbol, 1);
    }
    Ok(())
}

async fn poll(
    provider: Provider,
    client: &Client,
    symbols: &[SymbolConfig],
    state: &mut State,
) -> Result<Vec<AdapterOutcome<PendingUnit>>> {
    let mut outcomes = Vec::new();
    match provider {
        Provider::Bluesky => {
            // Overridable for replay-based shadow captures; default is the
            // production public API.
            let base =
                env::var("BLUESKY_API_BASE").unwrap_or_else(|_| "https://api.bsky.app".to_owned());
            let url = format!(
                "{}/xrpc/app.bsky.feed.searchPosts",
                base.trim_end_matches('/')
            );
            for symbol in symbols {
                for term in symbol.search_terms() {
                    state.limiter.acquire().await;
                    let mut request = client.get(url.as_str()).query(&[
                        ("q", term.as_str()),
                        ("limit", "25"),
                        ("sort", "latest"),
                    ]);
                    if let Some(since) = state.cursor.get(&term) {
                        request = request.query(&[("since", since)]);
                    }
                    let response = match request.send().await {
                        Ok(resp) => resp,
                        Err(error) => {
                            warn!(provider = "bluesky", term = %term, %error, "poll request failed; continuing");
                            outcomes.push(AdapterOutcome::failure(
                                ProviderStatus::TransientError,
                                None,
                            ));
                            continue;
                        }
                    };
                    match parse_response(response, |bytes| {
                        adapters::bluesky::parse(
                            bytes,
                            symbol,
                            &term,
                            state.cursor.get(&term).map(String::as_str),
                            Utc::now(),
                        )
                    })
                    .await
                    {
                        Ok(outcome) => outcomes.push(outcome),
                        Err(error) => {
                            warn!(provider = "bluesky", term = %term, %error, "failed reading response; continuing");
                            outcomes.push(AdapterOutcome::failure(
                                ProviderStatus::TransientError,
                                None,
                            ));
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        }
        Provider::Stocktwits => {
            // Overridable for replay-based shadow captures; default is the
            // production public API.
            let base = env::var("STOCKTWITS_API_BASE")
                .unwrap_or_else(|_| "https://api.stocktwits.com".to_owned());
            for symbol in due_symbols(symbols, &state.backoff) {
                state.limiter.acquire().await;
                let url = format!(
                    "{}/api/2/streams/symbol/{}.json",
                    base.trim_end_matches('/'),
                    symbol.symbol
                );
                let mut request = client.get(url.as_str());
                if let Some(since) = state
                    .cursor
                    .get(&symbol.symbol)
                    .filter(|value| value.as_str() != "0")
                {
                    request = request.query(&[("since", since)]);
                }
                let response = match request.send().await {
                    Ok(resp) => resp,
                    Err(error) => {
                        warn!(provider = "stocktwits", symbol = %symbol.symbol, %error, "poll request failed; continuing");
                        outcomes.push(AdapterOutcome::failure(
                            ProviderStatus::TransientError,
                            None,
                        ));
                        state.backoff.record_with_retry_after(
                            &symbol.symbol,
                            false,
                            None,
                            Instant::now(),
                        );
                        continue;
                    }
                };
                let outcome = match parse_response(response, |bytes| {
                    adapters::stocktwits::parse(bytes, &symbol.symbol, Utc::now())
                })
                .await
                {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        warn!(provider = "stocktwits", symbol = %symbol.symbol, %error, "failed reading response; continuing");
                        AdapterOutcome::failure(ProviderStatus::TransientError, None)
                    }
                };
                state.backoff.record_with_retry_after(
                    &symbol.symbol,
                    outcome.status == ProviderStatus::RateLimited,
                    outcome.retry_after,
                    Instant::now(),
                );
                outcomes.push(outcome);
            }
        }
        Provider::Finnhub => {
            let today = Utc::now().date_naive();
            let from = today
                .checked_sub_days(Days::new(env_u64("FINNHUB_LOOKBACK_DAYS", 3)))
                .unwrap_or(today);
            let token = env::var("FINNHUB_API_KEY").unwrap_or_default();
            for symbol in due_symbols(symbols, &state.backoff) {
                state.limiter.acquire().await;
                let response = match client
                    .get("https://finnhub.io/api/v1/company-news")
                    .query(&[
                        ("symbol", symbol.symbol.as_str()),
                        ("from", &from.to_string()),
                        ("to", &today.to_string()),
                        ("token", token.as_str()),
                    ])
                    .send()
                    .await
                {
                    Ok(resp) => resp,
                    Err(error) => {
                        warn!(provider = "finnhub", symbol = %symbol.symbol, %error, "poll request failed; continuing");
                        outcomes.push(AdapterOutcome::failure(
                            ProviderStatus::TransientError,
                            None,
                        ));
                        state.backoff.record_with_retry_after(
                            &symbol.symbol,
                            false,
                            None,
                            Instant::now(),
                        );
                        continue;
                    }
                };
                let outcome = match parse_response(response, |bytes| {
                    adapters::finnhub::parse(
                        bytes,
                        &symbol,
                        |key| state.cursor.contains_key(&key.to_owned()),
                        Utc::now(),
                    )
                })
                .await
                {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        warn!(provider = "finnhub", symbol = %symbol.symbol, %error, "failed reading response; continuing");
                        AdapterOutcome::failure(ProviderStatus::TransientError, None)
                    }
                };
                state.backoff.record_with_retry_after(
                    &symbol.symbol,
                    outcome.status == ProviderStatus::RateLimited,
                    outcome.retry_after,
                    Instant::now(),
                );
                outcomes.push(outcome);
            }
        }
        Provider::Alpaca => {
            let key = env::var("ALPACA_API_KEY").unwrap_or_default();
            let secret = env::var("ALPACA_API_SECRET").unwrap_or_default();
            let url = env::var("ALPACA_URL")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "https://data.alpaca.markets/v1beta1/news".into());
            for symbol in due_symbols(symbols, &state.backoff) {
                state.limiter.acquire().await;
                let response = match client
                    .get(&url)
                    .header("APCA-API-KEY-ID", &key)
                    .header("APCA-API-SECRET-KEY", &secret)
                    .query(&[("symbols", symbol.symbol.as_str()), ("limit", "50")])
                    .send()
                    .await
                {
                    Ok(resp) => resp,
                    Err(error) => {
                        warn!(provider = "alpaca", symbol = %symbol.symbol, %error, "poll request failed; continuing");
                        outcomes.push(AdapterOutcome::failure(
                            ProviderStatus::TransientError,
                            None,
                        ));
                        state.backoff.record_with_retry_after(
                            &symbol.symbol,
                            false,
                            None,
                            Instant::now(),
                        );
                        continue;
                    }
                };
                let outcome = match parse_response(response, |bytes| {
                    adapters::alpaca::parse(
                        bytes,
                        &symbol,
                        |key| state.cursor.contains_key(&key.to_owned()),
                        Utc::now(),
                    )
                })
                .await
                {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        warn!(provider = "alpaca", symbol = %symbol.symbol, %error, "failed reading response; continuing");
                        AdapterOutcome::failure(ProviderStatus::TransientError, None)
                    }
                };
                state.backoff.record_with_retry_after(
                    &symbol.symbol,
                    outcome.status == ProviderStatus::RateLimited,
                    outcome.retry_after,
                    Instant::now(),
                );
                outcomes.push(outcome);
            }
        }
    }
    Ok(outcomes)
}

fn due_symbols(symbols: &[SymbolConfig], backoff: &PerSymbolBackoff) -> Vec<SymbolConfig> {
    let now = Instant::now();
    symbols
        .iter()
        .filter(|symbol| backoff.is_due(&symbol.symbol, now))
        .cloned()
        .collect()
}

async fn parse_response<F>(response: Response, parser: F) -> Result<AdapterOutcome<PendingUnit>>
where
    F: FnOnce(&[u8]) -> AdapterOutcome<PendingUnit>,
{
    let status = response.status();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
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
    let body = response.bytes().await.context("read provider response")?;
    Ok(parser(&body))
}

fn validate_credentials(provider: Provider) -> Result<()> {
    if provider == Provider::Alpaca
        && (env::var("ALPACA_API_KEY").unwrap_or_default().is_empty()
            || env::var("ALPACA_API_SECRET").unwrap_or_default().is_empty())
    {
        bail!("ALPACA_API_KEY and ALPACA_API_SECRET must be set");
    }
    Ok(())
}

fn build_client() -> Result<Client> {
    Ok(Client::builder().timeout(Duration::from_secs(10)).build()?)
}

fn record_outcome(provider: Provider, status: ProviderStatus) {
    let status_name = match status {
        ProviderStatus::Success => "success",
        ProviderStatus::NoData => "no_data",
        ProviderStatus::RateLimited => "rate_limited",
        ProviderStatus::Blocked => "blocked",
        ProviderStatus::TransientError => "transient_error",
        ProviderStatus::PermanentError => "permanent_error",
    };
    increment_provider_request(provider.name(), status_name);
    if status == ProviderStatus::RateLimited {
        increment_rate_limit(provider.name());
    }
}

fn merge_status(left: ProviderStatus, right: ProviderStatus) -> ProviderStatus {
    fn rank(status: ProviderStatus) -> u8 {
        match status {
            ProviderStatus::NoData => 0,
            ProviderStatus::Success => 1,
            ProviderStatus::PermanentError => 2,
            ProviderStatus::TransientError => 3,
            ProviderStatus::Blocked => 4,
            ProviderStatus::RateLimited => 5,
        }
    }
    if rank(right) > rank(left) {
        right
    } else {
        left
    }
}

fn env_u64(key: &str, default: u64) -> u64 {
    env::var(key)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}
