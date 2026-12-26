use once_cell::sync::Lazy;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::HashSet;

static URL_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)https?://\S+|www\.\S+").expect("valid url regex"));

static USERNAME_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"@\w+").expect("valid username regex"));

static WHITESPACE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\s+").expect("valid whitespace regex"));

static CASHTAG_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\$([A-Za-z]{1,6})\b").expect("valid cashtag regex"));

static SENTENCE_SPLIT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?:[.!?;]+(?:\s+|$)|\n+)").expect("valid sentence regex"));

static CLAUSE_SPLIT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:,\s+(?:while|whereas|but|and|yet|as)\s+|\s+(?:while|whereas|but|versus|vs\.?|instead\s+of|rather\s+than|and\s+rotating|and\s+buying|and\s+selling|and\s+moving|and\s+switching|to\s+buy|to\s+short)\s+)",
    )
    .expect("valid clause regex")
});

pub const MIN_LENGTH: usize = 3;
/// Maximum 64-bit Hamming distance treated as a near-duplicate syndicated headline/post.
/// For 64-bit SimHash, unrelated texts average ~32 bits (P(d <= 6) < 1e-11), while
/// 1-word wire edits ("- Reuters", "today") typically flip 2..=6 bits.
pub const SIMHASH_DUPLICATE_MAX_DISTANCE: u32 = 6;

pub fn clean_text(raw: &str) -> String {
    let unescaped = html_escape::decode_html_entities(raw);
    let no_urls = URL_RE.replace_all(&unescaped, "http");
    let no_users = USERNAME_RE.replace_all(&no_urls, "@user");
    let clean_ws = WHITESPACE_RE.replace_all(&no_users, " ");
    clean_ws.trim().to_string()
}

pub fn is_valid(text: &str) -> bool {
    text.len() >= MIN_LENGTH
}

fn sha256_prefix(input: &str, hex_chars: usize) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(hex_chars);
    for byte in digest {
        if out.len() >= hex_chars {
            break;
        }
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out.truncate(hex_chars);
    out
}

/// Privacy-safe truncated SHA-256 hash of a platform-scoped author identifier.
pub fn hash_author(platform: &str, raw_author: &str) -> Option<String> {
    let normalized = raw_author.trim().to_lowercase();
    if normalized.is_empty() {
        return None;
    }
    let key = format!("{}:{normalized}", platform.trim().to_lowercase());
    Some(sha256_prefix(&key, 24))
}

/// Normalize a news/article URL (lowercased scheme+host, stripped fragments and
/// common tracking query params) and return its 32-char SHA-256 hex digest.
pub fn hash_canonical_url(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let (base, query_opt) = match without_frag.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (without_frag, None),
    };
    let (scheme, rest) = base.split_once("://")?;
    let (host, path) = match rest.split_once('/') {
        Some((h, p)) => (h, p.trim_end_matches('/')),
        None => (rest, ""),
    };
    let host_norm = host.trim().to_lowercase();
    if host_norm.is_empty() {
        return None;
    }
    let scheme_norm = scheme.trim().to_lowercase();

    let mut kept_params: Vec<&str> = query_opt
        .unwrap_or("")
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter(|pair| {
            let key = pair.split('=').next().unwrap_or("").to_lowercase();
            !(key.starts_with("utm_")
                || matches!(
                    key.as_str(),
                    "fbclid"
                        | "gclid"
                        | "ref"
                        | "source"
                        | "ncid"
                        | "sr_share"
                        | "s"
                        | "guccounter"
                        | "guce_referrer"
                        | "guce_referrer_sig"
                ))
        })
        .collect();
    kept_params.sort_unstable();

    let canonical = if kept_params.is_empty() {
        format!("{scheme_norm}://{host_norm}/{path}")
    } else {
        format!(
            "{scheme_norm}://{host_norm}/{path}?{}",
            kept_params.join("&")
        )
    };
    Some(sha256_prefix(&canonical, 32))
}

