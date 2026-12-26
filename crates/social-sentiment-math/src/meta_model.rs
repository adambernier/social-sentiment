//! Pure, zero-dependency shadow-mode meta-labeling probability estimator.
//!
//! Computes `P(triple barrier = good | v3 candidate)` from 12 live-parity causal features
//! calibrated offline via purged walk-forward L2 logistic regression (`ml-research/analyze.py`).

use crate::postprocess::exp_nonpositive;

/// Number of features consumed by [`MetaModelWeights`].
pub const META_FEATURE_COUNT: usize = 12;

/// Ordered feature contract shared between Rust inference and `ml-research/analyze.py`.
pub const META_FEATURE_NAMES: [&str; META_FEATURE_COUNT] = [
    "prod_v3_score",
    "vix_price",
    "hourly_volatility",
    "support_distance_atr",
    "resistance_distance_atr",
    "sentiment_z_score",
    "sentiment_sma",
    "buzz_z",
    "rvol",
    "news_social_divergence",
    "trailing_lead_r",
    "et_hour",
];

/// Per-feature z-score winsorization bound (`[-4.0, 4.0]`).
pub const META_Z_CLIP: f64 = 4.0;

/// Linear-predictor clip bound prior to sigmoid evaluation (`[-35.0, 35.0]`).
pub const META_ETA_CLIP: f64 = 35.0;

/// Standardized L2 logistic regression weights predicting win probability in `[0, 1]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MetaModelWeights {
    pub intercept: f64,
    pub means: [f64; META_FEATURE_COUNT],
    pub stds: [f64; META_FEATURE_COUNT],
    pub coefs: [f64; META_FEATURE_COUNT],
}

impl Default for MetaModelWeights {
    /// Exact 180-day calibrated compact 12-feature L2 logistic defaults
    /// (`n=558`, `485` purged OOS across 10 folds, inner-CV `l2_lambda=160.0`,
    /// OOS AUC `0.6352`, Brier `0.25509` / skill `-0.0216`, ECE `0.1248`).
    /// Re-run `ml-research/analyze.py --export-meta-model` to override via `META_MODEL_PATH`.
    fn default() -> Self {
        Self {
            intercept: 0.070642,
            means: [
                44.641577, 21.197294, 0.011505, 2.084541, 4.137615, 0.529881, 0.003737, 1.523587,
                1.425247, 0.294729, 0.150625, 12.387097,
            ],
            stds: [
                10.919083, 4.59619, 0.006061, 3.147009, 3.64881, 0.75347, 0.200765, 2.493569,
                1.076911, 0.397776, 0.068192, 1.8839,
            ],
            coefs: [
                0.13837, 0.14113, 0.111401, 0.021919, 0.021857, 0.055924, -0.076276, 0.081215,
                0.060608, 0.000852, -0.021385, 0.043079,
            ],
        }
    }
}

impl MetaModelWeights {
    /// Verify all weights are finite and every standard deviation is strictly positive.
    pub fn is_valid(&self) -> bool {
        if !self.intercept.is_finite() {
            return false;
        }
        let mut i = 0;
        while i < META_FEATURE_COUNT {
            if !self.means[i].is_finite()
                || !self.stds[i].is_finite()
                || self.stds[i] <= 0.0
                || !self.coefs[i].is_finite()
            {
                return false;
            }
            i += 1;
        }
        true
    }
}

/// Causal per-emission live features matching `ClosedHourCandidate`.
#[derive(Debug, Clone, Copy)]
pub struct MetaModelInputs {
    pub prod_v3_score: f64,
    pub vix_price: Option<f64>,
    pub hourly_volatility: Option<f64>,
    pub price: Option<f64>,
    pub support: Option<f64>,
    pub resistance: Option<f64>,
    pub hourly_atr: Option<f64>,
    pub sentiment_z_score: Option<f64>,
    pub sentiment_sma: Option<f64>,
    pub buzz_z: Option<f64>,
    pub rvol: Option<f64>,
    pub news_sentiment: Option<f64>,
    pub social_sentiment: Option<f64>,
    pub trailing_lead_r: Option<f64>,
    pub et_hour: Option<u32>,
}

#[inline]
fn clip_symmetric(val: f64, bound: f64) -> f64 {
    if !val.is_finite() {
        0.0
    } else if val > bound {
        bound
    } else if val < -bound {
        -bound
    } else {
        val
    }
}

#[inline]
fn standardize_opt(value: Option<f64>, mean: f64, std: f64) -> f64 {
    match value {
        Some(v) if v.is_finite() && std.is_finite() && std > 0.0 => {
            clip_symmetric((v - mean) / std, META_Z_CLIP)
        }
        _ => 0.0,
    }
}

