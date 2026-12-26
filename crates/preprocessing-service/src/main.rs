use anyhow::{anyhow, Result};
use chrono::{Timelike, Utc};
use futures_util::stream::StreamExt;
use lapin::{
    options::{
        BasicAckOptions, BasicConsumeOptions, BasicQosOptions, ConfirmSelectOptions,
        QueueDeclareOptions,
    },
    types::{AMQPValue, FieldTable},
    BasicProperties, Channel, Connection, ConnectionProperties,
};
use service_preprocessing::{
    quality_gate::{DropReason, QualityGate},
    topic_model::TopicModel,
};
use social_sentiment_core::{
    cleaner::{
        classify_news_source_tier, clean_text, compute_simhash, extract_targeted_text,
        is_news_platform, is_valid, simhash_distance, SIMHASH_DUPLICATE_MAX_DISTANCE,
    },
    config::Config,
    messaging::{
        dead_letter_queue_name, publish_confirmed, truncate_error, ERROR_HEADER, ERROR_TYPE_HEADER,
        LAST_ERROR_HEADER, LAST_ERROR_TYPE_HEADER, ORIGINAL_QUEUE_HEADER,
        PROCESSING_ATTEMPT_HEADER,
    },
    observability::{
        increment_errors, increment_preprocessing_dropped, increment_processed,
        start_metrics_server,
    },
    producer::TrackedSymbolRegistry,
    repository::Repository,
    runtime::shutdown_signal,
    schemas::{CleanPost, RawPost},
};
use sqlx::postgres::PgPoolOptions;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{error, info, warn};

fn get_attempt_header(delivery: &lapin::message::Delivery) -> i32 {
    delivery
        .properties
        .headers()
        .as_ref()
        .and_then(|headers| headers.inner().get(PROCESSING_ATTEMPT_HEADER))
        .and_then(|value| match value {
            AMQPValue::ShortShortInt(value) => Some(i32::from(*value)),
            AMQPValue::ShortInt(value) => Some(i32::from(*value)),
            AMQPValue::LongInt(value) => Some(*value),
            AMQPValue::LongLongInt(value) => i32::try_from(*value).ok(),
            _ => None,
        })
        .unwrap_or(0)
}

async fn dead_letter_message(
    channel: &Channel,
    input_queue: &str,
    payload: &[u8],
    delivery: &lapin::message::Delivery,
    error_message: &str,
) -> Result<()> {
    let mut headers = delivery_headers(delivery);
    headers.insert(
        ORIGINAL_QUEUE_HEADER.into(),
        AMQPValue::LongString(input_queue.into()),
    );
    headers.insert(
        ERROR_TYPE_HEADER.into(),
        AMQPValue::LongString("ProcessingError".into()),
    );
    headers.insert(
        ERROR_HEADER.into(),
        AMQPValue::LongString(truncate_error(error_message, 500).into()),
    );
    let properties = BasicProperties::default()
        .with_delivery_mode(2)
        .with_content_type("application/json".into())
        .with_headers(headers);

    publish_confirmed(
        channel,
        &dead_letter_queue_name(input_queue),
        payload,
        properties,
    )
    .await?;
    channel
        .basic_ack(delivery.delivery_tag, BasicAckOptions::default())
        .await?;
    increment_errors(1);
    Ok(())
}

async fn retry_or_dead_letter(
    channel: &Channel,
    input_queue: &str,
    payload: &[u8],
    delivery: &lapin::message::Delivery,
    attempt: i32,
    error_message: &str,
) -> Result<()> {
    if attempt >= 1 {
        return dead_letter_message(channel, input_queue, payload, delivery, error_message).await;
    }

    let mut headers = delivery_headers(delivery);
    headers.insert(
        PROCESSING_ATTEMPT_HEADER.into(),
        AMQPValue::LongInt(attempt + 1),
    );
    headers.insert(
        LAST_ERROR_TYPE_HEADER.into(),
        AMQPValue::LongString("ProcessingError".into()),
    );
    headers.insert(
        LAST_ERROR_HEADER.into(),
        AMQPValue::LongString(truncate_error(error_message, 500).into()),
    );
    let properties = BasicProperties::default()
        .with_delivery_mode(2)
        .with_content_type("application/json".into())
        .with_headers(headers);
    publish_confirmed(channel, input_queue, payload, properties).await?;
    channel
        .basic_ack(delivery.delivery_tag, BasicAckOptions::default())
        .await?;
    increment_errors(1);
    Ok(())
}

