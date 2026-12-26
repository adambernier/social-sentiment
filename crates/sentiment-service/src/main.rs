use anyhow::{anyhow, Result};
use chrono::Utc;
use futures_util::stream::StreamExt;
use lapin::{
    options::{
        BasicAckOptions, BasicConsumeOptions, BasicQosOptions, ConfirmSelectOptions,
        QueueDeclareOptions,
    },
    types::{AMQPValue, FieldTable},
    BasicProperties, Channel, Connection, ConnectionProperties,
};
use service_sentiment::calibration::{load_nlp_calibration_from_env, NlpCalibrationConfig};
use service_sentiment::sentiment_model::{blend_sentiment_predictions, SentimentModel};
use social_sentiment_core::{
    config::Config,
    messaging::{
        dead_letter_queue_name, publish_confirmed, truncate_error, ERROR_HEADER, ERROR_TYPE_HEADER,
        LAST_ERROR_HEADER, LAST_ERROR_TYPE_HEADER, ORIGINAL_QUEUE_HEADER,
        PROCESSING_ATTEMPT_HEADER,
    },
    observability::{
        increment_errors, increment_native_agreement, increment_processed, start_metrics_server,
    },
    runtime::shutdown_signal,
    schemas::{CleanPost, ScoredPost},
};
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

const BATCH_SIZE: usize = 32;
const BATCH_TIMEOUT: Duration = Duration::from_secs(1);
const NEWS_HEADLINE_WEIGHT: f64 = 0.7;

struct SentimentModels {
    social: Arc<SentimentModel>,
    news: Option<Arc<SentimentModel>>,
    calibration: Arc<NlpCalibrationConfig>,
}

impl SentimentModels {
    fn model_for(&self, platform: &str) -> &Arc<SentimentModel> {
        if social_sentiment_core::cleaner::is_news_platform(platform) {
            self.news.as_ref().unwrap_or(&self.social)
        } else {
            &self.social
        }
    }
}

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

fn delivery_headers(delivery: &lapin::message::Delivery) -> FieldTable {
    delivery
        .properties
        .headers()
        .as_ref()
        .cloned()
        .unwrap_or_default()
}

#[derive(Clone)]
struct ScoredItem {
    sentiment: String,
    scores: std::collections::HashMap<String, f64>,
    model_version: String,
    model_hash: String,
}

fn should_blend_news_headline(post: &CleanPost, body: &str) -> Option<String> {
    // Skip untargeted full-document headline blending when multi-ticker clause extraction
    // isolated a symbol-specific `scoring_text`.
    let has_targeted_scoring_text = post
        .scoring_text
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    if has_targeted_scoring_text
        || !social_sentiment_core::cleaner::is_news_platform(&post.platform)
    {
        return None;
    }
    post.headline
        .as_deref()
        .map(str::trim)
        .filter(|h| h.len() >= 3 && *h != body.trim())
        .map(str::to_owned)
}

async fn score_group(model: Arc<SentimentModel>, posts: &[CleanPost]) -> Result<Vec<ScoredItem>> {
    // Build a single flat inference list: each item has 1 primary scoring text, plus
    // an optional headline for single-ticker news items where headline is distinct from full text.
    let mut texts: Vec<String> = Vec::with_capacity(posts.len() * 2);
    let mut spans: Vec<(usize, Option<usize>)> = Vec::with_capacity(posts.len());

    for post in posts {
        let body = post
            .scoring_text
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(post.text.as_str());
        let body_idx = texts.len();
        texts.push(body.to_owned());

        let head_idx = should_blend_news_headline(post, body).map(|h| {
            let idx = texts.len();
            texts.push(h);
            idx
        });
        spans.push((body_idx, head_idx));
    }

    let version = model.version.clone();
    let hash = model.model_hash.clone();
    let raw_results = tokio::task::spawn_blocking(move || model.predict_batch(&texts)).await??;

    let mut out = Vec::with_capacity(posts.len());
    for (body_idx, head_idx) in spans {
        let (sentiment, scores) = if let Some(h_idx) = head_idx {
            blend_sentiment_predictions(
                &raw_results[h_idx].1,
                &raw_results[body_idx].1,
                NEWS_HEADLINE_WEIGHT,
            )
        } else {
            raw_results[body_idx].clone()
        };
        out.push(ScoredItem {
            sentiment,
            scores,
            model_version: version.clone(),
            model_hash: hash.clone(),
        });
    }
    Ok(out)
}

