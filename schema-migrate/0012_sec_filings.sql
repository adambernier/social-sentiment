-- Per-symbol SEC EDGAR filings (Form 4 insider trades, Form 8-K/6-K material events,
-- and 424B5/S-3 offering/dilution filings) keyed by exact `accepted_at` publication
-- timestamp for zero-lookahead evaluation and live catalyst/risk guardrails.

CREATE TABLE IF NOT EXISTS sec_filings (
    symbol                  TEXT NOT NULL,
    accession_number        TEXT NOT NULL,
    cik                     TEXT NOT NULL,
    form_type               TEXT NOT NULL,
    filing_date             DATE NOT NULL,
    accepted_at             TIMESTAMPTZ NOT NULL,
    items                   TEXT[] NOT NULL DEFAULT '{}',
    primary_doc             TEXT,
    primary_doc_description TEXT,
    filing_url              TEXT NOT NULL,
    insider_name            TEXT,
    insider_title           TEXT,
    is_officer              BOOLEAN,
    is_director             BOOLEAN,
    is_ten_percent_owner    BOOLEAN,
    transaction_code        TEXT,
    is_10b5_1               BOOLEAN,
    shares                  DOUBLE PRECISION,
    price_per_share         DOUBLE PRECISION,
    dollar_value            DOUBLE PRECISION,
    source                  TEXT NOT NULL DEFAULT 'sec-edgar',
    updated_at              TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (symbol, accession_number),
    CONSTRAINT sec_filings_shares_ck CHECK (
        shares IS NULL OR (shares >= 0.0 AND shares <> 'Infinity'::double precision AND shares <> 'NaN'::double precision)
    ),
    CONSTRAINT sec_filings_price_ck CHECK (
        price_per_share IS NULL OR (price_per_share >= 0.0 AND price_per_share <> 'Infinity'::double precision AND price_per_share <> 'NaN'::double precision)
    ),
    CONSTRAINT sec_filings_dollar_ck CHECK (
        dollar_value IS NULL OR (dollar_value >= 0.0 AND dollar_value <> 'Infinity'::double precision AND dollar_value <> 'NaN'::double precision)
    )
);

CREATE INDEX IF NOT EXISTS sec_filings_symbol_accepted_idx
    ON sec_filings (symbol, accepted_at DESC);

CREATE INDEX IF NOT EXISTS sec_filings_form_accepted_idx
    ON sec_filings (form_type, accepted_at DESC);

COMMENT ON TABLE sec_filings IS
    'Primary-source SEC EDGAR filings (Form 4, 8-K, 6-K, 424B5, S-3) indexed by exact UTC acceptanceDateTime for zero-lookahead signal evaluation and catalyst/risk visibility.';