const DEFAULT_BATCH_SIZE: usize = 1;
const MAX_BATCH_SIZE: usize = 32;
const BATCH_TIMEOUT: Duration = Duration::from_millis(500);

fn configured_batch_size() -> usize {
    std::env::var("PREPROCESSING_BATCH_SIZE")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&size| size > 0)
        .unwrap_or(DEFAULT_BATCH_SIZE)
        .clamp(1, MAX_BATCH_SIZE)
}

fn delivery_headers(delivery: &lapin::message::Delivery) -> FieldTable {
    delivery
        .properties
        .headers()
        .as_ref()
        .cloned()
        .unwrap_or_default()
}

struct PendingPost {
    raw: RawPost,
    cleaned: String,
    simhash: Option<i64>,
    source_tier: Option<i16>,
    scoring_text: Option<String>,
    delivery: lapin::message::Delivery,
    payload: Vec<u8>,
}

async fn process_batch(
    batch: Vec<PendingPost>,
    topic_model: Arc<TopicModel>,
    quality_gate: Arc<Mutex<QualityGate>>,
    channel: &Channel,
    input_queue: &str,
    output_queue: &str,
) -> Result<()> {
    let cleaned_texts: Vec<String> = batch.iter().map(|item| item.cleaned.clone()).collect();
    let inference_model = Arc::clone(&topic_model);
    let predictions =
        match tokio::task::spawn_blocking(move || inference_model.predict_batch(&cleaned_texts))
            .await
        {
            Ok(Ok(results)) if results.len() == batch.len() => results,
            Ok(Ok(results)) => {
                let error_message = format!(
                    "topic model returned {} results for {} posts",
                    results.len(),
                    batch.len()
                );
                for item in batch {
                    retry_or_dead_letter(
                        channel,
                        input_queue,
                        &item.payload,
                        &item.delivery,
                        get_attempt_header(&item.delivery),
                        &error_message,
                    )
                    .await?;
                }
                return Ok(());
            }
            Ok(Err(err)) => {
                let error_message = err.to_string();
                for item in batch {
                    retry_or_dead_letter(
                        channel,
                        input_queue,
                        &item.payload,
                        &item.delivery,
                        get_attempt_header(&item.delivery),
                        &error_message,
                    )
                    .await?;
                }
                return Ok(());
            }
            Err(err) => {
                let error_message = err.to_string();
                for item in batch {
                    retry_or_dead_letter(
                        channel,
                        input_queue,
                        &item.payload,
                        &item.delivery,
                        get_attempt_header(&item.delivery),
                        &error_message,
                    )
                    .await?;
                }
                return Ok(());
            }
        };

    for (item, (topic_id, topic_label)) in batch.into_iter().zip(predictions) {
        let now = Utc::now();
        let symbol = item.raw.symbol.clone();
        let timestamp = item.raw.timestamp;
        let url_hash = item.raw.canonical_url_hash.clone();
        let author_hash = item.raw.author_hash.clone();
        let simhash = item.simhash;
        let clean_post = CleanPost {
            id: item.raw.id.clone(),
            symbol: symbol.clone(),
            platform: item.raw.platform,
            text: item.cleaned,
            timestamp,
            topic_id: Some(topic_id),
            topic_label: Some(topic_label),
            engagement: item.raw.engagement,
            ingested_at: item.raw.ingested_at,
            engagement_observed_at: item.raw.engagement_observed_at,
            source_schema_version: item.raw.source_schema_version,
            pipeline_git_commit: item.raw.pipeline_git_commit,
            cleaned_at: now,
            topic_scored_at: now,
            topic_model_version: topic_model.version.clone(),
            topic_model_hash: topic_model.model_hash.clone(),
            author_hash: author_hash.clone(),
            source_publisher: item.raw.source_publisher,
            source_tier: item.source_tier,
            canonical_url_hash: url_hash.clone(),
            content_simhash: simhash,
            native_sentiment: item.raw.native_sentiment,
            headline: item.raw.headline.map(|h| clean_text(&h)),
            scoring_text: item.scoring_text,
            matched_symbol_count: item.raw.matched_symbol_count,
        };
        let clean_payload = serde_json::to_vec(&clean_post)?;
        let properties = BasicProperties::default()
            .with_delivery_mode(2)
            .with_content_type("application/json".into());

        if let Err(err) = publish_confirmed(channel, output_queue, &clean_payload, properties).await
        {
            retry_or_dead_letter(
                channel,
                input_queue,
                &item.payload,
                &item.delivery,
                get_attempt_header(&item.delivery),
                &err.to_string(),
            )
            .await?;
            continue;
        }
        channel
            .basic_ack(item.delivery.delivery_tag, BasicAckOptions::default())
            .await?;
        // Record in QualityGate only after confirmed publish so retries are never self-dropped.
        quality_gate.lock().expect("quality gate lock").record(
            &symbol,
            timestamp,
            url_hash.as_deref(),
            simhash,
            author_hash.as_deref(),
        );
        increment_processed(1);
        info!(post_id = %item.raw.id, symbol = %symbol, "preprocessed post");
    }

    Ok(())
}

