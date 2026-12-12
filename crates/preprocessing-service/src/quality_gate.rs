use chrono::{DateTime, Duration, Timelike, Utc};
use social_sentiment_core::cleaner::{simhash_distance, SIMHASH_DUPLICATE_MAX_DISTANCE};
use std::collections::{HashMap, VecDeque};

const MAX_RECENT_PER_SYMBOL: usize = 2_048;
const MAX_AUTHOR_BUCKETS: usize = 16_384;
const DEDUP_WINDOW_HOURS: i64 = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    NearDuplicateUrl,
    NearDuplicateContent,
    AuthorRateCap,
}

impl DropReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NearDuplicateUrl => "near_duplicate_url",
            Self::NearDuplicateContent => "near_duplicate_content",
            Self::AuthorRateCap => "author_rate_cap",
        }
    }
}

struct RecentFingerprint {
    timestamp: DateTime<Utc>,
    url_hash: Option<String>,
    simhash: Option<i64>,
}

/// Bounded sliding-window quality gate enforcing:
/// 1. Cross-platform near-duplicate suppression via canonical URL hash or 64-bit
///    SimHash (Hamming distance `<= 3`) within a 24h window per symbol.
/// 2. Per-author hourly vote capping (`max_author_posts_per_hour`, default `1`)
///    so spam/alert bots cannot dominate a ticker's hourly sentiment.
pub struct QualityGate {
    dedup_enabled: bool,
    max_author_posts_per_hour: usize,
    recent_by_symbol: HashMap<String, VecDeque<RecentFingerprint>>,
    author_hourly_counts: HashMap<(String, String, i64), usize>,
}

impl QualityGate {
    pub fn from_env() -> Self {
        let dedup_enabled = std::env::var("PREPROCESSING_DEDUP_ENABLED")
            .ok()
            .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no"))
            .unwrap_or(true);
        let max_author_posts_per_hour = std::env::var("PREPROCESSING_MAX_AUTHOR_POSTS_PER_HOUR")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(1);
        Self::new(dedup_enabled, max_author_posts_per_hour)
    }

    pub fn new(dedup_enabled: bool, max_author_posts_per_hour: usize) -> Self {
        Self {
            dedup_enabled,
            max_author_posts_per_hour,
            recent_by_symbol: HashMap::new(),
            author_hourly_counts: HashMap::new(),
        }
    }

