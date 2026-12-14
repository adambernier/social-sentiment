//! SEC EDGAR adapter for primary-source Form 4 (insider transactions), Form 8-K / 6-K
//! (material corporate events), and 424B5 / S-3 (equity offering / dilution) filings.
//!
//! Uses only official, free, unauthenticated SEC endpoints:
//! - `https://www.sec.gov/files/company_tickers.json`
//! - `https://data.sec.gov/submissions/CIK{cik10}.json`
//! - `https://www.sec.gov/Archives/edgar/data/{cik_int}/{acc_no_dashes}/{raw_xml}`

use std::collections::HashMap;

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use serde_json::Value;
use social_sentiment_core::repository::SecFiling;

pub const SEC_COMPANY_TICKERS_URL: &str = "https://www.sec.gov/files/company_tickers.json";

/// Returns whether a filing form type is tracked for catalyst, insider, or dilution analysis.
pub fn is_tracked_form(form: &str) -> bool {
    matches!(
        form.trim().to_ascii_uppercase().as_str(),
        "4" | "4/A" | "8-K" | "8-K/A" | "6-K" | "6-K/A" | "424B5" | "S-3" | "S-3ASR" | "S-3/A"
    )
}

/// Returns true when the form is a Form 4 / Form 4 amendment whose XML should be parsed.
pub fn is_form4(form: &str) -> bool {
    matches!(form.trim().to_ascii_uppercase().as_str(), "4" | "4/A")
}

/// Parse SEC `company_tickers.json` into an uppercase `SYMBOL -> 10-digit CIK` map.
pub fn parse_company_tickers(bytes: &[u8]) -> Result<HashMap<String, String>> {
    let root: Value =
        serde_json::from_slice(bytes).context("invalid JSON in SEC company_tickers.json")?;
    let mut map = HashMap::new();
    let Some(obj) = root.as_object() else {
        return Ok(map);
    };
    for entry in obj.values() {
        let Some(ticker) = entry.get("ticker").and_then(Value::as_str) else {
            continue;
        };
        let ticker = ticker.trim().to_ascii_uppercase();
        if ticker.is_empty() {
            continue;
        }
        let cik_num = match entry.get("cik_str") {
            Some(Value::Number(n)) => n.as_u64(),
            Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
            _ => None,
        };
        if let Some(cik) = cik_num {
            map.insert(ticker, format!("{cik:010}"));
        }
    }
    Ok(map)
}

/// Build the `data.sec.gov` submissions JSON URL for a 10-digit zero-padded CIK.
pub fn submissions_url(cik10: &str) -> String {
    format!("https://data.sec.gov/submissions/CIK{cik10}.json")
}

/// Strip leading SEC XSLT stylesheet directories (e.g. `xslF345X05/form4.xml` -> `form4.xml`)
/// so automated downloads retrieve the raw XML rather than rendered HTML.
pub fn raw_xml_document_path(primary_doc: &str) -> String {
    let trimmed = primary_doc.trim().trim_start_matches('/');
    if let Some((first, rest)) = trimmed.split_once('/') {
        if first.to_ascii_lowercase().starts_with("xsl") && !rest.is_empty() {
            return rest.to_owned();
        }
    }
    trimmed.to_owned()
}

/// Build a direct SEC Archives URL for a filing document.
pub fn archive_document_url(cik10: &str, accession_number: &str, document: &str) -> String {
    let cik_int = cik10.trim_start_matches('0');
    let cik_part = if cik_int.is_empty() { "0" } else { cik_int };
    let acc_nodash = accession_number.replace('-', "");
    let doc = document.trim().trim_start_matches('/');
    format!("https://www.sec.gov/Archives/edgar/data/{cik_part}/{acc_nodash}/{doc}")
}

