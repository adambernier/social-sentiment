use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;
use social_sentiment_core::{
    cleaner::{distinct_cashtag_count, hash_author},
    producer::{AdapterOutcome, ProviderStatus},
    symbols::SymbolConfig,
};

use crate::{raw_post, PendingUnit};

#[derive(Deserialize)]
struct SearchResponse {
    #[serde(default)]
    posts: Vec<Post>,
}

#[derive(Deserialize)]
struct Author {
    #[serde(default)]
    did: Option<String>,
    #[serde(default)]
    handle: Option<String>,
}

#[derive(Deserialize)]
struct Post {
    cid: String,
    record: Record,
    #[serde(default, rename = "indexedAt")]
    indexed_at: Option<String>,
    #[serde(default)]
    author: Option<Author>,
    #[serde(default, rename = "likeCount")]
    like_count: i32,
    #[serde(default, rename = "repostCount")]
    repost_count: i32,
    #[serde(default, rename = "replyCount")]
    reply_count: i32,
}

#[derive(Deserialize)]
struct Record {
    text: String,
    #[serde(rename = "createdAt")]
    created_at: String,
}

fn parse_rfc3339_utc(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|ts| ts.with_timezone(&Utc))
}

/// Resolve a Bluesky post's effective UTC timestamp without trusting
/// client-supplied future `record.createdAt` clocks (ATProto permits arbitrary
/// client timestamps).
///
/// - Uses `record.createdAt` when valid and `<= now`.
/// - Otherwise falls back to Bluesky's server-assigned `indexedAt` (clamped to `<= now`).
/// - Falls back to `now` if neither timestamp is usable.
fn effective_timestamp(
    created_at: &str,
    indexed_at: Option<&str>,
    now: DateTime<Utc>,
) -> DateTime<Utc> {
    if let Some(ts) = parse_rfc3339_utc(created_at) {
        if ts <= now {
            return ts;
        }
    }
    indexed_at
        .and_then(parse_rfc3339_utc)
        .map(|ts| ts.min(now))
        .unwrap_or(now)
}