    /// Evaluate and register one post. Returns `Ok(())` if admitted, or `Err(DropReason)`
    /// if suppressed by dedup or per-author rate cap.
    pub fn check_and_record(
        &mut self,
        symbol: &str,
        timestamp: DateTime<Utc>,
        url_hash: Option<&str>,
        simhash: Option<i64>,
        author_hash: Option<&str>,
    ) -> Result<(), DropReason> {
        // 1. Per-author hourly vote cap
        if self.max_author_posts_per_hour > 0 {
            if let Some(author) = author_hash {
                let bucket_hour = timestamp
                    .with_minute(0)
                    .and_then(|v| v.with_second(0))
                    .and_then(|v| v.with_nanosecond(0))
                    .unwrap_or(timestamp)
                    .timestamp();
                if self.author_hourly_counts.len() >= MAX_AUTHOR_BUCKETS {
                    let cutoff_epoch =
                        (timestamp - Duration::hours(DEDUP_WINDOW_HOURS)).timestamp();
                    self.author_hourly_counts
                        .retain(|(_, _, hour), _| *hour >= cutoff_epoch);
                    if self.author_hourly_counts.len() >= MAX_AUTHOR_BUCKETS {
                        self.author_hourly_counts.clear();
                    }
                }
                let key = (symbol.to_owned(), author.to_owned(), bucket_hour);
                let count = self.author_hourly_counts.get(&key).copied().unwrap_or(0);
                if count >= self.max_author_posts_per_hour {
                    return Err(DropReason::AuthorRateCap);
                }
            }
        }

        // 2. Near-duplicate URL & SimHash check within 24h per symbol
        if self.dedup_enabled && (url_hash.is_some() || simhash.is_some()) {
            let cutoff = timestamp - Duration::hours(DEDUP_WINDOW_HOURS);
            let queue = self.recent_by_symbol.entry(symbol.to_owned()).or_default();
            while queue.front().is_some_and(|entry| entry.timestamp < cutoff) {
                queue.pop_front();
            }
            for existing in queue.iter() {
                if let (Some(u1), Some(u2)) = (url_hash, existing.url_hash.as_deref()) {
                    if u1 == u2 {
                        return Err(DropReason::NearDuplicateUrl);
                    }
                }
                if let (Some(h1), Some(h2)) = (simhash, existing.simhash) {
                    if simhash_distance(h1, h2) <= SIMHASH_DUPLICATE_MAX_DISTANCE {
                        return Err(DropReason::NearDuplicateContent);
                    }
                }
            }
            if queue.len() >= MAX_RECENT_PER_SYMBOL {
                queue.pop_front();
            }
            queue.push_back(RecentFingerprint {
                timestamp,
                url_hash: url_hash.map(str::to_owned),
                simhash,
            });
        }

        // Commit author count only after post passes dedup
        if self.max_author_posts_per_hour > 0 {
            if let Some(author) = author_hash {
                let bucket_hour = timestamp
                    .with_minute(0)
                    .and_then(|v| v.with_second(0))
                    .and_then(|v| v.with_nanosecond(0))
                    .unwrap_or(timestamp)
                    .timestamp();
                let key = (symbol.to_owned(), author.to_owned(), bucket_hour);
                *self.author_hourly_counts.entry(key).or_insert(0) += 1;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use social_sentiment_core::cleaner::compute_simhash;

    #[test]
    fn suppresses_url_and_simhash_duplicates_within_24h() {
        let mut gate = QualityGate::new(true, 1);
        let t0 = Utc.with_ymd_and_hms(2026, 8, 22, 12, 0, 0).unwrap();
        let h1 = compute_simhash(
            "Nvidia beats quarterly revenue estimates on surging AI data center chip demand",
        );
        let h2 = compute_simhash(
            "Nvidia beats quarterly revenue estimates on surging AI data center chip demand today",
        );

        assert_eq!(
            gate.check_and_record("NVDA", t0, Some("url1"), h1, None),
            Ok(())
        );
        // Same URL on another wire -> dropped
        assert_eq!(
            gate.check_and_record("NVDA", t0 + Duration::minutes(10), Some("url1"), None, None),
            Err(DropReason::NearDuplicateUrl)
        );
        // Near-duplicate syndicated headline -> dropped
        assert_eq!(
            gate.check_and_record("NVDA", t0 + Duration::minutes(20), Some("url2"), h2, None),
            Err(DropReason::NearDuplicateContent)
        );
        // Same headline for a different symbol is allowed
        assert_eq!(
            gate.check_and_record("AMD", t0 + Duration::minutes(20), Some("url1"), h1, None),
            Ok(())
        );
        // After 25h the window expires and new coverage is admitted again
        assert_eq!(
            gate.check_and_record("NVDA", t0 + Duration::hours(25), Some("url1"), h1, None),
            Ok(())
        );
    }

    #[test]
    fn enforces_per_author_hourly_cap() {
        let mut gate = QualityGate::new(false, 1);
        let t0 = Utc.with_ymd_and_hms(2026, 8, 22, 12, 5, 0).unwrap();

        assert_eq!(
            gate.check_and_record("NVDA", t0, None, None, Some("author_a")),
            Ok(())
        );
        // Second post by same author in same hour -> capped
        assert_eq!(
            gate.check_and_record(
                "NVDA",
                t0 + Duration::minutes(15),
                None,
                None,
                Some("author_a")
            ),
            Err(DropReason::AuthorRateCap)
        );
        // Next hour -> admitted again
        assert_eq!(
            gate.check_and_record(
                "NVDA",
                t0 + Duration::hours(1),
                None,
                None,
                Some("author_a")
            ),
            Ok(())
        );
    }
}