/// Parse SEC `submissions/CIK{cik10}.json` (`filings.recent`) into normalized `SecFiling` rows
/// with `accepted_at >= cutoff`.
pub fn parse_submissions(
    bytes: &[u8],
    symbol: &str,
    cik10: &str,
    cutoff: DateTime<Utc>,
) -> Result<Vec<SecFiling>> {
    let root: Value = serde_json::from_slice(bytes).context("invalid JSON in SEC submissions")?;
    let Some(recent) = root
        .get("filings")
        .and_then(|f| f.get("recent"))
        .and_then(Value::as_object)
    else {
        return Ok(Vec::new());
    };

    let accessions = json_str_array(recent.get("accessionNumber"));
    let filing_dates = json_str_array(recent.get("filingDate"));
    let acceptances = json_str_array(recent.get("acceptanceDateTime"));
    let forms = json_str_array(recent.get("form"));
    let primary_docs = json_str_array(recent.get("primaryDocument"));
    let descriptions = json_str_array(recent.get("primaryDocDescription"));
    let items_col = recent.get("items").and_then(Value::as_array);

    let n = accessions.len().min(forms.len()).min(filing_dates.len());
    let sym = symbol.trim().to_ascii_uppercase();
    let mut out = Vec::new();

    for i in 0..n {
        let form = forms[i].trim();
        if !is_tracked_form(form) {
            continue;
        }
        let accession = accessions[i].trim();
        if accession.is_empty() {
            continue;
        }
        let Ok(filing_date) = NaiveDate::parse_from_str(filing_dates[i].trim(), "%Y-%m-%d") else {
            continue;
        };
        let acceptance_raw = acceptances.get(i).map(String::as_str).unwrap_or("");
        let accepted_at = parse_acceptance_datetime(acceptance_raw, filing_date);
        if accepted_at < cutoff {
            continue;
        }

        let primary_doc = primary_docs
            .get(i)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let primary_doc_description = descriptions
            .get(i)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        let items = items_col
            .and_then(|arr| arr.get(i))
            .map(parse_items_cell)
            .unwrap_or_default();

        let doc_for_url = primary_doc.as_deref().unwrap_or("");
        let filing_url = if doc_for_url.is_empty() {
            let acc_nodash = accession.replace('-', "");
            let cik_part = cik10.trim_start_matches('0');
            format!(
                "https://www.sec.gov/Archives/edgar/data/{}/{acc_nodash}/{accession}-index.htm",
                if cik_part.is_empty() { "0" } else { cik_part }
            )
        } else {
            archive_document_url(cik10, accession, doc_for_url)
        };

        out.push(SecFiling {
            symbol: sym.clone(),
            accession_number: accession.to_owned(),
            cik: cik10.to_owned(),
            form_type: form.to_ascii_uppercase(),
            filing_date,
            accepted_at,
            items,
            primary_doc,
            primary_doc_description,
            filing_url,
            insider_name: None,
            insider_title: None,
            is_officer: None,
            is_director: None,
            is_ten_percent_owner: None,
            transaction_code: None,
            is_10b5_1: None,
            shares: None,
            price_per_share: None,
            dollar_value: None,
            source: "sec-edgar".to_owned(),
        });
    }

    Ok(out)
}

/// Structured insider details extracted from a Form 4 / 4/A XML document.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Form4Details {
    pub insider_name: Option<String>,
    pub insider_title: Option<String>,
    pub is_officer: Option<bool>,
    pub is_director: Option<bool>,
    pub is_ten_percent_owner: Option<bool>,
    pub transaction_code: Option<String>,
    pub is_10b5_1: Option<bool>,
    pub shares: Option<f64>,
    pub price_per_share: Option<f64>,
    pub dollar_value: Option<f64>,
}

