# Offline ML Feature Attribution, Volatility & Calibration (`ml-research`)

Read-only, zero-leakage workflow for inspecting which stored features actually predict:

1. **Direction (`good` vs `bad` 6h triple barrier)** across all regular-session open bars — compared strictly out-of-sample against `prod_v3 >= 50` using purged, embargoed walk-forward CV.
2. **Volatility (`log1p(range%)` and volatility surprise vs trailing vol)** — typically higher signal-to-noise than raw direction.
3. **NLP Probability Calibration** — chronological 70/30 Temperature & Platt scaling on Stocktwits native self-labels and `(platform, source_tier)` alignment against forward 6h returns.

You can run this anytime—**after market close or on weekends is ideal** because it reads only historical PostgreSQL facts and never touches the live pipeline.

## Step 1: Export CSVs off-hours with `signal-eval`

```bash
mkdir -p ml-research/data ml-research/reports
docker compose --profile eval build signal-eval
docker compose --profile eval run --rm \
  -v "$PWD/ml-research/data:/data" \
  signal-eval --days 180 \
  --export-features /data/features.csv \
  --export-calibration /data/calibration.csv
```

*(Both `ml-research/data/` and `ml-research/reports/` are gitignored.)*

## Step 2: Run offline analysis (pure Python 3 + NumPy)

```bash
python3 ml-research/analyze.py \
  --features ml-research/data/features.csv \
  --calibration ml-research/data/calibration.csv \
  --report-out ml-research/reports/latest.md \
  --json-out ml-research/reports/latest.json
```

Optional flags: `--train-days 42 --test-days 14 --embargo-hours 6 --repeats 20 --meta-threshold 35 --cooldown-bars 4 --export-vol-weights ml-research/reports/vol_model.json`.

To deploy calibrated 6h volatility weights into `api-service`, mount the exported JSON and set `VOLATILITY_MODEL_PATH` in `.env` (otherwise `api-service` uses built-in default weights).

### Running in Docker with optional EBM (`interpret`)

On hosts without Python ML packages installed:

```bash
docker run --rm -v "$PWD:/work" -w /work python:3.11-slim bash -lc \
  'pip install -q numpy interpret && python3 ml-research/analyze.py \
    --features ml-research/data/features.csv \
    --calibration ml-research/data/calibration.csv \
    --meta-threshold 35 \
    --report-out ml-research/reports/latest.md \
    --json-out ml-research/reports/latest.json'
```

## Optional: Interactive Notebook & EBM (Explainable Boosting Machines)

`analyze.py` works out of the box with only `numpy`. If you want nonlinear GAM/EBM curves and plots in an isolated research venv (kept separate from the service lockfiles):

```bash
python3 -m venv ml-research/.venv
ml-research/.venv/bin/pip install numpy interpret matplotlib jupyter
ml-research/.venv/bin/jupyter notebook ml-research/feature_attribution.ipynb
```

When `interpret` is installed, `analyze.py` automatically runs `ExplainableBoostingClassifier` and `ExplainableBoostingRegressor` on the exact same purged folds and appends their OOS metrics to the report.
