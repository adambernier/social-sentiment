use chrono::{TimeZone, Utc};
use serde_json::{json, Value};
use social_news_producer::adapters;
use social_sentiment_core::{producer::ProviderStatus, schemas::RawPost, symbols::SymbolConfig};

fn fixture(provider: &str) -> Value {
    let raw = match provider {
        "bluesky" => include_str!("../../../tests/fixtures/providers/bluesky/cases.json"),
        "stocktwits" => include_str!("../../../tests/fixtures/providers/stocktwits/cases.json"),
        "finnhub" => include_str!("../../../tests/fixtures/providers/finnhub/cases.json"),
        "alpaca" => include_str!("../../../tests/fixtures/providers/alpaca/cases.json"),
        _ => panic!("unknown fixture"),
    };
    serde_json::from_str(raw).unwrap()
}

fn symbol() -> SymbolConfig {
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

fn body(value: &Value, scenario: &str) -> Vec<u8> {
    serde_json::to_vec(&value["responses"][scenario]["body"]).unwrap()
}

fn normalize(post: &RawPost) -> Value {
    json!({
        "id": post.id,
        "symbol": post.symbol,
        "platform": post.platform,
        "text": post.text,
        "timestamp": post.timestamp,
        "engagement": post.engagement,
    })
}

fn posts(items: Vec<social_news_producer::PendingUnit>) -> Vec<Value> {
    items
        .into_iter()
        .flat_map(|item| item.posts)
        .map(|post| normalize(&post))
        .collect()
}

#[test]
fn social_success_fixtures_match_normalized_oracle() {
    let now = Utc.with_ymd_and_hms(2026, 8, 22, 12, 0, 0).unwrap();
    for provider in ["bluesky", "stocktwits", "finnhub", "alpaca"] {
        let case = fixture(provider);
        let payload = body(&case, "success");
        let outcome = match provider {
            "bluesky" => adapters::bluesky::parse(&payload, &symbol(), "Apple", None, now),
            "stocktwits" => adapters::stocktwits::parse(&payload, "AAPL", now),
            "finnhub" => adapters::finnhub::parse(&payload, &symbol(), |_| false, now),
            "alpaca" => adapters::alpaca::parse(&payload, &symbol(), |_| false, now),
            _ => unreachable!(),
        };
        assert_eq!(outcome.status, ProviderStatus::Success, "{provider}");
        assert_eq!(
            Value::Array(posts(outcome.items)),
            case["expected"],
            "{provider}"
        );
    }
}

#[test]
fn empty_and_malformed_fixtures_have_explicit_outcomes() {
    let now = Utc.with_ymd_and_hms(2026, 8, 22, 12, 0, 0).unwrap();
    let case = fixture("finnhub");
    assert_eq!(
        adapters::finnhub::parse(&body(&case, "empty"), &symbol(), |_| false, now).status,
        ProviderStatus::NoData
    );
    assert_eq!(
        adapters::finnhub::parse(&body(&case, "malformed"), &symbol(), |_| false, now).status,
        ProviderStatus::PermanentError
    );
}

#[test]
fn cursor_units_retain_publish_before_commit_boundaries() {
    let now = Utc.with_ymd_and_hms(2026, 8, 22, 12, 0, 0).unwrap();
    let case = fixture("finnhub");
    let outcome = adapters::finnhub::parse(&body(&case, "success"), &symbol(), |_| false, now);
    assert_eq!(outcome.items.len(), 2);
    assert_eq!(outcome.items[0].posts.len(), 1);
    assert!(outcome.items[1].posts.is_empty());
    assert_eq!(outcome.items[1].cursor_key, "AAPL:finnhub_702");
}

#[test]
fn finnhub_and_alpaca_scope_cursor_keys_by_symbol() {
    let now = Utc.with_ymd_and_hms(2026, 8, 22, 12, 0, 0).unwrap();
    let other_sym = SymbolConfig {
        symbol: "NVDA".into(),
        keywords: vec!["Nvidia".into()],
        future: None,
        sector: Some("SMH".into()),
        require_uppercase: false,
        block_phrases: Vec::new(),
        require_cashtag: false,
    };
    let fh_case = fixture("finnhub");
    let fh_aapl = adapters::finnhub::parse(&body(&fh_case, "success"), &symbol(), |_| false, now);
    let fh_nvda = adapters::finnhub::parse(&body(&fh_case, "success"), &other_sym, |_| false, now);
    assert_eq!(fh_aapl.items[0].cursor_key, "AAPL:finnhub_701");
    assert_eq!(fh_nvda.items[0].cursor_key, "NVDA:finnhub_701");

    let ap_case = fixture("alpaca");
    let ap_aapl = adapters::alpaca::parse(&body(&ap_case, "success"), &symbol(), |_| false, now);
    let ap_nvda = adapters::alpaca::parse(&body(&ap_case, "success"), &other_sym, |_| false, now);
    assert_eq!(ap_aapl.items[0].cursor_key, "AAPL:alpaca_801");
    assert_eq!(ap_nvda.items[0].cursor_key, "NVDA:alpaca_801");
}

#[test]
fn adapters_extract_nlp_quality_metadata() {
    let now = Utc.with_ymd_and_hms(2026, 8, 22, 12, 0, 0).unwrap();

    // Stocktwits extracts hashed author + native Bullish/Bearish self-label
    let st_payload = serde_json::to_vec(&json!({
        "messages": [{
            "id": 99,
            "body": "$AAPL breaking out while $INTC lags",
            "created_at": "2026-08-22T11:00:00Z",
            "likes": {"total": 4},
            "user": {"id": 12345, "username": "trader_a"},
            "entities": {"sentiment": {"basic": "Bullish"}},
            "symbols": [{"symbol": "AAPL"}, {"symbol": "INTC"}]
        }]
    }))
    .unwrap();
    let st = adapters::stocktwits::parse(&st_payload, "AAPL", now);
    let post = &st.items[0].posts[0];
    assert!(post.author_hash.is_some());
    assert_eq!(post.native_sentiment.as_deref(), Some("positive"));
    assert_eq!(post.matched_symbol_count, 2);

    // Finnhub extracts headline, publisher, canonical URL hash, and neutral engagement=1
    let fh_payload = serde_json::to_vec(&json!([{
        "id": 701,
        "headline": "Apple beats guidance",
        "summary": "AAPL revenue up 12%",
        "source": "Reuters",
        "url": "https://www.reuters.com/tech/apple-beats?utm_source=finnhub",
        "related": "AAPL,NVDA",
        "datetime": 1787393160
    }]))
    .unwrap();
    let fh = adapters::finnhub::parse(&fh_payload, &symbol(), |_| false, now);
    let fh_post = &fh.items[0].posts[0];
    assert_eq!(fh_post.engagement, 1);
    assert_eq!(fh_post.source_publisher.as_deref(), Some("Reuters"));
    assert_eq!(fh_post.headline.as_deref(), Some("Apple beats guidance"));
    assert!(fh_post.canonical_url_hash.is_some());
    assert_eq!(fh_post.matched_symbol_count, 2);
}