/// Parse a raw SEC Form 4 XML document into structured insider & transaction summary fields.
pub fn parse_form4_xml(xml: &str) -> Form4Details {
    let insider_name = extract_tag_text(xml, "rptOwnerName").map(decode_xml_entities);
    let is_officer = extract_tag_text(xml, "isOfficer").and_then(parse_xml_bool);
    let is_director = extract_tag_text(xml, "isDirector").and_then(parse_xml_bool);
    let is_ten_percent_owner = extract_tag_text(xml, "isTenPercentOwner").and_then(parse_xml_bool);

    let officer_title = extract_tag_text(xml, "officerTitle")
        .map(decode_xml_entities)
        .filter(|s| !s.is_empty());
    let insider_title = officer_title.or_else(|| {
        if is_director == Some(true) {
            Some("Director".to_owned())
        } else if is_ten_percent_owner == Some(true) {
            Some("10% Owner".to_owned())
        } else if is_officer == Some(true) {
            Some("Officer".to_owned())
        } else {
            None
        }
    });

    let mut is_10b5_1 = extract_tag_text(xml, "aff10b5One").and_then(parse_xml_bool);
    if is_10b5_1.is_none() && xml.to_ascii_lowercase().contains("10b5-1") {
        is_10b5_1 = Some(true);
    }

    // Aggregate all `<nonDerivativeTransaction>` blocks by transaction code (`P`, `S`, `M`, `A`, `F`, ...).
    // (total_shares, priced_shares, total_dollar_value)
    let mut by_code: HashMap<String, (f64, f64, f64)> = HashMap::new();
    for block in extract_all_blocks(xml, "nonDerivativeTransaction") {
        let Some(code) = extract_tag_text(block, "transactionCode")
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let shares = extract_nested_value(block, "transactionShares")
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.0);
        let price = extract_nested_value(block, "transactionPricePerShare")
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0);

        let entry = by_code.entry(code).or_insert((0.0, 0.0, 0.0));
        entry.0 += shares;
        if let Some(p) = price {
            entry.1 += shares;
            entry.2 += shares * p;
        }
    }

    // Prioritize open-market purchases (`P`) and open-market sales (`S`) over grants/vesting/exercises.
    let chosen_code = match (by_code.get("P"), by_code.get("S")) {
        (Some(p), Some(s)) => {
            if p.2 >= s.2 && p.0 > 0.0 {
                Some("P".to_owned())
            } else if s.0 > 0.0 {
                Some("S".to_owned())
            } else {
                Some("P".to_owned())
            }
        }
        (Some(_), None) => Some("P".to_owned()),
        (None, Some(_)) => Some("S".to_owned()),
        (None, None) => by_code
            .iter()
            .max_by(|(ca, a), (cb, b)| {
                a.0.partial_cmp(&b.0)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| ca.cmp(cb))
            })
            .map(|(c, _)| c.clone()),
    };

    let (shares, price_per_share, dollar_value) = if let Some(ref code) = chosen_code {
        if let Some(&(tot_shares, priced_shares, tot_dollars)) = by_code.get(code) {
            let s = (tot_shares > 0.0).then_some(tot_shares);
            let avg_p =
                (priced_shares > 0.0 && tot_dollars >= 0.0).then_some(tot_dollars / priced_shares);
            let val = (priced_shares > 0.0 && tot_dollars >= 0.0).then_some(tot_dollars);
            (s, avg_p, val)
        } else {
            (None, None, None)
        }
    } else {
        (None, None, None)
    };

    Form4Details {
        insider_name,
        insider_title,
        is_officer,
        is_director,
        is_ten_percent_owner,
        transaction_code: chosen_code,
        is_10b5_1,
        shares,
        price_per_share,
        dollar_value,
    }
}

/// Apply parsed `Form4Details` onto a `SecFiling` row.
pub fn apply_form4_details(filing: &mut SecFiling, details: Form4Details) {
    filing.insider_name = details.insider_name;
    filing.insider_title = details.insider_title;
    filing.is_officer = details.is_officer;
    filing.is_director = details.is_director;
    filing.is_ten_percent_owner = details.is_ten_percent_owner;
    filing.transaction_code = details.transaction_code;
    filing.is_10b5_1 = details.is_10b5_1;
    filing.shares = details.shares;
    filing.price_per_share = details.price_per_share;
    filing.dollar_value = details.dollar_value;
}

