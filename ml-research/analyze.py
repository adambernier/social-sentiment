#!/usr/bin/env python3
"""Offline ML feature attribution, volatility modeling & NLP probability calibration.

Uses pure Python 3 + NumPy (no heavy ML dependencies required) with automatic optional
support for `interpret` (Explainable Boosting Machines) when installed in a research env.

Designed for off-hours analysis on read-only CSVs exported by `signal-eval`:
    signal-eval --days 180 \
        --export-features ml-research/data/features.csv \
        --export-calibration ml-research/data/calibration.csv

All supervised evaluations enforce purged, embargoed walk-forward cross-validation so
no training bar whose 6h triple-barrier label overlaps a test fold can leak information.
"""

from __future__ import annotations

import argparse
import csv
import json
import math
import sys
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

import numpy as np

FEATURE_COLUMNS: list[str] = [
    "support_distance_atr",
    "resistance_distance_atr",
    "hourly_volatility",
    "pe_relative",
    "decayed_sentiment",
    "sentiment_sma",
    "sentiment_macd_hist",
    "effective_sample_size",
    "sentiment_z_score",
    "buzz_z",
    "rvol",
    "future_ret_3h_pct",
    "news_sentiment",
    "social_sentiment",
    "news_social_divergence",
    "has_news",
    "has_catalyst_topic",
    "catalyst_post_share",
    "earnings_post_share",
    "technical_post_share",
    "vix_price",
    "days_to_earnings",
    "days_since_earnings",
    "sec_insider_buy_14d",
    "sec_discretionary_sell_14d",
    "sec_scheduled_sell_14d",
    "sec_catalyst_8k_3d",
    "sec_dilution_7d",
    "sec_adverse_8k_7d",
    "trailing_lead_r",
    "trailing_lag_abs_r",
    "et_hour",
    "primary_disclosure_sentiment",
    "syndicated_news_sentiment",
    "has_primary_disclosure",
    "stocktwits_native_sentiment",
]

BINARY_FEATURES: set[str] = {
    "has_news",
    "has_primary_disclosure",
    "has_catalyst_topic",
    "sec_insider_buy_14d",
    "sec_discretionary_sell_14d",
    "sec_scheduled_sell_14d",
    "sec_catalyst_8k_3d",
    "sec_dilution_7d",
    "sec_adverse_8k_7d",
}

MISSING_INDICATOR_FEATURES: set[str] = {
    "pe_relative",
    "days_to_earnings",
    "news_sentiment",
    "primary_disclosure_sentiment",
    "syndicated_news_sentiment",
    "rvol",
    "trailing_lead_r",
}

LAMBDA_GRID: tuple[float, ...] = (0.5, 2.0, 10.0, 50.0, 200.0, 500.0)
META_LAMBDA_GRID: tuple[float, ...] = (1.0, 5.0, 20.0, 100.0, 300.0, 1000.0)

META_FEATURE_COLUMNS: list[str] = [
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
    "earnings_post_share",
    "sec_catalyst_8k_3d",
    "trailing_lead_r",
    "et_hour",
]

COMPACT_VOL_FEATURE_NAMES: list[str] = [
    "log_hourly_volatility",
    "earnings_proximity",
    "has_catalyst_topic",
    "resistance_distance_atr",
    "effective_sample_size",
    "news_sentiment",
    "abs_news_social_divergence",
    "abs_sentiment_z",
    "et_hour_sq_offset",
    "log_vol_6h",
    "log_vol_5d",
]

COMPACT_META_FEATURE_NAMES: list[str] = [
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
]


def _parse_iso_ts(raw: str) -> float:
    text = raw.strip()
    if not text:
        return math.nan
    if text.endswith("Z"):
        text = text[:-1] + "+00:00"
    dt = datetime.fromisoformat(text)
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt.timestamp()


def _parse_float(raw: str) -> float:
    text = raw.strip()
    if not text:
        return math.nan
    try:
        val = float(text)
    except ValueError:
        return math.nan
    return val if math.isfinite(val) else math.nan


def load_csv_rows(path: Path) -> list[dict[str, str]]:
    with path.open("r", encoding="utf-8", newline="") as handle:
        return list(csv.DictReader(handle))


def parse_features_dataset(rows: list[dict[str, str]]) -> dict[str, Any]:
    """Convert raw CSV dict rows into typed NumPy arrays sorted by timestamp."""
    if not rows:
        return {
            "timestamps_s": np.empty(0, dtype=np.float64),
            "resolved_s": np.empty(0, dtype=np.float64),
            "range_end_s": np.empty(0, dtype=np.float64),
            "X": np.empty((0, len(FEATURE_COLUMNS)), dtype=np.float64),
            "feature_names": list(FEATURE_COLUMNS),
            "quality": np.empty(0, dtype=object),
            "realized_ret_pct": np.empty(0, dtype=np.float64),
            "excess_ret_pct": np.empty(0, dtype=np.float64),
            "realized_range_pct": np.empty(0, dtype=np.float64),
            "range_vol_ratio": np.empty(0, dtype=np.float64),
            "prod_v3_score": np.empty(0, dtype=np.float64),
            "prod_v3_emitted": np.empty(0, dtype=bool),
            "symbols": np.empty(0, dtype=object),
            "symbol_bar_index": np.empty(0, dtype=np.int64),
            "price": np.empty(0, dtype=np.float64),
        }

    order = sorted(
        range(len(rows)),
        key=lambda i: (_parse_iso_ts(rows[i].get("timestamp", "")), rows[i].get("symbol", "")),
    )
    n = len(order)
    timestamps_s = np.empty(n, dtype=np.float64)
    resolved_s = np.full(n, np.nan, dtype=np.float64)
    range_end_s = np.full(n, np.nan, dtype=np.float64)
    X = np.full((n, len(FEATURE_COLUMNS)), np.nan, dtype=np.float64)
    quality = np.empty(n, dtype=object)
    realized_ret_pct = np.full(n, np.nan, dtype=np.float64)
    excess_ret_pct = np.full(n, np.nan, dtype=np.float64)
    realized_range_pct = np.full(n, np.nan, dtype=np.float64)
    range_vol_ratio = np.full(n, np.nan, dtype=np.float64)
    prod_v3_score = np.full(n, np.nan, dtype=np.float64)
    prod_v3_emitted = np.zeros(n, dtype=bool)
    symbols = np.empty(n, dtype=object)
    symbol_bar_index = np.zeros(n, dtype=np.int64)
    price = np.full(n, np.nan, dtype=np.float64)
    seen_counts: dict[str, int] = {}

    for out_i, src_i in enumerate(order):
        r = rows[src_i]
        timestamps_s[out_i] = _parse_iso_ts(r.get("timestamp", ""))
        resolved_s[out_i] = _parse_iso_ts(r.get("forward_resolved_at", ""))
        range_end_s[out_i] = _parse_iso_ts(r.get("forward_range_end_at", ""))
        for j, col in enumerate(FEATURE_COLUMNS):
            X[out_i, j] = _parse_float(r.get(col, ""))
        quality[out_i] = (r.get("forward_barrier_quality") or "").strip().lower()
        realized_ret_pct[out_i] = _parse_float(r.get("forward_realized_return_pct", ""))
        excess_ret_pct[out_i] = _parse_float(r.get("forward_excess_return_pct", ""))
        realized_range_pct[out_i] = _parse_float(r.get("forward_realized_range_pct", ""))
        range_vol_ratio[out_i] = _parse_float(r.get("forward_range_vol_ratio", ""))
        prod_v3_score[out_i] = _parse_float(r.get("prod_v3_score", ""))
        prod_v3_emitted[out_i] = (r.get("prod_v3_emitted") or "").strip() in ("1", "true", "True")
        price[out_i] = _parse_float(r.get("price", ""))
        sym = (r.get("symbol") or "").strip().upper()
        symbols[out_i] = sym
        idx_for_sym = seen_counts.get(sym, 0)
        symbol_bar_index[out_i] = idx_for_sym
        seen_counts[sym] = idx_for_sym + 1

    return {
        "timestamps_s": timestamps_s,
        "resolved_s": resolved_s,
        "range_end_s": np.where(
            np.isfinite(range_end_s),
            range_end_s,
            np.where(
                np.isfinite(resolved_s),
                np.maximum(resolved_s, timestamps_s + 24.0 * 3600.0),
                timestamps_s + 24.0 * 3600.0,
            ),
        ),
        "X": X,
        "feature_names": list(FEATURE_COLUMNS),
        "quality": quality,
        "realized_ret_pct": realized_ret_pct,
        "excess_ret_pct": excess_ret_pct,
        "realized_range_pct": realized_range_pct,
        "range_vol_ratio": range_vol_ratio,
        "prod_v3_score": prod_v3_score,
        "prod_v3_emitted": prod_v3_emitted,
        "symbols": symbols,
        "symbol_bar_index": symbol_bar_index,
        "price": price,
    }


def build_purged_folds(
    timestamps_s: np.ndarray,
    resolved_s: np.ndarray,
    train_days: int = 42,
    test_days: int = 14,
    embargo_hours: int = 6,
    min_train: int = 20,
    min_test: int = 5,
) -> list[tuple[np.ndarray, np.ndarray]]:
    """Build strictly purged, embargoed walk-forward index folds.

    Any training observation whose `resolved_s >= test_start_s` (or whose
    `timestamps_s + embargo_hours >= test_start_s` when `resolved_s` is NaN)
    is dropped from the training fold to prevent triple-barrier label overlap.
    """
    n = len(timestamps_s)
    if n == 0 or train_days <= 0 or test_days <= 0:
        return []
    valid_t = timestamps_s[np.isfinite(timestamps_s)]
    if valid_t.size == 0:
        return []

    t_min = float(np.min(valid_t))
    t_max = float(np.max(valid_t))
    train_sec = float(train_days) * 86400.0
    test_sec = float(test_days) * 86400.0
    embargo_sec = max(0.0, float(embargo_hours)) * 3600.0

    # Fallback label end timestamp when resolved_s is missing
    label_end_s = np.where(np.isfinite(resolved_s), resolved_s, timestamps_s + embargo_sec)

    folds: list[tuple[np.ndarray, np.ndarray]] = []
    test_start = t_min + train_sec
    while test_start < t_max:
        test_end = test_start + test_sec
        train_start = test_start - train_sec
        train_mask = (
            np.isfinite(timestamps_s)
            & (timestamps_s >= train_start)
            & (timestamps_s < test_start)
            & (label_end_s < test_start)
        )
        test_mask = (
            np.isfinite(timestamps_s)
            & (timestamps_s >= test_start)
            & (timestamps_s < test_end)
        )
        train_idx = np.flatnonzero(train_mask)
        test_idx = np.flatnonzero(test_mask)
        if train_idx.size >= min_train and test_idx.size >= min_test:
            folds.append((train_idx, test_idx))
        test_start = test_end
    return folds


@dataclass
class FeaturePreprocessor:
    """Fold-local preprocessor: median imputation, missingness flags, winsorization & z-scaling."""

    feature_names: list[str]
    medians: np.ndarray
    means: np.ndarray
    stds: np.ndarray
    missing_flag_indices: list[int]
    output_names: list[str]

    @classmethod
    def fit(cls, X: np.ndarray, feature_names: list[str]) -> "FeaturePreprocessor":
        n_cols = X.shape[1]
        medians = np.zeros(n_cols, dtype=np.float64)
        missing_flag_indices: list[int] = []
        for j in range(n_cols):
            col = X[:, j]
            finite = col[np.isfinite(col)]
            medians[j] = float(np.median(finite)) if finite.size > 0 else 0.0
            if feature_names[j] in MISSING_INDICATOR_FEATURES and 0 < finite.size < len(col):
                missing_flag_indices.append(j)

        X_imp = np.where(np.isfinite(X), X, medians)
        means = np.mean(X_imp, axis=0)
        stds = np.std(X_imp, axis=0)
        stds = np.where(stds > 1e-8, stds, 1.0)

        output_names = list(feature_names) + [
            f"{feature_names[j]}__is_missing" for j in missing_flag_indices
        ]
        return cls(
            feature_names=list(feature_names),
            medians=medians,
            means=means,
            stds=stds,
            missing_flag_indices=missing_flag_indices,
            output_names=output_names,
        )

    def transform(self, X: np.ndarray) -> np.ndarray:
        X_imp = np.where(np.isfinite(X), X, self.medians)
        X_std = (X_imp - self.means) / self.stds
        X_std = np.clip(X_std, -5.0, 5.0)
        # Zero out constant columns cleanly
        if not self.missing_flag_indices:
            return X_std
        flags = np.column_stack(
            [(~np.isfinite(X[:, j])).astype(np.float64) for j in self.missing_flag_indices]
        )
        return np.hstack([X_std, flags])


@dataclass
class LinearModel:
    coef: np.ndarray
    intercept: float
    l2_lambda: float


def _sigmoid(z: np.ndarray) -> np.ndarray:
    z_clip = np.clip(z, -35.0, 35.0)
    return 1.0 / (1.0 + np.exp(-z_clip))


def _logit(p: np.ndarray) -> np.ndarray:
    p_clip = np.clip(p, 1e-6, 1.0 - 1e-6)
    return np.log(p_clip / (1.0 - p_clip))


def fit_l2_logistic(
    X: np.ndarray,
    y: np.ndarray,
    l2_lambda: float = 2.0,
    max_iter: int = 40,
    tol: float = 1e-7,
) -> LinearModel:
    """Fit L2-regularized logistic regression via damped Newton-IRLS (unpenalized intercept)."""
    n, d = X.shape
    y_f = y.astype(np.float64)
    p0 = float(np.clip(np.mean(y_f), 1e-4, 1.0 - 1e-4))
    w = np.zeros(d + 1, dtype=np.float64)
    w[0] = math.log(p0 / (1.0 - p0))

    Xa = np.hstack([np.ones((n, 1), dtype=np.float64), X])
    reg = np.full(d + 1, max(1e-6, float(l2_lambda)), dtype=np.float64)
    reg[0] = 1e-6  # keep intercept unpenalized while ensuring invertibility

    for _ in range(max_iter):
        eta = Xa @ w
        p = _sigmoid(eta)
        weights = np.clip(p * (1.0 - p), 1e-6, 0.25)
        grad = Xa.T @ (p - y_f) + reg * w
        # H = X^T W X + diag(reg)
        Xw = Xa * weights[:, None]
        H = Xw.T @ Xa
        H[np.diag_indices_from(H)] += reg
        try:
            step = np.linalg.solve(H, grad)
        except np.linalg.LinAlgError:
            H[np.diag_indices_from(H)] += 1e-3
            step = np.linalg.lstsq(H, grad, rcond=None)[0]

        # Backtracking line search for guaranteed monotonicity
        base_nll = float(
            np.sum(np.logaddexp(0.0, eta) - y_f * eta) + 0.5 * np.sum(reg * w * w)
        )
        alpha = 1.0
        accepted = False
        while alpha >= 1e-4:
            cand = w - alpha * step
            cand_eta = Xa @ cand
            cand_nll = float(
                np.sum(np.logaddexp(0.0, cand_eta) - y_f * cand_eta)
                + 0.5 * np.sum(reg * cand * cand)
            )
            if math.isfinite(cand_nll) and cand_nll <= base_nll + 1e-9:
                diff = float(np.max(np.abs(alpha * step)))
                w = cand
                accepted = True
                if diff < tol:
                    return LinearModel(coef=w[1:].copy(), intercept=float(w[0]), l2_lambda=l2_lambda)
                break
            alpha *= 0.5
        if not accepted:
            break

    return LinearModel(coef=w[1:].copy(), intercept=float(w[0]), l2_lambda=l2_lambda)


def predict_logistic_proba(model: LinearModel, X: np.ndarray) -> np.ndarray:
    return _sigmoid(X @ model.coef + model.intercept)


def fit_ridge(X: np.ndarray, y: np.ndarray, l2_lambda: float = 2.0) -> LinearModel:
    """Closed-form Ridge regression with unpenalized intercept."""
    n, d = X.shape
    y_f = y.astype(np.float64)
    Xa = np.hstack([np.ones((n, 1), dtype=np.float64), X])
    reg = np.full(d + 1, max(1e-6, float(l2_lambda)), dtype=np.float64)
    reg[0] = 1e-9
    A = Xa.T @ Xa
    A[np.diag_indices_from(A)] += reg
    b = Xa.T @ y_f
    try:
        w = np.linalg.solve(A, b)
    except np.linalg.LinAlgError:
        w = np.linalg.lstsq(A, b, rcond=None)[0]
    return LinearModel(coef=w[1:].copy(), intercept=float(w[0]), l2_lambda=l2_lambda)


def predict_ridge(model: LinearModel, X: np.ndarray) -> np.ndarray:
    return X @ model.coef + model.intercept


def brier_score(y_true: np.ndarray, y_prob: np.ndarray) -> float:
    return float(np.mean((y_true - y_prob) ** 2))


def log_loss(y_true: np.ndarray, y_prob: np.ndarray) -> float:
    p = np.clip(y_prob, 1e-6, 1.0 - 1e-6)
    return float(-np.mean(y_true * np.log(p) + (1.0 - y_true) * np.log(1.0 - p)))


def roc_auc_score(y_true: np.ndarray, y_score: np.ndarray) -> float | None:
    """Exact tie-aware Mann-Whitney U ROC AUC."""
    y = y_true.astype(np.int64)
    n_pos = int(np.sum(y == 1))
    n_neg = int(np.sum(y == 0))
    if n_pos == 0 or n_neg == 0:
        return None
    ranks = _average_ranks(y_score)
    pos_rank_sum = float(np.sum(ranks[y == 1]))
    auc = (pos_rank_sum - n_pos * (n_pos + 1) / 2.0) / (n_pos * n_neg)
    return float(np.clip(auc, 0.0, 1.0))


def _average_ranks(values: np.ndarray) -> np.ndarray:
    order = np.argsort(values, kind="mergesort")
    sorted_vals = values[order]
    n = len(values)
    ranks = np.empty(n, dtype=np.float64)
    i = 0
    while i < n:
        j = i
        while j + 1 < n and sorted_vals[j + 1] == sorted_vals[i]:
            j += 1
        avg_rank = 0.5 * (i + j) + 1.0
        ranks[order[i : j + 1]] = avg_rank
        i = j + 1
    return ranks


def expected_calibration_error(
    y_true: np.ndarray, y_prob: np.ndarray, n_bins: int = 10
) -> tuple[float, list[dict[str, float]]]:
    """Compute ECE and reliability-diagram bins."""
    n = len(y_true)
    if n == 0:
        return math.nan, []
    p = np.clip(y_prob, 0.0, 1.0)
    edges = np.linspace(0.0, 1.0, n_bins + 1)
    ece = 0.0
    bins: list[dict[str, float]] = []
    for k in range(n_bins):
        lo, hi = float(edges[k]), float(edges[k + 1])
        if k == n_bins - 1:
            mask = (p >= lo) & (p <= hi)
        else:
            mask = (p >= lo) & (p < hi)
        cnt = int(np.sum(mask))
        if cnt == 0:
            continue
        conf = float(np.mean(p[mask]))
        acc = float(np.mean(y_true[mask]))
        ece += (cnt / n) * abs(acc - conf)
        bins.append(
            {
                "bin_low": round(lo, 2),
                "bin_high": round(hi, 2),
                "count": cnt,
                "mean_prob": round(conf, 4),
                "empirical_rate": round(acc, 4),
            }
        )
    return float(ece), bins


