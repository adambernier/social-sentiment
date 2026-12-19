-- Immutable forward signal emission ledger and automatic 6h triple-barrier settlement.
-- Records closed-hour live `v3` buy signals with frozen feature telemetry, conformal tier,
-- alert delivery state, and realized ex-post outcomes for zero-drift paper-trade auditing.

CREATE TABLE IF NOT EXISTS signal_ledger (
    id                          BIGSERIAL PRIMARY KEY,
    symbol                      TEXT NOT NULL,
    bucket_hour                 TIMESTAMPTZ NOT NULL,
    model_version               TEXT NOT NULL DEFAULT 'v3',
    emitted_at                  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    -- Frozen market state at closed-hour emission
    entry_price                 DOUBLE PRECISION NOT NULL,
    support_price               DOUBLE PRECISION,
    resistance_price            DOUBLE PRECISION,
    hourly_atr                  DOUBLE PRECISION,
    hourly_volatility           DOUBLE PRECISION,
    future_symbol               TEXT,
    future_entry_price          DOUBLE PRECISION,
    -- Frozen model decision & conformal calibration state
    score                       DOUBLE PRECISION NOT NULL,
    classification              TEXT NOT NULL,
    strategy                    TEXT NOT NULL,
    checklist                   JSONB NOT NULL DEFAULT '[]'::jsonb,
    conformal_tier              TEXT NOT NULL,
    conformal_threshold_pct     DOUBLE PRECISION,
    calibrated_hit_prob         DOUBLE PRECISION,
    -- Frozen factor snapshot for drift analysis
    sentiment_index             DOUBLE PRECISION,
    sentiment_sma               DOUBLE PRECISION,
    sentiment_z_score           DOUBLE PRECISION,
    news_sentiment              DOUBLE PRECISION,
    social_sentiment            DOUBLE PRECISION,
    rvol                        DOUBLE PRECISION,
    vix_price                   DOUBLE PRECISION,
    trailing_lead_r             DOUBLE PRECISION,
    days_to_earnings            INTEGER,
    -- Alert delivery state (nullable until HTTP 2xx)
    alert_sent_at               TIMESTAMPTZ,
    alert_channel               TEXT,
    -- Settlement outcome (updated once when triple barrier resolves or expires)
    status                      TEXT NOT NULL DEFAULT 'pending',
    resolved_at                 TIMESTAMPTZ,
    exit_price                  DOUBLE PRECISION,
    realized_return_pct         DOUBLE PRECISION,
    barrier_pct                 DOUBLE PRECISION,
    horizon_bars                INTEGER NOT NULL DEFAULT 6,
    bars_observed               INTEGER NOT NULL DEFAULT 0,
    excess_return_vs_future_pct DOUBLE PRECISION,
    CONSTRAINT signal_ledger_unique_emission UNIQUE (symbol, bucket_hour, model_version),
    CONSTRAINT signal_ledger_entry_price_ck CHECK (
        entry_price > 0.0
        AND entry_price <> 'NaN'::double precision
        AND entry_price <> 'Infinity'::double precision
    ),
    CONSTRAINT signal_ledger_exit_price_ck CHECK (
        exit_price IS NULL OR (
            exit_price > 0.0
            AND exit_price <> 'NaN'::double precision
            AND exit_price <> 'Infinity'::double precision
        )
    ),
    CONSTRAINT signal_ledger_score_ck CHECK (
        score >= 0.0
        AND score <= 100.0
        AND score <> 'NaN'::double precision
    ),
    CONSTRAINT signal_ledger_tier_ck CHECK (
        conformal_tier IN ('high_conviction', 'standard_buy', 'abstain')
    ),
    CONSTRAINT signal_ledger_status_ck CHECK (
        status IN ('pending', 'good', 'bad', 'expired')
    ),
    CONSTRAINT signal_ledger_horizon_ck CHECK (
        horizon_bars > 0 AND bars_observed >= 0
    )
);

CREATE INDEX IF NOT EXISTS signal_ledger_pending_idx
    ON signal_ledger (status, bucket_hour ASC)
    WHERE status = 'pending';

CREATE INDEX IF NOT EXISTS signal_ledger_symbol_bucket_idx
    ON signal_ledger (symbol, bucket_hour DESC);

CREATE INDEX IF NOT EXISTS signal_ledger_emitted_idx
    ON signal_ledger (bucket_hour DESC);

COMMENT ON TABLE signal_ledger IS
    'Forward-only paper-trade ledger of closed-hour live v3 buy signals with frozen feature telemetry, alert delivery tracking, and automatic triple-barrier settlement.';
