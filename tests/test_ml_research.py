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
            if col == "et_hour":
                row[col] = str(9 + (i % 7))
            elif col == "sentiment_z_score":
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
    assert "meta_labeling" in payload
    assert "excess_return" in payload
    assert "loso" in payload
    assert "hypothesis_slices" in payload

    nb = json.loads(NOTEBOOK_PATH.read_text(encoding="utf-8"))
    assert nb["nbformat"] == 4
    assert any(cell["cell_type"] == "code" for cell in nb["cells"])


def test_apply_per_symbol_cooldown_and_paper_portfolio_mirror():
    analyze = _load_analyze()
    symbols = np.array(["NVDA", "NVDA", "NVDA", "AMD", "NVDA"], dtype=object)
    bar_idx = np.array([0, 2, 4, 0, 8], dtype=np.int64)
    selected = np.array([True, True, True, True, True], dtype=bool)
    emitted = analyze.apply_per_symbol_cooldown(symbols, bar_idx, selected, cooldown_bars=4)
    assert emitted.tolist() == [True, False, True, True, True]

    # 4 simultaneous trades at +2.0% + 1 skipped + 1 compounding trade at +4.0% (0 bps)
    entry_ts = np.array([100, 100, 100, 100, 100, 200], dtype=np.float64)
    exit_ts = np.array([200, 200, 200, 200, 200, 300], dtype=np.float64)
    ret_pct = np.array([2.0, 2.0, 2.0, 2.0, 10.0, 4.0], dtype=np.float64)
    pf = analyze.simulate_paper_portfolio_py(
        entry_ts, exit_ts, ret_pct, initial_equity=10_000.0, max_concurrent=4, cost_bps=0.0
    )
    assert pf["trades_taken"] == 5
    assert pf["trades_skipped_capacity"] == 1
    assert pf["peak_concurrent"] == 4
    assert abs(pf["final_equity"] - 10_302.0) < 0.01

    # Single trade with 10 bps cost: 4.10% gross -> 4.00% net on $2,500 slot -> $10,100
    pf_cost = analyze.simulate_paper_portfolio_py(
        np.array([1000.0]),
        np.array([2000.0]),
        np.array([4.10]),
        initial_equity=10_000.0,
        max_concurrent=4,
        cost_bps=10.0,
    )
    assert abs(pf_cost["final_equity"] - 10_100.0) < 0.01
    assert pf_cost["max_drawdown_pct"] == 0.0


