use anyhow::Result;
use ort::session::Session;
use ort::value::Value;
use social_sentiment_core::config::OrtThreadConfig;
use social_sentiment_core::model_identity::sha256_file;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use tokenizers::{EncodeInput, Tokenizer};

const MAX_PADDED_TOKENS_PER_FORWARD: usize = 4_096;

/// Blend two validated probability simplices `a` (weight `w_a`) and `b` (weight `1 - w_a`)
/// and select the winning label with conservative neutral-first tie-breaking.
pub fn blend_sentiment_predictions(
    a: &HashMap<String, f64>,
    b: &HashMap<String, f64>,
    w_a: f64,
) -> (String, HashMap<String, f64>) {
    let w = w_a.clamp(0.0, 1.0);
    let w_b = 1.0 - w;
    let p_neu = (w * a.get("neutral").copied().unwrap_or(0.0)
        + w_b * b.get("neutral").copied().unwrap_or(0.0))
    .clamp(0.0, 1.0);
    let p_pos = (w * a.get("positive").copied().unwrap_or(0.0)
        + w_b * b.get("positive").copied().unwrap_or(0.0))
    .clamp(0.0, 1.0);
    let p_neg = (w * a.get("negative").copied().unwrap_or(0.0)
        + w_b * b.get("negative").copied().unwrap_or(0.0))
    .clamp(0.0, 1.0);
    let sum = p_neu + p_pos + p_neg;
    let (neu, pos, neg) = if sum > 0.0 && sum.is_finite() {
        (p_neu / sum, p_pos / sum, p_neg / sum)
    } else {
        (1.0, 0.0, 0.0)
    };
    let label = if neu >= pos && neu >= neg {
        "neutral"
    } else if pos >= neg {
        "positive"
    } else {
        "negative"
    };
    let mut scores = HashMap::new();
    scores.insert("neutral".to_string(), neu);
    scores.insert("positive".to_string(), pos);
    scores.insert("negative".to_string(), neg);
    (label.to_string(), scores)
}

/// Resolve `[neutral_idx, positive_idx, negative_idx]` from HuggingFace `config.json` `id2label`.
/// Supports both FinTwitBERT (`{0: NEUTRAL, 1: BULLISH, 2: BEARISH}`) and
/// ProsusAI/finbert (`{0: positive, 1: negative, 2: neutral}`).
fn parse_label_indices(config_path: &Path) -> [usize; 3] {
    let default = [0, 1, 2]; // [neutral, positive, negative] (FinTwitBERT)
    let Ok(raw) = std::fs::read_to_string(config_path) else {
        return default;
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return default;
    };
    let Some(map) = json.get("id2label").and_then(serde_json::Value::as_object) else {
        return default;
    };

    let mut neutral_idx = None;
    let mut positive_idx = None;
    let mut negative_idx = None;
    for (k, v) in map {
        let Ok(idx) = k.parse::<usize>() else {
            continue;
        };
        let Some(label) = v.as_str() else {
            continue;
        };
        match label.trim().to_ascii_lowercase().as_str() {
            "neutral" => neutral_idx = Some(idx),
            "positive" | "bullish" => positive_idx = Some(idx),
            "negative" | "bearish" => negative_idx = Some(idx),
            _ => {}
        }
    }
    match (neutral_idx, positive_idx, negative_idx) {
        (Some(n), Some(p), Some(g)) => [n, p, g],
        _ => default,
    }
}