#[inline]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Deterministic 64-bit word-shingle SimHash over normalized post text for
/// cross-platform syndication and near-duplicate suppression.
pub fn compute_simhash(text: &str) -> Option<i64> {
    let tokens: Vec<String> = text
        .split_whitespace()
        .filter_map(|raw| {
            let lower = raw.to_lowercase();
            if lower.starts_with("http") || lower.starts_with('@') {
                return None;
            }
            let cleaned: String = lower
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect();
            (cleaned.len() >= 2).then_some(cleaned)
        })
        .collect();

    if tokens.len() < 3 {
        return None;
    }

    let mut weights = [0i32; 64];
    for tok in &tokens {
        let h = fnv1a_64(tok.as_bytes());
        for (bit, slot) in weights.iter_mut().enumerate() {
            if (h >> bit) & 1 == 1 {
                *slot += 2;
            } else {
                *slot -= 2;
            }
        }
    }
    for pair in tokens.windows(2) {
        let bigram = format!("{} {}", pair[0], pair[1]);
        let h = fnv1a_64(bigram.as_bytes());
        for (bit, slot) in weights.iter_mut().enumerate() {
            if (h >> bit) & 1 == 1 {
                *slot += 1;
            } else {
                *slot -= 1;
            }
        }
    }

    let mut fingerprint: u64 = 0;
    for (bit, &w) in weights.iter().enumerate() {
        if w > 0 {
            fingerprint |= 1u64 << bit;
        }
    }
    Some(fingerprint as i64)
}

/// Hamming distance between two 64-bit SimHash fingerprints.
#[inline]
pub fn simhash_distance(a: i64, b: i64) -> u32 {
    ((a as u64) ^ (b as u64)).count_ones()
}

/// Dedicated news platforms scored by FinBERT and weighted by publisher tier.
pub const NEWS_PLATFORMS: &[&str] = &["finnhub", "alpaca", "press_wire", "yahoo_rss", "sec_edgar"];

/// Primary corporate disclosure & regulatory filing feeds (`press_wire`, `sec_edgar`).
pub const PRIMARY_DISCLOSURE_PLATFORMS: &[&str] = &["press_wire", "sec_edgar"];

/// Syndicated financial news wires (`finnhub`, `alpaca`, `yahoo_rss`).
pub const SYNDICATED_NEWS_PLATFORMS: &[&str] = &["finnhub", "alpaca", "yahoo_rss"];

/// Returns `true` when `platform` is a news or primary-filing feed scored by FinBERT.
#[inline]
pub fn is_news_platform(platform: &str) -> bool {
    NEWS_PLATFORMS.contains(&platform)
}

/// Returns `true` when `platform` is a primary corporate disclosure or regulatory filing feed.
#[inline]
pub fn is_primary_disclosure_platform(platform: &str) -> bool {
    PRIMARY_DISCLOSURE_PLATFORMS.contains(&platform)
}

/// Returns `true` when `platform` is a syndicated financial news wire.
#[inline]
pub fn is_syndicated_news_platform(platform: &str) -> bool {
    SYNDICATED_NEWS_PLATFORMS.contains(&platform)
}

/// Classify a news publisher string into a credibility tier:
/// - `1`: Primary financial wires & regulatory filings (Reuters, Bloomberg, WSJ, Dow Jones, FT, AP, SEC, Nikkei)
/// - `2`: Major financial press & official release wires (CNBC, MarketWatch, Barron's, Seeking Alpha, Business Wire, etc.)
/// - `3`: Aggregators, retail syndicates, recap blogs, or unknown publisher
pub fn classify_news_source_tier(publisher: Option<&str>) -> i16 {
    let Some(raw) = publisher else {
        return 3;
    };
    let lower = raw.trim().to_lowercase();
    if lower.is_empty() {
        return 3;
    }

    const TIER_1: &[&str] = &[
        "reuters",
        "bloomberg",
        "wall street journal",
        "wsj",
        "dow jones",
        "financial times",
        "associated press",
        "ap news",
        "sec.gov",
        "edgar",
        "nikkei",
    ];
    if TIER_1.iter().any(|needle| lower.contains(needle)) {
        return 1;
    }

    const TIER_2: &[&str] = &[
        "cnbc",
        "marketwatch",
        "barron",
        "yahoo",
        "investor's business daily",
        "investors business daily",
        "seeking alpha",
        "techcrunch",
        "the information",
        "semianalysis",
        "business wire",
        "businesswire",
        "globenewswire",
        "pr newswire",
        "prnewswire",
        "accesswire",
        "investing.com",
        "forbes",
        "fortune",
        "morningstar",
        "thestreet",
        "tipranks",
    ];
    if TIER_2.iter().any(|needle| lower.contains(needle)) {
        return 2;
    }

    3
}

/// Weight multiplier for a news source tier (used alongside capped log-engagement for social).
#[inline]
pub fn news_source_tier_weight(tier: Option<i16>) -> f64 {
    match tier {
        Some(1) => 3.0,
        Some(2) => 1.8,
        _ => 1.0,
    }
}

