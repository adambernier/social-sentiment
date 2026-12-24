-- Per-symbol options implied volatility snapshots polled from Yahoo Finance
-- options chains (/v7/finance/options/{symbol}) for comparing predicted 6h
-- realized range against options-implied 6h move and put/call volume ratios.

CREATE TABLE IF NOT EXISTS symbol_options_snapshots (
    symbol                  TEXT NOT NULL,
    observed_at             TIMESTAMPTZ NOT NULL,
    expiration_date         DATE NOT NULL,
    dte_days                INTEGER NOT NULL,
    underlying_price        DOUBLE PRECISION NOT NULL,
    atm_strike              DOUBLE PRECISION,
    atm_iv                  DOUBLE PRECISION,
    implied_6h_range_pct    DOUBLE PRECISION,
    call_volume             BIGINT,
    put_volume              BIGINT,
    call_open_interest      BIGINT,
    put_open_interest       BIGINT,
    put_call_volume_ratio   DOUBLE PRECISION,
    source                  TEXT NOT NULL DEFAULT 'yahoo-options',
    updated_at              TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (symbol, observed_at),
    CONSTRAINT symbol_options_dte_ck CHECK (dte_days >= 0),
    CONSTRAINT symbol_options_underlying_price_ck CHECK (
        underlying_price > 0.0
        AND underlying_price <> 'NaN'::double precision
        AND underlying_price < 'Infinity'::double precision
    ),
    CONSTRAINT symbol_options_atm_strike_ck CHECK (
        atm_strike IS NULL
        OR (
            atm_strike > 0.0
            AND atm_strike <> 'NaN'::double precision
            AND atm_strike < 'Infinity'::double precision
        )
    ),
    CONSTRAINT symbol_options_atm_iv_ck CHECK (
        atm_iv IS NULL
        OR (
            atm_iv > 0.0
            AND atm_iv <> 'NaN'::double precision
            AND atm_iv < 'Infinity'::double precision
        )
    ),
    CONSTRAINT symbol_options_implied_range_ck CHECK (
        implied_6h_range_pct IS NULL
        OR (
            implied_6h_range_pct > 0.0
            AND implied_6h_range_pct <> 'NaN'::double precision
            AND implied_6h_range_pct < 'Infinity'::double precision
        )
    ),
    CONSTRAINT symbol_options_pc_ratio_ck CHECK (
        put_call_volume_ratio IS NULL
        OR (
            put_call_volume_ratio >= 0.0
            AND put_call_volume_ratio <> 'NaN'::double precision
            AND put_call_volume_ratio < 'Infinity'::double precision
        )
    )
);

CREATE INDEX IF NOT EXISTS symbol_options_snapshots_symbol_obs_idx
    ON symbol_options_snapshots (symbol, observed_at DESC);

COMMENT ON TABLE symbol_options_snapshots IS
    'Point-in-time options chain snapshots (ATM implied volatility, Brownian-scaled implied 6h range %, put/call volume & open interest) for IV-vs-predicted volatility strategy selection.';
