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
]

BINARY_FEATURES: set[str] = {
    "has_news",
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
    "rvol",
    "trailing_lead_r",
}

LAMBDA_GRID: tuple[float, ...] = (0.5, 2.0, 10.0, 50.0)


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
            "X": np.empty((0, len(FEATURE_COLUMNS)), dtype=np.float64),
            "feature_names": list(FEATURE_COLUMNS),
            "quality": np.empty(0, dtype=object),
            "realized_ret_pct": np.empty(0, dtype=np.float64),
            "realized_range_pct": np.empty(0, dtype=np.float64),
            "range_vol_ratio": np.empty(0, dtype=np.float64),
            "prod_v3_score": np.empty(0, dtype=np.float64),
            "prod_v3_emitted": np.empty(0, dtype=bool),
            "symbols": np.empty(0, dtype=object),
        }

    order = sorted(
        range(len(rows)),
        key=lambda i: (_parse_iso_ts(rows[i].get("timestamp", "")), rows[i].get("symbol", "")),
    )
    n = len(order)
    timestamps_s = np.empty(n, dtype=np.float64)
    resolved_s = np.full(n, np.nan, dtype=np.float64)
    X = np.full((n, len(FEATURE_COLUMNS)), np.nan, dtype=np.float64)
    quality = np.empty(n, dtype=object)
    realized_ret_pct = np.full(n, np.nan, dtype=np.float64)
    realized_range_pct = np.full(n, np.nan, dtype=np.float64)
    range_vol_ratio = np.full(n, np.nan, dtype=np.float64)
    prod_v3_score = np.full(n, np.nan, dtype=np.float64)
    prod_v3_emitted = np.zeros(n, dtype=bool)
    symbols = np.empty(n, dtype=object)

    for out_i, src_i in enumerate(order):
        r = rows[src_i]
        timestamps_s[out_i] = _parse_iso_ts(r.get("timestamp", ""))
        resolved_s[out_i] = _parse_iso_ts(r.get("forward_resolved_at", ""))
        for j, col in enumerate(FEATURE_COLUMNS):
            X[out_i, j] = _parse_float(r.get(col, ""))
        quality[out_i] = (r.get("forward_barrier_quality") or "").strip().lower()
        realized_ret_pct[out_i] = _parse_float(r.get("forward_realized_return_pct", ""))
        realized_range_pct[out_i] = _parse_float(r.get("forward_realized_range_pct", ""))
        range_vol_ratio[out_i] = _parse_float(r.get("forward_range_vol_ratio", ""))
        prod_v3_score[out_i] = _parse_float(r.get("prod_v3_score", ""))
        prod_v3_emitted[out_i] = (r.get("prod_v3_emitted") or "").strip() in ("1", "true", "True")
        symbols[out_i] = (r.get("symbol") or "").strip().upper()

    return {
        "timestamps_s": timestamps_s,
        "resolved_s": resolved_s,
        "X": X,
        "feature_names": list(FEATURE_COLUMNS),
        "quality": quality,
        "realized_ret_pct": realized_ret_pct,
        "realized_range_pct": realized_range_pct,
        "range_vol_ratio": range_vol_ratio,
        "prod_v3_score": prod_v3_score,
        "prod_v3_emitted": prod_v3_emitted,
        "symbols": symbols,
    }