#[inline]
fn sigmoid_stable(eta: f64) -> f64 {
    if eta >= 0.0 {
        let r = exp_nonpositive(-eta);
        1.0 / (1.0 + r)
    } else {
        let r = exp_nonpositive(eta);
        r / (1.0 + r)
    }
}

/// Predict calibrated shadow-mode win probability in `[0.0, 1.0]`.
///
/// Returns `None` if `weights` are invalid or `prod_v3_score` is non-finite.
pub fn predict_meta_probability(
    inputs: &MetaModelInputs,
    weights: &MetaModelWeights,
) -> Option<f64> {
    if !weights.is_valid() || !inputs.prod_v3_score.is_finite() {
        return None;
    }

    let support_dist_atr = match (inputs.price, inputs.support, inputs.hourly_atr) {
        (Some(p), Some(s), Some(atr))
            if p.is_finite() && s.is_finite() && atr.is_finite() && atr > 0.0 =>
        {
            Some((p - s) / atr)
        }
        _ => None,
    };
    let resistance_dist_atr = match (inputs.price, inputs.resistance, inputs.hourly_atr) {
        (Some(p), Some(r), Some(atr))
            if p.is_finite() && r.is_finite() && atr.is_finite() && atr > 0.0 =>
        {
            Some((r - p) / atr)
        }
        _ => None,
    };
    let news_social_div = match (inputs.news_sentiment, inputs.social_sentiment) {
        (Some(ns), Some(ss)) if ns.is_finite() && ss.is_finite() => Some(ns - ss),
        _ => None,
    };
    let et_hour_f = inputs.et_hour.map(f64::from);

    let z = [
        standardize_opt(
            Some(inputs.prod_v3_score),
            weights.means[0],
            weights.stds[0],
        ),
        standardize_opt(inputs.vix_price, weights.means[1], weights.stds[1]),
        standardize_opt(inputs.hourly_volatility, weights.means[2], weights.stds[2]),
        standardize_opt(support_dist_atr, weights.means[3], weights.stds[3]),
        standardize_opt(resistance_dist_atr, weights.means[4], weights.stds[4]),
        standardize_opt(inputs.sentiment_z_score, weights.means[5], weights.stds[5]),
        standardize_opt(inputs.sentiment_sma, weights.means[6], weights.stds[6]),
        standardize_opt(inputs.buzz_z, weights.means[7], weights.stds[7]),
        standardize_opt(inputs.rvol, weights.means[8], weights.stds[8]),
        standardize_opt(news_social_div, weights.means[9], weights.stds[9]),
        standardize_opt(inputs.trailing_lead_r, weights.means[10], weights.stds[10]),
        standardize_opt(et_hour_f, weights.means[11], weights.stds[11]),
    ];

    let mut linear = weights.intercept;
    let mut i = 0;
    while i < META_FEATURE_COUNT {
        linear += weights.coefs[i] * z[i];
        i += 1;
    }
    if !linear.is_finite() {
        return None;
    }
    let eta = clip_symmetric(linear, META_ETA_CLIP);
    let prob = sigmoid_stable(eta);
    if !prob.is_finite() {
        return None;
    }
    Some(prob.clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_inputs() -> MetaModelInputs {
        MetaModelInputs {
            prod_v3_score: 55.0,
            vix_price: Some(21.0),
            hourly_volatility: Some(0.012),
            price: Some(100.0),
            support: Some(98.0),
            resistance: Some(106.0),
            hourly_atr: Some(1.5),
            sentiment_z_score: Some(0.8),
            sentiment_sma: Some(0.05),
            buzz_z: Some(1.5),
            rvol: Some(1.4),
            news_sentiment: Some(0.3),
            social_sentiment: Some(0.1),
            trailing_lead_r: Some(0.15),
            et_hour: Some(12),
        }
    }

    #[test]
    fn defaults_valid_and_rejects_invalid_weights_or_score() {
        let w = MetaModelWeights::default();
        assert!(w.is_valid());
        let p = predict_meta_probability(&base_inputs(), &w).unwrap();
        assert!((0.0..=1.0).contains(&p));

        let mut bad_inp = base_inputs();
        bad_inp.prod_v3_score = f64::NAN;
        assert!(predict_meta_probability(&bad_inp, &w).is_none());

        let mut bad_w = w;
        bad_w.stds[3] = 0.0;
        assert!(!bad_w.is_valid());
        assert!(predict_meta_probability(&base_inputs(), &bad_w).is_none());
    }

    #[test]
    fn responds_monotonically_to_score_vix_and_crowding() {
        let w = MetaModelWeights::default();
        let mut low_score = base_inputs();
        low_score.prod_v3_score = 35.0;
        let mut high_score = base_inputs();
        high_score.prod_v3_score = 75.0;
        assert!(
            predict_meta_probability(&high_score, &w).unwrap()
                > predict_meta_probability(&low_score, &w).unwrap()
        );

        let mut low_vix = base_inputs();
        low_vix.vix_price = Some(13.0);
        let mut high_vix = base_inputs();
        high_vix.vix_price = Some(30.0);
        assert!(
            predict_meta_probability(&high_vix, &w).unwrap()
                > predict_meta_probability(&low_vix, &w).unwrap()
        );

        let mut calm_sma = base_inputs();
        calm_sma.sentiment_sma = Some(-0.05);
        let mut crowded_sma = base_inputs();
        crowded_sma.sentiment_sma = Some(0.35);
        assert!(
            predict_meta_probability(&calm_sma, &w).unwrap()
                > predict_meta_probability(&crowded_sma, &w).unwrap()
        );
    }

    #[test]
    fn handles_missing_and_non_finite_optional_inputs() {
        let w = MetaModelWeights::default();
        let inp = MetaModelInputs {
            prod_v3_score: 50.0,
            vix_price: Some(f64::NAN),
            hourly_volatility: None,
            price: Some(f64::INFINITY),
            support: Some(98.0),
            resistance: None,
            hourly_atr: Some(-1.0),
            sentiment_z_score: Some(f64::NEG_INFINITY),
            sentiment_sma: None,
            buzz_z: None,
            rvol: Some(f64::NAN),
            news_sentiment: None,
            social_sentiment: Some(f64::INFINITY),
            trailing_lead_r: None,
            et_hour: None,
        };
        let p = predict_meta_probability(&inp, &w).unwrap();
        assert!(p.is_finite() && (0.0..=1.0).contains(&p));
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    #[allow(dead_code)]
    fn stub_exp_nonpositive(x: f64) -> f64 {
        assert!(x.is_finite(), "exp input must be finite");
        assert!(x <= 0.0, "exp input must be non-positive");
        if x == 0.0 {
            1.0
        } else {
            let y: f64 = kani::any();
            kani::assume(y.is_finite() && (0.0..=1.0).contains(&y));
            y
        }
    }

    #[kani::proof]
    #[kani::stub(exp_nonpositive, stub_exp_nonpositive)]
    fn verify_predict_meta_probability_bounds_and_finiteness() {
        let score = f64::from(kani::any::<f32>());
        let inputs = MetaModelInputs {
            prod_v3_score: score,
            vix_price: if kani::any() {
                Some(f64::from(kani::any::<f32>()))
            } else {
                None
            },
            hourly_volatility: if kani::any() {
                Some(f64::from(kani::any::<f32>()))
            } else {
                None
            },
            price: if kani::any() {
                Some(f64::from(kani::any::<f32>()))
            } else {
                None
            },
            support: if kani::any() {
                Some(f64::from(kani::any::<f32>()))
            } else {
                None
            },
            resistance: if kani::any() {
                Some(f64::from(kani::any::<f32>()))
            } else {
                None
            },
            hourly_atr: if kani::any() {
                Some(f64::from(kani::any::<f32>()))
            } else {
                None
            },
            sentiment_z_score: if kani::any() {
                Some(f64::from(kani::any::<f32>()))
            } else {
                None
            },
            sentiment_sma: if kani::any() {
                Some(f64::from(kani::any::<f32>()))
            } else {
                None
            },
            buzz_z: if kani::any() {
                Some(f64::from(kani::any::<f32>()))
            } else {
                None
            },
            rvol: if kani::any() {
                Some(f64::from(kani::any::<f32>()))
            } else {
                None
            },
            news_sentiment: if kani::any() {
                Some(f64::from(kani::any::<f32>()))
            } else {
                None
            },
            social_sentiment: if kani::any() {
                Some(f64::from(kani::any::<f32>()))
            } else {
                None
            },
            trailing_lead_r: if kani::any() {
                Some(f64::from(kani::any::<f32>()))
            } else {
                None
            },
            et_hour: if kani::any() { Some(kani::any()) } else { None },
        };

        let w = MetaModelWeights::default();
        let res = predict_meta_probability(&inputs, &w);
        if !score.is_finite() {
            assert!(res.is_none());
            return;
        }
        if let Some(p) = res {
            assert!(p.is_finite());
            assert!((0.0..=1.0).contains(&p));
        }
    }
}