fn json_str_array(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|item| item.as_str().unwrap_or("").to_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn parse_items_cell(val: &Value) -> Vec<String> {
    match val {
        Value::Array(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect(),
        Value::String(s) => s
            .split(',')
            .map(|part| part.trim().to_owned())
            .filter(|part| !part.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_acceptance_datetime(raw: &str, filing_date: NaiveDate) -> DateTime<Utc> {
    let trimmed = raw.trim();
    if !trimmed.is_empty() {
        if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
            return dt.with_timezone(&Utc);
        }
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S") {
            return naive.and_utc();
        }
    }
    // Conservative end-of-session UTC fallback (21:00Z = 16:00/17:00 ET) if acceptanceDateTime is absent
    // so historical alignment never leaks into intraday bars prior to filing day close.
    filing_date
        .and_time(NaiveTime::from_hms_opt(21, 0, 0).expect("valid time"))
        .and_utc()
}

fn parse_xml_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Some(true),
        "0" | "false" | "no" => Some(false),
        _ => None,
    }
}

fn extract_tag_text<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    let text = xml[start..end].trim();
    (!text.is_empty()).then_some(text)
}

fn extract_nested_value<'a>(xml: &'a str, outer_tag: &str) -> Option<&'a str> {
    let inner = extract_tag_text(xml, outer_tag)?;
    extract_tag_text(inner, "value").or(Some(inner))
}

fn extract_all_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut blocks = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel_start) = xml[cursor..].find(&open) {
        let start = cursor + rel_start + open.len();
        let Some(rel_end) = xml[start..].find(&close) else {
            break;
        };
        let end = start + rel_end;
        blocks.push(&xml[start..end]);
        cursor = end + close.len();
    }
    blocks
}

