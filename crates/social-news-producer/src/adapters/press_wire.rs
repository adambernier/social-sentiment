//! Zero-dependency RSS 2.0 / Atom press release wire adapter.
//!
//! Parses official press release feeds (GlobeNewswire, Business Wire, PR Newswire,
//! and per-symbol Yahoo Finance RSS) into normalized `RawPost` items published under
//! the dedicated `"press_wire"` news platform so FinBERT scores them directly.

use chrono::{DateTime, Utc};
use social_sentiment_core::{
    cleaner::{distinct_cashtag_count, hash_canonical_url},
    schemas::RawPost,
    symbols::SymbolConfig,
};

use crate::raw_post;

/// Default free general-purpose press release wire RSS feeds.
/// Override at runtime via comma-separated `PRESS_WIRE_RSS_URLS`.
pub fn default_general_rss_urls() -> Vec<String> {
    vec![
        "https://www.globenewswire.com/RssFeed/subjectcode/14-Earnings%20Announcements/feedTitle/GlobeNewswire%20-%20Earnings%20Announcements".to_owned(),
        "https://www.globenewswire.com/RssFeed/subjectcode/27-Mergers%20and%20Acquisitions/feedTitle/GlobeNewswire%20-%20Mergers%20and%20Acquisitions".to_owned(),
        "https://www.globenewswire.com/RssFeed/subjectcode/15-Contracts%20and%20Agreements/feedTitle/GlobeNewswire%20-%20Contracts%20and%20Agreements".to_owned(),
        "https://www.globenewswire.com/RssFeed/industry/9576-Semiconductors/feedTitle/GlobeNewswire%20-%20Semiconductors".to_owned(),
        "https://www.globenewswire.com/RssFeed/industry/4577-Pharmaceuticals/feedTitle/GlobeNewswire%20-%20Pharmaceuticals".to_owned(),
        "https://feed.businesswire.com/rss/home/?rss=G1QFDERJXkJeGVtXWA==".to_owned(),
        "https://www.prnewswire.com/rss/news-releases-list.rss".to_owned(),
    ]
}

/// Build the per-symbol Yahoo Finance headline RSS URL.
pub fn yahoo_symbol_rss_url(symbol: &str) -> String {
    let sym = symbol.trim().to_ascii_uppercase();
    format!("https://feeds.finance.yahoo.com/rss/2.0/headline?s={sym}&region=US&lang=en-US")
}

/// Parse an RSS 2.0 or Atom XML feed into deduplicated `RawPost` rows for tracked symbols.
pub fn parse_rss_feed(
    xml: &str,
    feed_url: &str,
    symbols: &[SymbolConfig],
    target_symbol: Option<&SymbolConfig>,
    seen: impl Fn(&str) -> bool,
    now: DateTime<Utc>,
) -> Vec<RawPost> {
    let items = extract_feed_items(xml);
    if items.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    for item in items {
        let title = clean_xml_fragment(&item.title);
        let summary = clean_xml_fragment(&item.summary);
        if title.is_empty() && summary.is_empty() {
            continue;
        }
        let text = if summary.is_empty() {
            title.clone()
        } else if title.is_empty() || summary.starts_with(&title) {
            summary.clone()
        } else {
            format!("{title}. {summary}")
        };

        let capped_text = truncate_chars(&text, 900);
        let capped_headline = (!title.is_empty()).then(|| truncate_chars(&title, 220));
        let publisher = infer_publisher(
            item.source.as_deref(),
            feed_url,
            item.link.as_deref(),
            &capped_text,
        );
        let canonical_url_hash = item.link.as_deref().and_then(hash_canonical_url);
        let dedup_digest = canonical_url_hash
            .clone()
            .unwrap_or_else(|| stable_hex_hash(&format!("{title}|{publisher}")));
        let timestamp = item
            .published
            .as_deref()
            .and_then(parse_feed_datetime)
            .unwrap_or(now);

        let matched_targets: Vec<&SymbolConfig> = if let Some(sym) = target_symbol {
            // Per-symbol Yahoo Finance feeds can occasionally carry unrelated sector roundups;
            // still accept when the matcher matches or when the headline directly carries text.
            if sym.matcher().matches(&capped_text) {
                vec![sym]
            } else {
                Vec::new()
            }
        } else {
            symbols
                .iter()
                .filter(|s| s.matcher().matches(&capped_text))
                .collect()
        };

        if matched_targets.is_empty() {
            continue;
        }

        let matched_count = matched_targets
            .len()
            .max(distinct_cashtag_count(&capped_text))
            .clamp(1, 255) as u8;

        let is_yahoo_syndicated =
            target_symbol.is_some() || feed_url.to_ascii_lowercase().contains("finance.yahoo.com");
        let platform = if is_yahoo_syndicated {
            "yahoo_rss"
        } else {
            "press_wire"
        };

        for sym in matched_targets {
            let post_id = format!(
                "{platform}_{}_{}",
                sym.symbol,
                &dedup_digest[..dedup_digest.len().min(20)]
            );
            if seen(&post_id) {
                continue;
            }
            let mut rp = raw_post(
                post_id,
                &sym.symbol,
                platform,
                capped_text.clone(),
                timestamp,
                1,
                now,
            );
            rp.source_publisher = Some(publisher.clone());
            rp.canonical_url_hash = canonical_url_hash.clone();
            rp.headline = capped_headline.clone();
            rp.matched_symbol_count = matched_count;
            out.push(rp);
        }
    }
    out
}