def test_meta_labeling_improves_candidate_hit_rate_and_portfolio():
    analyze = _load_analyze()
    rng = np.random.default_rng(2026)
    start = datetime(2026, 7, 1, 15, 0, tzinfo=timezone.utc)
    rows: list[dict[str, str]] = []
    for i in range(240):
        ts = start + timedelta(hours=i * 8)
        resolved = ts + timedelta(hours=6)
        v3_score = float(rng.uniform(35.0, 75.0))
        vix = float(rng.normal(20.0, 5.0))
        sent_z = float(rng.normal(0.0, 1.0))
        # Strong synthetic winner separator among v3>=35 candidates
        p_good = 1.0 / (1.0 + math.exp(-(1.8 * sent_z + 0.25 * (vix - 20.0))))
        is_good = float(rng.random()) < p_good
        row: dict[str, str] = {
            "timestamp": ts.isoformat(),
            "symbol": "NVDA" if i % 2 == 0 else "AMD",
            "et_hour": "11",
            "price": "100.0",
            "forward_barrier_quality": "good" if is_good else "bad",
            "forward_realized_return_pct": f"{2.5 if is_good else -2.0:.4f}",
            "forward_excess_return_pct": f"{2.0 if is_good else -2.0:.4f}",
            "forward_barrier_pct": "2.0",
            "forward_resolved_at": resolved.isoformat(),
            "forward_realized_range_pct": "4.0",
            "forward_range_vol_ratio": "1.0",
            "prod_v2_score": "50.0",
            "prod_v3_score": f"{v3_score:.2f}",
            "prod_v3_emitted": "1" if v3_score >= 50.0 else "0",
        }
        for col in analyze.FEATURE_COLUMNS:
            if col == "et_hour":
                row[col] = str(9 + (i % 7))
            elif col == "sentiment_z_score":
                row[col] = f"{sent_z:.6f}"
            elif col == "vix_price":
                row[col] = f"{vix:.6f}"
            elif col in analyze.BINARY_FEATURES:
                row[col] = "1" if rng.random() < 0.3 else "0"
            else:
                row[col] = f"{float(rng.normal(0.0, 1.0)):.6f}"
        rows.append(row)

    dataset = analyze.parse_features_dataset(rows)
    res = analyze.run_meta_labeling_analysis(
        dataset,
        candidate_threshold=35.0,
        cooldown_bars=1,
        train_days=28,
        test_days=14,
        embargo_hours=6,
        n_repeats=5,
        seed=11,
    )
    assert res["status"] == "ok"
    assert res["logistic_oos"]["auc"] is not None
    assert res["logistic_oos"]["auc"] > 0.72
    by_slice = {c["slice"]: c for c in res["comparisons"]}
    cand = by_slice["candidates_v3>=35"]
    meta_55 = by_slice["meta_logistic_p>=0.55"]
    assert meta_55["count"] > 0
    assert meta_55["hit_rate"] > cand["hit_rate"]
    assert meta_55["portfolio"]["total_return_pct"] > cand["portfolio"]["total_return_pct"]
    assert res["permutation_importance"][0]["feature"] in ("sentiment_z_score", "vix_price")