/// Group sequence indices into length-sorted sub-batches whose padded tensor area
/// (`chunk.len() * chunk_max_len`) stays within `max_padded_tokens` so one long
/// news article never forces 31 short social posts to pad out to 512 tokens.
fn plan_token_budget_chunks(lengths: &[usize], max_padded_tokens: usize) -> Vec<Vec<usize>> {
    if lengths.is_empty() {
        return Vec::new();
    }
    let mut order: Vec<usize> = (0..lengths.len()).collect();
    order.sort_by_key(|&idx| lengths[idx]);

    let mut chunks = Vec::new();
    let mut current = Vec::new();

    for idx in order {
        let projected_tokens = (current.len() + 1).saturating_mul(lengths[idx]);
        if !current.is_empty() && projected_tokens > max_padded_tokens {
            chunks.push(std::mem::take(&mut current));
        }
        current.push(idx);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

pub struct SentimentModel {
    tokenizer: Tokenizer,
    session: Mutex<Session>,
    pub version: String,
    pub model_hash: String,
    /// Logit indices for `[neutral, positive, negative]` parsed from `config.json`.
    label_indices: [usize; 3],
    has_token_type_ids: bool,
}

impl SentimentModel {
    pub fn new<P: AsRef<Path>>(model_dir: P) -> Result<Self> {
        let version = std::env::var("SENTIMENT_MODEL_VERSION")
            .unwrap_or_else(|_| "fintwitbert-onnx-v1".to_string());
        Self::new_with_version(model_dir, version)
    }

    pub fn new_with_version<P: AsRef<Path>>(model_dir: P, version: String) -> Result<Self> {
        let model_dir_ref = model_dir.as_ref();
        let tokenizer_path = model_dir_ref.join("tokenizer.json");
        let model_path = model_dir_ref.join("model_quant.onnx");
        let config_path = model_dir_ref.join("config.json");

        let mut tokenizer = Tokenizer::from_file(&tokenizer_path).map_err(|e| {
            anyhow::anyhow!("Failed to load tokenizer from {:?}: {}", tokenizer_path, e)
        })?;

        tokenizer
            .with_truncation(Some(tokenizers::TruncationParams {
                max_length: 512,
                strategy: tokenizers::TruncationStrategy::LongestFirst,
                stride: 0,
                direction: tokenizers::TruncationDirection::Right,
            }))
            .map_err(|e| anyhow::anyhow!("Failed to set truncation: {}", e))?;

        // Keep encodings unpadded so we can pack length-sorted sub-batches and
        // pad (id=0, mask=0, type_id=0) per chunk.
        tokenizer.with_padding(None);

        let threads = OrtThreadConfig::from_env();
        let session = Session::builder()?
            .with_intra_threads(threads.intra_threads)
            .map_err(|e| anyhow::anyhow!("Failed to set ORT intra_threads: {e}"))?
            .with_inter_threads(threads.inter_threads)
            .map_err(|e| anyhow::anyhow!("Failed to set ORT inter_threads: {e}"))?
            .commit_from_file(&model_path)?;

        let has_token_type_ids = session
            .inputs()
            .iter()
            .any(|input| input.name() == "token_type_ids");
        let label_indices = parse_label_indices(&config_path);
        let model_hash = sha256_file(&model_path)?;

        Ok(Self {
            tokenizer,
            session: Mutex::new(session),
            version,
            model_hash,
            label_indices,
            has_token_type_ids,
        })
    }

    pub fn predict_batch(&self, texts: &[String]) -> Result<Vec<(String, HashMap<String, f64>)>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }

        let inputs: Vec<EncodeInput> = texts
            .iter()
            .map(|t| EncodeInput::Single(t.as_str().into()))
            .collect();

        let encodings = self
            .tokenizer
            .encode_batch(inputs, true)
            .map_err(|e| anyhow::anyhow!("Tokenization failed: {}", e))?;

        let lengths: Vec<usize> = encodings.iter().map(|e| e.get_ids().len()).collect();
        let chunks = plan_token_budget_chunks(&lengths, MAX_PADDED_TOKENS_PER_FORWARD);

        let mut session_guard = self
            .session
            .lock()
            .map_err(|_| anyhow::anyhow!("ONNX session lock poisoned"))?;

        let mut results: Vec<Option<(String, HashMap<String, f64>)>> = vec![None; texts.len()];
        let [neu_idx, pos_idx, neg_idx] = self.label_indices;

        for chunk in chunks {
            let chunk_size = chunk.len();
            let max_len = chunk.iter().map(|&idx| lengths[idx]).max().unwrap_or(0);

            let mut input_ids_vec = vec![0i64; chunk_size * max_len];
            let mut attention_mask_vec = vec![0i64; chunk_size * max_len];
            let mut token_type_ids_vec = vec![0i64; chunk_size * max_len];

            for (row_idx, &orig_idx) in chunk.iter().enumerate() {
                let encoding = &encodings[orig_idx];
                let row_offset = row_idx * max_len;
                for (j, &id) in encoding.get_ids().iter().enumerate() {
                    input_ids_vec[row_offset + j] = id as i64;
                }
                for (j, &mask) in encoding.get_attention_mask().iter().enumerate() {
                    attention_mask_vec[row_offset + j] = mask as i64;
                }
                for (j, &type_id) in encoding.get_type_ids().iter().enumerate() {
                    token_type_ids_vec[row_offset + j] = type_id as i64;
                }
            }

            let shape = vec![chunk_size as i64, max_len as i64];
            let input_ids_tensor = Value::from_array((shape.clone(), input_ids_vec))?;
            let attention_mask_tensor = Value::from_array((shape.clone(), attention_mask_vec))?;

            let outputs = if self.has_token_type_ids {
                let token_type_ids_tensor = Value::from_array((shape, token_type_ids_vec))?;
                session_guard.run(ort::inputs![
                    "input_ids" => input_ids_tensor,
                    "attention_mask" => attention_mask_tensor,
                    "token_type_ids" => token_type_ids_tensor
                ])?
            } else {
                session_guard.run(ort::inputs![
                    "input_ids" => input_ids_tensor,
                    "attention_mask" => attention_mask_tensor
                ])?
            };

            let (out_shape, logits) = outputs[0].try_extract_tensor::<f32>()?;
            let max_needed_idx = neu_idx.max(pos_idx).max(neg_idx);
            if out_shape.len() < 2
                || out_shape[0] as usize != chunk_size
                || (out_shape[1] as usize) <= max_needed_idx
            {
                return Err(anyhow::anyhow!("Unexpected logits shape: {:?}", out_shape));
            }
            let num_classes = out_shape[1] as usize;

            for (row_idx, &orig_idx) in chunk.iter().enumerate() {
                let offset = row_idx * num_classes;
                let l_neu = logits[offset + neu_idx];
                let l_pos = logits[offset + pos_idx];
                let l_neg = logits[offset + neg_idx];

                let pred = social_sentiment_math::postprocess::sentiment_softmax_and_label([
                    l_neu, l_pos, l_neg,
                ])
                .ok_or_else(|| {
                    anyhow::anyhow!("Non-finite sentiment logits for batch item {orig_idx}")
                })?;

                let mut scores = HashMap::new();
                scores.insert("neutral".to_string(), pred.neutral);
                scores.insert("positive".to_string(), pred.positive);
                scores.insert("negative".to_string(), pred.negative);

                results[orig_idx] = Some((pred.label.as_str().to_string(), scores));
            }
        }

        results
            .into_iter()
            .enumerate()
            .map(|(idx, item)| {
                item.ok_or_else(|| anyhow::anyhow!("Missing sentiment prediction for item {idx}"))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{blend_sentiment_predictions, parse_label_indices, plan_token_budget_chunks};
    use social_sentiment_math::postprocess::{sentiment_softmax_and_label, SentimentLabel};
    use std::collections::HashMap;
    use std::io::Write;
    use std::path::Path;

    #[test]
    fn test_softmax_calculation() {
        let pred = sentiment_softmax_and_label([1.0, 2.0, 0.5]).expect("finite logits");
        assert!((pred.neutral + pred.positive + pred.negative - 1.0).abs() < 1e-12);
        assert_eq!(pred.label, SentimentLabel::Positive);
        assert!(pred.positive > pred.neutral && pred.positive > pred.negative);
    }

    #[test]
    fn parses_fintwitbert_and_finbert_id2label_mappings() {
        let dir = std::env::temp_dir();
        let finbert_cfg = dir.join("test_finbert_id2label.json");
        let mut f = std::fs::File::create(&finbert_cfg).unwrap();
        writeln!(
            f,
            r#"{{"id2label":{{"0":"positive","1":"negative","2":"neutral"}}}}"#
        )
        .unwrap();
        assert_eq!(parse_label_indices(&finbert_cfg), [2, 0, 1]);
        let _ = std::fs::remove_file(&finbert_cfg);
    }

    #[test]
    fn blends_headline_and_body_probabilities_preserving_simplex() {
        let mut head = HashMap::new();
        head.insert("positive".into(), 0.85);
        head.insert("neutral".into(), 0.10);
        head.insert("negative".into(), 0.05);

        let mut body = HashMap::new();
        body.insert("positive".into(), 0.20);
        body.insert("neutral".into(), 0.60);
        body.insert("negative".into(), 0.20);

        let (label, blended) = blend_sentiment_predictions(&head, &body, 0.7);
        assert_eq!(label, "positive");
        let sum: f64 = blended.values().sum();
        assert!((sum - 1.0).abs() < 1e-12);
        assert!((blended["positive"] - 0.655).abs() < 1e-12);
    }

    #[test]
    fn token_budget_prevents_single_long_post_from_padding_entire_batch() {
        let mut lengths = vec![30; 31];
        lengths.push(512);
        let chunks = plan_token_budget_chunks(&lengths, 4_096);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 31);
        assert_eq!(chunks[1], vec![31]);
    }

    #[test]
    fn bundled_news_finbert_and_social_fintwitbert_score_directional_examples() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let news_dir = workspace_root.join("sentiment-service/news_model_quant");
        let social_dir = workspace_root.join("sentiment-service/model_quant");
        let news_onnx = news_dir.join("model_quant.onnx");
        let social_onnx = social_dir.join("model_quant.onnx");
        let is_materialized = |p: &Path| {
            std::fs::metadata(p)
                .map(|m| m.len() > 1_000_000)
                .unwrap_or(false)
        };
        if !is_materialized(&news_onnx) || !is_materialized(&social_onnx) {
            // Skip when running on a shallow/non-LFS checkout (e.g. CI rust job without lfs: true).
            return;
        }

        // Verify ProsusAI/finbert dynamic id2label remapping on financial news headlines
        let news_model =
            super::SentimentModel::new_with_version(&news_dir, "finbert-news-onnx-v1".to_string())
                .expect("load bundled news FinBERT");
        let news_preds = news_model
            .predict_batch(&[
                "Nvidia quarterly revenue surged 94% and raised full-year data center guidance."
                    .to_string(),
                "Intel shares plunged 14% after revenue missed estimates and management cut guidance."
                    .to_string(),
            ])
            .expect("news inference");
        assert_eq!(news_preds[0].0, "positive");
        assert_eq!(news_preds[1].0, "negative");

        // Verify FinTwitBERT on entity-targeted opposing clauses
        let social_model = super::SentimentModel::new(&social_dir).expect("load FinTwitBERT");
        let comparative = "Dumping $INTC and rotating into $NVDA!";
        let intc_text =
            social_sentiment_core::cleaner::extract_targeted_text(comparative, "INTC", &[], 2)
                .expect("INTC clause");
        let nvda_text =
            social_sentiment_core::cleaner::extract_targeted_text(comparative, "NVDA", &[], 2)
                .expect("NVDA clause");
        let social_preds = social_model
            .predict_batch(&[intc_text, nvda_text])
            .expect("social inference");
        assert_eq!(social_preds[0].0, "negative");
        assert_eq!(social_preds[1].0, "positive");
    }
}