async fn process_batch(
    posts: Vec<CleanPost>,
    deliveries: Vec<(lapin::message::Delivery, Vec<u8>)>,
    models: Arc<SentimentModels>,
    channel: &Channel,
    input_queue: &str,
    output_queue: &str,
) -> Result<()> {
    // Partition batch indices by target model (social FinTwitBERT vs news FinBERT)
    let mut social_indices = Vec::new();
    let mut news_indices = Vec::new();
    for (idx, post) in posts.iter().enumerate() {
        if models.news.is_some() && social_sentiment_core::cleaner::is_news_platform(&post.platform)
        {
            news_indices.push(idx);
        } else {
            social_indices.push(idx);
        }
    }

    let mut combined: Vec<Option<ScoredItem>> = vec![None; posts.len()];

    let groups: Vec<(Vec<usize>, Arc<SentimentModel>)> = [
        (social_indices, Arc::clone(&models.social)),
        (news_indices, Arc::clone(models.model_for("finnhub"))),
    ]
    .into_iter()
    .filter(|(indices, _)| !indices.is_empty())
    .collect();

    for (indices, model) in groups {
        let group_posts: Vec<CleanPost> = indices.iter().map(|&i| posts[i].clone()).collect();
        match score_group(model, &group_posts).await {
            Ok(scored) if scored.len() == indices.len() => {
                for (orig_idx, result) in indices.into_iter().zip(scored) {
                    combined[orig_idx] = Some(result);
                }
            }
            Ok(scored) => {
                let error_message = format!(
                    "model returned {} results for {} posts",
                    scored.len(),
                    indices.len()
                );
                for (delivery, payload) in deliveries {
                    retry_or_dead_letter(
                        channel,
                        input_queue,
                        &payload,
                        &delivery,
                        get_attempt_header(&delivery),
                        &error_message,
                    )
                    .await?;
                }
                return Ok(());
            }
            Err(err) => {
                let error_message = err.to_string();
                for (delivery, payload) in deliveries {
                    retry_or_dead_letter(
                        channel,
                        input_queue,
                        &payload,
                        &delivery,
                        get_attempt_header(&delivery),
                        &error_message,
                    )
                    .await?;
                }
                return Ok(());
            }
        }
    }

    for ((clean_post, (delivery, input_payload)), result_opt) in
        posts.into_iter().zip(deliveries).zip(combined)
    {
        let Some(ScoredItem {
            sentiment,
            scores,
            model_version,
            model_hash,
        }) = result_opt
        else {
            retry_or_dead_letter(
                channel,
                input_queue,
                &input_payload,
                &delivery,
                get_attempt_header(&delivery),
                "missing sentiment prediction for batch item",
            )
            .await?;
            continue;
        };

        // Record raw ONNX agreement against platform-native self-labels BEFORE any calibration.
        if let Some(native) = clean_post.native_sentiment.as_deref() {
            if sentiment != "neutral" {
                let outcome = if sentiment == native {
                    "agree"
                } else {
                    "disagree"
                };
                increment_native_agreement(&clean_post.platform, outcome);
            }
        }

        let (sentiment, scores, was_calibrated) =
            models
                .calibration
                .apply(&clean_post.platform, sentiment, scores);
        let (model_version, model_hash) = if was_calibrated {
            models
                .calibration
                .calibrated_identity(&clean_post.platform, &model_version, &model_hash)
                .unwrap_or((model_version, model_hash))
        } else {
            (model_version, model_hash)
        };

        let scored_post = ScoredPost {
            clean: clean_post,
            sentiment,
            scores,
            sentiment_scored_at: Utc::now(),
            sentiment_model_version: model_version,
            sentiment_model_hash: model_hash,
        };
        if let Err(validation_error) = scored_post.validate() {
            dead_letter_message(
                channel,
                input_queue,
                &input_payload,
                &delivery,
                &validation_error,
            )
            .await?;
            continue;
        }

        let output_payload = serde_json::to_vec(&scored_post)?;
        let properties = BasicProperties::default()
            .with_delivery_mode(2)
            .with_content_type("application/json".into());
        if let Err(err) =
            publish_confirmed(channel, output_queue, &output_payload, properties).await
        {
            retry_or_dead_letter(
                channel,
                input_queue,
                &input_payload,
                &delivery,
                get_attempt_header(&delivery),
                &err.to_string(),
            )
            .await?;
            continue;
        }
        channel
            .basic_ack(delivery.delivery_tag, BasicAckOptions::default())
            .await?;
        increment_processed(1);
    }
    Ok(())
}