def test_compact_vol_weights_export_schema(tmp_path: Path):
    rows = _make_synthetic_feature_rows(260)
    rng = np.random.default_rng(77)
    for r in rows:
        hv = float(np.clip(math.exp(-4.7 + rng.normal(0.0, 0.5)), 0.001, 0.050))
        r["hourly_volatility"] = f"{hv:.6f}"
        range_pct = max(
            0.2,
            math.exp(1.6 + 0.50 * (math.log(hv) + 4.7) + float(rng.normal(0.0, 0.08))) - 1.0,
        )
        r["forward_realized_range_pct"] = f"{range_pct:.4f}"
    feat_csv = tmp_path / "features.csv"
    with feat_csv.open("w", encoding="utf-8", newline="") as handle:
        writer = csv.DictWriter(handle, fieldnames=list(rows[0].keys()))
        writer.writeheader()
        writer.writerows(rows)

    weights_out = tmp_path / "vol_model.json"
    subprocess.run(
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
            "2",
            "--export-vol-weights",
            str(weights_out),
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    payload = json.loads(weights_out.read_text(encoding="utf-8"))
    assert payload["version"] == 3
    assert payload["feature_names"][0] == "log_hourly_volatility"
    assert payload["feature_names"][8:] == ["et_hour_sq_offset", "log_vol_6h", "log_vol_5d"]
    assert len(payload["feature_names"]) == 11
    assert len(payload["means"]) == 11
    assert len(payload["stds"]) == 11
    assert len(payload["coefs"]) == 11
    assert all(s > 0.0 for s in payload["stds"])
    assert math.isfinite(payload["intercept"])
    assert payload["conformal_alpha"] == 0.2
    assert payload["conformal_q_log1p"] > 0.0
    assert payload["oos_r2"] is not None and payload["oos_r2"] > 0.5


def test_excess_return_analysis_recovers_alpha_driver():
    analyze = _load_analyze()
    rng = np.random.default_rng(314)
    start = datetime(2026, 7, 1, 15, 0, tzinfo=timezone.utc)
    rows: list[dict[str, str]] = []
    for i in range(320):
        ts = start + timedelta(hours=i * 4)
        resolved = ts + timedelta(hours=6)
        sent_z = float(rng.normal(0.0, 1.0))
        ex_ret = 1.6 * sent_z + float(rng.normal(0.0, 0.5))
        row: dict[str, str] = {
            "timestamp": ts.isoformat(),
            "symbol": "NVDA" if i % 2 == 0 else "AMD",
            "et_hour": str(9 + (i % 7)),
            "price": "120.0",
            "forward_barrier_quality": "good" if ex_ret > 0 else "bad",
            "forward_realized_return_pct": f"{ex_ret + 0.2:.4f}",
            "forward_excess_return_pct": f"{ex_ret:.4f}",
            "forward_barrier_pct": "2.0",
            "forward_resolved_at": resolved.isoformat(),
            "forward_realized_range_pct": "3.5",
            "forward_range_vol_ratio": "1.0",
            "prod_v2_score": "40.0",
            "prod_v3_score": "55.0" if sent_z > 0.9 else "30.0",
            "prod_v3_emitted": "1" if sent_z > 0.9 else "0",
        }
        for col in analyze.FEATURE_COLUMNS:
            if col == "et_hour":
                row[col] = str(9 + (i % 7))
            elif col == "sentiment_z_score":
                row[col] = f"{sent_z:.6f}"
            elif col in analyze.BINARY_FEATURES:
                row[col] = "1" if rng.random() < 0.3 else "0"
            else:
                row[col] = f"{float(rng.normal(0.0, 1.0)):.6f}"
        rows.append(row)

    dataset = analyze.parse_features_dataset(rows)
    res = analyze.run_excess_return_analysis(
        dataset, train_days=24, test_days=12, embargo_hours=6, n_repeats=5, seed=9
    )
    assert res["status"] == "ok"
    assert res["logistic_oos"]["auc"] is not None and res["logistic_oos"]["auc"] > 0.72
    assert res["ridge_oos"]["r2"] is not None and res["ridge_oos"]["r2"] > 0.20
    assert res["permutation_importance"][0]["feature"] == "sentiment_z_score"


def test_loso_validation_separates_shared_driver_from_ticker_proxy():
    analyze = _load_analyze()
    rng = np.random.default_rng(42)
    start = datetime(2026, 7, 1, 15, 0, tzinfo=timezone.utc)
    symbols = ["NVDA", "AMD", "AVGO", "MU"]
    rows: list[dict[str, str]] = []
    for i in range(280):
        sym = symbols[i % len(symbols)]
        ts = start + timedelta(hours=i * 3)
        resolved = ts + timedelta(hours=6)
        sent_z = float(rng.normal(0.0, 1.0))
        vix = float(np.clip(20.0 + rng.normal(0.0, 4.0), 11.0, 40.0))
        p_good = 1.0 / (1.0 + math.exp(-2.2 * sent_z))
        is_good = float(rng.random()) < p_good
        range_pct = max(0.2, math.exp(0.10 * (vix - 12.0) + float(rng.normal(0.0, 0.12))) - 0.5)
        row: dict[str, str] = {
            "timestamp": ts.isoformat(),
            "symbol": sym,
            "et_hour": str(9 + (i % 7)),
            "price": "100.0",
            "forward_barrier_quality": "good" if is_good else "bad",
            "forward_realized_return_pct": f"{2.0 if is_good else -2.0:.4f}",
            "forward_excess_return_pct": f"{1.5 if is_good else -1.5:.4f}",
            "forward_barrier_pct": "2.0",
            "forward_resolved_at": resolved.isoformat(),
            "forward_realized_range_pct": f"{range_pct:.4f}",
            "forward_range_vol_ratio": "1.0",
            "prod_v2_score": "35.0",
            "prod_v3_score": "35.0",
            "prod_v3_emitted": "0",
        }
        for col in analyze.FEATURE_COLUMNS:
            if col == "et_hour":
                row[col] = str(9 + (i % 7))
            elif col == "sentiment_z_score":
                row[col] = f"{sent_z:.6f}"
            elif col == "vix_price":
                row[col] = f"{vix:.6f}"
            elif col == "sec_scheduled_sell_14d":
                # Pure ticker proxy: always 1 for NVDA, 0 otherwise
                row[col] = "1" if sym == "NVDA" else "0"
            elif col in analyze.BINARY_FEATURES:
                row[col] = "1" if rng.random() < 0.3 else "0"
            else:
                row[col] = f"{float(rng.normal(0.0, 1.0)):.6f}"
        rows.append(row)

    dataset = analyze.parse_features_dataset(rows)
    res = analyze.run_loso_validation(dataset, n_repeats=5, seed=7)
    assert res["status"] == "ok"
    assert len(res["per_symbol"]) == 4
    assert res["direction"]["status"] == "ok"
    assert res["direction"]["loso_oos"]["auc"] is not None
    assert res["direction"]["loso_oos"]["auc"] > 0.70
    assert res["direction"]["permutation_importance"][0]["feature"] == "sentiment_z_score"
    assert res["volatility"]["status"] == "ok"
    assert res["volatility"]["loso_oos"]["r2"] > 0.70


def test_hypothesis_slices_and_widened_lambda_grids():
    analyze = _load_analyze()
    assert analyze.LAMBDA_GRID[-1] >= 500.0
    assert analyze.META_LAMBDA_GRID[-1] >= 1000.0
    assert "et_hour" in analyze.FEATURE_COLUMNS

    start = datetime(2026, 7, 1, 15, 0, tzinfo=timezone.utc)
    rows: list[dict[str, str]] = []
    specs = [
        (0.05, 0.30, "good", 2.0, 1.5, 55.0, "1"),
        (0.10, 0.05, "good", 1.5, 1.0, 52.0, "1"),
        (0.25, 0.40, "bad", -2.0, -1.5, 58.0, "1"),
        (0.30, -0.05, "bad", -1.0, -0.8, 40.0, "0"),
    ]
    for i, (sma, fut3h, q, ret, ex, v3, emit) in enumerate(specs):
        ts = start + timedelta(hours=i * 8)
        row: dict[str, str] = {
            "timestamp": ts.isoformat(),
            "symbol": "NVDA",
            "et_hour": "11",
            "price": "100.0",
            "forward_barrier_quality": q,
            "forward_realized_return_pct": f"{ret:.4f}",
            "forward_excess_return_pct": f"{ex:.4f}",
            "forward_barrier_pct": "2.0",
            "forward_resolved_at": (ts + timedelta(hours=6)).isoformat(),
            "forward_realized_range_pct": "3.0",
            "forward_range_vol_ratio": "1.0",
            "prod_v2_score": f"{v3:.2f}",
            "prod_v3_score": f"{v3:.2f}",
            "prod_v3_emitted": emit,
        }
        for col in analyze.FEATURE_COLUMNS:
            if col == "et_hour":
                row[col] = "11"
            elif col == "sentiment_sma":
                row[col] = f"{sma:.4f}"
            elif col == "future_ret_3h_pct":
                row[col] = f"{fut3h:.4f}"
            else:
                row[col] = "0.0"
        rows.append(row)

    dataset = analyze.parse_features_dataset(rows)
    res = analyze.run_hypothesis_slices(dataset, cooldown_bars=1)
    assert res["status"] == "ok"
    em_slices = {s["slice"]: s for s in res["pools"]["v3>=50 (emitted)"]}
    assert em_slices["ALL"]["count"] == 3
    assert em_slices["sma <= 0.15"]["count"] == 2
    assert em_slices["sma <= 0.15"]["hit_rate"] == 1.0
    assert em_slices["sma > 0.15"]["count"] == 1
    assert em_slices["sma > 0.15"]["hit_rate"] == 0.0
    assert "final_equity" in em_slices["sma <= 0.15"]["portfolio"]
    assert "primary_disclosure_sentiment" in analyze.FEATURE_COLUMNS
    assert "syndicated_news_sentiment" in analyze.FEATURE_COLUMNS
    assert "has_primary_disclosure" in analyze.FEATURE_COLUMNS
    assert "stocktwits_native_sentiment" in analyze.FEATURE_COLUMNS
    assert "has_news & news > 0" in em_slices
    assert "social_only (!has_news)" in em_slices
    assert "sma <= 0.15 & has_news & news > 0" in em_slices


def test_nlp_calibration_export_schema(tmp_path: Path):
    rows = _make_synthetic_feature_rows(220)
    feat_csv = tmp_path / "features.csv"
    with feat_csv.open("w", encoding="utf-8", newline="") as handle:
        writer = csv.DictWriter(handle, fieldnames=list(rows[0].keys()))
        writer.writeheader()
        writer.writerows(rows)

    rng = np.random.default_rng(1234)
    start = datetime(2026, 11, 1, 0, 0, tzinfo=timezone.utc)
    cal_rows: list[dict[str, str]] = []
    for i in range(300):
        ts = start + timedelta(minutes=i * 30)
        true_logit = float(rng.normal(0.0, 1.0))
        is_pos = float(rng.random()) < 1.0 / (1.0 + math.exp(-true_logit))
        overconf = max(-12.0, min(12.0, true_logit * 4.5))
        p_over = 1.0 / (1.0 + math.exp(-overconf))
        p_pos = 0.90 * p_over
        p_neg = 0.90 * (1.0 - p_over)
        cal_rows.append(
            {
                "timestamp": ts.isoformat(),
                "symbol": "NVDA",
                "platform": "stocktwits",
                "source_tier": "",
                "source_publisher": "",
                "sentiment": "positive" if p_pos >= p_neg else "negative",
                "p_positive": f"{p_pos:.6f}",
                "p_neutral": "0.100000",
                "p_negative": f"{p_neg:.6f}",
                "raw_signal": f"{p_pos - p_neg:.6f}",
                "native_sentiment": "positive" if is_pos else "negative",
                "forward_6h_return_pct": f"{(1.5 if is_pos else -1.5):.4f}",
                "forward_barrier_quality": "good" if is_pos else "bad",
            }
        )
    cal_csv = tmp_path / "calibration.csv"
    with cal_csv.open("w", encoding="utf-8", newline="") as handle:
        writer = csv.DictWriter(handle, fieldnames=list(cal_rows[0].keys()))
        writer.writeheader()
        writer.writerows(cal_rows)

    out_json = tmp_path / "nlp_calibration.json"
    subprocess.run(
        [
            sys.executable,
            str(ANALYZE_PATH),
            "--features",
            str(feat_csv),
            "--calibration",
            str(cal_csv),
            "--train-days",
            "20",
            "--test-days",
            "10",
            "--repeats",
            "1",
            "--export-nlp-calibration",
            str(out_json),
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    payload = json.loads(out_json.read_text(encoding="utf-8"))
    assert payload["version"] == 1
    st = payload["platforms"]["stocktwits"]
    assert st["method"] in ("platt", "temperature")
    assert st["platt_a"] > 0.0
    assert math.isfinite(st["platt_b"])
    assert st["temperature"] > 0.0
    assert st["calibrated_ece"] < st["raw_ece"]


def test_compact_meta_model_export_schema(tmp_path: Path):
    rng = np.random.default_rng(777)
    start = datetime(2026, 7, 1, 15, 0, tzinfo=timezone.utc)
    rows: list[dict[str, str]] = []
    for i in range(220):
        ts = start + timedelta(hours=i * 8)
        v3 = float(rng.uniform(35.0, 75.0))
        vix = float(rng.normal(20.0, 4.0))
        is_good = float(rng.random()) < (1.0 / (1.0 + math.exp(-(0.35 * (vix - 20.0) + 0.05 * (v3 - 50.0)))))
        row: dict[str, str] = {
            "timestamp": ts.isoformat(),
            "symbol": "NVDA" if i % 2 == 0 else "AMD",
            "et_hour": str(9 + (i % 7)),
            "price": "100.0",
            "forward_barrier_quality": "good" if is_good else "bad",
            "forward_realized_return_pct": f"{2.0 if is_good else -2.0:.4f}",
            "forward_excess_return_pct": f"{1.5 if is_good else -1.5:.4f}",
            "forward_barrier_pct": "2.0",
            "forward_resolved_at": (ts + timedelta(hours=6)).isoformat(),
            "forward_realized_range_pct": "3.0",
            "forward_range_vol_ratio": "1.0",
            "prod_v2_score": f"{v3:.2f}",
            "prod_v3_score": f"{v3:.2f}",
            "prod_v3_emitted": "1" if v3 >= 50.0 else "0",
        }
        analyze = _load_analyze()
        for col in analyze.FEATURE_COLUMNS:
            if col == "et_hour":
                row[col] = str(9 + (i % 7))
            elif col == "vix_price":
                row[col] = f"{vix:.4f}"
            elif col in analyze.BINARY_FEATURES:
                row[col] = "0"
            else:
                row[col] = f"{float(rng.normal(0.0, 1.0)):.4f}"
        rows.append(row)

    feat_csv = tmp_path / "features.csv"
    with feat_csv.open("w", encoding="utf-8", newline="") as handle:
        writer = csv.DictWriter(handle, fieldnames=list(rows[0].keys()))
        writer.writeheader()
        writer.writerows(rows)

    out_json = tmp_path / "meta_model.json"
    subprocess.run(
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
            "1",
            "--meta-threshold",
            "35",
            "--export-meta-model",
            str(out_json),
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    payload = json.loads(out_json.read_text(encoding="utf-8"))
    assert payload["version"] == 1
    assert len(payload["feature_names"]) == 12
    assert len(payload["means"]) == 12
    assert len(payload["stds"]) == 12
    assert len(payload["coefs"]) == 12
    assert all(s > 0.0 for s in payload["stds"])
    assert math.isfinite(payload["intercept"])
    assert payload["oos_auc"] is not None and payload["oos_auc"] > 0.55


def test_parse_features_dataset_range_end_s_prefers_explicit_and_falls_back_safely():
    analyze = _load_analyze()
    t0 = datetime(2026, 7, 1, 15, 0, tzinfo=timezone.utc)
    explicit_end = t0 + timedelta(hours=20)
    rows = [
        {
            "timestamp": t0.isoformat(),
            "symbol": "NVDA",
            "forward_resolved_at": (t0 + timedelta(hours=1)).isoformat(),
            "forward_range_end_at": explicit_end.isoformat(),
        },
        {
            "timestamp": (t0 + timedelta(hours=2)).isoformat(),
            "symbol": "NVDA",
            "forward_resolved_at": (t0 + timedelta(hours=3)).isoformat(),
        },
    ]
    ds = analyze.parse_features_dataset(rows)
    assert math.isclose(ds["range_end_s"][0], explicit_end.timestamp(), abs_tol=1e-6)
    # Legacy row lacking forward_range_end_at must purge at least 24h past timestamp.
    assert ds["range_end_s"][1] >= ds["timestamps_s"][1] + 24.0 * 3600.0


def test_stocktwits_native_sentiment_not_in_missing_indicator_features():
    analyze = _load_analyze()
    assert "stocktwits_native_sentiment" not in analyze.MISSING_INDICATOR_FEATURES


def test_paper_portfolio_tie_breaking_is_causal():
    analyze = _load_analyze()
    entry = np.array([100.0, 100.0])
    exit_a = np.array([500.0, 150.0])
    exit_b = np.array([150.0, 500.0])
    ret = np.array([-10.0, 20.0])

    s1 = analyze.simulate_paper_portfolio_py(
        entry, exit_a, ret, initial_equity=10_000.0, max_concurrent=1, cost_bps=0.0
    )
    s2 = analyze.simulate_paper_portfolio_py(
        entry, exit_b, ret, initial_equity=10_000.0, max_concurrent=1, cost_bps=0.0
    )
    assert s1["trades_taken"] == 1
    assert s2["trades_taken"] == 1
    assert math.isclose(s1["final_equity"], 9_000.0, abs_tol=1e-6)
    assert math.isclose(s2["final_equity"], 9_000.0, abs_tol=1e-6)

