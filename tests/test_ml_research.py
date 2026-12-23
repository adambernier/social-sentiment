import csv
import importlib.util
import json
import math
import subprocess
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path

import numpy as np

ROOT = Path(__file__).parents[1]
ANALYZE_PATH = ROOT / "ml-research" / "analyze.py"
NOTEBOOK_PATH = ROOT / "ml-research" / "feature_attribution.ipynb"


def _load_analyze():
    spec = importlib.util.spec_from_file_location("ml_research_analyze", ANALYZE_PATH)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules["ml_research_analyze"] = mod
    spec.loader.exec_module(mod)
    return mod


def _make_synthetic_feature_rows(n: int = 360) -> list[dict[str, str]]:
    analyze = _load_analyze()
    rng = np.random.default_rng(123)
    start = datetime(2026, 7, 1, 15, 0, tzinfo=timezone.utc)
    rows: list[dict[str, str]] = []
    for i in range(n):
        ts = start + timedelta(hours=i * 4)
        resolved = ts + timedelta(hours=6)
        sent_z = float(rng.normal(0.0, 1.0))
        vix = float(np.clip(20.0 + rng.normal(0.0, 4.0), 11.0, 40.0))
        noise = float(rng.normal(0.0, 1.0))

        # Direction strongly driven by `sentiment_z_score`
        logit = 2.0 * sent_z
        p_good = 1.0 / (1.0 + math.exp(-logit))
        is_good = float(rng.random()) < p_good

        # Realized range strongly driven by `vix_price`
        range_pct = max(0.2, math.exp(0.10 * (vix - 12.0) + float(rng.normal(0.0, 0.12))) - 0.5)
        expected_vol = 0.015 * math.sqrt(6.0) * 100.0
        vol_ratio = range_pct / expected_vol

        row: dict[str, str] = {
            "timestamp": ts.isoformat(),
            "symbol": "NVDA",
            "et_hour": "11",
            "price": "130.0",
            "forward_barrier_quality": "good" if is_good else "bad",
            "forward_realized_return_pct": f"{2.0 if is_good else -2.0:.4f}",
            "forward_excess_return_pct": f"{1.5 if is_good else -1.5:.4f}",
            "forward_barrier_pct": "2.0",
            "forward_resolved_at": resolved.isoformat(),
            "forward_realized_range_pct": f"{range_pct:.4f}",
            "forward_range_vol_ratio": f"{vol_ratio:.4f}",
            "prod_v2_score": "55.0" if sent_z > 0.8 else "30.0",
            "prod_v3_score": "60.0" if sent_z > 0.8 else "30.0",
            "prod_v3_emitted": "1" if sent_z > 0.8 else "0",
        }
        for col in analyze.FEATURE_COLUMNS:
            if col == "sentiment_z_score":
                row[col] = f"{sent_z:.6f}"
            elif col == "vix_price":
                row[col] = f"{vix:.6f}"
            elif col == "buzz_z":
                row[col] = f"{noise:.6f}"
            elif col in analyze.BINARY_FEATURES:
                row[col] = "1" if rng.random() < 0.3 else "0"
            elif col == "pe_relative" and i % 10 == 0:
                row[col] = ""
            else:
                row[col] = f"{float(rng.normal(0.0, 1.0)):.6f}"
        rows.append(row)
    return rows


def test_build_purged_folds_eliminates_label_overlap():
    analyze = _load_analyze()
    t0 = 1_700_000_000.0
    timestamps = np.array([t0 + i * 3600.0 for i in range(24 * 60)], dtype=np.float64)
    # 12-hour resolution horizon so the final 12 hours before each test fold must be purged
    resolved = timestamps + 12.0 * 3600.0

    folds = analyze.build_purged_folds(
        timestamps, resolved, train_days=30, test_days=14, embargo_hours=6
    )
    assert len(folds) >= 1
    for tr_idx, te_idx in folds:
        test_start = float(np.min(timestamps[te_idx]))
        assert np.all(timestamps[tr_idx] < test_start)
        assert np.all(resolved[tr_idx] < test_start)