fn decode_xml_entities(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_company_tickers_with_numeric_and_string_ciks() {
        let payload = br#"{
            "0": {"cik_str": 1045810, "ticker": "NVDA", "title": "NVIDIA CORP"},
            "1": {"cik_str": "0000002488", "ticker": "amd", "title": "ADVANCED MICRO DEVICES INC"}
        }"#;
        let map = parse_company_tickers(payload).unwrap();
        assert_eq!(map.get("NVDA").map(String::as_str), Some("0001045810"));
        assert_eq!(map.get("AMD").map(String::as_str), Some("0000002488"));
    }

    #[test]
    fn strips_xslt_prefix_for_raw_form4_xml_download() {
        assert_eq!(
            raw_xml_document_path("xslF345X05/wk-form4_170001.xml"),
            "wk-form4_170001.xml"
        );
        assert_eq!(raw_xml_document_path("form4.xml"), "form4.xml");
        assert_eq!(
            archive_document_url("0001045810", "0001045810-26-000123", "wk-form4_170001.xml"),
            "https://www.sec.gov/Archives/edgar/data/1045810/000104581026000123/wk-form4_170001.xml"
        );
    }

    #[test]
    fn parses_submissions_filtering_forms_and_cutoff() {
        let payload = br#"{
            "filings": {
                "recent": {
                    "accessionNumber": [
                        "0001045810-26-000101",
                        "0001045810-26-000102",
                        "0001045810-26-000103",
                        "0001045810-25-000001"
                    ],
                    "filingDate": ["2026-11-18", "2026-11-10", "2026-11-05", "2025-01-10"],
                    "acceptanceDateTime": [
                        "2026-11-18T21:20:05.000Z",
                        "2026-11-10T13:05:00.000Z",
                        "2026-11-05T16:00:00.000Z",
                        "2025-01-10T18:00:00.000Z"
                    ],
                    "form": ["8-K", "4", "10-Q", "8-K"],
                    "items": [["1.01", "9.01"], [], [], ["2.02"]],
                    "primaryDocument": [
                        "nvda-20261118.htm",
                        "xslF345X05/form4.xml",
                        "nvda-10q.htm",
                        "old-8k.htm"
                    ],
                    "primaryDocDescription": ["8-K", "FORM 4", "10-Q", "8-K"]
                }
            }
        }"#;
        let cutoff = DateTime::parse_from_rfc3339("2026-06-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let filings = parse_submissions(payload, "nvda", "0001045810", cutoff).unwrap();
        assert_eq!(filings.len(), 2);
        assert_eq!(filings[0].symbol, "NVDA");
        assert_eq!(filings[0].form_type, "8-K");
        assert_eq!(filings[0].items, vec!["1.01", "9.01"]);
        assert_eq!(filings[1].form_type, "4");
        assert_eq!(
            filings[1].primary_doc.as_deref(),
            Some("xslF345X05/form4.xml")
        );
    }

    #[test]
    fn parses_form4_xml_open_market_buy_and_10b5_1_flag() {
        let xml = r#"
        <ownershipDocument>
            <aff10b5One>0</aff10b5One>
            <reportingOwner>
                <reportingOwnerId>
                    <rptOwnerName>Doe Jane &amp; Co</rptOwnerName>
                </reportingOwnerId>
                <reportingOwnerRelationship>
                    <isDirector>1</isDirector>
                    <isOfficer>1</isOfficer>
                    <isTenPercentOwner>0</isTenPercentOwner>
                    <officerTitle>Chief Executive Officer</officerTitle>
                </reportingOwnerRelationship>
            </reportingOwner>
            <nonDerivativeTable>
                <nonDerivativeTransaction>
                    <transactionCoding><transactionCode>P</transactionCode></transactionCoding>
                    <transactionAmounts>
                        <transactionShares><value>1000</value></transactionShares>
                        <transactionPricePerShare><value>50.00</value></transactionPricePerShare>
                    </transactionAmounts>
                </nonDerivativeTransaction>
                <nonDerivativeTransaction>
                    <transactionCoding><transactionCode>P</transactionCode></transactionCoding>
                    <transactionAmounts>
                        <transactionShares><value>3000</value></transactionShares>
                        <transactionPricePerShare><value>52.00</value></transactionPricePerShare>
                    </transactionAmounts>
                </nonDerivativeTransaction>
            </nonDerivativeTable>
        </ownershipDocument>
        "#;
        let details = parse_form4_xml(xml);
        assert_eq!(details.insider_name.as_deref(), Some("Doe Jane & Co"));
        assert_eq!(
            details.insider_title.as_deref(),
            Some("Chief Executive Officer")
        );
        assert_eq!(details.is_officer, Some(true));
        assert_eq!(details.is_director, Some(true));
        assert_eq!(details.is_10b5_1, Some(false));
        assert_eq!(details.transaction_code.as_deref(), Some("P"));
        assert_eq!(details.shares, Some(4000.0));
        assert_eq!(details.dollar_value, Some(206_000.0));
        assert!((details.price_per_share.unwrap() - 51.5).abs() < 1e-9);
    }

    #[test]
    fn parses_form4_xml_scheduled_10b5_1_sale() {
        let xml = r#"
        <ownershipDocument>
            <aff10b5One>1</aff10b5One>
            <reportingOwner>
                <reportingOwnerId><rptOwnerName>Exec Smith</rptOwnerName></reportingOwnerId>
                <reportingOwnerRelationship>
                    <isDirector>0</isDirector>
                    <isOfficer>1</isOfficer>
                    <officerTitle>EVP</officerTitle>
                </reportingOwnerRelationship>
            </reportingOwner>
            <nonDerivativeTable>
                <nonDerivativeTransaction>
                    <transactionCoding><transactionCode>M</transactionCode></transactionCoding>
                    <transactionAmounts>
                        <transactionShares><value>5000</value></transactionShares>
                        <transactionPricePerShare><value>10.0</value></transactionPricePerShare>
                    </transactionAmounts>
                </nonDerivativeTransaction>
                <nonDerivativeTransaction>
                    <transactionCoding><transactionCode>S</transactionCode></transactionCoding>
                    <transactionAmounts>
                        <transactionShares><value>5000</value></transactionShares>
                        <transactionPricePerShare><value>140.0</value></transactionPricePerShare>
                    </transactionAmounts>
                </nonDerivativeTransaction>
            </nonDerivativeTable>
        </ownershipDocument>
        "#;
        let details = parse_form4_xml(xml);
        assert_eq!(details.transaction_code.as_deref(), Some("S"));
        assert_eq!(details.is_10b5_1, Some(true));
        assert_eq!(details.shares, Some(5000.0));
        assert_eq!(details.dollar_value, Some(700_000.0));
    }
}