/// Count distinct `$TICKER` cashtags present in text.
pub fn distinct_cashtag_count(text: &str) -> usize {
    let mut seen = HashSet::new();
    for cap in CASHTAG_RE.captures_iter(text) {
        if let Some(m) = cap.get(1) {
            seen.insert(m.as_str().to_ascii_uppercase());
        }
    }
    seen.len()
}

fn contains_term_boundary(haystack_lower: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return false;
    }
    let bytes = haystack_lower.as_bytes();
    let mut offset = 0;
    while let Some(pos) = haystack_lower[offset..].find(needle_lower) {
        let start = offset + pos;
        let end = start + needle_lower.len();
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

fn mentions_target(segment: &str, symbol_lower: &str, keywords_lower: &[String]) -> bool {
    let lower = segment.to_lowercase();
    if lower.contains(&format!("${symbol_lower}")) || contains_term_boundary(&lower, symbol_lower) {
        return true;
    }
    keywords_lower
        .iter()
        .any(|kw| contains_term_boundary(&lower, kw))
}

/// Extract the target-symbol sentence/clause window from a multi-ticker post so
/// comparative posts (e.g. "Dumping $INTC and rotating into $NVDA") do not give
/// opposing symbols the same document-level sentiment score.
///
/// Returns `None` when the post only discusses one symbol or no narrower target
/// segment can be cleanly isolated.
pub fn extract_targeted_text(
    text: &str,
    symbol: &str,
    keywords: &[String],
    matched_symbol_count: u8,
) -> Option<String> {
    if matched_symbol_count < 2 && distinct_cashtag_count(text) < 2 {
        return None;
    }
    let symbol_lower = symbol.trim().to_lowercase();
    if symbol_lower.is_empty() {
        return None;
    }
    let keywords_lower: Vec<String> = keywords
        .iter()
        .map(|k| k.trim().to_lowercase())
        .filter(|k| !k.is_empty())
        .collect();

    let sentences: Vec<&str> = SENTENCE_SPLIT_RE
        .split(text)
        .map(str::trim)
        .filter(|s| s.len() >= MIN_LENGTH)
        .collect();

    let mut targeted_segments: Vec<&str> = Vec::new();
    for sentence in sentences {
        if !mentions_target(sentence, &symbol_lower, &keywords_lower) {
            continue;
        }
        // If this single sentence still references multiple cashtags/symbols, split on
        // contrastive/comparative clauses and keep only the clause mentioning our target.
        let clauses: Vec<&str> = CLAUSE_SPLIT_RE
            .split(sentence)
            .map(str::trim)
            .filter(|c| c.len() >= MIN_LENGTH)
            .collect();
        if clauses.len() >= 2 {
            let matching_clauses: Vec<&str> = clauses
                .into_iter()
                .filter(|c| mentions_target(c, &symbol_lower, &keywords_lower))
                .collect();
            if !matching_clauses.is_empty() {
                targeted_segments.extend(matching_clauses);
                continue;
            }
        }
        targeted_segments.push(sentence);
    }

    if targeted_segments.is_empty() {
        return None;
    }
    let joined = targeted_segments.join(". ");
    if joined.len() >= MIN_LENGTH && joined.len() < text.trim().len() {
        Some(joined)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clean_text_html_urls_usernames() {
        let raw =
            "Check out &quot;NVDA&quot; at https://example.com/chart! CC @trader_joe &amp; @alex";
        let cleaned = clean_text(raw);
        assert_eq!(cleaned, "Check out \"NVDA\" at http CC @user & @user");
    }

    #[test]
    fn test_clean_text_whitespace() {
        let raw = "  Multiple    spaces   \n and  newlines  ";
        let cleaned = clean_text(raw);
        assert_eq!(cleaned, "Multiple spaces and newlines");
    }

    #[test]
    fn test_is_valid() {
        assert!(is_valid("AAPL"));
        assert!(is_valid("123"));
        assert!(!is_valid("a"));
        assert!(!is_valid("hi"));
    }

    #[test]
    fn hash_author_and_url_are_deterministic_and_strip_tracking() {
        assert_eq!(
            hash_author("bluesky", " Alice.Bsky.Social "),
            hash_author("bluesky", "alice.bsky.social")
        );
        assert_ne!(
            hash_author("bluesky", "alice"),
            hash_author("stocktwits", "alice")
        );
        assert_eq!(hash_author("bluesky", "   "), None);

        let a = hash_canonical_url("https://Reuters.com/tech/nvda-beats/?utm_source=x&id=42#top");
        let b = hash_canonical_url("https://reuters.com/tech/nvda-beats?id=42&fbclid=abc");
        assert!(a.is_some());
        assert_eq!(a, b);
    }

    #[test]
    fn simhash_detects_near_duplicate_syndication() {
        let h1 = compute_simhash(
            "Nvidia beats quarterly revenue estimates on surging AI data center chip demand",
        )
        .unwrap();
        let h2 = compute_simhash(
            "Nvidia beats quarterly revenue estimates on surging AI data center chip demand today",
        )
        .unwrap();
        let h3 = compute_simhash(
            "Federal Reserve holds interest rates steady amid persistent housing inflation data",
        )
        .unwrap();

        assert!(simhash_distance(h1, h2) <= 6);
        assert!(simhash_distance(h1, h3) > 10);
        assert_eq!(simhash_distance(h1, h1), 0);
    }

    #[test]
    fn source_tier_classifies_wires_vs_aggregators() {
        assert_eq!(classify_news_source_tier(Some("Reuters")), 1);
        assert_eq!(classify_news_source_tier(Some("Bloomberg News")), 1);
        assert_eq!(classify_news_source_tier(Some("SEC EDGAR")), 1);
        assert_eq!(classify_news_source_tier(Some("CNBC")), 2);
        assert_eq!(classify_news_source_tier(Some("Seeking Alpha")), 2);
        assert_eq!(classify_news_source_tier(Some("Business Wire")), 2);
        assert_eq!(classify_news_source_tier(Some("GlobeNewswire")), 2);
        assert_eq!(classify_news_source_tier(Some("PR Newswire")), 2);
        assert_eq!(classify_news_source_tier(Some("Benzinga")), 3);
        assert_eq!(classify_news_source_tier(None), 3);

        for p in ["finnhub", "alpaca", "press_wire", "yahoo_rss", "sec_edgar"] {
            assert!(is_news_platform(p), "expected {p} to be a news platform");
        }
        for p in ["press_wire", "sec_edgar"] {
            assert!(is_primary_disclosure_platform(p));
            assert!(!is_syndicated_news_platform(p));
        }
        for p in ["finnhub", "alpaca", "yahoo_rss"] {
            assert!(is_syndicated_news_platform(p));
            assert!(!is_primary_disclosure_platform(p));
        }
        for p in ["bluesky", "stocktwits", "reddit"] {
            assert!(!is_news_platform(p), "expected {p} to be social");
            assert!(!is_primary_disclosure_platform(p));
            assert!(!is_syndicated_news_platform(p));
        }
    }

    #[test]
    fn extract_targeted_text_isolates_opposing_multi_ticker_clauses() {
        let comparative = "Dumping $INTC and rotating into $NVDA!";
        let intc = extract_targeted_text(comparative, "INTC", &["Intel".into()], 2).unwrap();
        let nvda = extract_targeted_text(comparative, "NVDA", &["Nvidia".into()], 2).unwrap();
        assert!(intc.contains("Dumping") && intc.contains("$INTC") && !intc.contains("$NVDA"));
        assert!(nvda.contains("$NVDA") && !nvda.contains("$INTC"));

        let contrasting =
            "$AMD surged 4% after strong guidance, while $INTC tumbled on foundry delays.";
        let amd = extract_targeted_text(contrasting, "AMD", &[], 2).unwrap();
        let intc2 = extract_targeted_text(contrasting, "INTC", &[], 2).unwrap();
        assert!(amd.contains("surged") && !amd.contains("tumbled"));
        assert!(intc2.contains("tumbled") && !intc2.contains("surged"));

        // Single-ticker post returns None so full text is scored
        assert_eq!(
            extract_targeted_text("$NVDA earnings beat expectations cleanly", "NVDA", &[], 1),
            None
        );

        // Decimals and percentages must not split sentences mid-clause
        let decimals = "$NVDA jumped 12.5% after beating EPS of $0.81, while $INTC dropped 8.2%.";
        let nvda_dec = extract_targeted_text(decimals, "NVDA", &[], 2).unwrap();
        let intc_dec = extract_targeted_text(decimals, "INTC", &[], 2).unwrap();
        assert!(
            nvda_dec.contains("12.5%") && nvda_dec.contains("$0.81") && !nvda_dec.contains("$INTC")
        );
        assert!(intc_dec.contains("8.2%") && !intc_dec.contains("$NVDA"));
    }
}