async fn run_consumer_session(config: &Config, models: Arc<SentimentModels>) -> Result<()> {
    info!(
        host = %config.rabbit_host,
        port = config.rabbit_port,
        "connecting to RabbitMQ"
    );
    let connection =
        Connection::connect(&config.rabbit_url(), ConnectionProperties::default()).await?;
    let channel = connection.create_channel().await?;
    channel
        .confirm_select(ConfirmSelectOptions::default())
        .await?;
    channel
        .basic_qos((BATCH_SIZE * 2) as u16, BasicQosOptions::default())
        .await?;

    let input_queue = &config.queue_clean_posts;
    let output_queue = &config.queue_scored_posts;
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
            "sentiment-consumer",
            BasicConsumeOptions::default(),
            FieldTable::default(),
        )
        .await?;
    let mut deliveries = Vec::with_capacity(BATCH_SIZE);
    let mut posts = Vec::with_capacity(BATCH_SIZE);

    loop {
        let timeout = tokio::time::sleep(BATCH_TIMEOUT);
        tokio::pin!(timeout);
        tokio::select! {
            delivery_result = consumer.next() => {
                let delivery = delivery_result.ok_or_else(|| anyhow!("RabbitMQ consumer stream ended"))??;
                let payload = delivery.data.clone();
                match serde_json::from_slice::<CleanPost>(&payload) {
                    Ok(post) => {
                        deliveries.push((delivery, payload));
                        posts.push(post);
                        if posts.len() < BATCH_SIZE {
                            continue;
                        }
                    }
                    Err(err) => {
                        dead_letter_message(
                            &channel,
                            input_queue,
                            &payload,
                            &delivery,
                            &err.to_string(),
                        ).await?;
                        continue;
                    }
                }
            }
            () = &mut timeout => {}
        }

        if !posts.is_empty() {
            process_batch(
                std::mem::take(&mut posts),
                std::mem::take(&mut deliveries),
                Arc::clone(&models),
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
    start_metrics_server(8009, "sentiment");

    let config = Config::from_env();
    let model_dir =
        std::env::var("MODEL_DIR").unwrap_or_else(|_| "sentiment-service/model_quant".to_string());
    let social_model = Arc::new(SentimentModel::new(&model_dir)?);
    info!(
        version = %social_model.version,
        model_hash = %social_model.model_hash,
        "social sentiment model loaded"
    );

    let news_model_dir = std::env::var("NEWS_SENTIMENT_MODEL_DIR")
        .unwrap_or_else(|_| "sentiment-service/news_model_quant".to_string());
    let news_model = if std::path::Path::new(&news_model_dir)
        .join("model_quant.onnx")
        .exists()
    {
        let news_version = std::env::var("NEWS_SENTIMENT_MODEL_VERSION")
            .unwrap_or_else(|_| "finbert-news-onnx-v1".to_string());
        match SentimentModel::new_with_version(&news_model_dir, news_version) {
            Ok(loaded) => {
                info!(
                    version = %loaded.version,
                    model_hash = %loaded.model_hash,
                    dir = %news_model_dir,
                    "dedicated news sentiment model loaded"
                );
                Some(Arc::new(loaded))
            }
            Err(err) => {
                warn!(%err, dir = %news_model_dir, "failed to load news sentiment model; falling back to primary model");
                None
            }
        }
    } else {
        info!(dir = %news_model_dir, "no separate news sentiment model found; using primary model for news");
        None
    };

    let (calibration, cal_source) = load_nlp_calibration_from_env();
    info!(
        source = cal_source,
        platforms = ?calibration.configured_platforms(),
        "NLP probability calibration configured"
    );

    let models = Arc::new(SentimentModels {
        social: social_model,
        news: news_model,
        calibration: Arc::new(calibration),
    });

    loop {
        tokio::select! {
            result = run_consumer_session(&config, Arc::clone(&models)) => {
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

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn sample_news_post(scoring_text: Option<&str>, headline: Option<&str>) -> CleanPost {
        CleanPost {
            id: "1".to_string(),
            symbol: "NVDA".to_string(),
            platform: "finnhub".to_string(),
            text: "Intel fell while Nvidia surged.".to_string(),
            timestamp: Utc::now(),
            topic_id: None,
            topic_label: None,
            engagement: 1,
            ingested_at: Utc::now(),
            engagement_observed_at: Utc::now(),
            source_schema_version: 1,
            pipeline_git_commit: "test".to_string(),
            cleaned_at: Utc::now(),
            topic_scored_at: Utc::now(),
            topic_model_version: "v1".to_string(),
            topic_model_hash: "0".repeat(64),
            author_hash: None,
            source_publisher: Some("Reuters".to_string()),
            source_tier: Some(1),
            canonical_url_hash: None,
            content_simhash: None,
            native_sentiment: None,
            headline: headline.map(str::to_owned),
            scoring_text: scoring_text.map(str::to_owned),
            matched_symbol_count: 2,
        }
    }

    #[test]
    fn skips_headline_blend_when_targeted_scoring_text_is_present() {
        let targeted = sample_news_post(
            Some("Nvidia surged"),
            Some("Intel fell while Nvidia surged"),
        );
        assert_eq!(should_blend_news_headline(&targeted, "Nvidia surged"), None);

        let untargeted = sample_news_post(None, Some("Nvidia surged on guidance"));
        assert_eq!(
            should_blend_news_headline(&untargeted, "Nvidia surged on guidance. Full article body"),
            Some("Nvidia surged on guidance".to_string())
        );
    }
}
