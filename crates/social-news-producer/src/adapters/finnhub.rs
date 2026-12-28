use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde_json::Value;
use social_sentiment_core::{
    cleaner::{distinct_cashtag_count, hash_canonical_url},
    producer::{AdapterOutcome, ProviderStatus},
    repository::EarningsEvent,
    symbols::SymbolConfig,
};

use crate::{raw_post, PendingUnit};

pub fn parse(
    payload: &[u8],
    symbol: &SymbolConfig,
    seen: impl Fn(&str) -> bool,
    now: DateTime<Utc>,
) -> AdapterOutcome<PendingUnit> {
    let articles: Vec<Value> = match serde_json::from_slice(payload) {
        Ok(articles) => articles,
        Err(error) => {
            let mut outcome = AdapterOutcome::failure(ProviderStatus::PermanentError, None);
            outcome.detail = Some(format!("invalid Finnhub response: {error}"));
            return outcome;
        }
    };
    let matcher = symbol.matcher();
    let mut items = Vec::new();
    for article in articles {
        let Some(raw_id) = article.get("id") else {
            continue;
        };
        let Some(id) = raw_id
            .as_str()
            .map(str::to_owned)
            .or_else(|| raw_id.as_i64().map(|id| id.to_string()))
        else {
            continue;
        };
        let post_id = format!("finnhub_{id}");
        let cursor_key = format!("{}:{post_id}", symbol.symbol);
        if seen(&cursor_key) {
            continue;
        }
        let headline = article
            .get("headline")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let summary = article
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let text = if summary.is_empty() {
            headline.to_owned()
        } else {
            format!("{headline}. {summary}")
        };
        if text.trim().is_empty() {
            continue;
        }
        let source_publisher = article
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let canonical_url_hash = article
            .get("url")
            .and_then(Value::as_str)
            .and_then(hash_canonical_url);
        let related_count = article
            .get("related")
            .and_then(Value::as_str)
            .map(|r| r.split(',').filter(|s| !s.trim().is_empty()).count())
            .unwrap_or(0);
        let posts = if matcher.matches(&text) {
            let timestamp = article
                .get("datetime")
                .and_then(|value| value.as_i64().or_else(|| value.as_str()?.parse().ok()))
                .and_then(|seconds| Utc.timestamp_opt(seconds, 0).single())
                .unwrap_or(now);
            let matched_symbol_count = related_count
                .max(distinct_cashtag_count(&text))
                .clamp(1, 255) as u8;
            let mut rp = raw_post(
                post_id.clone(),
                &symbol.symbol,
                "finnhub",
                text,
                timestamp,
                1,
                now,
            );
            rp.source_publisher = source_publisher;
            rp.canonical_url_hash = canonical_url_hash;
            rp.headline = (!headline.is_empty()).then(|| headline.to_owned());
            rp.matched_symbol_count = matched_symbol_count;
            vec![rp]
        } else {
            Vec::new()
        };
        items.push(PendingUnit {
            posts,
            cursor_key,
            cursor_value: post_id,
        });
    }
    AdapterOutcome::success(items)
}

/// Parse a Finnhub `/api/v1/calendar/earnings` response payload into normalized `EarningsEvent` rows.
pub fn parse_earnings_calendar(
    payload: &[u8],
    expected_symbol: Option<&str>,
) -> anyhow::Result<Vec<EarningsEvent>> {
    let root: Value = serde_json::from_slice(payload)?;
    let Some(entries) = root.get("earningsCalendar").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let expected_upper = expected_symbol.map(|s| s.trim().to_uppercase());
    let mut events = Vec::new();
    for entry in entries {
        let Some(sym_raw) = entry.get("symbol").and_then(Value::as_str) else {
            continue;
        };
        let symbol = sym_raw.trim().to_uppercase();
        if symbol.is_empty() {
            continue;
        }
        if let Some(ref want) = expected_upper {
            if &symbol != want {
                continue;
            }
        }
        let Some(date_str) = entry.get("date").and_then(Value::as_str) else {
            continue;
        };
        let Ok(report_date) = NaiveDate::parse_from_str(date_str.trim(), "%Y-%m-%d") else {
            continue;
        };
        let report_hour = entry
            .get("hour")
            .and_then(Value::as_str)
            .map(|h| h.trim().to_lowercase())
            .filter(|h| matches!(h.as_str(), "bmo" | "amc" | "dmh"));
        let quarter = entry
            .get("quarter")
            .and_then(Value::as_i64)
            .filter(|q| (1..=4).contains(q))
            .map(|q| q as i16);
        let fiscal_year = entry
            .get("year")
            .and_then(Value::as_i64)
            .filter(|y| (2000..=2100).contains(y))
            .map(|y| y as i16);
        let finite_f64 = |key: &str| {
            entry
                .get(key)
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
        };
        events.push(EarningsEvent {
            symbol,
            report_date,
            report_hour,
            quarter,
            fiscal_year,
            eps_estimate: finite_f64("epsEstimate"),
            eps_actual: finite_f64("epsActual"),
            revenue_estimate: finite_f64("revenueEstimate"),
            revenue_actual: finite_f64("revenueActual"),
            source: "finnhub".to_string(),
        });
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_finnhub_earnings_calendar_and_filters_invalid_fields() {
        let payload = br#"{
            "earningsCalendar": [
                {
                    "date": "2026-11-19",
                    "epsActual": 0.81,
                    "epsEstimate": 0.75,
                    "hour": "AMC",
                    "quarter": 3,
                    "revenueActual": 35082000000.0,
                    "revenueEstimate": 33160000000.0,
                    "symbol": "NVDA",
                    "year": 2026
                },
                {
                    "date": "2027-02-24",
                    "epsActual": null,
                    "epsEstimate": 0.88,
                    "hour": "",
                    "quarter": 4,
                    "symbol": "NVDA",
                    "year": 2026
                },
                {
                    "date": "2026-11-20",
                    "hour": "bmo",
                    "symbol": "AMD",
                    "year": 2026
                }
            ]
        }"#;
        let events = parse_earnings_calendar(payload, Some("NVDA")).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0].report_date,
            NaiveDate::from_ymd_opt(2026, 11, 19).unwrap()
        );
        assert_eq!(events[0].report_hour.as_deref(), Some("amc"));
        assert_eq!(events[0].quarter, Some(3));
        assert_eq!(events[0].eps_actual, Some(0.81));
        assert_eq!(events[1].report_hour, None);
        assert_eq!(events[1].eps_actual, None);
    }
}