def test_direction_and_volatility_models_recover_synthetic_drivers():
    analyze = _load_analyze()
    dataset = analyze.parse_features_dataset(_make_synthetic_feature_rows(360))

    d_res = analyze.run_direction_analysis(
        dataset, train_days=30, test_days=14, embargo_hours=6, n_repeats=5, seed=7
    )
    assert d_res["status"] == "ok"
    assert d_res["logistic_oos"]["auc"] is not None
    assert d_res["logistic_oos"]["auc"] > 0.72
    top_dir_feature = d_res["permutation_importance"][0]["feature"]
    assert top_dir_feature == "sentiment_z_score"
    assert d_res["permutation_importance"][0]["delta_brier"] > 0.01

    v_res = analyze.run_volatility_analysis(
        dataset, train_days=30, test_days=14, embargo_hours=6, n_repeats=5, seed=7
    )
    abs_rng = v_res["realized_range_pct_log1p"]
    assert abs_rng["status"] == "ok"
    assert abs_rng["ridge_oos"]["r2"] > 0.80
    assert abs_rng["permutation_importance"][0]["feature"] == "vix_price"
    assert abs_rng["permutation_importance"][0]["delta_r2"] > 0.10


def test_nlp_calibration_improves_overconfident_probabilities():
    analyze = _load_analyze()
    rng = np.random.default_rng(99)
    start = datetime(2026, 11, 1, 0, 0, tzinfo=timezone.utc)
    rows: list[dict[str, str]] = []
    for i in range(400):
        ts = start + timedelta(minutes=i * 30)
        true_logit = float(rng.normal(0.0, 1.0))
        p_true = 1.0 / (1.0 + math.exp(-true_logit))
        is_pos = float(rng.random()) < p_true
        # Overconfident model logits (5x too sharp)
        overconf_logit = true_logit * 5.0
        p_over = 1.0 / (1.0 + math.exp(-max(-15.0, min(15.0, overconf_logit))))
        p_pos = 0.85 * p_over
        p_neg = 0.85 * (1.0 - p_over)
        p_neu = 0.15
        rows.append(
            {
                "timestamp": ts.isoformat(),
                "symbol": "INTC",
                "platform": "stocktwits",
                "source_tier": "",
                "source_publisher": "",
                "sentiment": "positive" if p_pos >= p_neg else "negative",
                "p_positive": f"{p_pos:.6f}",
                "p_neutral": f"{p_neu:.6f}",
                "p_negative": f"{p_neg:.6f}",
                "raw_signal": f"{p_pos - p_neg:.6f}",
                "native_sentiment": "positive" if is_pos else "negative",
                "forward_6h_return_pct": f"{(1.5 if is_pos else -1.5):.4f}",
                "forward_barrier_quality": "good" if is_pos else "bad",
            }
        )

    res = analyze.run_nlp_calibration(rows)
    assert res["status"] == "ok"
    st = res["native_labels"]["stocktwits"]
    assert st["status"] == "ok"
    assert st["temperature"] > 2.0
    assert st["temperature_scaled"]["log_loss"] < st["raw"]["log_loss"]
    assert st["platt_scaled"]["ece"] < st["raw"]["ece"]
    assert len(res["return_alignment"]) == 1


def test_cli_end_to_end_and_notebook_structure(tmp_path: Path):
    rows = _make_synthetic_feature_rows(260)
    feat_csv = tmp_path / "features.csv"
    with feat_csv.open("w", encoding="utf-8", newline="") as handle:
        writer = csv.DictWriter(handle, fieldnames=list(rows[0].keys()))
        writer.writeheader()
        writer.writerows(rows)

    md_out = tmp_path / "report.md"
    json_out = tmp_path / "report.json"
    proc = subprocess.run(
        [
            sys.executable,
            str(ANALYZE_PATH),
            "--features",
            str(feat_csv),
            "--train-days",
            "20",
            "--test-days",
            "10",
            "--repeats",
            "3",
            "--report-out",
            str(md_out),
            "--json-out",
            str(json_out),
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    assert "Offline ML Feature Attribution" in proc.stdout
    assert md_out.exists() and len(md_out.read_text(encoding="utf-8")) > 200
    payload = json.loads(json_out.read_text(encoding="utf-8"))
    assert payload["direction"]["status"] == "ok"
    assert payload["volatility"]["realized_range_pct_log1p"]["status"] == "ok"

    nb = json.loads(NOTEBOOK_PATH.read_text(encoding="utf-8"))
    assert nb["nbformat"] == 4
    assert any(cell["cell_type"] == "code" for cell in nb["cells"])