def build_purged_folds(
    timestamps_s: np.ndarray,
    resolved_s: np.ndarray,
    train_days: int = 42,
    test_days: int = 14,
    embargo_hours: int = 6,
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
        if train_idx.size >= 20 and test_idx.size >= 5:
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
            if feature_names[j] in MISSING_INDICATOR_FEATURES and finite.size < len(col):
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
) -> dict[str, Any]:
    """Target 1: Predict triple-barrier `good` vs `bad` across all resolved open bars."""
    q = dataset["quality"]
    mask = (q == "good") | (q == "bad")
    X_all = dataset["X"][mask]
    y_all = (q[mask] == "good").astype(np.float64)
    ts_all = dataset["timestamps_s"][mask]
    res_all = dataset["resolved_s"][mask]
    ret_all = dataset["realized_ret_pct"][mask]
    rng_all = dataset["realized_range_pct"][mask]
    v3_score = dataset["prod_v3_score"][mask]
    v3_emit = dataset["prod_v3_emitted"][mask]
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
                interactions=3, max_bins=32, random_state=seed
            )
            ebm.fit(X_tr, y_all[tr_idx])
            ebm_prob_parts.append(ebm.predict_proba(X_te)[:, 1])

    if not oos_idx_parts:
        return {"status": "insufficient_folds", "n_rows": int(n)}

    oos_idx = np.concatenate(oos_idx_parts)
    oos_prob = np.concatenate(oos_prob_parts)
    y_oos = y_all[oos_idx]
    ret_oos = ret_all[oos_idx]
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
    if ebm_available and ebm_prob_parts:
        ebm_probs = np.concatenate(ebm_prob_parts)
        ebm_summary = {
            "auc": round(roc_auc_score(y_oos, ebm_probs) or 0.0, 4),
            "brier": round(brier_score(y_oos, ebm_probs), 5),
            "log_loss": round(log_loss(y_oos, ebm_probs), 5),
        }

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
                interactions=3, max_bins=32, random_state=seed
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
    if ebm_available and ebm_pred_parts:
        ebm_pred = np.concatenate(ebm_pred_parts)
        e_r2 = r2_score(y_oos, ebm_pred)
        e_sp = spearman_corr(y_oos, ebm_pred)
        ebm_summary = {
            "r2": round(e_r2, 4) if e_r2 is not None else None,
            "mae": round(float(np.mean(np.abs(y_oos - ebm_pred))), 5),
            "spearman": round(e_sp, 4) if e_sp is not None else None,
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
) -> dict[str, Any]:
    """Target 2: Predict absolute 6h realized range and volatility surprise ratio."""
    feature_names: list[str] = dataset["feature_names"]
    range_raw = dataset["realized_range_pct"]
    range_mask = np.isfinite(range_raw) & (range_raw >= 0.0)
    abs_range = _evaluate_volatility_target(
        dataset["X"][range_mask],
        np.log1p(range_raw[range_mask]),
        range_raw[range_mask],
        dataset["timestamps_s"][range_mask],
        dataset["resolved_s"][range_mask],
        feature_names,
        train_days,
        test_days,
        embargo_hours,
        n_repeats,
        seed,
    )

    ratio_raw = dataset["range_vol_ratio"]
    ratio_mask = np.isfinite(ratio_raw) & (ratio_raw > 0.0)
    vol_surprise = _evaluate_volatility_target(
        dataset["X"][ratio_mask],
        np.log(ratio_raw[ratio_mask]),
        ratio_raw[ratio_mask],
        dataset["timestamps_s"][ratio_mask],
        dataset["resolved_s"][ratio_mask],
        feature_names,
        train_days,
        test_days,
        embargo_hours,
        n_repeats,
        seed + 1,
    )
    return {
        "realized_range_pct_log1p": abs_range,
        "vol_surprise_ratio_log": vol_surprise,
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

    return "\n".join(lines).rstrip() + "\n"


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
    parser.add_argument("--report-out", type=Path, default=None, help="Write Markdown report to this path")
    parser.add_argument("--json-out", type=Path, default=None, help="Write full JSON report to this path")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    feature_rows = load_csv_rows(args.features)
    dataset = parse_features_dataset(feature_rows)

    report: dict[str, Any] = {
        "generated_at": datetime.now(timezone.utc).isoformat().replace("+00:00", "Z"),
        "config": {
            "train_days": args.train_days,
            "test_days": args.test_days,
            "embargo_hours": args.embargo_hours,
            "repeats": args.repeats,
        },
        "direction": run_direction_analysis(
            dataset,
            train_days=args.train_days,
            test_days=args.test_days,
            embargo_hours=args.embargo_hours,
            n_repeats=args.repeats,
        ),
        "volatility": run_volatility_analysis(
            dataset,
            train_days=args.train_days,
            test_days=args.test_days,
            embargo_hours=args.embargo_hours,
            n_repeats=args.repeats,
        ),
        "nlp_calibration": None,
    }
    if args.calibration is not None:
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

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
