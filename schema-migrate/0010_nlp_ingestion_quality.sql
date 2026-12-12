-- NLP & ingestion quality metadata:
-- - Privacy-safe hashed author IDs for per-author hourly spam caps
-- - Publisher wire & tiering for calibrated news weights
-- - Canonical URL hash & 64-bit content SimHash for cross-platform syndication dedup
-- - Native platform self-labels (e.g. Stocktwits Bullish/Bearish) for calibration telemetry
-- - Additive weight_sq_sum on hourly_sentiment_facts for exact cold-tier Kish N_eff

ALTER TABLE posts
    ADD COLUMN IF NOT EXISTS author_hash TEXT,
    ADD COLUMN IF NOT EXISTS source_publisher TEXT,
    ADD COLUMN IF NOT EXISTS source_tier SMALLINT,
    ADD COLUMN IF NOT EXISTS canonical_url_hash TEXT,
    ADD COLUMN IF NOT EXISTS content_simhash BIGINT,
    ADD COLUMN IF NOT EXISTS native_sentiment TEXT;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'posts_native_sentiment_ck'
          AND conrelid = 'posts'::regclass
    ) THEN
        ALTER TABLE posts
            ADD CONSTRAINT posts_native_sentiment_ck CHECK (
                native_sentiment IS NULL
                OR native_sentiment IN ('positive', 'negative')
            );
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'posts_source_tier_ck'
          AND conrelid = 'posts'::regclass
    ) THEN
        ALTER TABLE posts
            ADD CONSTRAINT posts_source_tier_ck CHECK (
                source_tier IS NULL
                OR source_tier BETWEEN 1 AND 3
            );
    END IF;
END $$;

CREATE INDEX IF NOT EXISTS posts_symbol_simhash_ts_idx
    ON posts (symbol, content_simhash, timestamp DESC)
    WHERE content_simhash IS NOT NULL;

CREATE INDEX IF NOT EXISTS posts_symbol_url_hash_ts_idx
    ON posts (symbol, canonical_url_hash, timestamp DESC)
    WHERE canonical_url_hash IS NOT NULL;

CREATE INDEX IF NOT EXISTS posts_symbol_author_ts_idx
    ON posts (symbol, author_hash, timestamp DESC)
    WHERE author_hash IS NOT NULL;

ALTER TABLE hourly_sentiment_facts
    ADD COLUMN IF NOT EXISTS weight_sq_sum DOUBLE PRECISION NOT NULL DEFAULT 0;

ALTER TABLE hourly_sentiment_fact_snapshots
    ADD COLUMN IF NOT EXISTS weight_sq_sum DOUBLE PRECISION NOT NULL DEFAULT 0;

ALTER TABLE hourly_sentiment_facts
    ADD CONSTRAINT hourly_sentiment_facts_weight_sq_nonneg_ck CHECK (
        weight_sq_sum >= 0
        AND weight_sq_sum <> 'NaN'::double precision
        AND weight_sq_sum < 'Infinity'::double precision
    );

ALTER TABLE hourly_sentiment_fact_snapshots
    ADD CONSTRAINT hourly_sentiment_snapshots_weight_sq_nonneg_ck CHECK (
        weight_sq_sum >= 0
        AND weight_sq_sum <> 'NaN'::double precision
        AND weight_sq_sum < 'Infinity'::double precision
    );

COMMENT ON COLUMN posts.author_hash IS
    'Truncated SHA-256 hash of platform-scoped author identifier for per-author hourly caps.';
COMMENT ON COLUMN posts.source_tier IS
    'Declarative news publisher credibility tier: 1=primary wire, 2=financial press, 3=aggregator/PR.';
COMMENT ON COLUMN posts.content_simhash IS
    '64-bit word-shingle SimHash over cleaned post text for cross-platform near-duplicate suppression.';
COMMENT ON COLUMN posts.native_sentiment IS
    'Platform-native self-labeled sentiment (e.g. Stocktwits Bullish/Bearish) used for calibration telemetry.';
