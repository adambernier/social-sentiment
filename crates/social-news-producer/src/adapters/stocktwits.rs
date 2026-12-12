use chrono::{DateTime, Utc};
use serde::Deserialize;
use social_sentiment_core::{
    cleaner::{distinct_cashtag_count, hash_author},
    producer::{AdapterOutcome, ProviderStatus},
};

use crate::{parse_timestamp, raw_post, PendingUnit};

#[derive(Deserialize)]
struct Response {
    #[serde(default)]
    messages: Vec<Message>,
}

#[derive(Deserialize)]
struct User {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    username: Option<String>,
}

#[derive(Deserialize)]
struct SentimentEntity {
    #[serde(default)]
    basic: Option<String>,
}

#[derive(Deserialize)]
struct Entities {
    #[serde(default)]
    sentiment: Option<SentimentEntity>,
}

#[derive(Deserialize)]
struct Message {
    id: i64,
    body: String,
    created_at: String,
    #[serde(default)]
    likes: Option<Likes>,
    #[serde(default)]
    user: Option<User>,
    #[serde(default)]
    entities: Option<Entities>,
    #[serde(default)]
    symbols: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct Likes {
    #[serde(default)]
    total: i32,
}

fn parse_native_sentiment(entities: Option<&Entities>) -> Option<String> {
    let basic = entities?.sentiment.as_ref()?.basic.as_deref()?;
    match basic.trim().to_ascii_lowercase().as_str() {
        "bullish" => Some("positive".to_owned()),
        "bearish" => Some("negative".to_owned()),
        _ => None,
    }
}

pub fn parse(payload: &[u8], symbol: &str, now: DateTime<Utc>) -> AdapterOutcome<PendingUnit> {
    let response: Response = match serde_json::from_slice(payload) {
        Ok(response) => response,
        Err(error) => {
            let mut outcome = AdapterOutcome::failure(ProviderStatus::TransientError, None);
            outcome.detail = Some(format!("invalid StockTwits response: {error}"));
            return outcome;
        }
    };
    let items = response
        .messages
        .into_iter()
        .rev()
        .map(|message| {
            let id = message.id.to_string();
            let author_key = message
                .user
                .as_ref()
                .and_then(|u| u.id.map(|i| i.to_string()).or_else(|| u.username.clone()));
            let author_hash = author_key
                .as_deref()
                .and_then(|key| hash_author("stocktwits", key));
            let native_sentiment = parse_native_sentiment(message.entities.as_ref());
            let matched_symbol_count = message
                .symbols
                .len()
                .max(distinct_cashtag_count(&message.body))
                .clamp(1, 255) as u8;
            let mut rp = raw_post(
                format!("st_{id}"),
                symbol,
                "stocktwits",
                message.body,
                parse_timestamp(Some(&message.created_at), now),
                message.likes.map_or(0, |likes| likes.total),
                now,
            );
            rp.author_hash = author_hash;
            rp.native_sentiment = native_sentiment;
            rp.matched_symbol_count = matched_symbol_count;
            PendingUnit {
                posts: vec![rp],
                cursor_key: symbol.to_owned(),
                cursor_value: id,
            }
        })
        .collect();
    AdapterOutcome::success(items)
}