fn hour_bucket(timestamp: chrono::DateTime<Utc>) -> i64 {
    timestamp
        .with_minute(0)
        .and_then(|v| v.with_second(0))
        .and_then(|v| v.with_nanosecond(0))
        .unwrap_or(timestamp)
        .timestamp()
}

fn check_in_batch_duplicate(
    batch: &[PendingPost],
    raw: &RawPost,
    simhash: Option<i64>,
    dedup_enabled: bool,
    max_author_per_hour: usize,
) -> Result<(), DropReason> {
    if max_author_per_hour > 0 {
        if let Some(author) = raw.author_hash.as_deref() {
            let bucket = hour_bucket(raw.timestamp);
            let in_batch_count = batch
                .iter()
                .filter(|item| {
                    item.raw.symbol == raw.symbol
                        && item.raw.author_hash.as_deref() == Some(author)
                        && hour_bucket(item.raw.timestamp) == bucket
                })
                .count();
            if in_batch_count >= max_author_per_hour {
                return Err(DropReason::AuthorRateCap);
            }
        }
    }
    if dedup_enabled && (raw.canonical_url_hash.is_some() || simhash.is_some()) {
        for item in batch {
            if item.raw.symbol != raw.symbol {
                continue;
            }
            if (raw.timestamp - item.raw.timestamp).num_seconds().abs() > 24 * 3600 {
                continue;
            }
            if let (Some(u1), Some(u2)) = (
                raw.canonical_url_hash.as_deref(),
                item.raw.canonical_url_hash.as_deref(),
            ) {
                if u1 == u2 {
                    return Err(DropReason::NearDuplicateUrl);
                }
            }
            if let (Some(h1), Some(h2)) = (simhash, item.simhash) {
                if simhash_distance(h1, h2) <= SIMHASH_DUPLICATE_MAX_DISTANCE {
                    return Err(DropReason::NearDuplicateContent);
                }
            }
        }
    }
    Ok(())
}

