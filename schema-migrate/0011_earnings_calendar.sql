-- Per-symbol earnings calendar dates (past + upcoming) ingested from Finnhub
-- `/calendar/earnings` to guard buy signals against pre-earnings binary gap/IV-crush regimes.

CREATE TABLE IF NOT EXISTS symbol_earnings_calendar (
    symbol           TEXT NOT NULL,
    report_date      DATE NOT NULL,
    report_hour      TEXT,
    quarter          SMALLINT,
    fiscal_year      SMALLINT,
    eps_estimate     DOUBLE PRECISION,
    eps_actual       DOUBLE PRECISION,
    revenue_estimate DOUBLE PRECISION,
    revenue_actual   DOUBLE PRECISION,
    source           TEXT NOT NULL DEFAULT 'finnhub',
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (symbol, report_date),
    CONSTRAINT symbol_earnings_calendar_hour_ck CHECK (
        report_hour IS NULL OR report_hour IN ('bmo', 'amc', 'dmh')
    ),
    CONSTRAINT symbol_earnings_calendar_quarter_ck CHECK (
        quarter IS NULL OR quarter BETWEEN 1 AND 4
    )
);

CREATE INDEX IF NOT EXISTS symbol_earnings_calendar_symbol_date_idx
    ON symbol_earnings_calendar (symbol, report_date ASC);

COMMENT ON TABLE symbol_earnings_calendar IS
    'Per-symbol earnings report dates (historical and upcoming) used for pre-earnings binary-event guardrails.';