pub fn parse(
    payload: &[u8],
    symbol: &SymbolConfig,
    term: &str,
    since: Option<&str>,
    now: DateTime<Utc>,
) -> AdapterOutcome<PendingUnit> {
    let response: SearchResponse = match serde_json::from_slice(payload) {
        Ok(response) => response,
        Err(error) => {
            let mut outcome = AdapterOutcome::failure(ProviderStatus::TransientError, None);
            outcome.detail = Some(format!("invalid Bluesky response: {error}"));
            return outcome;
        }
    };
    let since_ts = since.and_then(parse_rfc3339_utc).map(|ts| ts.min(now));
    let matcher = symbol.matcher();
    let matched = response
        .posts
        .into_iter()
        .map(|post| {
            let timestamp =
                effective_timestamp(&post.record.created_at, post.indexed_at.as_deref(), now);
            (post, timestamp)
        })
        .filter(|(_, timestamp)| since_ts.is_none_or(|cursor| *timestamp > cursor))
        .filter(|(post, _)| matcher.matches(&post.record.text))
        .map(|(post, timestamp)| {
            let engagement = post.like_count + 2 * post.repost_count + 3 * post.reply_count;
            let author_hash = post
                .author
                .as_ref()
                .and_then(|a| a.did.as_deref().or(a.handle.as_deref()))
                .and_then(|id| hash_author("bluesky", id));
            let matched_symbol_count =
                distinct_cashtag_count(&post.record.text).clamp(1, 255) as u8;
            let mut rp = raw_post(
                post.cid,
                &symbol.symbol,
                "bluesky",
                post.record.text,
                timestamp,
                engagement,
                now,
            );
            rp.author_hash = author_hash;
            rp.matched_symbol_count = matched_symbol_count;
            (rp, timestamp)
        })
        .collect::<Vec<_>>();
    let items = matched
        .iter()
        .map(|(_, timestamp)| *timestamp)
        .max()
        .map(|max_ts| PendingUnit {
            posts: matched.into_iter().map(|(post, _)| post).collect(),
            cursor_key: term.to_owned(),
            cursor_value: max_ts.to_rfc3339_opts(SecondsFormat::AutoSi, true),
        })
        .into_iter()
        .collect();
    AdapterOutcome::success(items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    fn aapl_symbol() -> SymbolConfig {
        SymbolConfig {
            symbol: "AAPL".into(),
            keywords: vec!["Apple".into()],
            future: None,
            sector: Some("XLK".into()),
            require_uppercase: false,
            block_phrases: Vec::new(),
            require_cashtag: false,
        }
    }

    #[test]
    fn clamps_future_created_at_to_indexed_at_and_prevents_cursor_poisoning() {
        let now = Utc.with_ymd_and_hms(2026, 12, 17, 20, 0, 0).unwrap();
        let payload = serde_json::to_vec(&json!({
            "posts": [
                {
                    "cid": "bafy-future",
                    "record": {
                        "text": "$AAPL breakout coming",
                        "createdAt": "2026-12-18T02:38:27.53366Z"
                    },
                    "indexedAt": "2026-12-17T19:50:12.123Z",
                    "likeCount": 1
                },
                {
                    "cid": "bafy-normal",
                    "record": {
                        "text": "Apple earnings look strong",
                        "createdAt": "2026-12-17T19:45:00Z"
                    },
                    "indexedAt": "2026-12-17T19:45:01Z",
                    "likeCount": 2
                }
            ]
        }))
        .unwrap();

        let outcome = parse(&payload, &aapl_symbol(), "Apple", None, now);
        assert_eq!(outcome.items.len(), 1);
        let unit = &outcome.items[0];
        assert_eq!(unit.posts.len(), 2);

        let future_post = unit.posts.iter().find(|p| p.id == "bafy-future").unwrap();
        assert_eq!(
            future_post.timestamp,
            DateTime::parse_from_rfc3339("2026-12-17T19:50:12.123Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        // Cursor must not jump into the future.
        assert_eq!(unit.cursor_value, "2026-12-17T19:50:12.123Z");

        // Next poll with a newer legitimate post + the same future-dated post:
        // legitimate post must be accepted, and the future-dated post must not re-emit.
        let next_now = Utc.with_ymd_and_hms(2026, 12, 17, 20, 5, 0).unwrap();
        let next_payload = serde_json::to_vec(&json!({
            "posts": [
                {
                    "cid": "bafy-future",
                    "record": {
                        "text": "$AAPL breakout coming",
                        "createdAt": "2026-12-18T02:38:27.53366Z"
                    },
                    "indexedAt": "2026-12-17T19:50:12.123Z"
                },
                {
                    "cid": "bafy-newer",
                    "record": {
                        "text": "$AAPL volume picking up",
                        "createdAt": "2026-12-17T20:01:00Z"
                    },
                    "indexedAt": "2026-12-17T20:01:01Z"
                }
            ]
        }))
        .unwrap();

        let next = parse(
            &next_payload,
            &aapl_symbol(),
            "Apple",
            Some(&unit.cursor_value),
            next_now,
        );
        assert_eq!(next.items.len(), 1);
        assert_eq!(next.items[0].posts.len(), 1);
        assert_eq!(next.items[0].posts[0].id, "bafy-newer");
        assert_eq!(next.items[0].cursor_value, "2026-12-17T20:01:00Z");
    }

    #[test]
    fn clamps_future_created_at_to_now_when_indexed_at_missing_or_future() {
        let now = Utc.with_ymd_and_hms(2026, 12, 17, 20, 0, 0).unwrap();
        let payload = serde_json::to_vec(&json!({
            "posts": [
                {
                    "cid": "bafy-no-indexed",
                    "record": {
                        "text": "$AAPL moon",
                        "createdAt": "2026-12-19T00:00:00Z"
                    }
                },
                {
                    "cid": "bafy-future-indexed",
                    "record": {
                        "text": "$AAPL guidance",
                        "createdAt": "2026-12-19T00:00:00Z"
                    },
                    "indexedAt": "2026-12-18T01:00:00Z"
                }
            ]
        }))
        .unwrap();

        let outcome = parse(&payload, &aapl_symbol(), "Apple", None, now);
        assert_eq!(outcome.items.len(), 1);
        for post in &outcome.items[0].posts {
            assert_eq!(post.timestamp, now);
        }
        assert_eq!(outcome.items[0].cursor_value, "2026-12-17T20:00:00Z");
    }

    #[test]
    fn compares_non_utc_offsets_chronologically_against_since_cursor() {
        let now = Utc.with_ymd_and_hms(2026, 12, 17, 20, 0, 0).unwrap();
        // 14:55:00-05:00 == 19:55:00Z, which is AFTER 19:50:00Z even though "14" < "19".
        let payload = serde_json::to_vec(&json!({
            "posts": [
                {
                    "cid": "bafy-tz",
                    "record": {
                        "text": "$AAPL rallying",
                        "createdAt": "2026-12-17T14:55:00-05:00"
                    }
                }
            ]
        }))
        .unwrap();

        let outcome = parse(
            &payload,
            &aapl_symbol(),
            "Apple",
            Some("2026-12-17T19:50:00Z"),
            now,
        );
        assert_eq!(outcome.items.len(), 1);
        assert_eq!(outcome.items[0].posts.len(), 1);
        assert_eq!(outcome.items[0].posts[0].id, "bafy-tz");
        assert_eq!(outcome.items[0].cursor_value, "2026-12-17T19:55:00Z");
    }
}