def r2_score(y_true: np.ndarray, y_pred: np.ndarray) -> float | None:
    ss_res = float(np.sum((y_true - y_pred) ** 2))
    ss_tot = float(np.sum((y_true - np.mean(y_true)) ** 2))
    if ss_tot <= 1e-12:
        return None
    return 1.0 - (ss_res / ss_tot)


def spearman_corr(x: np.ndarray, y: np.ndarray) -> float | None:
    mask = np.isfinite(x) & np.isfinite(y)
    if int(np.sum(mask)) < 5:
        return None
    rx = _average_ranks(x[mask])
    ry = _average_ranks(y[mask])
    sx = float(np.std(rx))
    sy = float(np.std(ry))
    if sx <= 1e-12 or sy <= 1e-12:
        return None
    return float(np.corrcoef(rx, ry)[0, 1])


def _select_lambda_logistic(
    X_raw: np.ndarray,
    y: np.ndarray,
    timestamps_s: np.ndarray,
    resolved_s: np.ndarray,
) -> float:
    """Quick inner 70/30 chronological purged split for L2 lambda selection."""
    n = len(y)
    if n < 60:
        return 10.0
    split_idx = int(n * 0.7)
    val_start = timestamps_s[split_idx]
    label_end = np.where(np.isfinite(resolved_s), resolved_s, timestamps_s + 6 * 3600.0)
    tr_idx = np.flatnonzero((np.arange(n) < split_idx) & (label_end < val_start))
    va_idx = np.flatnonzero(np.arange(n) >= split_idx)
    if tr_idx.size < 25 or va_idx.size < 10:
        return 10.0
    if len(np.unique(y[tr_idx])) < 2:
        return 10.0

    prep = FeaturePreprocessor.fit(X_raw[tr_idx], FEATURE_COLUMNS)
    X_tr = prep.transform(X_raw[tr_idx])
    X_va = prep.transform(X_raw[va_idx])
    best_lam = 10.0
    best_ll = math.inf
    for lam in LAMBDA_GRID:
        model = fit_l2_logistic(X_tr, y[tr_idx], l2_lambda=lam)
        probs = predict_logistic_proba(model, X_va)
        ll = log_loss(y[va_idx], probs)
        if ll < best_ll:
            best_ll = ll
            best_lam = lam
    return best_lam


def _select_lambda_ridge(
    X_raw: np.ndarray,
    y: np.ndarray,
    timestamps_s: np.ndarray,
    resolved_s: np.ndarray,
) -> float:
    n = len(y)
    if n < 60:
        return 10.0
    split_idx = int(n * 0.7)
    val_start = timestamps_s[split_idx]
    label_end = np.where(np.isfinite(resolved_s), resolved_s, timestamps_s + 6 * 3600.0)
    tr_idx = np.flatnonzero((np.arange(n) < split_idx) & (label_end < val_start))
    va_idx = np.flatnonzero(np.arange(n) >= split_idx)
    if tr_idx.size < 25 or va_idx.size < 10:
        return 10.0
    prep = FeaturePreprocessor.fit(X_raw[tr_idx], FEATURE_COLUMNS)
    X_tr = prep.transform(X_raw[tr_idx])
    X_va = prep.transform(X_raw[va_idx])
    best_lam = 10.0
    best_mse = math.inf
    for lam in LAMBDA_GRID:
        model = fit_ridge(X_tr, y[tr_idx], l2_lambda=lam)
        preds = predict_ridge(model, X_va)
        mse = float(np.mean((y[va_idx] - preds) ** 2))
        if mse < best_mse:
            best_mse = mse
            best_lam = lam
    return best_lam


def _compute_binned_curves(
    X: np.ndarray,
    feature_names: list[str],
    y_good: np.ndarray,
    ret_pct: np.ndarray,
    range_pct: np.ndarray,
) -> dict[str, list[dict[str, Any]]]:
    curves: dict[str, list[dict[str, Any]]] = {}
    for j, name in enumerate(feature_names):
        col = X[:, j]
        valid = np.isfinite(col)
        if int(np.sum(valid)) < 25:
            continue
        bins: list[dict[str, Any]] = []
        if name in BINARY_FEATURES:
            for val, label in ((0.0, "0 (no)"), (1.0, "1 (yes)")):
                mask = valid & (col == val)
                cnt = int(np.sum(mask))
                if cnt == 0:
                    continue
                r_mask = mask & np.isfinite(ret_pct)
                g_mask = mask & np.isfinite(range_pct)
                bins.append(
                    {
                        "label": label,
                        "count": cnt,
                        "hit_rate": round(float(np.mean(y_good[mask])), 4),
                        "avg_return_pct": (
                            round(float(np.mean(ret_pct[r_mask])), 4)
                            if int(np.sum(r_mask)) > 0
                            else None
                        ),
                        "avg_range_pct": (
                            round(float(np.mean(range_pct[g_mask])), 4)
                            if int(np.sum(g_mask)) > 0
                            else None
                        ),
                    }
                )
        else:
            qs = np.quantile(col[valid], [0.0, 0.2, 0.4, 0.6, 0.8, 1.0])
            edges = np.unique(qs)
            if len(edges) < 3:
                continue
            for k in range(len(edges) - 1):
                lo, hi = float(edges[k]), float(edges[k + 1])
                if k == len(edges) - 2:
                    mask = valid & (col >= lo) & (col <= hi)
                else:
                    mask = valid & (col >= lo) & (col < hi)
                cnt = int(np.sum(mask))
                if cnt == 0:
                    continue
                r_mask = mask & np.isfinite(ret_pct)
                g_mask = mask & np.isfinite(range_pct)
                bins.append(
                    {
                        "label": f"[{lo:.3g}, {hi:.3g}]",
                        "count": cnt,
                        "hit_rate": round(float(np.mean(y_good[mask])), 4),
                        "avg_return_pct": (
                            round(float(np.mean(ret_pct[r_mask])), 4)
                            if int(np.sum(r_mask)) > 0
                            else None
                        ),
                        "avg_range_pct": (
                            round(float(np.mean(range_pct[g_mask])), 4)
                            if int(np.sum(g_mask)) > 0
                            else None
                        ),
                    }
                )
        if len(bins) >= 2:
            curves[name] = bins
    return curves


def run_direction_analysis(
    dataset: dict[str, Any],
    train_days: int = 42,
    test_days: int = 14,
    embargo_hours: int = 6,
    n_repeats: int = 20,
    seed: int = 42,
    ebm_n_jobs: int = 4,
) -> dict[str, Any]:
    """Target 1: Predict triple-barrier `good` vs `bad` across all resolved open bars."""
    q = dataset["quality"]
    mask = (q == "good") | (q == "bad")
    X_all = dataset["X"][mask]
    y_all = (q[mask] == "good").astype(np.float64)
    ts_all = dataset["timestamps_s"][mask]
    res_all = dataset["resolved_s"][mask]
    ret_all = dataset["realized_ret_pct"][mask]
    ex_full = dataset.get("excess_ret_pct")
    if ex_full is None or len(ex_full) != len(q):
        ex_full = np.full(len(q), np.nan, dtype=np.float64)
    ex_all = ex_full[mask]
    rng_all = dataset["realized_range_pct"][mask]
    v3_score = dataset["prod_v3_score"][mask]
    v3_emit = dataset["prod_v3_emitted"][mask]
    sym_all = dataset["symbols"][mask]
    feature_names: list[str] = dataset["feature_names"]

    n = len(y_all)
    if n < 50 or len(np.unique(y_all)) < 2:
        return {"status": "insufficient_data", "n_rows": int(n)}

    folds = build_purged_folds(ts_all, res_all, train_days, test_days, embargo_hours)
    if not folds:
        # Fallback single chronological purged 70/30 split when span < train_days + test_days
        split_idx = int(n * 0.7)
        val_start = ts_all[split_idx]
        label_end = np.where(np.isfinite(res_all), res_all, ts_all + embargo_hours * 3600.0)
        tr_idx = np.flatnonzero((np.arange(n) < split_idx) & (label_end < val_start))
        te_idx = np.flatnonzero(np.arange(n) >= split_idx)
        if tr_idx.size < 20 or te_idx.size < 5:
            return {"status": "insufficient_folds", "n_rows": int(n)}
        folds = [(tr_idx, te_idx)]

    oos_idx_parts: list[np.ndarray] = []
    oos_prob_parts: list[np.ndarray] = []
    fold_models: list[tuple[FeaturePreprocessor, LinearModel, np.ndarray]] = []
    chosen_lambdas: list[float] = []
    ebm_prob_parts: list[np.ndarray] = []
    ebm_available = False

    try:
        from interpret.glassbox import ExplainableBoostingClassifier  # type: ignore[import-not-found]

        ebm_available = True
    except ImportError:
        ExplainableBoostingClassifier = None

    for tr_idx, te_idx in folds:
        if len(np.unique(y_all[tr_idx])) < 2:
            continue
        lam = _select_lambda_logistic(X_all[tr_idx], y_all[tr_idx], ts_all[tr_idx], res_all[tr_idx])
        chosen_lambdas.append(lam)
        prep = FeaturePreprocessor.fit(X_all[tr_idx], feature_names)
        X_tr = prep.transform(X_all[tr_idx])
        X_te = prep.transform(X_all[te_idx])
        model = fit_l2_logistic(X_tr, y_all[tr_idx], l2_lambda=lam)
        probs = predict_logistic_proba(model, X_te)
        oos_idx_parts.append(te_idx)
        oos_prob_parts.append(probs)
        fold_models.append((prep, model, te_idx))

        if ebm_available and ExplainableBoostingClassifier is not None:
            ebm = ExplainableBoostingClassifier(
                feature_names=prep.output_names,
                interactions=3,
                max_bins=32,
                random_state=seed,
                n_jobs=ebm_n_jobs,
            )
            ebm.fit(X_tr, y_all[tr_idx])
            ebm_prob_parts.append(ebm.predict_proba(X_te)[:, 1])

    if not oos_idx_parts:
        return {"status": "insufficient_folds", "n_rows": int(n)}

    oos_idx = np.concatenate(oos_idx_parts)
    oos_prob = np.concatenate(oos_prob_parts)
    y_oos = y_all[oos_idx]
    ret_oos = ret_all[oos_idx]
    ex_oos = ex_all[oos_idx]
    sym_oos = sym_all[oos_idx]
    v3_oos_score = v3_score[oos_idx]
    v3_oos_emit = v3_emit[oos_idx]

    base_rate = float(np.mean(y_oos))
    base_brier = brier_score(y_oos, np.full_like(y_oos, base_rate))
    base_ll = log_loss(y_oos, np.full_like(y_oos, base_rate))
    model_brier = brier_score(y_oos, oos_prob)
    model_ll = log_loss(y_oos, oos_prob)
    model_auc = roc_auc_score(y_oos, oos_prob)
    model_ece, _ = expected_calibration_error(y_oos, oos_prob)

    # Top-decile slice
    decile_cut = float(np.quantile(oos_prob, 0.90))
    top_mask = oos_prob >= decile_cut
    top_ret_mask = top_mask & np.isfinite(ret_oos)

    # Production v3 on exact same OOS bars
    v3_mask = np.isfinite(v3_oos_score) & (v3_oos_score >= 50.0)
    v3_emit_mask = v3_oos_emit
    v3_ret_mask = v3_mask & np.isfinite(ret_oos)
    v3_emit_ret_mask = v3_emit_mask & np.isfinite(ret_oos)

    # Seeded OOS permutation importance (per raw feature column, across all folds)
    rng = np.random.default_rng(seed)
    perm_importance: list[dict[str, Any]] = []
    for j, name in enumerate(feature_names):
        delta_briers: list[float] = []
        delta_aucs: list[float] = []
        for _ in range(n_repeats):
            perm_probs_parts: list[np.ndarray] = []
            for prep, model, te_idx in fold_models:
                X_perm = X_all[te_idx].copy()
                rng.shuffle(X_perm[:, j])
                perm_probs_parts.append(predict_logistic_proba(model, prep.transform(X_perm)))
            perm_probs = np.concatenate(perm_probs_parts)
            delta_briers.append(brier_score(y_oos, perm_probs) - model_brier)
            if model_auc is not None:
                p_auc = roc_auc_score(y_oos, perm_probs)
                if p_auc is not None:
                    delta_aucs.append(model_auc - p_auc)
        perm_importance.append(
            {
                "feature": name,
                "delta_brier": round(float(np.mean(delta_briers)), 6),
                "delta_auc": round(float(np.mean(delta_aucs)), 6) if delta_aucs else None,
            }
        )
    perm_importance.sort(key=lambda d: d["delta_brier"], reverse=True)

    # Full-sample standardized coefficients for direction/odds-ratio inspection
    median_lam = float(np.median(chosen_lambdas))
    full_prep = FeaturePreprocessor.fit(X_all, feature_names)
    full_model = fit_l2_logistic(full_prep.transform(X_all), y_all, l2_lambda=median_lam)
    coefs = [
        {
            "feature": fname,
            "coef": round(float(c), 4),
            "odds_ratio_1sd": round(math.exp(float(np.clip(c, -10.0, 10.0))), 4),
        }
        for fname, c in zip(full_prep.output_names, full_model.coef)
    ]
    coefs.sort(key=lambda d: abs(d["coef"]), reverse=True)

    ebm_summary: dict[str, Any] | None = None
    if ebm_available and ExplainableBoostingClassifier is not None and ebm_prob_parts:
        ebm_probs = np.concatenate(ebm_prob_parts)
        full_ebm = ExplainableBoostingClassifier(
            feature_names=full_prep.output_names,
            interactions=3,
            max_bins=32,
            random_state=seed,
            n_jobs=ebm_n_jobs,
        )
        full_ebm.fit(full_prep.transform(X_all), y_all)
        ebm_summary = {
            "auc": round(roc_auc_score(y_oos, ebm_probs) or 0.0, 4),
            "brier": round(brier_score(y_oos, ebm_probs), 5),
            "log_loss": round(log_loss(y_oos, ebm_probs), 5),
            "top_terms": _extract_ebm_top_terms(full_ebm, full_prep.output_names, top_k=12),
        }

    # Per-symbol OOS breakdown
    per_symbol_oos: list[dict[str, Any]] = []
    for sym in sorted({str(s) for s in sym_oos if str(s)}):
        sm = sym_oos == sym
        s_y = y_oos[sm]
        s_p = oos_prob[sm]
        s_auc = roc_auc_score(s_y, s_p)
        s_v3_em = sm & v3_oos_emit
        s_v3_ret = s_v3_em & np.isfinite(ret_oos)
        s_v3_ex = s_v3_em & np.isfinite(ex_oos)
        per_symbol_oos.append(
            {
                "symbol": sym,
                "n_oos": int(np.sum(sm)),
                "base_rate": round(float(np.mean(s_y)), 4),
                "logistic_auc": round(s_auc, 4) if s_auc is not None else None,
                "logistic_brier": round(brier_score(s_y, s_p), 5),
                "v3_emitted_count": int(np.sum(s_v3_em)),
                "v3_emitted_hit_rate": (
                    round(float(np.mean(y_oos[s_v3_em])), 4) if int(np.sum(s_v3_em)) > 0 else None
                ),
                "v3_emitted_avg_ret_pct": (
                    round(float(np.mean(ret_oos[s_v3_ret])), 4)
                    if int(np.sum(s_v3_ret)) > 0
                    else None
                ),
                "v3_emitted_avg_excess_ret_pct": (
                    round(float(np.mean(ex_oos[s_v3_ex])), 4)
                    if int(np.sum(s_v3_ex)) > 0
                    else None
                ),
            }
        )

    return {
        "status": "ok",
        "n_rows": int(n),
        "n_oos": int(len(oos_idx)),
        "n_folds": len(fold_models),
        "median_lambda": median_lam,
        "base_rate": round(base_rate, 4),
        "baseline_brier": round(base_brier, 5),
        "baseline_log_loss": round(base_ll, 5),
        "logistic_oos": {
            "auc": round(model_auc, 4) if model_auc is not None else None,
            "brier": round(model_brier, 5),
            "brier_skill": round(1.0 - model_brier / base_brier, 4) if base_brier > 0 else None,
            "log_loss": round(model_ll, 5),
            "ece": round(model_ece, 4),
            "top_decile_count": int(np.sum(top_mask)),
            "top_decile_hit_rate": round(float(np.mean(y_oos[top_mask])), 4),
            "top_decile_avg_ret_pct": (
                round(float(np.mean(ret_oos[top_ret_mask])), 4)
                if int(np.sum(top_ret_mask)) > 0
                else None
            ),
        },
        "prod_v3_oos": {
            "score_ge_50_count": int(np.sum(v3_mask)),
            "score_ge_50_hit_rate": (
                round(float(np.mean(y_oos[v3_mask])), 4) if int(np.sum(v3_mask)) > 0 else None
            ),
            "score_ge_50_avg_ret_pct": (
                round(float(np.mean(ret_oos[v3_ret_mask])), 4)
                if int(np.sum(v3_ret_mask)) > 0
                else None
            ),
            "emitted_count": int(np.sum(v3_emit_mask)),
            "emitted_hit_rate": (
                round(float(np.mean(y_oos[v3_emit_mask])), 4)
                if int(np.sum(v3_emit_mask)) > 0
                else None
            ),
            "emitted_avg_ret_pct": (
                round(float(np.mean(ret_oos[v3_emit_ret_mask])), 4)
                if int(np.sum(v3_emit_ret_mask)) > 0
                else None
            ),
        },
        "ebm_oos": ebm_summary,
        "per_symbol_oos": per_symbol_oos,
        "permutation_importance": perm_importance,
        "coefficients": coefs,
        "binned_curves": _compute_binned_curves(X_all, feature_names, y_all, ret_all, rng_all),
    }