/// Infer a canonical publisher name recognized by `classify_news_source_tier`.
pub fn infer_publisher(
    raw_source: Option<&str>,
    feed_url: &str,
    link: Option<&str>,
    text: &str,
) -> String {
    let candidates = [raw_source.unwrap_or(""), link.unwrap_or(""), feed_url, text];
    for c in candidates {
        let lower = c.to_ascii_lowercase();
        if lower.contains("reuters") {
            return "Reuters".to_owned();
        }
        if lower.contains("bloomberg") {
            return "Bloomberg".to_owned();
        }
        if lower.contains("wall street journal") || lower.contains("wsj.com") {
            return "Wall Street Journal".to_owned();
        }
        if lower.contains("cnbc") {
            return "CNBC".to_owned();
        }
        if lower.contains("businesswire") || lower.contains("business wire") {
            return "Business Wire".to_owned();
        }
        if lower.contains("globenewswire") || lower.contains("globe newswire") {
            return "GlobeNewswire".to_owned();
        }
        if lower.contains("prnewswire") || lower.contains("pr newswire") {
            return "PR Newswire".to_owned();
        }
        if lower.contains("accesswire") {
            return "Accesswire".to_owned();
        }
        if lower.contains("barron") {
            return "Barron's".to_owned();
        }
        if lower.contains("marketwatch") {
            return "MarketWatch".to_owned();
        }
        if lower.contains("seeking alpha") || lower.contains("seekingalpha") {
            return "Seeking Alpha".to_owned();
        }
        if lower.contains("yahoo") {
            return "Yahoo Finance".to_owned();
        }
    }
    if let Some(src) = raw_source.map(str::trim).filter(|s| !s.is_empty()) {
        return truncate_chars(src, 64);
    }
    "Press Wire".to_owned()
}

#[derive(Debug, Default)]
struct FeedItem {
    title: String,
    summary: String,
    link: Option<String>,
    published: Option<String>,
    source: Option<String>,
}

fn extract_feed_items(xml: &str) -> Vec<FeedItem> {
    let mut blocks = extract_blocks(xml, "item");
    if !blocks.is_empty() {
        return blocks
            .drain(..)
            .map(|b| FeedItem {
                title: extract_first_tag(b, &["title"]).unwrap_or_default(),
                summary: extract_first_tag(b, &["description", "content:encoded"])
                    .unwrap_or_default(),
                link: extract_first_tag(b, &["link"]).map(|s| unwrap_cdata(&s).trim().to_owned()),
                published: extract_first_tag(b, &["pubDate", "dc:date"]),
                source: extract_first_tag(b, &["source", "dc:creator"]),
            })
            .collect();
    }

    extract_blocks(xml, "entry")
        .into_iter()
        .map(|b| FeedItem {
            title: extract_first_tag(b, &["title"]).unwrap_or_default(),
            summary: extract_first_tag(b, &["summary", "content"]).unwrap_or_default(),
            link: extract_atom_link(b).or_else(|| extract_first_tag(b, &["id"])),
            published: extract_first_tag(b, &["published", "updated"]),
            source: extract_first_tag(b, &["name", "author"]),
        })
        .collect()
}

