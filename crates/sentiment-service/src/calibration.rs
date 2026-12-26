use serde::Deserialize;
use social_sentiment_core::model_identity::calibrated_model_identity;
use social_sentiment_math::postprocess::{
    calibrate_sentiment_prediction, PlattCalibration, SentimentLabel, SentimentPrediction,
};
use std::collections::HashMap;
use tracing::{info, warn};

const CALIBRATION_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Deserialize)]
struct NlpCalibrationFile {
    version: u32,
    #[serde(default)]
    platforms: HashMap<String, PlatformCalibrationEntry>,
}

#[derive(Debug, Deserialize)]
struct PlatformCalibrationEntry {
    method: String,
    #[serde(default)]
    platt_a: Option<f64>,
    #[serde(default)]
    platt_b: Option<f64>,
    #[serde(default)]
    temperature: Option<f64>,
}

/// Per-platform directional Platt / temperature calibration table applied after ONNX inference.
#[derive(Debug, Clone)]
pub struct NlpCalibrationConfig {
    platforms: HashMap<String, PlattCalibration>,
}

impl Default for NlpCalibrationConfig {
    /// Pass-through by default so raw ONNX scores stay unmixed and unbiased in `posts`
    /// and `calibration.csv`; opt into calibration explicitly via `NLP_CALIBRATION_PATH`.
    fn default() -> Self {
        Self::empty()
    }
}

impl NlpCalibrationConfig {
    /// Empty calibration config (passes all predictions through unmodified).
    pub fn empty() -> Self {
        Self {
            platforms: HashMap::new(),
        }
    }

    /// Sorted list of platforms with active calibration parameters.
    pub fn configured_platforms(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.platforms.keys().cloned().collect();
        keys.sort();
        keys
    }

    /// Apply per-platform calibration if configured; unconfigured platforms pass through unchanged.
    /// Returns `(sentiment, scores, was_calibrated)`.
    pub fn apply(
        &self,
        platform: &str,
        sentiment: String,
        scores: HashMap<String, f64>,
    ) -> (String, HashMap<String, f64>, bool) {
        let key = platform.trim().to_ascii_lowercase();
        let Some(&cal) = self.platforms.get(&key) else {
            return (sentiment, scores, false);
        };
        let (Some(&neu), Some(&pos), Some(&neg)) = (
            scores.get("neutral"),
            scores.get("positive"),
            scores.get("negative"),
        ) else {
            return (sentiment, scores, false);
        };
        let input_label = match sentiment.as_str() {
            "positive" => SentimentLabel::Positive,
            "negative" => SentimentLabel::Negative,
            _ => SentimentLabel::Neutral,
        };
        let pred = SentimentPrediction {
            label: input_label,
            neutral: neu,
            positive: pos,
            negative: neg,
        };
        let Some(calibrated) = calibrate_sentiment_prediction(pred, cal) else {
            return (sentiment, scores, false);
        };
        let mut out_scores = HashMap::with_capacity(3);
        out_scores.insert("neutral".to_string(), calibrated.neutral);
        out_scores.insert("positive".to_string(), calibrated.positive);
        out_scores.insert("negative".to_string(), calibrated.negative);
        (calibrated.label.as_str().to_string(), out_scores, true)
    }

    /// Derive distinct `(model_version, model_hash)` provenance for a calibrated prediction
    /// while keeping `model_hash` compliant with the 64-hex-char SHA-256 DB constraint.
    pub fn calibrated_identity(
        &self,
        platform: &str,
        raw_version: &str,
        raw_hash: &str,
    ) -> Option<(String, String)> {
        let key = platform.trim().to_ascii_lowercase();
        let &cal = self.platforms.get(&key)?;
        Some(calibrated_model_identity(
            raw_version,
            raw_hash,
            &key,
            cal.a,
            cal.b,
        ))
    }
}

/// Parse and validate a versioned `nlp_calibration.json` payload.
pub fn load_nlp_calibration_from_json(raw: &str) -> Option<NlpCalibrationConfig> {
    let parsed: NlpCalibrationFile = serde_json::from_str(raw).ok()?;
    if parsed.version != CALIBRATION_SCHEMA_VERSION {
        return None;
    }
    let mut platforms = HashMap::with_capacity(parsed.platforms.len());
    for (raw_key, entry) in parsed.platforms {
        let key = raw_key.trim().to_ascii_lowercase();
        if key.is_empty() {
            return None;
        }
        let method = entry.method.trim().to_ascii_lowercase();
        let cal = match method.as_str() {
            "platt" => {
                let c = PlattCalibration {
                    a: entry.platt_a?,
                    b: entry.platt_b?,
                };
                if !c.is_valid() {
                    return None;
                }
                c
            }
            "temperature" => PlattCalibration::from_temperature(entry.temperature?)?,
            _ => return None,
        };
        platforms.insert(key, cal);
    }
    Some(NlpCalibrationConfig { platforms })
}