def _evaluate_volatility_target(
    X_all: np.ndarray,
    y_all: np.ndarray,
    raw_target: np.ndarray,
    ts_all: np.ndarray,
    res_all: np.ndarray,
    feature_names: list[str],
    train_days: int,
    test_days: int,
    embargo_hours: int,
    n_repeats: int,
    seed: int,
    ebm_n_jobs: int = 4,
) -> dict[str, Any]:
    n = len(y_all)
    if n < 50:
        return {"status": "insufficient_data", "n_rows": int(n)}

    folds = build_purged_folds(ts_all, res_all, train_days, test_days, embargo_hours)
    if not folds:
        split_idx = int(n * 0.7)
        val_start = ts_all[split_idx]
        label_end = np.where(np.isfinite(res_all), res_all, ts_all + embargo_hours * 3600.0)
        tr_idx = np.flatnonzero((np.arange(n) < split_idx) & (label_end < val_start))
        te_idx = np.flatnonzero(np.arange(n) >= split_idx)
        if tr_idx.size < 20 or te_idx.size < 5:
            return {"status": "insufficient_folds", "n_rows": int(n)}
        folds = [(tr_idx, te_idx)]

    oos_idx_parts: list[np.ndarray] = []
    oos_pred_parts: list[np.ndarray] = []
    fold_models: list[tuple[FeaturePreprocessor, LinearModel, np.ndarray]] = []
    chosen_lambdas: list[float] = []

    ebm_available = False
    try:
        from interpret.glassbox import ExplainableBoostingRegressor  # type: ignore[import-not-found]

        ebm_available = True
    except ImportError:
        ExplainableBoostingRegressor = None
    ebm_pred_parts: list[np.ndarray] = []

    for tr_idx, te_idx in folds:
        lam = _select_lambda_ridge(X_all[tr_idx], y_all[tr_idx], ts_all[tr_idx], res_all[tr_idx])
        chosen_lambdas.append(lam)
        prep = FeaturePreprocessor.fit(X_all[tr_idx], feature_names)
        X_tr = prep.transform(X_all[tr_idx])
        X_te = prep.transform(X_all[te_idx])
        model = fit_ridge(X_tr, y_all[tr_idx], l2_lambda=lam)
        preds = predict_ridge(model, X_te)
        oos_idx_parts.append(te_idx)
        oos_pred_parts.append(preds)
        fold_models.append((prep, model, te_idx))

        if ebm_available and ExplainableBoostingRegressor is not None:
            ebm = ExplainableBoostingRegressor(
                feature_names=prep.output_names,
                interactions=3,
                max_bins=32,
                random_state=seed,
                n_jobs=ebm_n_jobs,
            )
            ebm.fit(X_tr, y_all[tr_idx])
            ebm_pred_parts.append(ebm.predict(X_te))

    oos_idx = np.concatenate(oos_idx_parts)
    oos_pred = np.concatenate(oos_pred_parts)
    y_oos = y_all[oos_idx]
    raw_oos = raw_target[oos_idx]

    base_r2 = r2_score(y_oos, oos_pred)
    mae = float(np.mean(np.abs(y_oos - oos_pred)))
    spearman = spearman_corr(y_oos, oos_pred)
    decile_cut = float(np.quantile(oos_pred, 0.90))
    top_mask = oos_pred >= decile_cut

    rng = np.random.default_rng(seed)
    perm_importance: list[dict[str, Any]] = []
    for j, name in enumerate(feature_names):
        delta_r2s: list[float] = []
        for _ in range(n_repeats):
            perm_parts: list[np.ndarray] = []
            for prep, model, te_idx in fold_models:
                X_perm = X_all[te_idx].copy()
                rng.shuffle(X_perm[:, j])
                perm_parts.append(predict_ridge(model, prep.transform(X_perm)))
            perm_pred = np.concatenate(perm_parts)
            p_r2 = r2_score(y_oos, perm_pred)
            if base_r2 is not None and p_r2 is not None:
                delta_r2s.append(base_r2 - p_r2)
        perm_importance.append(
            {
                "feature": name,
                "delta_r2": round(float(np.mean(delta_r2s)), 6) if delta_r2s else None,
            }
        )
    perm_importance.sort(
        key=lambda d: d["delta_r2"] if d["delta_r2"] is not None else -math.inf, reverse=True
    )

    ebm_summary: dict[str, Any] | None = None
    if ebm_available and ExplainableBoostingRegressor is not None and ebm_pred_parts:
        ebm_pred = np.concatenate(ebm_pred_parts)
        e_r2 = r2_score(y_oos, ebm_pred)
        e_sp = spearman_corr(y_oos, ebm_pred)
        full_prep = FeaturePreprocessor.fit(X_all, feature_names)
        full_ebm = ExplainableBoostingRegressor(
            feature_names=full_prep.output_names,
            interactions=3,
            max_bins=32,
            random_state=seed,
            n_jobs=ebm_n_jobs,
        )
        full_ebm.fit(full_prep.transform(X_all), y_all)
        ebm_summary = {
            "r2": round(e_r2, 4) if e_r2 is not None else None,
            "mae": round(float(np.mean(np.abs(y_oos - ebm_pred))), 5),
            "spearman": round(e_sp, 4) if e_sp is not None else None,
            "top_terms": _extract_ebm_top_terms(full_ebm, full_prep.output_names, top_k=12),
        }

    return {
        "status": "ok",
        "n_rows": int(n),
        "n_oos": int(len(oos_idx)),
        "n_folds": len(fold_models),
        "median_lambda": float(np.median(chosen_lambdas)),
        "ridge_oos": {
            "r2": round(base_r2, 4) if base_r2 is not None else None,
            "mae": round(mae, 5),
            "spearman": round(spearman, 4) if spearman is not None else None,
            "median_actual": round(float(np.median(raw_oos)), 4),
            "top_decile_mean_actual": round(float(np.mean(raw_oos[top_mask])), 4),
        },
        "ebm_oos": ebm_summary,
        "permutation_importance": perm_importance,
    }


def run_volatility_analysis(
    dataset: dict[str, Any],
    train_days: int = 42,
    test_days: int = 14,
    embargo_hours: int = 6,
    n_repeats: int = 20,
    seed: int = 42,
    ebm_n_jobs: int = 4,
) -> dict[str, Any]:
    """Target 2: Predict absolute 6h realized range and volatility surprise ratio."""
    feature_names: list[str] = dataset["feature_names"]
    # Purge using the full 6-open-bar range end timestamp rather than early-exit barrier time.
    range_end_all = dataset.get("range_end_s")
    if range_end_all is None or len(range_end_all) != len(dataset["timestamps_s"]):
        range_end_all = np.where(
            np.isfinite(dataset["resolved_s"]),
            np.maximum(dataset["resolved_s"], dataset["timestamps_s"] + 24.0 * 3600.0),
            dataset["timestamps_s"] + 24.0 * 3600.0,
        )
    range_raw = dataset["realized_range_pct"]
    range_mask = np.isfinite(range_raw) & (range_raw >= 0.0)
    abs_range = _evaluate_volatility_target(
        dataset["X"][range_mask],
        np.log1p(range_raw[range_mask]),
        range_raw[range_mask],
        dataset["timestamps_s"][range_mask],
        range_end_all[range_mask],
        feature_names,
        train_days,
        test_days,
        embargo_hours,
        n_repeats,
        seed,
        ebm_n_jobs=ebm_n_jobs,
    )

    ratio_raw = dataset["range_vol_ratio"]
    ratio_mask = np.isfinite(ratio_raw) & (ratio_raw > 0.0)
    vol_surprise = _evaluate_volatility_target(
        dataset["X"][ratio_mask],
        np.log(ratio_raw[ratio_mask]),
        ratio_raw[ratio_mask],
        dataset["timestamps_s"][ratio_mask],
        range_end_all[ratio_mask],
        feature_names,
        train_days,
        test_days,
        embargo_hours,
        n_repeats,
        seed + 1,
        ebm_n_jobs=ebm_n_jobs,
    )
    return {
        "realized_range_pct_log1p": abs_range,
        "vol_surprise_ratio_log": vol_surprise,
        "compact_8_feature_model": fit_compact_volatility_model(
            dataset,
            train_days=train_days,
            test_days=test_days,
            embargo_hours=embargo_hours,
        ),
    }


def _compute_har_rolling_vol(
    prices: np.ndarray,
    symbols: np.ndarray,
    timestamps_s: np.ndarray,
    window_open_bars: int,
    min_returns: int,
) -> np.ndarray:
    """Mirror Rust `rolling_hourly_volatility` over consecutive regular-session open bars."""
    n = len(prices)
    out = np.full(n, np.nan, dtype=np.float64)
    if n == 0 or window_open_bars < 2:
        return out
    req = max(2, int(min_returns))
    by_sym: dict[str, list[int]] = {}
    for i in range(n):
        by_sym.setdefault(str(symbols[i]), []).append(i)
    for idxs in by_sym.values():
        idxs.sort(key=lambda idx: timestamps_s[idx])
        returns: list[float] = []
        for pos, i in enumerate(idxs):
            if pos > 0:
                prev_i = idxs[pos - 1]
                p0 = float(prices[prev_i])
                p1 = float(prices[i])
                dt_h = (float(timestamps_s[i]) - float(timestamps_s[prev_i])) / 3600.0
                if (
                    math.isfinite(p0)
                    and math.isfinite(p1)
                    and p0 > 0.0
                    and p1 > 0.0
                    and 0.0 < dt_h <= 1.5
                ):
                    returns.append((p1 - p0) / p0)
            if len(returns) >= req:
                sl = returns[-window_open_bars:]
                out[i] = float(np.std(sl, ddof=1))
    return out


def _build_compact_vol_matrix(dataset: dict[str, Any], mask: np.ndarray) -> np.ndarray:
    """Build the exact 11-feature matrix matching `social_sentiment_math::volatility::VOL_FEATURE_NAMES`."""
    idx = {name: j for j, name in enumerate(dataset["feature_names"])}
    X = dataset["X"][mask]
    n = X.shape[0]
    out = np.full((n, len(COMPACT_VOL_FEATURE_NAMES)), np.nan, dtype=np.float64)

    hv = X[:, idx["hourly_volatility"]]
    log_hv = np.where(
        np.isfinite(hv) & (hv > 0.0),
        np.log(np.clip(hv, 1e-4, 1.0)),
        np.nan,
    )
    out[:, 0] = log_hv

    days = X[:, idx["days_to_earnings"]]
    prox = np.where(
        np.isfinite(days) & (days >= 0.0) & (days <= 30.0),
        1.0 / (1.0 + days / 7.0),
        0.0,
    )
    out[:, 1] = np.clip(prox, 0.0, 1.0)

    cat = X[:, idx["has_catalyst_topic"]]
    out[:, 2] = np.where(np.isfinite(cat) & (cat > 0.0), 1.0, 0.0)
    out[:, 3] = X[:, idx["resistance_distance_atr"]]
    out[:, 4] = X[:, idx["effective_sample_size"]]
    out[:, 5] = X[:, idx["news_sentiment"]]
    div = X[:, idx["news_social_divergence"]]
    out[:, 6] = np.where(np.isfinite(div), np.abs(div), np.nan)
    sz = X[:, idx["sentiment_z_score"]]
    out[:, 7] = np.where(np.isfinite(sz), np.abs(sz), np.nan)

    et_h = X[:, idx["et_hour"]]
    out[:, 8] = np.where(np.isfinite(et_h), (et_h - 12.5) ** 2, np.nan)

    prices = dataset.get("price")
    if prices is not None and len(prices) == len(mask):
        vol_6h_full = _compute_har_rolling_vol(
            prices, dataset["symbols"], dataset["timestamps_s"], window_open_bars=6, min_returns=4
        )
        vol_5d_full = _compute_har_rolling_vol(
            prices, dataset["symbols"], dataset["timestamps_s"], window_open_bars=35, min_returns=8
        )
        v6 = vol_6h_full[mask]
        v5 = vol_5d_full[mask]
        out[:, 9] = np.where(
            np.isfinite(v6) & (v6 > 0.0), np.log(np.clip(v6, 1e-4, 1.0)), log_hv
        )
        out[:, 10] = np.where(
            np.isfinite(v5) & (v5 > 0.0), np.log(np.clip(v5, 1e-4, 1.0)), log_hv
        )
    else:
        out[:, 9] = log_hv
        out[:, 10] = log_hv
    return out