fn extract_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(pos) = rest.find(&open) {
        let after_open = &rest[pos + open.len()..];
        let next_ch = after_open.chars().next();
        if !matches!(next_ch, Some('>' | ' ' | '\t' | '\n' | '\r')) {
            rest = after_open;
            continue;
        }
        let Some(gt) = after_open.find('>') else {
            break;
        };
        let body_start = &after_open[gt + 1..];
        let Some(end_pos) = body_start.find(&close) else {
            break;
        };
        out.push(&body_start[..end_pos]);
        rest = &body_start[end_pos + close.len()..];
    }
    out
}

fn extract_first_tag(block: &str, tags: &[&str]) -> Option<String> {
    for tag in tags {
        if let Some(val) = extract_blocks(block, tag).into_iter().next() {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn extract_atom_link(block: &str) -> Option<String> {
    let mut rest = block;
    while let Some(pos) = rest.find("<link") {
        let after = &rest[pos + 5..];
        let Some(gt) = after.find('>') else {
            break;
        };
        let attrs = &after[..gt];
        if let Some(href_pos) = attrs.find("href=") {
            let q_start = &attrs[href_pos + 5..];
            let quote = q_start.chars().next()?;
            if quote == '"' || quote == '\'' {
                let inner = &q_start[1..];
                if let Some(end_q) = inner.find(quote) {
                    let url = inner[..end_q].trim();
                    if !url.is_empty() {
                        return Some(url.to_owned());
                    }
                }
            }
        }
        rest = &after[gt + 1..];
    }
    None
}

fn unwrap_cdata(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix("<![CDATA[") {
        if let Some(clean) = inner.strip_suffix("]]>") {
            return clean;
        }
    }
    trimmed
}

fn clean_xml_fragment(raw: &str) -> String {
    let un_cdata = unwrap_cdata(raw);
    let decoded = decode_entities(un_cdata);
    let no_html = strip_html_tags(&decoded);
    let decoded_again = decode_entities(&no_html);
    decoded_again
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn decode_entities(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&#8217;", "'")
        .replace("&#8216;", "'")
        .replace("&#8220;", "\"")
        .replace("&#8221;", "\"")
        .replace("&#8211;", "-")
        .replace("&#8212;", "-")
}

fn parse_feed_datetime(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = unwrap_cdata(raw).trim();
    if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    None
}

fn stable_hex_hash(input: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in input.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_owned()
    } else {
        s.chars().take(max_chars).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_symbols() -> Vec<SymbolConfig> {
        vec![
            SymbolConfig {
                symbol: "NVDA".to_owned(),
                keywords: vec!["Nvidia".to_owned()],
                future: Some("NQ=F".to_owned()),
                sector: Some("XLK".to_owned()),
                require_uppercase: true,
                require_cashtag: false,
                block_phrases: Vec::new(),
            },
            SymbolConfig {
                symbol: "LLY".to_owned(),
                keywords: vec!["Eli Lilly".to_owned(), "Zepbound".to_owned()],
                future: Some("ES=F".to_owned()),
                sector: Some("XLV".to_owned()),
                require_uppercase: true,
                require_cashtag: false,
                block_phrases: Vec::new(),
            },
        ]
    }

    #[test]
    fn parses_rss2_wire_feed_matches_symbols_and_infers_publisher() {
        let xml = r#"
        <rss version="2.0"><channel>
          <item>
            <title><![CDATA[Eli Lilly Reports Strong Zepbound Demand &amp; Raises Guidance]]></title>
            <link>https://www.businesswire.com/news/home/20261224001?utm_source=rss</link>
            <description><![CDATA[<p>Eli Lilly announced record quarter sales.</p>]]></description>
            <pubDate>Thu, 24 Dec 2026 13:00:00 +0000</pubDate>
          </item>
          <item>
            <title>Unrelated Bakery Opens Third Location</title>
            <link>https://www.businesswire.com/news/home/20261224002</link>
            <description>Fresh croissants every morning.</description>
            <pubDate>Thu, 24 Dec 2026 13:05:00 +0000</pubDate>
          </item>
        </channel></rss>
        "#;
        let now = Utc::now();
        let posts = parse_rss_feed(
            xml,
            "https://feed.businesswire.com/rss/home/",
            &test_symbols(),
            None,
            |_| false,
            now,
        );
        assert_eq!(posts.len(), 1);
        let p = &posts[0];
        assert_eq!(p.platform, "press_wire");
        assert_eq!(p.symbol, "LLY");
        assert_eq!(p.source_publisher.as_deref(), Some("Business Wire"));
        assert!(p.text.contains("Zepbound"));
        assert!(p.text.contains("record quarter sales"));
        assert!(!p.text.contains("<p>"));
        assert!(p.canonical_url_hash.is_some());
        assert_eq!(p.timestamp.to_rfc3339(), "2026-12-24T13:00:00+00:00");

        // Second pass with seen predicate deduplicates cleanly.
        let id = p.id.clone();
        let deduped = parse_rss_feed(
            xml,
            "https://feed.businesswire.com/rss/home/",
            &test_symbols(),
            None,
            |cand| cand == id,
            now,
        );
        assert!(deduped.is_empty());
    }

    #[test]
    fn parses_atom_globenewswire_entry() {
        let xml = r#"
        <feed xmlns="http://www.w3.org/2005/Atom">
          <entry>
            <title>Nvidia Announces Next-Gen AI Supply Agreement</title>
            <link rel="alternate" href="https://www.globenewswire.com/news-release/2026/12/24/nvda"/>
            <summary>Expanded foundry partnership boosts FY2027 capacity.</summary>
            <published>2026-12-24T14:15:00Z</published>
            <source><name>GlobeNewswire</name></source>
          </entry>
        </feed>
        "#;
        let posts = parse_rss_feed(
            xml,
            "https://www.globenewswire.com/RssFeed/industry/9576-Semiconductors",
            &test_symbols(),
            None,
            |_| false,
            Utc::now(),
        );
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].symbol, "NVDA");
        assert_eq!(posts[0].source_publisher.as_deref(), Some("GlobeNewswire"));
        assert_eq!(
            posts[0].headline.as_deref(),
            Some("Nvidia Announces Next-Gen AI Supply Agreement")
        );
    }

    #[test]
    fn yahoo_symbol_rss_filters_by_target_symbol_matcher() {
        let xml = r#"
        <rss version="2.0"><channel>
          <item>
            <title>NVDA edges higher on Blackwell demand</title>
            <link>https://finance.yahoo.com/news/nvda-blackwell-123.html</link>
            <description>Analysts lift targets.</description>
            <pubDate>Thu, 24 Dec 2026 14:30:00 +0000</pubDate>
          </item>
          <item>
            <title>Gold miners rally on weaker dollar</title>
            <link>https://finance.yahoo.com/news/gold-miners-456.html</link>
            <description>Macro roundup.</description>
            <pubDate>Thu, 24 Dec 2026 14:31:00 +0000</pubDate>
          </item>
        </channel></rss>
        "#;
        let syms = test_symbols();
        let posts = parse_rss_feed(
            xml,
            &yahoo_symbol_rss_url("NVDA"),
            &syms,
            Some(&syms[0]),
            |_| false,
            Utc::now(),
        );
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].platform, "yahoo_rss");
        assert!(posts[0].id.starts_with("yahoo_rss_NVDA_"));
        assert_eq!(posts[0].symbol, "NVDA");
        assert_eq!(posts[0].source_publisher.as_deref(), Some("Yahoo Finance"));
    }
}