/// Load NLP calibration from `NLP_CALIBRATION_PATH`, supporting `"none"`/`"off"`/`"disabled"`
/// opt-out and defaulting to pass-through (`empty`) when unset, invalid, or unreadable.
pub fn load_nlp_calibration_from_env() -> (NlpCalibrationConfig, &'static str) {
    let Some(path) = std::env::var("NLP_CALIBRATION_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return (NlpCalibrationConfig::empty(), "disabled");
    };
    if matches!(
        path.to_ascii_lowercase().as_str(),
        "none" | "off" | "disabled"
    ) {
        return (NlpCalibrationConfig::empty(), "disabled");
    }
    match std::fs::read_to_string(&path) {
        Ok(raw) => match load_nlp_calibration_from_json(&raw) {
            Some(cfg) => {
                info!(path = %path, platforms = ?cfg.configured_platforms(), "loaded NLP calibration file");
                (cfg, "calibrated_file")
            }
            None => {
                warn!(path = %path, "invalid NLP calibration file; falling back to pass-through (uncalibrated)");
                (NlpCalibrationConfig::empty(), "disabled")
            }
        },
        Err(error) => {
            warn!(path = %path, %error, "failed to read NLP calibration file; falling back to pass-through (uncalibrated)");
            (NlpCalibrationConfig::empty(), "disabled")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_scores(neu: f64, pos: f64, neg: f64) -> HashMap<String, f64> {
        let mut m = HashMap::new();
        m.insert("neutral".to_string(), neu);
        m.insert("positive".to_string(), pos);
        m.insert("negative".to_string(), neg);
        m
    }

    #[test]
    fn loads_valid_platt_and_temperature_json_and_rejects_invalid() {
        let valid = r#"{
            "version": 1,
            "platforms": {
                "Stocktwits": {
                    "method": "platt",
                    "platt_a": 0.2902,
                    "platt_b": 1.2827,
                    "temperature": 4.031
                },
                "bluesky": {
                    "method": "temperature",
                    "temperature": 2.5
                }
            }
        }"#;
        let cfg = load_nlp_calibration_from_json(valid).unwrap();
        assert_eq!(cfg.configured_platforms(), vec!["bluesky", "stocktwits"]);

        let bad_ver = r#"{"version": 2, "platforms": {}}"#;
        assert!(load_nlp_calibration_from_json(bad_ver).is_none());

        let bad_method = r#"{"version": 1, "platforms": {"stocktwits": {"method": "isotonic"}}}"#;
        assert!(load_nlp_calibration_from_json(bad_method).is_none());

        let bad_a = r#"{"version": 1, "platforms": {"stocktwits": {"method": "platt", "platt_a": 0.0, "platt_b": 0.0}}}"#;
        assert!(load_nlp_calibration_from_json(bad_a).is_none());

        let bad_temp = r#"{"version": 1, "platforms": {"stocktwits": {"method": "temperature", "temperature": -1.0}}}"#;
        assert!(load_nlp_calibration_from_json(bad_temp).is_none());
    }

    #[test]
    fn default_is_passthrough_and_explicit_platt_tags_provenance() {
        let raw_scores = sample_scores(0.10, 0.90 * 0.026, 0.90 * (1.0 - 0.026));

        let default_cfg = NlpCalibrationConfig::default();
        assert!(default_cfg.configured_platforms().is_empty());
        let (def_label, def_scores, def_applied) =
            default_cfg.apply("stocktwits", "negative".to_string(), raw_scores.clone());
        assert!(!def_applied);
        assert_eq!(def_label, "negative");
        assert_eq!(def_scores, raw_scores);

        let mut platforms = HashMap::new();
        platforms.insert(
            "stocktwits".to_string(),
            PlattCalibration::stocktwits_default(),
        );
        let cfg = NlpCalibrationConfig { platforms };

        let (st_label, st_scores, st_applied) =
            cfg.apply("stocktwits", "negative".to_string(), raw_scores.clone());
        assert!(st_applied);
        assert_eq!(st_label, "positive");
        assert!((st_scores["neutral"] - 0.10).abs() < 1e-12);
        assert!(st_scores["positive"] > st_scores["negative"]);

        let raw_hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let (cal_ver, cal_hash) = cfg
            .calibrated_identity("stocktwits", "fintwitbert-onnx-v1", raw_hash)
            .expect("calibrated provenance");
        assert!(cal_ver.starts_with("fintwitbert-onnx-v1+cal-"));
        assert_eq!(cal_hash.len(), 64);
        assert!(cal_hash
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_ne!(cal_hash, raw_hash);

        let (fh_label, fh_scores, fh_applied) =
            cfg.apply("finnhub", "negative".to_string(), raw_scores.clone());
        assert!(!fh_applied);
        assert_eq!(fh_label, "negative");
        assert_eq!(fh_scores, raw_scores);
    }
}