def fit_compact_volatility_model(
    dataset: dict[str, Any],
    train_days: int = 42,
    test_days: int = 14,
    embargo_hours: int = 6,
    l2_lambda: float = 25.0,
    conformal_alpha: float = 0.20,
) -> dict[str, Any]:
    """Fit & evaluate the compact 11-feature HAR-v3 Ridge volatility model exportable to Rust."""
    idx = {name: j for j, name in enumerate(dataset["feature_names"])}
    range_raw = dataset["realized_range_pct"]
    hv_raw = dataset["X"][:, idx["hourly_volatility"]] if len(range_raw) > 0 else np.empty(0)
    mask = np.isfinite(range_raw) & (range_raw >= 0.0) & np.isfinite(hv_raw) & (hv_raw > 0.0)
    n = int(np.sum(mask))
    if n < 50:
        return {"status": "insufficient_data", "n_rows": n}

    X_c = _build_compact_vol_matrix(dataset, mask)
    y_raw = range_raw[mask]
    y_c = np.log1p(y_raw)
    ts_c = dataset["timestamps_s"][mask]
    range_end_all = dataset.get("range_end_s")
    if range_end_all is None or len(range_end_all) != len(dataset["timestamps_s"]):
        range_end_all = np.where(
            np.isfinite(dataset["resolved_s"]),
            np.maximum(dataset["resolved_s"], dataset["timestamps_s"] + 24.0 * 3600.0),
            dataset["timestamps_s"] + 24.0 * 3600.0,
        )
    res_c = range_end_all[mask]

    def _fit_std(X_in: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
        means = np.zeros(X_in.shape[1], dtype=np.float64)
        stds = np.ones(X_in.shape[1], dtype=np.float64)
        for j in range(X_in.shape[1]):
            col = X_in[:, j]
            fin = col[np.isfinite(col)]
            if fin.size > 0:
                means[j] = float(np.mean(fin))
                s = float(np.std(fin))
                stds[j] = s if s > 1e-8 else 1.0
        return means, stds

    def _transform_std(X_in: np.ndarray, means: np.ndarray, stds: np.ndarray) -> np.ndarray:
        imp = np.where(np.isfinite(X_in), X_in, means)
        return np.clip((imp - means) / stds, -4.0, 4.0)

    def _select_lambda_compact_meta(
        X_raw: np.ndarray,
        y_raw: np.ndarray,
        ts_raw: np.ndarray,
        res_raw: np.ndarray,
    ) -> float:
        m_n = len(y_raw)
        if m_n < 40:
            return 10.0
        split_idx = int(m_n * 0.7)
        val_start = ts_raw[split_idx]
        lbl_end = np.where(np.isfinite(res_raw), res_raw, ts_raw + 6 * 3600.0)
        in_tr = np.flatnonzero((np.arange(m_n) < split_idx) & (lbl_end < val_start))
        in_va = np.flatnonzero(np.arange(m_n) >= split_idx)
        if in_tr.size < 15 or in_va.size < 5 or len(np.unique(y_raw[in_tr])) < 2:
            return 10.0
        mu, sd = _fit_std(X_raw[in_tr])
        X_tr_s = _transform_std(X_raw[in_tr], mu, sd)
        X_va_s = _transform_std(X_raw[in_va], mu, sd)
        best_lam = 10.0
        best_ll = math.inf
        for lam in META_LAMBDA_GRID:
            cand = fit_l2_logistic(X_tr_s, y_raw[in_tr], l2_lambda=lam)
            ll = log_loss(y_raw[in_va], predict_logistic_proba(cand, X_va_s))
            if ll < best_ll:
                best_ll = ll
                best_lam = lam
        return best_lam

    folds = build_purged_folds(ts_c, res_c, train_days, test_days, embargo_hours)
    if not folds:
        split_idx = int(n * 0.7)
        val_start = ts_c[split_idx]
        label_end = np.where(np.isfinite(res_c), res_c, ts_c + embargo_hours * 3600.0)
        tr_idx = np.flatnonzero((np.arange(n) < split_idx) & (label_end < val_start))
        te_idx = np.flatnonzero(np.arange(n) >= split_idx)
        if tr_idx.size >= 20 and te_idx.size >= 5:
            folds = [(tr_idx, te_idx)]

    oos_idx_parts: list[np.ndarray] = []
    oos_pred_parts: list[np.ndarray] = []
    fold_cov_hits: list[bool] = []
    for tr_idx, te_idx in folds:
        m, s = _fit_std(X_c[tr_idx])
        model = fit_ridge(_transform_std(X_c[tr_idx], m, s), y_c[tr_idx], l2_lambda=l2_lambda)
        oos_idx_parts.append(te_idx)
        oos_pred_parts.append(predict_ridge(model, _transform_std(X_c[te_idx], m, s)))

        # Purged inner 70/30 split-conformal coverage evaluation
        if tr_idx.size >= 30:
            sp_i = int(tr_idx.size * 0.70)
            val_start = ts_c[tr_idx[sp_i]]
            lbl_end = np.where(
                np.isfinite(res_c[tr_idx]),
                res_c[tr_idx],
                ts_c[tr_idx] + float(embargo_hours) * 3600.0,
            )
            tr_fit = tr_idx[(np.arange(tr_idx.size) < sp_i) & (lbl_end < val_start)]
            tr_cal = tr_idx[sp_i:]
            if tr_fit.size >= 15 and tr_cal.size >= 5:
                mf, sf = _fit_std(X_c[tr_fit])
                m_fit = fit_ridge(
                    _transform_std(X_c[tr_fit], mf, sf), y_c[tr_fit], l2_lambda=l2_lambda
                )
                cal_preds = predict_ridge(m_fit, _transform_std(X_c[tr_cal], mf, sf))
                cal_abs = np.abs(y_c[tr_cal] - cal_preds)
                q_lvl = min(1.0, math.ceil((cal_abs.size + 1) * (1.0 - conformal_alpha)) / cal_abs.size)
                q_fold = float(np.quantile(cal_abs, q_lvl))
                te_preds = predict_ridge(m_fit, _transform_std(X_c[te_idx], mf, sf))
                fold_cov_hits.extend((np.abs(y_c[te_idx] - te_preds) <= q_fold).tolist())

    oos_r2 = None
    oos_mae = None
    oos_sp = None
    n_oos = 0
    conformal_q_log1p = 0.48
    conformal_oos_coverage = None
    if oos_idx_parts:
        oos_idx = np.concatenate(oos_idx_parts)
        oos_pred = np.concatenate(oos_pred_parts)
        y_oos = y_c[oos_idx]
        n_oos = int(len(oos_idx))
        oos_r2 = round(r2_score(y_oos, oos_pred), 4) if r2_score(y_oos, oos_pred) is not None else None
        oos_mae = round(float(np.mean(np.abs(y_oos - oos_pred))), 5)
        oos_sp = round(sp, 4) if (sp := spearman_corr(y_oos, oos_pred)) is not None else None
        abs_res = np.abs(y_oos - oos_pred)
        q_level = min(1.0, math.ceil((n_oos + 1) * (1.0 - conformal_alpha)) / n_oos)
        conformal_q_log1p = round(float(np.quantile(abs_res, q_level)), 6)
    if fold_cov_hits:
        conformal_oos_coverage = round(float(np.mean(fold_cov_hits)), 4)

    full_means, full_stds = _fit_std(X_c)
    full_model = fit_ridge(_transform_std(X_c, full_means, full_stds), y_c, l2_lambda=l2_lambda)

    return {
        "status": "ok",
        "version": 3,
        "feature_names": list(COMPACT_VOL_FEATURE_NAMES),
        "n_rows": n,
        "n_oos": n_oos,
        "n_folds": len(folds),
        "l2_lambda": float(l2_lambda),
        "oos_r2": oos_r2,
        "oos_mae": oos_mae,
        "oos_spearman": oos_sp,
        "conformal_alpha": float(conformal_alpha),
        "conformal_q_log1p": conformal_q_log1p,
        "conformal_oos_coverage": conformal_oos_coverage,
        "intercept": round(float(full_model.intercept), 6),
        "means": [round(float(v), 6) for v in full_means],
        "stds": [round(float(v), 6) for v in full_stds],
        "coefs": [round(float(v), 6) for v in full_model.coef],
    }


def _fit_temperature_scaling(logits: np.ndarray, y: np.ndarray) -> float:
    """Fit single scalar temperature T > 0 minimizing binary cross-entropy of sigmoid(logit / T)."""
    best_t = 1.0
    best_ll = math.inf
    for t in np.geomspace(0.25, 10.0, 61):
        ll = log_loss(y, _sigmoid(logits / float(t)))
        if ll < best_ll:
            best_ll = ll
            best_t = float(t)
    # Local golden-section-style refinement
    lo = max(0.1, best_t / 1.25)
    hi = min(20.0, best_t * 1.25)
    for t in np.linspace(lo, hi, 41):
        ll = log_loss(y, _sigmoid(logits / float(t)))
        if ll < best_ll:
            best_ll = ll
            best_t = float(t)
    return best_t


def _fit_platt_scaling(logits: np.ndarray, y: np.ndarray) -> tuple[float, float]:
    """Fit Platt scaling sigmoid(a * logit + b) using L2-regularized Newton-IRLS."""
    model = fit_l2_logistic(logits.reshape(-1, 1), y, l2_lambda=0.1)
    return float(model.coef[0]), float(model.intercept)


def run_nlp_calibration(rows: list[dict[str, str]]) -> dict[str, Any]:
    """Evaluate raw vs Temperature/Platt-calibrated NLP probabilities."""
    if not rows:
        return {"status": "no_data", "native_labels": {}, "return_alignment": []}

    sorted_rows = sorted(rows, key=lambda r: _parse_iso_ts(r.get("timestamp", "")))

    # 1. Native self-labels (e.g., Stocktwits Bullish/Bearish)
    native_groups: dict[str, list[dict[str, str]]] = {}
    for r in sorted_rows:
        nat = (r.get("native_sentiment") or "").strip().lower()
        if nat in ("positive", "negative"):
            plat = (r.get("platform") or "unknown").strip().lower()
            native_groups.setdefault(plat, []).append(r)

    native_results: dict[str, Any] = {}
    for plat, items in sorted(native_groups.items()):
        if len(items) < 20:
            native_results[plat] = {"status": "insufficient_data", "n_rows": len(items)}
            continue
        p_pos = np.array([_parse_float(r.get("p_positive", "")) for r in items], dtype=np.float64)
        p_neg = np.array([_parse_float(r.get("p_negative", "")) for r in items], dtype=np.float64)
        y = np.array(
            [1.0 if (r.get("native_sentiment") or "").strip().lower() == "positive" else 0.0 for r in items],
            dtype=np.float64,
        )
        # Conditional bullish probability among directional mass (p_pos + p_neg)
        denom = np.where((p_pos + p_neg) > 1e-6, p_pos + p_neg, 1.0)
        p_bull = np.where((p_pos + p_neg) > 1e-6, p_pos / denom, 0.5)
        logits = _logit(p_bull)

        split = int(len(items) * 0.7)
        if split < 10 or len(items) - split < 10:
            native_results[plat] = {"status": "insufficient_data", "n_rows": len(items)}
            continue
        temp = _fit_temperature_scaling(logits[:split], y[:split])
        platt_a, platt_b = _fit_platt_scaling(logits[:split], y[:split])

        p_raw_te = p_bull[split:]
        p_temp_te = _sigmoid(logits[split:] / temp)
        p_platt_te = _sigmoid(platt_a * logits[split:] + platt_b)
        y_te = y[split:]

        raw_ece, raw_bins = expected_calibration_error(y_te, p_raw_te)
        temp_ece, _ = expected_calibration_error(y_te, p_temp_te)
        platt_ece, platt_bins = expected_calibration_error(y_te, p_platt_te)

        native_results[plat] = {
            "status": "ok",
            "n_total": len(items),
            "n_train": split,
            "n_test": len(items) - split,
            "test_agreement_rate": round(float(np.mean((p_raw_te >= 0.5) == (y_te >= 0.5))), 4),
            "temperature": round(temp, 4),
            "platt_a": round(platt_a, 4),
            "platt_b": round(platt_b, 4),
            "raw": {
                "ece": round(raw_ece, 4),
                "brier": round(brier_score(y_te, p_raw_te), 5),
                "log_loss": round(log_loss(y_te, p_raw_te), 5),
                "bins": raw_bins,
            },
            "temperature_scaled": {
                "ece": round(temp_ece, 4),
                "brier": round(brier_score(y_te, p_temp_te), 5),
                "log_loss": round(log_loss(y_te, p_temp_te), 5),
            },
            "platt_scaled": {
                "ece": round(platt_ece, 4),
                "brier": round(brier_score(y_te, p_platt_te), 5),
                "log_loss": round(log_loss(y_te, p_platt_te), 5),
                "bins": platt_bins,
            },
        }

    # 2. Post-level return alignment by (platform, source_tier)
    align_groups: dict[tuple[str, str], list[dict[str, str]]] = {}
    for r in sorted_rows:
        ret = _parse_float(r.get("forward_6h_return_pct", ""))
        if not math.isfinite(ret):
            continue
        plat = (r.get("platform") or "unknown").strip().lower()
        tier = (r.get("source_tier") or "n/a").strip()
        align_groups.setdefault((plat, tier), []).append(r)

    return_alignment: list[dict[str, Any]] = []
    for (plat, tier), items in sorted(align_groups.items()):
        if len(items) < 20:
            continue
        raw_sig = np.array([_parse_float(r.get("raw_signal", "")) for r in items], dtype=np.float64)
        fwd_ret = np.array(
            [_parse_float(r.get("forward_6h_return_pct", "")) for r in items], dtype=np.float64
        )
        y_up = (fwd_ret > 0.0).astype(np.float64)
        p_raw = np.clip(0.5 + 0.5 * raw_sig, 1e-6, 1.0 - 1e-6)
        logits = _logit(p_raw)
        split = int(len(items) * 0.7)
        platt_a, platt_b = _fit_platt_scaling(logits[:split], y_up[:split])
        p_cal_te = _sigmoid(platt_a * logits[split:] + platt_b)
        raw_ece, _ = expected_calibration_error(y_up[split:], p_raw[split:])
        cal_ece, _ = expected_calibration_error(y_up[split:], p_cal_te)
        dir_mask = np.abs(raw_sig) >= 0.10
        dir_acc = (
            float(np.mean((raw_sig[dir_mask] > 0.0) == (fwd_ret[dir_mask] > 0.0)))
            if int(np.sum(dir_mask)) > 0
            else None
        )
        return_alignment.append(
            {
                "platform": plat,
                "source_tier": tier,
                "n_posts": len(items),
                "spearman_vs_6h_ret": (
                    round(sp, 4) if (sp := spearman_corr(raw_sig, fwd_ret)) is not None else None
                ),
                "directional_hit_rate": round(dir_acc, 4) if dir_acc is not None else None,
                "raw_test_brier": round(brier_score(y_up[split:], p_raw[split:]), 5),
                "platt_test_brier": round(brier_score(y_up[split:], p_cal_te), 5),
                "raw_test_ece": round(raw_ece, 4),
                "platt_test_ece": round(cal_ece, 4),
                "platt_a": round(platt_a, 4),
                "platt_b": round(platt_b, 4),
            }
        )

    return {
        "status": "ok",
        "native_labels": native_results,
        "return_alignment": return_alignment,
    }


def apply_per_symbol_cooldown(
    symbols: np.ndarray,
    bar_indices: np.ndarray,
    selected_mask: np.ndarray,
    cooldown_bars: int = 4,
) -> np.ndarray:
    """Enforce per-symbol open-bar spacing matching `apply_signal_cooldown` in Rust."""
    n = len(selected_mask)
    emitted = np.zeros(n, dtype=bool)
    last_bar: dict[str, int] = {}
    cd = max(0, int(cooldown_bars))
    for i in range(n):
        if not bool(selected_mask[i]):
            continue
        sym = str(symbols[i])
        bidx = int(bar_indices[i])
        prev = last_bar.get(sym)
        if prev is None or (bidx - prev) >= cd:
            emitted[i] = True
            last_bar[sym] = bidx
    return emitted


def simulate_paper_portfolio_py(
    entry_ts_s: np.ndarray,
    exit_ts_s: np.ndarray,
    realized_ret_pct: np.ndarray,
    initial_equity: float = 10_000.0,
    max_concurrent: int = 4,
    cost_bps: float = 10.0,
) -> dict[str, Any]:
    """Python mirror of `social_sentiment_math::portfolio::simulate_paper_portfolio`."""
    init_eq = float(initial_equity) if math.isfinite(initial_equity) and initial_equity > 0.0 else 10_000.0
    max_slots = max(1, int(max_concurrent))
    c_bps = float(cost_bps) if math.isfinite(cost_bps) and cost_bps >= 0.0 else 10.0

    trades: list[tuple[float, float, int, float]] = []
    for idx in range(len(realized_ret_pct)):
        ret = float(realized_ret_pct[idx])
        en = float(entry_ts_s[idx])
        ex = float(exit_ts_s[idx]) if math.isfinite(float(exit_ts_s[idx])) else en
        if not (math.isfinite(ret) and math.isfinite(en)):
            continue
        net_frac = max(-1.0, (ret - c_bps / 100.0) / 100.0)
        trades.append((en, max(en, ex), idx, net_frac))
    # Causal tie-breaking only: never peek at future exit_ts when selecting slots.
    trades.sort(key=lambda t: (t[0], t[2]))

    cash = init_eq
    peak_equity = init_eq
    max_dd_pct = 0.0
    peak_concurrent = 0
    taken = 0
    skipped = 0
    gross_win = 0.0
    gross_loss = 0.0
    net_ret_sum = 0.0
    open_pos: list[tuple[float, float, float]] = []  # (exit_ts, allocated, net_frac)

    def _settle_one(pos: tuple[float, float, float], remaining: list[tuple[float, float, float]]) -> None:
        nonlocal cash, peak_equity, max_dd_pct, gross_win, gross_loss
        _, alloc, net_f = pos
        proceeds = max(0.0, alloc * (1.0 + net_f))
        pnl = proceeds - alloc
        if pnl > 0.0:
            gross_win += pnl
        elif pnl < 0.0:
            gross_loss += -pnl
        cash += proceeds
        marked = cash + sum(p[1] for p in remaining)
        if marked > peak_equity:
            peak_equity = marked
        if peak_equity > 0.0 and marked < peak_equity:
            dd = min(100.0, max(0.0, ((peak_equity - marked) / peak_equity) * 100.0))
            if dd > max_dd_pct:
                max_dd_pct = dd

    for entry_ts, exit_ts, _, net_frac in trades:
        to_settle = sorted([p for p in open_pos if p[0] <= entry_ts], key=lambda p: p[0])
        open_pos = [p for p in open_pos if p[0] > entry_ts]
        for k, pos in enumerate(to_settle):
            _settle_one(pos, open_pos + to_settle[k + 1 :])

        if len(open_pos) >= max_slots or cash <= 0.0:
            skipped += 1
            continue
        slots_left = max_slots - len(open_pos)
        alloc = min(cash, cash / float(slots_left))
        if alloc <= 0.0:
            skipped += 1
            continue
        cash = max(0.0, cash - alloc)
        open_pos.append((exit_ts, alloc, net_frac))
        if len(open_pos) > peak_concurrent:
            peak_concurrent = len(open_pos)
        taken += 1
        net_ret_sum += net_frac * 100.0

    open_pos.sort(key=lambda p: p[0])
    for k, pos in enumerate(open_pos):
        _settle_one(pos, open_pos[k + 1 :])

    total_ret_pct = ((cash - init_eq) / init_eq) * 100.0
    net_pf = (gross_win / gross_loss) if gross_loss > 0.0 else None
    return {
        "initial_equity": round(init_eq, 2),
        "final_equity": round(cash, 2),
        "total_return_pct": round(total_ret_pct, 2),
        "max_drawdown_pct": round(max_dd_pct, 2),
        "trades_taken": taken,
        "trades_skipped_capacity": skipped,
        "peak_concurrent": peak_concurrent,
        "net_profit_factor": round(net_pf, 3) if net_pf is not None else None,
        "avg_net_trade_return_pct": round(net_ret_sum / taken, 4) if taken > 0 else None,
    }


def _extract_ebm_top_terms(
    ebm_model: Any, feature_names: list[str], top_k: int = 12
) -> list[dict[str, Any]]:
    try:
        global_exp = ebm_model.explain_global()
        data = global_exp.data()
        names = data.get("names") or []
        scores = data.get("scores") or []
        pairs: list[tuple[str, float]] = []
        for raw_name, score in zip(names, scores):
            if not math.isfinite(float(score)):
                continue
            name_str = str(raw_name)
            # Map fallback `feature_0000` labels if interpret ignored feature_names
            if name_str.startswith("feature_"):
                parts = [p.strip() for p in name_str.split("&")]
                mapped: list[str] = []
                for p in parts:
                    if p.startswith("feature_"):
                        try:
                            idx = int(p.split("_", 1)[1])
                            mapped.append(feature_names[idx] if 0 <= idx < len(feature_names) else p)
                        except ValueError:
                            mapped.append(p)
                    else:
                        mapped.append(p)
                name_str = " & ".join(mapped)
            pairs.append((name_str, float(score)))
        pairs.sort(key=lambda item: item[1], reverse=True)
        return [{"term": name, "importance": round(score, 5)} for name, score in pairs[:top_k]]
    except Exception:
        return []


def _select_lambda_meta(
    X_raw: np.ndarray,
    y: np.ndarray,
    timestamps_s: np.ndarray,
    resolved_s: np.ndarray,
    feature_names: list[str],
) -> float:
    n = len(y)
    if n < 40:
        return 10.0
    split_idx = int(n * 0.7)
    val_start = timestamps_s[split_idx]
    label_end = np.where(np.isfinite(resolved_s), resolved_s, timestamps_s + 6 * 3600.0)
    tr_idx = np.flatnonzero((np.arange(n) < split_idx) & (label_end < val_start))
    va_idx = np.flatnonzero(np.arange(n) >= split_idx)
    if tr_idx.size < 15 or va_idx.size < 5 or len(np.unique(y[tr_idx])) < 2:
        return 10.0
    prep = FeaturePreprocessor.fit(X_raw[tr_idx], feature_names)
    X_tr = prep.transform(X_raw[tr_idx])
    X_va = prep.transform(X_raw[va_idx])
    best_lam = 10.0
    best_ll = math.inf
    for lam in META_LAMBDA_GRID:
        model = fit_l2_logistic(X_tr, y[tr_idx], l2_lambda=lam)
        ll = log_loss(y[va_idx], predict_logistic_proba(model, X_va))
        if ll < best_ll:
            best_ll = ll
            best_lam = lam
    return best_lam


def _summarize_meta_slice(
    name: str,
    selected_mask: np.ndarray,
    y_oos: np.ndarray,
    ret_oos: np.ndarray,
    ts_oos: np.ndarray,
    res_oos: np.ndarray,
    sym_oos: np.ndarray,
    bidx_oos: np.ndarray,
    cooldown_bars: int,
) -> dict[str, Any]:
    emitted = apply_per_symbol_cooldown(sym_oos, bidx_oos, selected_mask, cooldown_bars)
    n_sel = int(np.sum(emitted))
    if n_sel == 0:
        return {
            "slice": name,
            "count": 0,
            "hit_rate": None,
            "avg_return_pct": None,
            "profit_factor": None,
            "portfolio": simulate_paper_portfolio_py(
                np.empty(0), np.empty(0), np.empty(0)
            ),
        }
    y_s = y_oos[emitted]
    r_s = ret_oos[emitted]
    r_fin = r_s[np.isfinite(r_s)]
    gross_win = float(np.sum(r_fin[r_fin > 0.0]))
    gross_loss = float(np.sum(-r_fin[r_fin < 0.0]))
    pf = (gross_win / gross_loss) if gross_loss > 0.0 else None
    portfolio = simulate_paper_portfolio_py(ts_oos[emitted], res_oos[emitted], r_s)
    return {
        "slice": name,
        "count": n_sel,
        "hit_rate": round(float(np.mean(y_s)), 4),
        "avg_return_pct": round(float(np.mean(r_fin)), 4) if r_fin.size > 0 else None,
        "profit_factor": round(pf, 3) if pf is not None else None,
        "portfolio": portfolio,
    }


def run_meta_labeling_analysis(
    dataset: dict[str, Any],
    candidate_threshold: float = 35.0,
    cooldown_bars: int = 4,
    train_days: int = 42,
    test_days: int = 14,
    embargo_hours: int = 6,
    n_repeats: int = 20,
    seed: int = 42,
    ebm_n_jobs: int = 4,
) -> dict[str, Any]:
    """Train a compact meta-labeler exclusively on `prod_v3_score >= candidate_threshold` setups."""
    q = dataset["quality"]
    v3_score_full = dataset["prod_v3_score"]
    mask = ((q == "good") | (q == "bad")) & np.isfinite(v3_score_full) & (
        v3_score_full >= float(candidate_threshold)
    )
    n = int(np.sum(mask))
    if n < 30:
        return {
            "status": "insufficient_data",
            "candidate_threshold": candidate_threshold,
            "n_rows": n,
        }

    # Build compact meta-feature matrix
    full_feat_idx = {name: j for j, name in enumerate(dataset["feature_names"])}
    cols: list[np.ndarray] = []
    for name in META_FEATURE_COLUMNS:
        if name == "prod_v3_score":
            cols.append(v3_score_full[mask])
        else:
            cols.append(dataset["X"][mask, full_feat_idx[name]])
    X_meta = np.column_stack(cols)
    y_all = (q[mask] == "good").astype(np.float64)
    ts_all = dataset["timestamps_s"][mask]
    res_all = dataset["resolved_s"][mask]
    ret_all = dataset["realized_ret_pct"][mask]
    v3_all = v3_score_full[mask]
    sym_all = dataset["symbols"][mask]
    bidx_all = dataset.get("symbol_bar_index")
    if bidx_all is None or len(bidx_all) != len(q):
        bidx_all = np.arange(len(q), dtype=np.int64)
    bidx_sub = bidx_all[mask]

    if len(np.unique(y_all)) < 2:
        return {
            "status": "insufficient_data",
            "candidate_threshold": candidate_threshold,
            "n_rows": n,
        }

    folds = build_purged_folds(
        ts_all,
        res_all,
        train_days=train_days,
        test_days=test_days,
        embargo_hours=embargo_hours,
        min_train=15,
        min_test=3,
    )
    if not folds:
        split_idx = int(n * 0.7)
        val_start = ts_all[split_idx]
        label_end = np.where(np.isfinite(res_all), res_all, ts_all + embargo_hours * 3600.0)
        tr_idx = np.flatnonzero((np.arange(n) < split_idx) & (label_end < val_start))
        te_idx = np.flatnonzero(np.arange(n) >= split_idx)
        if tr_idx.size < 15 or te_idx.size < 3:
            return {
                "status": "insufficient_folds",
                "candidate_threshold": candidate_threshold,
                "n_rows": n,
            }
        folds = [(tr_idx, te_idx)]

    ebm_available = False
    try:
        from interpret.glassbox import ExplainableBoostingClassifier  # type: ignore[import-not-found]

        ebm_available = True
    except ImportError:
        ExplainableBoostingClassifier = None

    oos_idx_parts: list[np.ndarray] = []
    oos_prob_parts: list[np.ndarray] = []
    oos_top30_parts: list[np.ndarray] = []
    oos_ebm_parts: list[np.ndarray] = []
    oos_ebm_top30_parts: list[np.ndarray] = []
    fold_models: list[tuple[FeaturePreprocessor, LinearModel, np.ndarray]] = []
    chosen_lambdas: list[float] = []

    for tr_idx, te_idx in folds:
        if len(np.unique(y_all[tr_idx])) < 2:
            continue
        lam = _select_lambda_meta(
            X_meta[tr_idx], y_all[tr_idx], ts_all[tr_idx], res_all[tr_idx], META_FEATURE_COLUMNS
        )
        chosen_lambdas.append(lam)
        prep = FeaturePreprocessor.fit(X_meta[tr_idx], META_FEATURE_COLUMNS)
        X_tr = prep.transform(X_meta[tr_idx])
        X_te = prep.transform(X_meta[te_idx])
        model = fit_l2_logistic(X_tr, y_all[tr_idx], l2_lambda=lam)
        tr_probs = predict_logistic_proba(model, X_tr)
        te_probs = predict_logistic_proba(model, X_te)
        cut_30 = float(np.quantile(tr_probs, 0.70))

        oos_idx_parts.append(te_idx)
        oos_prob_parts.append(te_probs)
        oos_top30_parts.append(te_probs >= cut_30)
        fold_models.append((prep, model, te_idx))

        if ebm_available and ExplainableBoostingClassifier is not None:
            ebm = ExplainableBoostingClassifier(
                feature_names=prep.output_names,
                interactions=4,
                max_bins=16,
                random_state=seed,
                n_jobs=ebm_n_jobs,
            )
            ebm.fit(X_tr, y_all[tr_idx])
            ebm_tr_probs = ebm.predict_proba(X_tr)[:, 1]
            ebm_te_probs = ebm.predict_proba(X_te)[:, 1]
            ebm_cut_30 = float(np.quantile(ebm_tr_probs, 0.70))
            oos_ebm_parts.append(ebm_te_probs)
            oos_ebm_top30_parts.append(ebm_te_probs >= ebm_cut_30)

    if not oos_idx_parts:
        return {
            "status": "insufficient_folds",
            "candidate_threshold": candidate_threshold,
            "n_rows": n,
        }

    oos_idx = np.concatenate(oos_idx_parts)
    oos_prob = np.concatenate(oos_prob_parts)
    oos_top30 = np.concatenate(oos_top30_parts)

    y_oos = y_all[oos_idx]
    ret_oos = ret_all[oos_idx]
    ts_oos = ts_all[oos_idx]
    res_oos = res_all[oos_idx]
    v3_oos = v3_all[oos_idx]
    sym_oos = sym_all[oos_idx]
    bidx_oos = bidx_sub[oos_idx]

    base_rate = float(np.mean(y_oos))
    base_brier = brier_score(y_oos, np.full_like(y_oos, base_rate))
    model_brier = brier_score(y_oos, oos_prob)
    model_auc = roc_auc_score(y_oos, oos_prob)
    model_ece, _ = expected_calibration_error(y_oos, oos_prob)

    comparisons = [
        _summarize_meta_slice(
            f"candidates_v3>={candidate_threshold:.0f}",
            np.ones(len(oos_idx), dtype=bool),
            y_oos,
            ret_oos,
            ts_oos,
            res_oos,
            sym_oos,
            bidx_oos,
            cooldown_bars,
        ),
        _summarize_meta_slice(
            "prod_v3>=50",
            v3_oos >= 50.0,
            y_oos,
            ret_oos,
            ts_oos,
            res_oos,
            sym_oos,
            bidx_oos,
            cooldown_bars,
        ),
        _summarize_meta_slice(
            "meta_logistic_p>=0.50",
            oos_prob >= 0.50,
            y_oos,
            ret_oos,
            ts_oos,
            res_oos,
            sym_oos,
            bidx_oos,
            cooldown_bars,
        ),
        _summarize_meta_slice(
            "meta_logistic_p>=0.55",
            oos_prob >= 0.55,
            y_oos,
            ret_oos,
            ts_oos,
            res_oos,
            sym_oos,
            bidx_oos,
            cooldown_bars,
        ),
        _summarize_meta_slice(
            "meta_logistic_causal_top30",
            oos_top30,
            y_oos,
            ret_oos,
            ts_oos,
            res_oos,
            sym_oos,
            bidx_oos,
            cooldown_bars,
        ),
    ]

    # Seeded OOS permutation importance on compact meta feature set
    rng = np.random.default_rng(seed)
    perm_importance: list[dict[str, Any]] = []
    for j, name in enumerate(META_FEATURE_COLUMNS):
        delta_briers: list[float] = []
        delta_aucs: list[float] = []
        for _ in range(n_repeats):
            perm_parts: list[np.ndarray] = []
            for prep, model, te_idx in fold_models:
                X_perm = X_meta[te_idx].copy()
                rng.shuffle(X_perm[:, j])
                perm_parts.append(predict_logistic_proba(model, prep.transform(X_perm)))
            perm_probs = np.concatenate(perm_parts)
            delta_briers.append(brier_score(y_oos, perm_probs) - model_brier)
            if model_auc is not None:
                p_auc = roc_auc_score(y_oos, perm_probs)
                if p_auc is not None:
                    delta_aucs.append(model_auc - p_auc)
        perm_importance.append(
            {
                "feature": name,
                "delta_brier": round(float(np.mean(delta_briers)), 6),
                "delta_auc": round(float(np.mean(delta_aucs)), 6) if delta_aucs else None,
            }
        )
    perm_importance.sort(key=lambda d: d["delta_brier"], reverse=True)

    median_lam = float(np.median(chosen_lambdas))
    full_prep = FeaturePreprocessor.fit(X_meta, META_FEATURE_COLUMNS)
    full_model = fit_l2_logistic(full_prep.transform(X_meta), y_all, l2_lambda=median_lam)
    coefs = [
        {
            "feature": fname,
            "coef": round(float(c), 4),
            "odds_ratio_1sd": round(math.exp(float(np.clip(c, -10.0, 10.0))), 4),
        }
        for fname, c in zip(full_prep.output_names, full_model.coef)
    ]
    coefs.sort(key=lambda d: abs(d["coef"]), reverse=True)

    ebm_summary: dict[str, Any] | None = None
    if ebm_available and ExplainableBoostingClassifier is not None and oos_ebm_parts:
        ebm_probs = np.concatenate(oos_ebm_parts)
        ebm_top30 = np.concatenate(oos_ebm_top30_parts)
        comparisons.extend(
            [
                _summarize_meta_slice(
                    "meta_ebm_p>=0.50",
                    ebm_probs >= 0.50,
                    y_oos,
                    ret_oos,
                    ts_oos,
                    res_oos,
                    sym_oos,
                    bidx_oos,
                    cooldown_bars,
                ),
                _summarize_meta_slice(
                    "meta_ebm_p>=0.55",
                    ebm_probs >= 0.55,
                    y_oos,
                    ret_oos,
                    ts_oos,
                    res_oos,
                    sym_oos,
                    bidx_oos,
                    cooldown_bars,
                ),
                _summarize_meta_slice(
                    "meta_ebm_causal_top30",
                    ebm_top30,
                    y_oos,
                    ret_oos,
                    ts_oos,
                    res_oos,
                    sym_oos,
                    bidx_oos,
                    cooldown_bars,
                ),
            ]
        )
        full_ebm = ExplainableBoostingClassifier(
            feature_names=full_prep.output_names,
            interactions=4,
            max_bins=16,
            random_state=seed,
            n_jobs=ebm_n_jobs,
        )
        full_ebm.fit(full_prep.transform(X_meta), y_all)
        ebm_summary = {
            "auc": round(roc_auc_score(y_oos, ebm_probs) or 0.0, 4),
            "brier": round(brier_score(y_oos, ebm_probs), 5),
            "log_loss": round(log_loss(y_oos, ebm_probs), 5),
            "top_terms": _extract_ebm_top_terms(full_ebm, full_prep.output_names, top_k=12),
        }

    return {
        "status": "ok",
        "candidate_threshold": candidate_threshold,
        "cooldown_bars": cooldown_bars,
        "n_rows": n,
        "n_oos": int(len(oos_idx)),
        "n_folds": len(fold_models),
        "median_lambda": median_lam,
        "base_rate": round(base_rate, 4),
        "baseline_brier": round(base_brier, 5),
        "logistic_oos": {
            "auc": round(model_auc, 4) if model_auc is not None else None,
            "brier": round(model_brier, 5),
            "brier_skill": round(1.0 - model_brier / base_brier, 4) if base_brier > 0 else None,
            "log_loss": round(log_loss(y_oos, oos_prob), 5),
            "ece": round(model_ece, 4),
        },
        "ebm_oos": ebm_summary,
        "comparisons": comparisons,
        "permutation_importance": perm_importance,
        "coefficients": coefs,
    }


def run_excess_return_analysis(
    dataset: dict[str, Any],
    train_days: int = 42,
    test_days: int = 14,
    embargo_hours: int = 6,
    n_repeats: int = 20,
    seed: int = 42,
    ebm_n_jobs: int = 4,
) -> dict[str, Any]:
    """Target 3: Purged walk-forward alpha modeling on `forward_excess_return_pct` (vs NQ=F)."""
    ex_full = dataset.get("excess_ret_pct")
    if ex_full is None or len(ex_full) == 0:
        return {"status": "insufficient_data", "n_rows": 0}
    mask = np.isfinite(ex_full)
    n = int(np.sum(mask))
    if n < 50:
        return {"status": "insufficient_data", "n_rows": n}

    X_all = dataset["X"][mask]
    y_reg = ex_full[mask]
    y_cls = (y_reg > 0.0).astype(np.float64)
    ts_all = dataset["timestamps_s"][mask]
    res_all = dataset["resolved_s"][mask]
    v3_score = dataset["prod_v3_score"][mask]
    v3_emit = dataset["prod_v3_emitted"][mask]
    feature_names: list[str] = dataset["feature_names"]

    if len(np.unique(y_cls)) < 2:
        return {"status": "insufficient_data", "n_rows": n}

    folds = build_purged_folds(ts_all, res_all, train_days, test_days, embargo_hours)
    if not folds:
        split_idx = int(n * 0.7)
        val_start = ts_all[split_idx]
        label_end = np.where(np.isfinite(res_all), res_all, ts_all + embargo_hours * 3600.0)
        tr_idx = np.flatnonzero((np.arange(n) < split_idx) & (label_end < val_start))
        te_idx = np.flatnonzero(np.arange(n) >= split_idx)
        if tr_idx.size < 20 or te_idx.size < 5:
            return {"status": "insufficient_folds", "n_rows": n}
        folds = [(tr_idx, te_idx)]

    ebm_available = False
    try:
        from interpret.glassbox import (  # type: ignore[import-not-found]
            ExplainableBoostingClassifier,
            ExplainableBoostingRegressor,
        )

        ebm_available = True
    except ImportError:
        ExplainableBoostingClassifier = None
        ExplainableBoostingRegressor = None

    oos_idx_parts: list[np.ndarray] = []
    oos_prob_parts: list[np.ndarray] = []
    oos_pred_parts: list[np.ndarray] = []
    ebm_prob_parts: list[np.ndarray] = []
    ebm_pred_parts: list[np.ndarray] = []
    cls_fold_models: list[tuple[FeaturePreprocessor, LinearModel, np.ndarray]] = []
    cls_lambdas: list[float] = []
    reg_lambdas: list[float] = []

    for tr_idx, te_idx in folds:
        if len(np.unique(y_cls[tr_idx])) < 2:
            continue
        lam_c = _select_lambda_logistic(X_all[tr_idx], y_cls[tr_idx], ts_all[tr_idx], res_all[tr_idx])
        lam_r = _select_lambda_ridge(X_all[tr_idx], y_reg[tr_idx], ts_all[tr_idx], res_all[tr_idx])
        cls_lambdas.append(lam_c)
        reg_lambdas.append(lam_r)
        prep = FeaturePreprocessor.fit(X_all[tr_idx], feature_names)
        X_tr = prep.transform(X_all[tr_idx])
        X_te = prep.transform(X_all[te_idx])
        cls_model = fit_l2_logistic(X_tr, y_cls[tr_idx], l2_lambda=lam_c)
        reg_model = fit_ridge(X_tr, y_reg[tr_idx], l2_lambda=lam_r)

        oos_idx_parts.append(te_idx)
        oos_prob_parts.append(predict_logistic_proba(cls_model, X_te))
        oos_pred_parts.append(predict_ridge(reg_model, X_te))
        cls_fold_models.append((prep, cls_model, te_idx))

        if ebm_available and ExplainableBoostingClassifier is not None and ExplainableBoostingRegressor is not None:
            ebm_c = ExplainableBoostingClassifier(
                feature_names=prep.output_names,
                interactions=3,
                max_bins=32,
                random_state=seed,
                n_jobs=ebm_n_jobs,
            )
            ebm_c.fit(X_tr, y_cls[tr_idx])
            ebm_prob_parts.append(ebm_c.predict_proba(X_te)[:, 1])

            ebm_r = ExplainableBoostingRegressor(
                feature_names=prep.output_names,
                interactions=3,
                max_bins=32,
                random_state=seed,
                n_jobs=ebm_n_jobs,
            )
            ebm_r.fit(X_tr, y_reg[tr_idx])
            ebm_pred_parts.append(ebm_r.predict(X_te))

    if not oos_idx_parts:
        return {"status": "insufficient_folds", "n_rows": n}

    oos_idx = np.concatenate(oos_idx_parts)
    oos_prob = np.concatenate(oos_prob_parts)
    oos_pred = np.concatenate(oos_pred_parts)
    y_cls_oos = y_cls[oos_idx]
    y_reg_oos = y_reg[oos_idx]
    v3_oos_score = v3_score[oos_idx]
    v3_oos_emit = v3_emit[oos_idx]

    base_pos_rate = float(np.mean(y_cls_oos))
    base_brier = brier_score(y_cls_oos, np.full_like(y_cls_oos, base_pos_rate))
    model_brier = brier_score(y_cls_oos, oos_prob)
    model_auc = roc_auc_score(y_cls_oos, oos_prob)
    decile_cut = float(np.quantile(oos_prob, 0.90))
    top_mask = oos_prob >= decile_cut

    ridge_r2 = r2_score(y_reg_oos, oos_pred)
    ridge_sp = spearman_corr(y_reg_oos, oos_pred)

    v3_ge50_mask = np.isfinite(v3_oos_score) & (v3_oos_score >= 50.0)

    rng = np.random.default_rng(seed)
    perm_importance: list[dict[str, Any]] = []
    for j, name in enumerate(feature_names):
        delta_briers: list[float] = []
        delta_aucs: list[float] = []
        for _ in range(n_repeats):
            perm_parts: list[np.ndarray] = []
            for prep, cls_model, te_idx in cls_fold_models:
                X_perm = X_all[te_idx].copy()
                rng.shuffle(X_perm[:, j])
                perm_parts.append(predict_logistic_proba(cls_model, prep.transform(X_perm)))
            perm_probs = np.concatenate(perm_parts)
            delta_briers.append(brier_score(y_cls_oos, perm_probs) - model_brier)
            if model_auc is not None:
                p_auc = roc_auc_score(y_cls_oos, perm_probs)
                if p_auc is not None:
                    delta_aucs.append(model_auc - p_auc)
        perm_importance.append(
            {
                "feature": name,
                "delta_brier": round(float(np.mean(delta_briers)), 6),
                "delta_auc": round(float(np.mean(delta_aucs)), 6) if delta_aucs else None,
            }
        )
    perm_importance.sort(key=lambda d: d["delta_brier"], reverse=True)

    median_lam_c = float(np.median(cls_lambdas))
    median_lam_r = float(np.median(reg_lambdas))
    full_prep = FeaturePreprocessor.fit(X_all, feature_names)
    full_cls = fit_l2_logistic(full_prep.transform(X_all), y_cls, l2_lambda=median_lam_c)
    coefs = [
        {
            "feature": fname,
            "coef": round(float(c), 4),
            "odds_ratio_1sd": round(math.exp(float(np.clip(c, -10.0, 10.0))), 4),
        }
        for fname, c in zip(full_prep.output_names, full_cls.coef)
    ]
    coefs.sort(key=lambda d: abs(d["coef"]), reverse=True)

    ebm_cls_summary: dict[str, Any] | None = None
    ebm_reg_summary: dict[str, Any] | None = None
    if ebm_available and ExplainableBoostingClassifier is not None and ebm_prob_parts:
        ebm_probs = np.concatenate(ebm_prob_parts)
        full_ebm_c = ExplainableBoostingClassifier(
            feature_names=full_prep.output_names,
            interactions=3,
            max_bins=32,
            random_state=seed,
            n_jobs=ebm_n_jobs,
        )
        full_ebm_c.fit(full_prep.transform(X_all), y_cls)
        ebm_cls_summary = {
            "auc": round(roc_auc_score(y_cls_oos, ebm_probs) or 0.0, 4),
            "brier": round(brier_score(y_cls_oos, ebm_probs), 5),
            "log_loss": round(log_loss(y_cls_oos, ebm_probs), 5),
            "top_terms": _extract_ebm_top_terms(full_ebm_c, full_prep.output_names, top_k=12),
        }
    if ebm_available and ExplainableBoostingRegressor is not None and ebm_pred_parts:
        ebm_preds = np.concatenate(ebm_pred_parts)
        e_r2 = r2_score(y_reg_oos, ebm_preds)
        e_sp = spearman_corr(y_reg_oos, ebm_preds)
        full_ebm_r = ExplainableBoostingRegressor(
            feature_names=full_prep.output_names,
            interactions=3,
            max_bins=32,
            random_state=seed,
            n_jobs=ebm_n_jobs,
        )
        full_ebm_r.fit(full_prep.transform(X_all), y_reg)
        ebm_reg_summary = {
            "r2": round(e_r2, 4) if e_r2 is not None else None,
            "spearman": round(e_sp, 4) if e_sp is not None else None,
            "mae": round(float(np.mean(np.abs(y_reg_oos - ebm_preds))), 5),
            "top_terms": _extract_ebm_top_terms(full_ebm_r, full_prep.output_names, top_k=12),
        }

    return {
        "status": "ok",
        "n_rows": n,
        "n_oos": int(len(oos_idx)),
        "n_folds": len(cls_fold_models),
        "median_lambda_cls": median_lam_c,
        "median_lambda_reg": median_lam_r,
        "base_pos_rate": round(base_pos_rate, 4),
        "baseline_brier": round(base_brier, 5),
        "base_mean_excess_ret_pct": round(float(np.mean(y_reg_oos)), 4),
        "logistic_oos": {
            "auc": round(model_auc, 4) if model_auc is not None else None,
            "brier": round(model_brier, 5),
            "brier_skill": round(1.0 - model_brier / base_brier, 4) if base_brier > 0 else None,
            "top_decile_count": int(np.sum(top_mask)),
            "top_decile_pos_rate": round(float(np.mean(y_cls_oos[top_mask])), 4),
            "top_decile_mean_excess_ret_pct": round(float(np.mean(y_reg_oos[top_mask])), 4),
        },
        "ridge_oos": {
            "r2": round(ridge_r2, 4) if ridge_r2 is not None else None,
            "spearman": round(ridge_sp, 4) if ridge_sp is not None else None,
            "mae": round(float(np.mean(np.abs(y_reg_oos - oos_pred))), 5),
        },
        "prod_v3_oos": {
            "score_ge_50_count": int(np.sum(v3_ge50_mask)),
            "score_ge_50_pos_rate": (
                round(float(np.mean(y_cls_oos[v3_ge50_mask])), 4)
                if int(np.sum(v3_ge50_mask)) > 0
                else None
            ),
            "score_ge_50_mean_excess_ret_pct": (
                round(float(np.mean(y_reg_oos[v3_ge50_mask])), 4)
                if int(np.sum(v3_ge50_mask)) > 0
                else None
            ),
            "emitted_count": int(np.sum(v3_oos_emit)),
            "emitted_pos_rate": (
                round(float(np.mean(y_cls_oos[v3_oos_emit])), 4)
                if int(np.sum(v3_oos_emit)) > 0
                else None
            ),
            "emitted_mean_excess_ret_pct": (
                round(float(np.mean(y_reg_oos[v3_oos_emit])), 4)
                if int(np.sum(v3_oos_emit)) > 0
                else None
            ),
        },
        "ebm_cls_oos": ebm_cls_summary,
        "ebm_reg_oos": ebm_reg_summary,
        "permutation_importance": perm_importance,
        "coefficients": coefs,
    }


def run_loso_validation(
    dataset: dict[str, Any],
    n_repeats: int = 10,
    seed: int = 42,
) -> dict[str, Any]:
    """Leave-One-Symbol-Out (LOSO) CV separating cross-symbol drivers from ticker proxies."""
    feature_names: list[str] = dataset["feature_names"]
    symbols = dataset["symbols"]
    q = dataset["quality"]
    dir_mask = (q == "good") | (q == "bad")

    dir_syms = sorted(
        sym
        for sym in {str(s) for s in symbols[dir_mask] if str(s)}
        if int(np.sum(dir_mask & (symbols == sym))) >= 20
    )
    if len(dir_syms) < 3:
        return {"status": "insufficient_symbols", "n_symbols": len(dir_syms)}

    # Direction LOSO
    dir_X = dataset["X"][dir_mask]
    dir_y = (q[dir_mask] == "good").astype(np.float64)
    dir_ts = dataset["timestamps_s"][dir_mask]
    dir_res = dataset["resolved_s"][dir_mask]
    dir_s = symbols[dir_mask]

    d_oos_idx_parts: list[np.ndarray] = []
    d_oos_prob_parts: list[np.ndarray] = []
    d_fold_models: list[tuple[FeaturePreprocessor, LinearModel, np.ndarray]] = []
    d_lambdas: list[float] = []
    dir_by_sym: dict[str, dict[str, Any]] = {}

    for sym in dir_syms:
        te_idx = np.flatnonzero(dir_s == sym)
        tr_idx = np.flatnonzero(dir_s != sym)
        if tr_idx.size < 20 or len(np.unique(dir_y[tr_idx])) < 2:
            continue
        lam = _select_lambda_logistic(dir_X[tr_idx], dir_y[tr_idx], dir_ts[tr_idx], dir_res[tr_idx])
        d_lambdas.append(lam)
        prep = FeaturePreprocessor.fit(dir_X[tr_idx], feature_names)
        model = fit_l2_logistic(prep.transform(dir_X[tr_idx]), dir_y[tr_idx], l2_lambda=lam)
        probs = predict_logistic_proba(model, prep.transform(dir_X[te_idx]))

        d_oos_idx_parts.append(te_idx)
        d_oos_prob_parts.append(probs)
        d_fold_models.append((prep, model, te_idx))
        s_auc = roc_auc_score(dir_y[te_idx], probs)
        dir_by_sym[sym] = {
            "n": int(te_idx.size),
            "base_rate": round(float(np.mean(dir_y[te_idx])), 4),
            "auc": round(s_auc, 4) if s_auc is not None else None,
            "brier": round(brier_score(dir_y[te_idx], probs), 5),
        }

    dir_result: dict[str, Any] = {"status": "insufficient_symbols", "n_symbols": len(dir_by_sym)}
    if d_oos_idx_parts:
        d_oos_idx = np.concatenate(d_oos_idx_parts)
        d_oos_prob = np.concatenate(d_oos_prob_parts)
        d_y_oos = dir_y[d_oos_idx]
        d_base_rate = float(np.mean(d_y_oos))
        d_base_brier = brier_score(d_y_oos, np.full_like(d_y_oos, d_base_rate))
        d_brier = brier_score(d_y_oos, d_oos_prob)
        d_auc = roc_auc_score(d_y_oos, d_oos_prob)

        rng = np.random.default_rng(seed)
        d_perm: list[dict[str, Any]] = []
        for j, name in enumerate(feature_names):
            delta_briers: list[float] = []
            delta_aucs: list[float] = []
            for _ in range(n_repeats):
                p_parts: list[np.ndarray] = []
                for prep, model, te_idx in d_fold_models:
                    X_perm = dir_X[te_idx].copy()
                    rng.shuffle(X_perm[:, j])
                    p_parts.append(predict_logistic_proba(model, prep.transform(X_perm)))
                p_all = np.concatenate(p_parts)
                delta_briers.append(brier_score(d_y_oos, p_all) - d_brier)
                if d_auc is not None:
                    pa = roc_auc_score(d_y_oos, p_all)
                    if pa is not None:
                        delta_aucs.append(d_auc - pa)
            d_perm.append(
                {
                    "feature": name,
                    "delta_brier": round(float(np.mean(delta_briers)), 6),
                    "delta_auc": round(float(np.mean(delta_aucs)), 6) if delta_aucs else None,
                }
            )
        d_perm.sort(key=lambda d: d["delta_brier"], reverse=True)
        dir_result = {
            "status": "ok",
            "n_symbols": len(d_fold_models),
            "n_oos": int(len(d_oos_idx)),
            "median_lambda": float(np.median(d_lambdas)),
            "base_rate": round(d_base_rate, 4),
            "baseline_brier": round(d_base_brier, 5),
            "loso_oos": {
                "auc": round(d_auc, 4) if d_auc is not None else None,
                "brier": round(d_brier, 5),
                "brier_skill": round(1.0 - d_brier / d_base_brier, 4) if d_base_brier > 0 else None,
            },
            "permutation_importance": d_perm,
        }

    # Volatility LOSO (log1p realized range %)
    range_raw = dataset["realized_range_pct"]
    vol_mask = np.isfinite(range_raw) & (range_raw >= 0.0)
    vol_syms = sorted(
        sym
        for sym in {str(s) for s in symbols[vol_mask] if str(s)}
        if int(np.sum(vol_mask & (symbols == sym))) >= 20
    )
    vol_by_sym: dict[str, dict[str, Any]] = {}
    vol_result: dict[str, Any] = {"status": "insufficient_symbols", "n_symbols": len(vol_syms)}
    if len(vol_syms) >= 3:
        vol_X = dataset["X"][vol_mask]
        vol_y = np.log1p(range_raw[vol_mask])
        vol_ts = dataset["timestamps_s"][vol_mask]
        vol_res = dataset["range_end_s"][vol_mask]
        vol_s = symbols[vol_mask]

        v_oos_idx_parts: list[np.ndarray] = []
        v_oos_pred_parts: list[np.ndarray] = []
        v_fold_models: list[tuple[FeaturePreprocessor, LinearModel, np.ndarray]] = []
        v_lambdas: list[float] = []

        for sym in vol_syms:
            te_idx = np.flatnonzero(vol_s == sym)
            tr_idx = np.flatnonzero(vol_s != sym)
            if tr_idx.size < 20:
                continue
            lam = _select_lambda_ridge(vol_X[tr_idx], vol_y[tr_idx], vol_ts[tr_idx], vol_res[tr_idx])
            v_lambdas.append(lam)
            prep = FeaturePreprocessor.fit(vol_X[tr_idx], feature_names)
            model = fit_ridge(prep.transform(vol_X[tr_idx]), vol_y[tr_idx], l2_lambda=lam)
            preds = predict_ridge(model, prep.transform(vol_X[te_idx]))

            v_oos_idx_parts.append(te_idx)
            v_oos_pred_parts.append(preds)
            v_fold_models.append((prep, model, te_idx))
            s_r2 = r2_score(vol_y[te_idx], preds)
            s_sp = spearman_corr(vol_y[te_idx], preds)
            vol_by_sym[sym] = {
                "vol_r2": round(s_r2, 4) if s_r2 is not None else None,
                "vol_spearman": round(s_sp, 4) if s_sp is not None else None,
            }

        if v_oos_idx_parts:
            v_oos_idx = np.concatenate(v_oos_idx_parts)
            v_oos_pred = np.concatenate(v_oos_pred_parts)
            v_y_oos = vol_y[v_oos_idx]
            v_r2 = r2_score(v_y_oos, v_oos_pred)
            v_mae = float(np.mean(np.abs(v_y_oos - v_oos_pred)))
            v_sp = spearman_corr(v_y_oos, v_oos_pred)

            rng_v = np.random.default_rng(seed + 1)
            v_perm: list[dict[str, Any]] = []
            for j, name in enumerate(feature_names):
                delta_r2s: list[float] = []
                for _ in range(n_repeats):
                    p_parts = []
                    for prep, model, te_idx in v_fold_models:
                        X_perm = vol_X[te_idx].copy()
                        rng_v.shuffle(X_perm[:, j])
                        p_parts.append(predict_ridge(model, prep.transform(X_perm)))
                    p_all = np.concatenate(p_parts)
                    p_r2 = r2_score(v_y_oos, p_all)
                    if v_r2 is not None and p_r2 is not None:
                        delta_r2s.append(v_r2 - p_r2)
                v_perm.append(
                    {
                        "feature": name,
                        "delta_r2": round(float(np.mean(delta_r2s)), 6) if delta_r2s else None,
                    }
                )
            v_perm.sort(
                key=lambda d: d["delta_r2"] if d["delta_r2"] is not None else -math.inf,
                reverse=True,
            )
            vol_result = {
                "status": "ok",
                "n_symbols": len(v_fold_models),
                "n_oos": int(len(v_oos_idx)),
                "median_lambda": float(np.median(v_lambdas)),
                "loso_oos": {
                    "r2": round(v_r2, 4) if v_r2 is not None else None,
                    "mae": round(v_mae, 5),
                    "spearman": round(v_sp, 4) if v_sp is not None else None,
                },
                "permutation_importance": v_perm,
            }

    all_syms = sorted(set(dir_by_sym.keys()) | set(vol_by_sym.keys()))
    per_symbol: list[dict[str, Any]] = []
    for sym in all_syms:
        d_info = dir_by_sym.get(sym, {})
        v_info = vol_by_sym.get(sym, {})
        per_symbol.append(
            {
                "symbol": sym,
                "n": d_info.get("n", 0),
                "base_rate": d_info.get("base_rate"),
                "auc": d_info.get("auc"),
                "brier": d_info.get("brier"),
                "vol_r2": v_info.get("vol_r2"),
                "vol_spearman": v_info.get("vol_spearman"),
            }
        )

    return {
        "status": "ok",
        "direction": dir_result,
        "volatility": vol_result,
        "per_symbol": per_symbol,
    }


def _summarize_hypothesis_slice(
    label: str,
    mask: np.ndarray,
    y_good: np.ndarray,
    ret_pct: np.ndarray,
    ex_pct: np.ndarray,
    ts_s: np.ndarray,
    res_s: np.ndarray,
) -> dict[str, Any]:
    cnt = int(np.sum(mask))
    if cnt == 0:
        return {
            "slice": label,
            "count": 0,
            "hit_rate": None,
            "avg_return_pct": None,
            "avg_excess_return_pct": None,
            "profit_factor": None,
            "portfolio": simulate_paper_portfolio_py(np.empty(0), np.empty(0), np.empty(0)),
        }
    r_sub = ret_pct[mask]
    r_fin = r_sub[np.isfinite(r_sub)]
    ex_sub = ex_pct[mask]
    ex_fin = ex_sub[np.isfinite(ex_sub)]
    gross_win = float(np.sum(r_fin[r_fin > 0.0]))
    gross_loss = float(np.sum(-r_fin[r_fin < 0.0]))
    pf = (gross_win / gross_loss) if gross_loss > 0.0 else None
    portfolio = simulate_paper_portfolio_py(ts_s[mask], res_s[mask], r_sub)
    return {
        "slice": label,
        "count": cnt,
        "hit_rate": round(float(np.mean(y_good[mask])), 4),
        "avg_return_pct": round(float(np.mean(r_fin)), 4) if r_fin.size > 0 else None,
        "avg_excess_return_pct": round(float(np.mean(ex_fin)), 4) if ex_fin.size > 0 else None,
        "profit_factor": round(pf, 3) if pf is not None else None,
        "portfolio": portfolio,
    }


def run_hypothesis_slices(
    dataset: dict[str, Any], cooldown_bars: int = 4
) -> dict[str, Any]:
    """Evaluate crowded-euphoria (`sentiment_sma`) and flat-tape (`|future_ret_3h_pct|`) hypotheses."""
    q = dataset["quality"]
    n = len(q)
    if n == 0:
        return {"status": "no_data", "pools": {}}

    resolved = (q == "good") | (q == "bad")
    y_good = (q == "good").astype(np.float64)
    ret_pct = dataset["realized_ret_pct"]
    ex_pct = dataset.get("excess_ret_pct")
    if ex_pct is None or len(ex_pct) != n:
        ex_pct = np.full(n, np.nan, dtype=np.float64)
    ts_s = dataset["timestamps_s"]
    res_s = dataset["resolved_s"]
    v3_score = dataset["prod_v3_score"]
    v3_emit = dataset["prod_v3_emitted"]
    symbols = dataset["symbols"]
    bidx = dataset.get("symbol_bar_index")
    if bidx is None or len(bidx) != n:
        bidx = np.arange(n, dtype=np.int64)

    feat_idx = {name: j for j, name in enumerate(dataset["feature_names"])}
    sma = dataset["X"][:, feat_idx["sentiment_sma"]]
    fut3h = dataset["X"][:, feat_idx["future_ret_3h_pct"]]
    has_news_col = dataset["X"][:, feat_idx["has_news"]]
    news_sent_col = dataset["X"][:, feat_idx["news_sentiment"]]
    has_prim_col = dataset["X"][:, feat_idx["has_primary_disclosure"]]

    sma_fin = np.isfinite(sma)
    fut_fin = np.isfinite(fut3h)
    news_fin = np.isfinite(news_sent_col)
    has_news_yes = np.isfinite(has_news_col) & (has_news_col > 0.0)
    slice_defs: list[tuple[str, np.ndarray]] = [
        ("ALL", np.ones(n, dtype=bool)),
        ("sma <= 0.15", sma_fin & (sma <= 0.15)),
        ("sma > 0.15", sma_fin & (sma > 0.15)),
        ("sma <= 0.20", sma_fin & (sma <= 0.20)),
        ("sma > 0.20", sma_fin & (sma > 0.20)),
        ("|fut3h| >= 0.15%", fut_fin & (np.abs(fut3h) >= 0.15)),
        ("|fut3h| < 0.15%", fut_fin & (np.abs(fut3h) < 0.15)),
        ("sma <= 0.15 & |fut3h| >= 0.15%", sma_fin & (sma <= 0.15) & fut_fin & (np.abs(fut3h) >= 0.15)),
        ("has_news & news > 0", has_news_yes & news_fin & (news_sent_col > 0.0)),
        ("social_only (!has_news)", ~has_news_yes),
        ("sma <= 0.15 & has_news & news > 0", sma_fin & (sma <= 0.15) & has_news_yes & news_fin & (news_sent_col > 0.0)),
    ]
    if np.any(np.isfinite(has_prim_col) & (has_prim_col > 0.0)):
        slice_defs.append(
            ("has_primary_disclosure", np.isfinite(has_prim_col) & (has_prim_col > 0.0))
        )

    v3_ge50_cd = apply_per_symbol_cooldown(
        symbols, bidx, resolved & np.isfinite(v3_score) & (v3_score >= 50.0), cooldown_bars
    )
    v3_ge35_cd = apply_per_symbol_cooldown(
        symbols, bidx, resolved & np.isfinite(v3_score) & (v3_score >= 35.0), cooldown_bars
    )

    pools_def = [
        ("v3>=50 (emitted)", resolved & v3_emit),
        ("v3>=50 (all, cooldown)", v3_ge50_cd),
        ("v3>=35 (all, cooldown)", v3_ge35_cd),
    ]
    pools: dict[str, list[dict[str, Any]]] = {}
    for pool_name, pool_mask in pools_def:
        pools[pool_name] = [
            _summarize_hypothesis_slice(
                s_label, pool_mask & s_mask, y_good, ret_pct, ex_pct, ts_s, res_s
            )
            for s_label, s_mask in slice_defs
        ]

    return {
        "status": "ok",
        "cooldown_bars": cooldown_bars,
        "pools": pools,
    }


def render_markdown_report(report: dict[str, Any]) -> str:
    lines: list[str] = [
        "# Offline ML Feature Attribution, Volatility & Calibration Report",
        "",
        f"Generated: `{report['generated_at']}`",
        "",
        "## 1. Direction Model (Purged Walk-Forward: `good` vs `bad` Triple Barrier)",
        "",
    ]
    d = report["direction"]
    if d.get("status") != "ok":
        lines.append(f"- Status: `{d.get('status')}` (rows: {d.get('n_rows', 0)})")
    else:
        lo = d["logistic_oos"]
        v3 = d["prod_v3_oos"]
        lines.extend(
            [
                f"- Resolved bars: **{d['n_rows']}** ({d['n_oos']} strictly OOS across **{d['n_folds']}** purged folds, median L2 `lambda={d['median_lambda']}`)",
                f"- OOS base rate: **{d['base_rate']:.1%}** (baseline Brier `{d['baseline_brier']}`, Log-Loss `{d['baseline_log_loss']}`)",
                f"- L2 Logistic OOS: AUC **{lo['auc']}**, Brier `{lo['brier']}` (skill `{lo['brier_skill']}`), Log-Loss `{lo['log_loss']}`, ECE `{lo['ece']}`",
                f"- L2 Logistic top decile (n={lo['top_decile_count']}): hit rate **{lo['top_decile_hit_rate']:.1%}**, avg 6h ret `{lo['top_decile_avg_ret_pct']}%`",
                f"- Production `v3 >= 50` (same OOS bars, n={v3['score_ge_50_count']}): hit rate `{v3['score_ge_50_hit_rate']}`, avg 6h ret `{v3['score_ge_50_avg_ret_pct']}%` (emitted w/ cooldown n={v3['emitted_count']}: hit rate `{v3['emitted_hit_rate']}`)",
            ]
        )
        if d.get("ebm_oos"):
            ebm = d["ebm_oos"]
            lines.append(
                f"- Optional EBM OOS: AUC **{ebm['auc']}**, Brier `{ebm['brier']}`, Log-Loss `{ebm['log_loss']}`"
            )
            if ebm.get("top_terms"):
                lines.extend(["", "#### Top Global EBM Terms / Interactions", "", "| Term | Importance |", "| --- | ---: |"])
                for item in ebm["top_terms"][:10]:
                    lines.append(f"| `{item['term']}` | {item['importance']:.5f} |")
        lines.extend(
            [
                "",
                "### Top Direction Drivers (OOS Permutation Importance)",
                "",
                "| Feature | ΔBrier (higher = more useful) | ΔAUC |",
                "| --- | ---: | ---: |",
            ]
        )
        for item in d["permutation_importance"][:12]:
            lines.append(
                f"| `{item['feature']}` | {item['delta_brier']:+.6f} | "
                f"{item['delta_auc']:+.6f} |"
                if item["delta_auc"] is not None
                else f"| `{item['feature']}` | {item['delta_brier']:+.6f} | — |"
            )

        lines.extend(
            [
                "",
                "### Top Standardized Coefficients (Odds Ratio per 1σ)",
                "",
                "| Feature | Coef | Odds Ratio (1σ) |",
                "| --- | ---: | ---: |",
            ]
        )
        for item in d["coefficients"][:12]:
            lines.append(f"| `{item['feature']}` | {item['coef']:+.4f} | {item['odds_ratio_1sd']:.3f}× |")

        if d.get("per_symbol_oos"):
            lines.extend(
                [
                    "",
                    "### Per-Symbol OOS Breakdown",
                    "",
                    "| Symbol | n (OOS) | Base Hit | Log AUC | Log Brier | v3 Em (n) | v3 Hit | v3 AvgRet | v3 ExNQ=F |",
                    "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
                ]
            )
            for row in d["per_symbol_oos"]:
                auc_s = f"{row['logistic_auc']:.3f}" if row["logistic_auc"] is not None else "—"
                v3h_s = f"{row['v3_emitted_hit_rate']:.1%}" if row["v3_emitted_hit_rate"] is not None else "—"
                v3r_s = f"{row['v3_emitted_avg_ret_pct']:+.2f}%" if row["v3_emitted_avg_ret_pct"] is not None else "—"
                v3e_s = (
                    f"{row['v3_emitted_avg_excess_ret_pct']:+.2f}%"
                    if row["v3_emitted_avg_excess_ret_pct"] is not None
                    else "—"
                )
                lines.append(
                    f"| `{row['symbol']}` | {row['n_oos']} | {row['base_rate']:.1%} | {auc_s} | "
                    f"{row['logistic_brier']:.4f} | {row['v3_emitted_count']} | {v3h_s} | {v3r_s} | {v3e_s} |"
                )

    lines.extend(["", "## 2. Volatility Models (Purged Walk-Forward Ridge)", ""])
    for key, title in (
        ("realized_range_pct_log1p", "Absolute 6h Realized Range (`log1p(range%)`)"),
        ("vol_surprise_ratio_log", "Volatility Surprise (`log(range / expected_vol)`)"),
    ):
        v = report["volatility"][key]
        lines.append(f"### {title}")
        lines.append("")
        if v.get("status") != "ok":
            lines.append(f"- Status: `{v.get('status')}` (rows: {v.get('n_rows', 0)})")
            lines.append("")
            continue
        ro = v["ridge_oos"]
        lines.extend(
            [
                f"- Rows: **{v['n_rows']}** ({v['n_oos']} OOS across **{v['n_folds']}** folds, median `lambda={v['median_lambda']}`)",
                f"- Ridge OOS: R² **{ro['r2']}**, MAE `{ro['mae']}`, Spearman `{ro['spearman']}` (top-decile actual mean `{ro['top_decile_mean_actual']}` vs median `{ro['median_actual']}`)",
            ]
        )
        if v.get("ebm_oos"):
            eo = v["ebm_oos"]
            lines.append(
                f"- Optional EBM OOS: R² **{eo['r2']}**, MAE `{eo['mae']}`, Spearman `{eo['spearman']}`"
            )
            if eo.get("top_terms"):
                lines.extend(["", "| EBM Term | Importance |", "| --- | ---: |"])
                for item in eo["top_terms"][:8]:
                    lines.append(f"| `{item['term']}` | {item['importance']:.5f} |")
        lines.extend(
            [
                "",
                "| Feature | ΔR² (higher = more useful) |",
                "| --- | ---: |",
            ]
        )
        for item in v["permutation_importance"][:10]:
            dr2 = f"{item['delta_r2']:+.6f}" if item["delta_r2"] is not None else "—"
            lines.append(f"| `{item['feature']}` | {dr2} |")
        lines.append("")

    compact = report["volatility"].get("compact_8_feature_model")
    if compact and compact.get("status") == "ok":
        cov_str = (
            f"{compact['conformal_oos_coverage']:.1%}"
            if compact.get("conformal_oos_coverage") is not None
            else "—"
        )
        target_cov = 1.0 - float(compact.get("conformal_alpha", 0.20))
        lines.extend(
            [
                "### Compact 11-Feature Production Volatility Model (v3, Rust-Exportable)",
                "",
                f"- Rows: **{compact['n_rows']}** ({compact['n_oos']} OOS across **{compact['n_folds']}** folds, `lambda={compact['l2_lambda']}`)",
                f"- OOS R²: **{compact['oos_r2']}**, MAE `{compact['oos_mae']}`, Spearman `{compact['oos_spearman']}`",
                f"- Split-conformal ({target_cov:.0%} target): `q_log1p = ±{compact.get('conformal_q_log1p')}` (empirical fold coverage `{cov_str}`)",
                "",
            ]
        )

    cal = report.get("nlp_calibration")
    if cal:
        lines.extend(["## 3. NLP Probability Calibration", ""])
        native = cal.get("native_labels", {})
        if native:
            lines.append("### Native Self-Labels (Chronological 70/30 Test Split)")
            lines.append("")
            lines.append("| Platform | n (test) | Agree | T | Raw ECE | Temp ECE | Platt ECE | Raw LL | Platt LL |")
            lines.append("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
            for plat, res in native.items():
                if res.get("status") != "ok":
                    lines.append(f"| `{plat}` | {res.get('n_rows', 0)} | insufficient | — | — | — | — | — | — |")
                else:
                    lines.append(
                        f"| `{plat}` | {res['n_test']} | {res['test_agreement_rate']:.1%} | "
                        f"{res['temperature']:.2f} | {res['raw']['ece']:.4f} | "
                        f"{res['temperature_scaled']['ece']:.4f} | {res['platt_scaled']['ece']:.4f} | "
                        f"{res['raw']['log_loss']:.4f} | {res['platt_scaled']['log_loss']:.4f} |"
                    )
            lines.append("")
        align = cal.get("return_alignment", [])
        if align:
            lines.append("### Post-Level Signal vs Forward 6h Return")
            lines.append("")
            lines.append("| Platform | Tier | n | Spearman | Dir Hit | Raw Brier | Platt Brier | Raw ECE | Platt ECE |")
            lines.append("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
            for item in align:
                sp = f"{item['spearman_vs_6h_ret']:+.4f}" if item["spearman_vs_6h_ret"] is not None else "—"
                dh = f"{item['directional_hit_rate']:.1%}" if item["directional_hit_rate"] is not None else "—"
                lines.append(
                    f"| `{item['platform']}` | `{item['source_tier']}` | {item['n_posts']} | "
                    f"{sp} | {dh} | {item['raw_test_brier']:.4f} | {item['platt_test_brier']:.4f} | "
                    f"{item['raw_test_ece']:.4f} | {item['platt_test_ece']:.4f} |"
                )
            lines.append("")

    meta = report.get("meta_labeling")
    if meta:
        lines.extend(
            [
                f"## 4. Meta-Labeling on `v3` Candidates (`prod_v3_score >= {meta.get('candidate_threshold', 35):.0f}`)",
                "",
            ]
        )
        if meta.get("status") != "ok":
            lines.append(f"- Status: `{meta.get('status')}` (rows: {meta.get('n_rows', 0)})")
        else:
            mlo = meta["logistic_oos"]
            lines.extend(
                [
                    f"- Candidate bars: **{meta['n_rows']}** ({meta['n_oos']} strictly OOS across **{meta['n_folds']}** purged folds, cooldown `{meta['cooldown_bars']}h`, median `lambda={meta['median_lambda']}`)",
                    f"- Candidate OOS base rate: **{meta['base_rate']:.1%}** (Brier `{meta['baseline_brier']}`)",
                    f"- Meta L2 Logistic OOS: AUC **{mlo['auc']}**, Brier `{mlo['brier']}` (skill `{mlo['brier_skill']}`), Log-Loss `{mlo['log_loss']}`, ECE `{mlo['ece']}`",
                ]
            )
            if meta.get("ebm_oos"):
                me = meta["ebm_oos"]
                lines.append(
                    f"- Meta EBM OOS: AUC **{me['auc']}**, Brier `{me['brier']}`, Log-Loss `{me['log_loss']}`"
                )
            lines.extend(
                [
                    "",
                    "### Head-to-Head OOS Strategy & Paper Portfolio ($10k · Max 4 Slots · 10bps)",
                    "",
                    "| Slice | n (cd) | Hit% | AvgRet | PF | Equity | Port Ret | MaxDD | NetPF |",
                    "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
                ]
            )
            for c in meta["comparisons"]:
                pf_str = f"{c['profit_factor']:.2f}" if c["profit_factor"] is not None else "—"
                hr_str = f"{c['hit_rate']:.1%}" if c["hit_rate"] is not None else "—"
                ar_str = f"{c['avg_return_pct']:+.2f}%" if c["avg_return_pct"] is not None else "—"
                port = c["portfolio"]
                npf_str = (
                    f"{port['net_profit_factor']:.2f}"
                    if port["net_profit_factor"] is not None
                    else "—"
                )
                lines.append(
                    f"| `{c['slice']}` | {c['count']} | {hr_str} | {ar_str} | {pf_str} | "
                    f"${port['final_equity']:,.0f} | {port['total_return_pct']:+.2f}% | "
                    f"{port['max_drawdown_pct']:.2f}% | {npf_str} |"
                )
            lines.extend(
                [
                    "",
                    "### Top Meta-Labeling Drivers (OOS Permutation Importance)",
                    "",
                    "| Feature | ΔBrier | ΔAUC |",
                    "| --- | ---: | ---: |",
                ]
            )
            for item in meta["permutation_importance"][:10]:
                dauc = f"{item['delta_auc']:+.6f}" if item["delta_auc"] is not None else "—"
                lines.append(f"| `{item['feature']}` | {item['delta_brier']:+.6f} | {dauc} |")
            if meta.get("ebm_oos") and meta["ebm_oos"].get("top_terms"):
                lines.extend(
                    [
                        "",
                        "### Top Meta EBM Terms / Interactions",
                        "",
                        "| Term | Importance |",
                        "| --- | ---: |",
                    ]
                )
                for item in meta["ebm_oos"]["top_terms"][:10]:
                    lines.append(f"| `{item['term']}` | {item['importance']:.5f} |")
            lines.append("")

    ex = report.get("excess_return")
    if ex:
        lines.extend(["## 5. Excess Return Alpha Model (`forward_excess_return_pct` vs `NQ=F`)", ""])
        if ex.get("status") != "ok":
            lines.append(f"- Status: `{ex.get('status')}` (rows: {ex.get('n_rows', 0)})")
        else:
            elo = ex["logistic_oos"]
            ero = ex["ridge_oos"]
            ev3 = ex["prod_v3_oos"]
            lines.extend(
                [
                    f"- Bars: **{ex['n_rows']}** ({ex['n_oos']} OOS across **{ex['n_folds']}** folds, median `lambda_cls={ex['median_lambda_cls']}`, `lambda_reg={ex['median_lambda_reg']}`)",
                    f"- OOS baseline: positive rate **{ex['base_pos_rate']:.1%}**, mean excess ret `{ex['base_mean_excess_ret_pct']:+.4f}%` (Brier `{ex['baseline_brier']}`)",
                    f"- L2 Logistic (`>0%`): AUC **{elo['auc']}**, Brier `{elo['brier']}` (skill `{elo['brier_skill']}`), top decile (n={elo['top_decile_count']}) pos `{elo['top_decile_pos_rate']:.1%}`, mean ex `{elo['top_decile_mean_excess_ret_pct']:+.4f}%`",
                    f"- Ridge Regression: R² **{ero['r2']}**, Spearman `{ero['spearman']}`, MAE `{ero['mae']}`",
                    f"- Production `v3 >= 50` (n={ev3['score_ge_50_count']}): pos `{ev3['score_ge_50_pos_rate']}`, mean ex `{ev3['score_ge_50_mean_excess_ret_pct']}%` (emitted n={ev3['emitted_count']}: pos `{ev3['emitted_pos_rate']}`, mean ex `{ev3['emitted_mean_excess_ret_pct']}%`)",
                ]
            )
            if ex.get("ebm_cls_oos"):
                ec = ex["ebm_cls_oos"]
                lines.append(
                    f"- EBM Classifier (`>0%`): AUC **{ec['auc']}**, Brier `{ec['brier']}`, Log-Loss `{ec['log_loss']}`"
                )
            if ex.get("ebm_reg_oos"):
                er = ex["ebm_reg_oos"]
                lines.append(
                    f"- EBM Regressor: R² **{er['r2']}**, Spearman `{er['spearman']}`, MAE `{er['mae']}`"
                )
            lines.extend(
                [
                    "",
                    "### Top Excess-Return Drivers (OOS Permutation Importance)",
                    "",
                    "| Feature | ΔBrier | ΔAUC |",
                    "| --- | ---: | ---: |",
                ]
            )
            for item in ex["permutation_importance"][:12]:
                dauc = f"{item['delta_auc']:+.6f}" if item["delta_auc"] is not None else "—"
                lines.append(f"| `{item['feature']}` | {item['delta_brier']:+.6f} | {dauc} |")
            if ex.get("ebm_cls_oos") and ex["ebm_cls_oos"].get("top_terms"):
                lines.extend(
                    [
                        "",
                        "### Top Excess-Return EBM Terms / Interactions",
                        "",
                        "| Term | Importance |",
                        "| --- | ---: |",
                    ]
                )
                for item in ex["ebm_cls_oos"]["top_terms"][:10]:
                    lines.append(f"| `{item['term']}` | {item['importance']:.5f} |")
        lines.append("")

    loso = report.get("loso")
    if loso:
        lines.extend(["## 6. Leave-One-Symbol-Out (LOSO) Generalization", ""])
        if loso.get("status") != "ok":
            lines.append(f"- Status: `{loso.get('status')}` (symbols: {loso.get('n_symbols', 0)})")
        else:
            ld = loso.get("direction", {})
            lv = loso.get("volatility", {})
            if ld.get("status") == "ok":
                ldo = ld["loso_oos"]
                lines.append(
                    f"- Direction LOSO (**{ld['n_symbols']}** symbols, {ld['n_oos']} rows, median `lambda={ld['median_lambda']}`): AUC **{ldo['auc']}**, Brier `{ldo['brier']}` (skill `{ldo['brier_skill']}`, base rate `{ld['base_rate']:.1%}`)"
                )
            if lv.get("status") == "ok":
                lvo = lv["loso_oos"]
                lines.append(
                    f"- Volatility LOSO (**{lv['n_symbols']}** symbols, {lv['n_oos']} rows, median `lambda={lv['median_lambda']}`): R² **{lvo['r2']}**, MAE `{lvo['mae']}`, Spearman `{lvo['spearman']}`"
                )
            if loso.get("per_symbol"):
                lines.extend(
                    [
                        "",
                        "### Per-Symbol Held-Out Performance",
                        "",
                        "| Symbol | n | Base Hit | Dir AUC | Dir Brier | Vol R² | Vol Spearman |",
                        "| --- | ---: | ---: | ---: | ---: | ---: | ---: |",
                    ]
                )
                for row in loso["per_symbol"]:
                    bh = f"{row['base_rate']:.1%}" if row["base_rate"] is not None else "—"
                    au = f"{row['auc']:.3f}" if row["auc"] is not None else "—"
                    br = f"{row['brier']:.4f}" if row["brier"] is not None else "—"
                    vr = f"{row['vol_r2']:.3f}" if row["vol_r2"] is not None else "—"
                    vs = f"{row['vol_spearman']:.3f}" if row["vol_spearman"] is not None else "—"
                    lines.append(f"| `{row['symbol']}` | {row['n']} | {bh} | {au} | {br} | {vr} | {vs} |")
            if ld.get("status") == "ok" and ld.get("permutation_importance"):
                lines.extend(
                    [
                        "",
                        "### Top Direction LOSO Survivors (Cross-Symbol Permutation Importance)",
                        "",
                        "| Feature | ΔBrier | ΔAUC |",
                        "| --- | ---: | ---: |",
                    ]
                )
                for item in ld["permutation_importance"][:12]:
                    dauc = f"{item['delta_auc']:+.6f}" if item["delta_auc"] is not None else "—"
                    lines.append(f"| `{item['feature']}` | {item['delta_brier']:+.6f} | {dauc} |")
            if lv.get("status") == "ok" and lv.get("permutation_importance"):
                lines.extend(
                    [
                        "",
                        "### Top Volatility LOSO Survivors",
                        "",
                        "| Feature | ΔR² |",
                        "| --- | ---: |",
                    ]
                )
                for item in lv["permutation_importance"][:10]:
                    dr2 = f"{item['delta_r2']:+.6f}" if item["delta_r2"] is not None else "—"
                    lines.append(f"| `{item['feature']}` | {dr2} |")
        lines.append("")

    hyps = report.get("hypothesis_slices")
    if hyps and hyps.get("status") == "ok":
        lines.extend(
            [
                f"## 7. Hypothesis Slices (`sentiment_sma` Crowding & `|future_ret_3h_pct|` Flat Tape, cooldown `{hyps.get('cooldown_bars', 4)}h`)",
                "",
            ]
        )
        for pool_name, slices in hyps.get("pools", {}).items():
            lines.extend(
                [
                    f"### Pool: `{pool_name}`",
                    "",
                    "| Slice | n | Hit% | AvgRet | ExNQ=F | PF | Equity | Port Ret | MaxDD | NetPF |",
                    "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
                ]
            )
            for c in slices:
                hr = f"{c['hit_rate']:.1%}" if c["hit_rate"] is not None else "—"
                ar = f"{c['avg_return_pct']:+.2f}%" if c["avg_return_pct"] is not None else "—"
                ex_s = f"{c['avg_excess_return_pct']:+.2f}%" if c["avg_excess_return_pct"] is not None else "—"
                pf = f"{c['profit_factor']:.2f}" if c["profit_factor"] is not None else "—"
                port = c["portfolio"]
                npf = f"{port['net_profit_factor']:.2f}" if port["net_profit_factor"] is not None else "—"
                lines.append(
                    f"| `{c['slice']}` | {c['count']} | {hr} | {ar} | {ex_s} | {pf} | "
                    f"${port['final_equity']:,.0f} | {port['total_return_pct']:+.2f}% | "
                    f"{port['max_drawdown_pct']:.2f}% | {npf} |"
                )
            lines.append("")

    return "\n".join(lines).rstrip() + "\n"


def fit_compact_meta_model(
    dataset: dict[str, Any],
    candidate_threshold: float = 35.0,
    train_days: int = 42,
    test_days: int = 14,
    embargo_hours: int = 6,
    l2_lambda: float | None = None,
) -> dict[str, Any]:
    """Fit & evaluate the compact 12-feature live-parity L2 logistic meta-model."""
    q = dataset["quality"]
    v3_score_full = dataset["prod_v3_score"]
    mask = ((q == "good") | (q == "bad")) & np.isfinite(v3_score_full) & (
        v3_score_full >= float(candidate_threshold)
    )
    n = int(np.sum(mask))
    if n < 30:
        return {"status": "insufficient_data", "n_rows": n}

    full_feat_idx = {name: j for j, name in enumerate(dataset["feature_names"])}
    cols: list[np.ndarray] = []
    for name in COMPACT_META_FEATURE_NAMES:
        if name == "prod_v3_score":
            cols.append(v3_score_full[mask])
        else:
            cols.append(dataset["X"][mask, full_feat_idx[name]])
    X_m = np.column_stack(cols)
    y_m = (q[mask] == "good").astype(np.float64)
    ts_m = dataset["timestamps_s"][mask]
    res_m = dataset["resolved_s"][mask]
    if len(np.unique(y_m)) < 2:
        return {"status": "insufficient_data", "n_rows": n}

    def _fit_std(X_in: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
        means = np.zeros(X_in.shape[1], dtype=np.float64)
        stds = np.ones(X_in.shape[1], dtype=np.float64)
        for j in range(X_in.shape[1]):
            col = X_in[:, j]
            fin = col[np.isfinite(col)]
            if fin.size > 0:
                means[j] = float(np.mean(fin))
                s = float(np.std(fin))
                stds[j] = s if s > 1e-8 else 1.0
        return means, stds

    def _transform_std(X_in: np.ndarray, means: np.ndarray, stds: np.ndarray) -> np.ndarray:
        imp = np.where(np.isfinite(X_in), X_in, means)
        return np.clip((imp - means) / stds, -4.0, 4.0)

    def _select_lambda_compact_meta(
        X_raw: np.ndarray,
        y_raw: np.ndarray,
        ts_raw: np.ndarray,
        res_raw: np.ndarray,
    ) -> float:
        m_n = len(y_raw)
        if m_n < 40:
            return 10.0
        split_idx = int(m_n * 0.7)
        val_start = ts_raw[split_idx]
        lbl_end = np.where(np.isfinite(res_raw), res_raw, ts_raw + 6 * 3600.0)
        in_tr = np.flatnonzero((np.arange(m_n) < split_idx) & (lbl_end < val_start))
        in_va = np.flatnonzero(np.arange(m_n) >= split_idx)
        if in_tr.size < 15 or in_va.size < 5 or len(np.unique(y_raw[in_tr])) < 2:
            return 10.0
        mu, sd = _fit_std(X_raw[in_tr])
        X_tr_s = _transform_std(X_raw[in_tr], mu, sd)
        X_va_s = _transform_std(X_raw[in_va], mu, sd)
        best_lam = 10.0
        best_ll = math.inf
        for lam in META_LAMBDA_GRID:
            cand = fit_l2_logistic(X_tr_s, y_raw[in_tr], l2_lambda=lam)
            ll = log_loss(y_raw[in_va], predict_logistic_proba(cand, X_va_s))
            if ll < best_ll:
                best_ll = ll
                best_lam = lam
        return best_lam

    folds = build_purged_folds(
        ts_m,
        res_m,
        train_days=train_days,
        test_days=test_days,
        embargo_hours=embargo_hours,
        min_train=15,
        min_test=3,
    )
    if not folds:
        split_idx = int(n * 0.7)
        val_start = ts_m[split_idx]
        lbl_end = np.where(np.isfinite(res_m), res_m, ts_m + float(embargo_hours) * 3600.0)
        tr_idx = np.flatnonzero((np.arange(n) < split_idx) & (lbl_end < val_start))
        te_idx = np.flatnonzero(np.arange(n) >= split_idx)
        if tr_idx.size >= 15 and te_idx.size >= 3 and len(np.unique(y_m[tr_idx])) == 2:
            folds = [(tr_idx, te_idx)]

    oos_y_parts: list[np.ndarray] = []
    oos_p_parts: list[np.ndarray] = []
    chosen_lambdas: list[float] = []
    for tr_idx, te_idx in folds:
        if len(np.unique(y_m[tr_idx])) < 2:
            continue
        fold_lam = (
            float(l2_lambda)
            if l2_lambda is not None
            else _select_lambda_compact_meta(
                X_m[tr_idx],
                y_m[tr_idx],
                ts_m[tr_idx],
                res_m[tr_idx],
            )
        )
        chosen_lambdas.append(fold_lam)
        m, s = _fit_std(X_m[tr_idx])
        model = fit_l2_logistic(
            _transform_std(X_m[tr_idx], m, s), y_m[tr_idx], l2_lambda=fold_lam
        )
        oos_y_parts.append(y_m[te_idx])
        oos_p_parts.append(predict_logistic_proba(model, _transform_std(X_m[te_idx], m, s)))

    selected_lambda = (
        float(l2_lambda)
        if l2_lambda is not None
        else (
            float(np.median(chosen_lambdas))
            if chosen_lambdas
            else _select_lambda_compact_meta(X_m, y_m, ts_m, res_m)
        )
    )

    oos_auc = None
    oos_brier = None
    oos_brier_skill = None
    oos_log_loss = None
    oos_ece = None
    n_oos = 0
    if oos_y_parts:
        y_oos = np.concatenate(oos_y_parts)
        p_oos = np.concatenate(oos_p_parts)
        n_oos = int(len(y_oos))
        base_rate = float(np.mean(y_oos))
        base_brier = brier_score(y_oos, np.full_like(y_oos, base_rate))
        br = brier_score(y_oos, p_oos)
        auc_v = roc_auc_score(y_oos, p_oos)
        ece_v, _ = expected_calibration_error(y_oos, p_oos)
        oos_auc = round(auc_v, 4) if auc_v is not None else None
        oos_brier = round(br, 5)
        oos_brier_skill = round(1.0 - br / base_brier, 4) if base_brier > 0.0 else None
        oos_log_loss = round(log_loss(y_oos, p_oos), 5)
        oos_ece = round(ece_v, 4)

    full_means, full_stds = _fit_std(X_m)
    full_model = fit_l2_logistic(
        _transform_std(X_m, full_means, full_stds), y_m, l2_lambda=selected_lambda
    )
    return {
        "status": "ok",
        "version": 1,
        "feature_names": list(COMPACT_META_FEATURE_NAMES),
        "candidate_threshold": float(candidate_threshold),
        "l2_lambda": float(selected_lambda),
        "n_rows": n,
        "n_oos": n_oos,
        "n_folds": len(folds),
        "oos_auc": oos_auc,
        "oos_brier": oos_brier,
        "oos_brier_skill": oos_brier_skill,
        "oos_log_loss": oos_log_loss,
        "oos_ece": oos_ece,
        "intercept": round(float(full_model.intercept), 6),
        "means": [round(float(v), 6) for v in full_means],
        "stds": [round(float(v), 6) for v in full_stds],
        "coefs": [round(float(v), 6) for v in full_model.coef],
    }


def build_nlp_calibration_export(
    cal_report: dict[str, Any], generated_at: str
) -> dict[str, Any]:
    """Build gated versioned per-platform Platt/temperature calibration JSON for Rust."""
    platforms: dict[str, dict[str, Any]] = {}
    native = cal_report.get("native_labels") or {}
    for plat, res in sorted(native.items()):
        if not isinstance(res, dict) or res.get("status") != "ok":
            continue
        raw_ll = float(res["raw"]["log_loss"])
        platt_ll = float(res["platt_scaled"]["log_loss"])
        temp_ll = float(res["temperature_scaled"]["log_loss"])
        best_ll = min(platt_ll, temp_ll)
        if not (math.isfinite(raw_ll) and math.isfinite(best_ll) and best_ll < raw_ll):
            continue
        method = "platt" if platt_ll <= temp_ll else "temperature"
        cal_metrics = res["platt_scaled"] if method == "platt" else res["temperature_scaled"]
        platforms[str(plat).strip().lower()] = {
            "method": method,
            "platt_a": res["platt_a"],
            "platt_b": res["platt_b"],
            "temperature": res["temperature"],
            "n_train": res["n_train"],
            "n_test": res["n_test"],
            "raw_ece": res["raw"]["ece"],
            "calibrated_ece": cal_metrics["ece"],
            "raw_log_loss": res["raw"]["log_loss"],
            "calibrated_log_loss": cal_metrics["log_loss"],
        }
    return {
        "version": 1,
        "generated_at": generated_at,
        "platforms": platforms,
    }


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Offline ML feature attribution, volatility modeling & NLP probability calibration."
    )
    parser.add_argument("--features", required=True, type=Path, help="Features CSV from signal-eval --export-features")
    parser.add_argument("--calibration", type=Path, default=None, help="Calibration CSV from signal-eval --export-calibration")
    parser.add_argument("--train-days", type=int, default=42, help="Purged walk-forward training window (default: 42)")
    parser.add_argument("--test-days", type=int, default=14, help="Purged walk-forward test window (default: 14)")
    parser.add_argument("--embargo-hours", type=int, default=6, help="Fallback embargo hours when resolved_at is missing (default: 6)")
    parser.add_argument("--repeats", type=int, default=20, help="Permutation importance repeats (default: 20)")
    parser.add_argument("--meta-threshold", type=float, default=35.0, help="Minimum prod_v3_score for meta-labeling candidate pool (default: 35.0)")
    parser.add_argument("--cooldown-bars", type=int, default=4, help="Per-symbol open-bar cooldown for meta-labeling comparisons (default: 4)")
    parser.add_argument("--ebm-jobs", type=int, default=4, help="Parallel worker jobs for optional interpret EBM fitting (default: 4)")
    parser.add_argument("--report-out", type=Path, default=None, help="Write Markdown report to this path")
    parser.add_argument("--json-out", type=Path, default=None, help="Write full JSON report to this path")
    parser.add_argument("--export-vol-weights", type=Path, default=None, help="Write compact 11-feature HAR-v3 volatility model JSON for Rust api-service")
    parser.add_argument("--export-nlp-calibration", type=Path, default=None, help="Write versioned per-platform Platt/temperature calibration JSON for sentiment-service")
    parser.add_argument("--export-meta-model", type=Path, default=None, help="Write compact 12-feature L2 logistic meta-model JSON for api-service shadow logging")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    feature_rows = load_csv_rows(args.features)
    dataset = parse_features_dataset(feature_rows)

    def _log_stage(label: str) -> None:
        ts = datetime.now(timezone.utc).strftime("%H:%M:%S")
        print(f"[{ts}Z] Running {label}...", file=sys.stderr, flush=True)

    report: dict[str, Any] = {
        "generated_at": datetime.now(timezone.utc).isoformat().replace("+00:00", "Z"),
        "config": {
            "train_days": args.train_days,
            "test_days": args.test_days,
            "embargo_hours": args.embargo_hours,
            "repeats": args.repeats,
            "meta_threshold": args.meta_threshold,
            "cooldown_bars": args.cooldown_bars,
            "ebm_jobs": args.ebm_jobs,
        },
    }

    _log_stage("direction")
    report["direction"] = run_direction_analysis(
        dataset,
        train_days=args.train_days,
        test_days=args.test_days,
        embargo_hours=args.embargo_hours,
        n_repeats=args.repeats,
        ebm_n_jobs=args.ebm_jobs,
    )
    _log_stage("volatility")
    report["volatility"] = run_volatility_analysis(
        dataset,
        train_days=args.train_days,
        test_days=args.test_days,
        embargo_hours=args.embargo_hours,
        n_repeats=args.repeats,
        ebm_n_jobs=args.ebm_jobs,
    )
    _log_stage("meta_labeling")
    report["meta_labeling"] = run_meta_labeling_analysis(
        dataset,
        candidate_threshold=args.meta_threshold,
        cooldown_bars=args.cooldown_bars,
        train_days=args.train_days,
        test_days=args.test_days,
        embargo_hours=args.embargo_hours,
        n_repeats=args.repeats,
        ebm_n_jobs=args.ebm_jobs,
    )
    _log_stage("excess_return")
    report["excess_return"] = run_excess_return_analysis(
        dataset,
        train_days=args.train_days,
        test_days=args.test_days,
        embargo_hours=args.embargo_hours,
        n_repeats=args.repeats,
        ebm_n_jobs=args.ebm_jobs,
    )
    _log_stage("loso")
    report["loso"] = run_loso_validation(
        dataset,
        n_repeats=max(1, min(args.repeats, 10)),
    )
    _log_stage("hypothesis_slices")
    report["hypothesis_slices"] = run_hypothesis_slices(
        dataset,
        cooldown_bars=args.cooldown_bars,
    )
    report["nlp_calibration"] = None
    if args.calibration is not None:
        _log_stage("nlp_calibration")
        cal_rows = load_csv_rows(args.calibration)
        report["nlp_calibration"] = run_nlp_calibration(cal_rows)

    md = render_markdown_report(report)
    print(md)

    if args.report_out is not None:
        args.report_out.parent.mkdir(parents=True, exist_ok=True)
        args.report_out.write_text(md, encoding="utf-8")
        print(f"Wrote Markdown report to {args.report_out}", file=sys.stderr)

    if args.json_out is not None:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(report, indent=2), encoding="utf-8")
        print(f"Wrote JSON report to {args.json_out}", file=sys.stderr)

    if args.export_vol_weights is not None:
        compact = report["volatility"].get("compact_8_feature_model")
        if not compact or compact.get("status") != "ok":
            print("Skipping --export-vol-weights: insufficient data", file=sys.stderr)
        else:
            args.export_vol_weights.parent.mkdir(parents=True, exist_ok=True)
            export_payload = {
                "version": compact["version"],
                "generated_at": report["generated_at"],
                "feature_names": compact["feature_names"],
                "oos_r2": compact["oos_r2"],
                "oos_spearman": compact["oos_spearman"],
                "conformal_alpha": compact["conformal_alpha"],
                "conformal_q_log1p": compact["conformal_q_log1p"],
                "conformal_oos_coverage": compact["conformal_oos_coverage"],
                "intercept": compact["intercept"],
                "means": compact["means"],
                "stds": compact["stds"],
                "coefs": compact["coefs"],
            }
            args.export_vol_weights.write_text(json.dumps(export_payload, indent=2), encoding="utf-8")
            print(f"Wrote compact volatility weights to {args.export_vol_weights}", file=sys.stderr)

    if args.export_nlp_calibration is not None:
        cal = report.get("nlp_calibration")
        if not cal or cal.get("status") != "ok":
            print("Skipping --export-nlp-calibration: no calibration report available", file=sys.stderr)
        else:
            cal_payload = build_nlp_calibration_export(cal, report["generated_at"])
            args.export_nlp_calibration.parent.mkdir(parents=True, exist_ok=True)
            args.export_nlp_calibration.write_text(json.dumps(cal_payload, indent=2), encoding="utf-8")
            print(
                f"Wrote NLP calibration parameters ({len(cal_payload['platforms'])} platforms) "
                f"to {args.export_nlp_calibration}",
                file=sys.stderr,
            )

    if args.export_meta_model is not None:
        meta_compact = fit_compact_meta_model(
            dataset,
            candidate_threshold=args.meta_threshold,
            train_days=args.train_days,
            test_days=args.test_days,
            embargo_hours=args.embargo_hours,
        )
        if meta_compact.get("status") != "ok":
            print("Skipping --export-meta-model: insufficient data", file=sys.stderr)
        else:
            args.export_meta_model.parent.mkdir(parents=True, exist_ok=True)
            export_payload = {
                "version": meta_compact["version"],
                "generated_at": report["generated_at"],
                "feature_names": meta_compact["feature_names"],
                "candidate_threshold": meta_compact["candidate_threshold"],
                "l2_lambda": meta_compact["l2_lambda"],
                "n_rows": meta_compact["n_rows"],
                "n_oos": meta_compact["n_oos"],
                "oos_auc": meta_compact["oos_auc"],
                "oos_brier": meta_compact["oos_brier"],
                "oos_brier_skill": meta_compact["oos_brier_skill"],
                "oos_log_loss": meta_compact["oos_log_loss"],
                "oos_ece": meta_compact["oos_ece"],
                "intercept": meta_compact["intercept"],
                "means": meta_compact["means"],
                "stds": meta_compact["stds"],
                "coefs": meta_compact["coefs"],
            }
            args.export_meta_model.write_text(json.dumps(export_payload, indent=2), encoding="utf-8")
            print(f"Wrote compact meta-model weights to {args.export_meta_model}", file=sys.stderr)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