async fn run_consumer_session(
    config: &Config,
    topic_model: Arc<TopicModel>,
    quality_gate: Arc<Mutex<QualityGate>>,
    symbol_registry: Option<TrackedSymbolRegistry>,
) -> Result<()> {
    let batch_size = configured_batch_size();
    info!(
        host = %config.rabbit_host,
        port = config.rabbit_port,
        batch_size,
        "connecting to RabbitMQ"
    );
    let connection =
        Connection::connect(&config.rabbit_url(), ConnectionProperties::default()).await?;
    let channel = connection.create_channel().await?;
    channel
        .confirm_select(ConfirmSelectOptions::default())
        .await?;
    channel
        .basic_qos((batch_size * 2).max(4) as u16, BasicQosOptions::default())
        .await?;

    let input_queue = &config.queue_raw_posts;
    let output_queue = &config.queue_clean_posts;
    let dead_letter_queue = dead_letter_queue_name(input_queue);
    for queue_name in [
        input_queue.as_str(),
        output_queue.as_str(),
        dead_letter_queue.as_str(),
    ] {
        channel
            .queue_declare(
                queue_name,
                QueueDeclareOptions {
                    durable: true,
                    ..Default::default()
                },
                FieldTable::default(),
            )
            .await?;
    }

    let mut consumer = channel
        .basic_consume(
            input_queue,
            "preprocessing-consumer",
            BasicConsumeOptions::default(),
            FieldTable::default(),
        )
        .await?;
    info!(queue = %input_queue, "ready to consume raw posts");

    let mut batch: Vec<PendingPost> = Vec::with_capacity(batch_size);

    loop {
        let timeout = tokio::time::sleep(BATCH_TIMEOUT);
        tokio::pin!(timeout);
        tokio::select! {
            delivery_result = consumer.next() => {
                let delivery = delivery_result.ok_or_else(|| anyhow!("RabbitMQ consumer stream ended"))??;
                let payload = delivery.data.clone();
                let raw: RawPost = match serde_json::from_slice(&payload) {
                    Ok(post) => post,
                    Err(err) => {
                        error!(%err, "malformed raw post message");
                        dead_letter_message(&channel, input_queue, &payload, &delivery, &err.to_string())
                            .await?;
                        continue;
                    }
                };

                let cleaned = clean_text(&raw.text);
                if !is_valid(&cleaned) {
                    increment_preprocessing_dropped("too_short", &raw.platform);
                    channel
                        .basic_ack(delivery.delivery_tag, BasicAckOptions::default())
                        .await?;
                    increment_processed(1);
                    continue;
                }

                let simhash = compute_simhash(&cleaned);
                let gate_check = {
                    let gate = quality_gate.lock().expect("quality gate lock");
                    gate.check(
                        &raw.symbol,
                        raw.timestamp,
                        raw.canonical_url_hash.as_deref(),
                        simhash,
                        raw.author_hash.as_deref(),
                    )
                    .and_then(|()| {
                        check_in_batch_duplicate(
                            &batch,
                            &raw,
                            simhash,
                            gate.dedup_enabled(),
                            gate.max_author_posts_per_hour(),
                        )
                    })
                };
                if let Err(reason) = gate_check {
                    increment_preprocessing_dropped(reason.as_str(), &raw.platform);
                    channel
                        .basic_ack(delivery.delivery_tag, BasicAckOptions::default())
                        .await?;
                    increment_processed(1);
                    continue;
                }

                let is_news = is_news_platform(&raw.platform);
                let source_tier = is_news
                    .then(|| classify_news_source_tier(raw.source_publisher.as_deref()));
                let keywords = if let Some(ref registry) = symbol_registry {
                    registry
                        .snapshot()
                        .await
                        .into_iter()
                        .find(|cfg| cfg.symbol.eq_ignore_ascii_case(&raw.symbol))
                        .map(|cfg| cfg.keywords)
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                let scoring_text =
                    extract_targeted_text(&cleaned, &raw.symbol, &keywords, raw.matched_symbol_count);

                batch.push(PendingPost {
                    raw,
                    cleaned,
                    simhash,
                    source_tier,
                    scoring_text,
                    delivery,
                    payload,
                });
                if batch.len() < batch_size {
                    continue;
                }
            }
            () = &mut timeout => {}
        }

        if !batch.is_empty() {
            process_batch(
                std::mem::take(&mut batch),
                Arc::clone(&topic_model),
                Arc::clone(&quality_gate),
                &channel,
                input_queue,
                output_queue,
            )
            .await?;
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    start_metrics_server(8007, "preprocessing");

    let config = Config::from_env();
    let model_dir = std::env::var("MODEL_DIR")
        .unwrap_or_else(|_| "preprocessing-service/model_quant".to_string());
    let topic_model = Arc::new(TopicModel::new(&model_dir)?);
    info!(model_hash = %topic_model.model_hash, "topic model loaded");

    // Preserve QualityGate state across RabbitMQ reconnects.
    let quality_gate = Arc::new(Mutex::new(QualityGate::from_env()));

    // Best-effort tracked-symbol registry for company-name keyword matching in multi-ticker posts.
    let symbol_registry = match PgPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(Duration::from_secs(3))
        .connect(&config.database_dsn)
        .await
    {
        Ok(pool) => {
            let registry = TrackedSymbolRegistry::new(Repository::new(pool));
            if let Err(err) = registry.refresh().await {
                warn!(%err, "initial tracked-symbol refresh failed; retrying in background");
            }
            let _refresh_task = registry.spawn_refresh_loop(Duration::from_secs(300));
            Some(registry)
        }
        Err(err) => {
            warn!(%err, "database unavailable for tracked-symbol keywords; using symbol/cashtag matching only");
            None
        }
    };

    loop {
        tokio::select! {
            result = run_consumer_session(
                &config,
                Arc::clone(&topic_model),
                Arc::clone(&quality_gate),
                symbol_registry.clone(),
            ) => {
                warn!(error = ?result.err(), "consumer session ended; reconnecting");
            }
            () = shutdown_signal() => {
                info!("shutdown requested; unacknowledged messages will be requeued");
                return Ok(());
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}
