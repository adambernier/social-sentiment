use anyhow::Result;
use chrono::{DateTime, Utc};
use social_sentiment_core::schemas::ScoredPost;
use sqlx::{postgres::PgPoolOptions, PgPool, Row};
use std::collections::HashSet;
use uuid::Uuid;

pub const POST_RETENTION_ADVISORY_LOCK_KEY: i64 = 4815162343;
pub const QUOTE_RETENTION_ADVISORY_LOCK_KEY: i64 = 4815162344;

pub const INSERT_POSTS_BULK_SQL: &str = r#"
    INSERT INTO posts (
        id, symbol, platform, text, timestamp, sentiment, scores,
        topic_id, topic_label, engagement, ingested_at, cleaned_at,
        topic_scored_at, sentiment_scored_at, engagement_observed_at,
        source_schema_version, pipeline_git_commit, topic_model_version,
        topic_model_hash, sentiment_model_version, sentiment_model_hash,
        author_hash, source_publisher, source_tier, canonical_url_hash,
        content_simhash, native_sentiment
    )
    SELECT *
    FROM UNNEST(
        $1::TEXT[], $2::TEXT[], $3::TEXT[], $4::TEXT[], $5::TIMESTAMPTZ[],
        $6::TEXT[], $7::JSONB[], $8::INTEGER[], $9::TEXT[], $10::INTEGER[],
        $11::TIMESTAMPTZ[], $12::TIMESTAMPTZ[], $13::TIMESTAMPTZ[],
        $14::TIMESTAMPTZ[], $15::TIMESTAMPTZ[], $16::INTEGER[], $17::TEXT[],
        $18::TEXT[], $19::TEXT[], $20::TEXT[], $21::TEXT[],
        $22::TEXT[], $23::TEXT[], $24::SMALLINT[], $25::TEXT[],
        $26::BIGINT[], $27::TEXT[]
    )
    ON CONFLICT (platform, id, symbol) DO NOTHING
"#;

pub const UPSERT_PIPELINE_QUALITY_SQL: &str = r#"
    INSERT INTO hourly_pipeline_quality_facts (
        bucket_hour, pipeline_stage, platform, reason, pipeline_version,
        count, first_observed_at, last_observed_at
    )
    VALUES (
        date_trunc('hour', NOW()), 'storage', $1,
        'duplicate_or_conflict', 'storage-insert-v1', $2, NOW(), NOW()
    )
    ON CONFLICT (
        bucket_hour, pipeline_stage, platform, reason, pipeline_version
    ) DO UPDATE SET
        count = hourly_pipeline_quality_facts.count + EXCLUDED.count,
        last_observed_at = EXCLUDED.last_observed_at,
        computed_at = NOW()
"#;

pub const ROLLUP_AND_PRUNE_POSTS_SQL: &str = r#"
    WITH maintenance_run AS MATERIALIZED (
        SELECT
            pg_advisory_xact_lock($1),
            $2::uuid AS run_id,
            NOW() AS as_of
    ),
    retention_candidates AS MATERIALIZED (
        SELECT
            p.*,
            probabilities.positive_probability,
            probabilities.neutral_probability,
            probabilities.negative_probability,
            probabilities.positive_probability
                - probabilities.negative_probability AS signal,
            CASE
                WHEN p.platform IN ('finnhub', 'alpaca', 'press_wire', 'yahoo_rss', 'sec_edgar') THEN
                    CASE p.source_tier
                        WHEN 1 THEN 3.0
                        WHEN 2 THEN 1.8
                        ELSE 1.0
                    END
                ELSE LEAST(LN(GREATEST(p.engagement, 0) + 1.0), LN(501.0))
            END AS weight
        FROM posts AS p
        CROSS JOIN LATERAL (
            SELECT
                COALESCE(
                    (p.scores ->> 'positive')::DOUBLE PRECISION,
                    CASE WHEN p.sentiment = 'positive' THEN 1.0 ELSE 0.0 END
                ) AS positive_probability,
                COALESCE(
                    (p.scores ->> 'neutral')::DOUBLE PRECISION,
                    CASE WHEN p.sentiment = 'neutral' THEN 1.0 ELSE 0.0 END
                ) AS neutral_probability,
                COALESCE(
                    (p.scores ->> 'negative')::DOUBLE PRECISION,
                    CASE WHEN p.sentiment = 'negative' THEN 1.0 ELSE 0.0 END
                ) AS negative_probability
        ) AS probabilities
        WHERE p.timestamp < $3
          AND EXISTS (SELECT 1 FROM maintenance_run)
    ),
    archived_candidates AS (
        INSERT INTO raw_post_archive_staging (
            platform, source_post_id, symbol, cohort, text, event_at,
            ingested_at, engagement, engagement_observed_at, sentiment,
            scores, topic_id, topic_label, topic_model_version,
            topic_model_hash, sentiment_model_version, sentiment_model_hash,
            source_schema_version, pipeline_git_commit,
            inclusion_probability, selection_reasons,
            sampling_policy_version, stratum
        )
        SELECT
            c.platform, c.id, c.symbol, 'probability', c.text, c.timestamp,
            c.ingested_at, c.engagement, c.engagement_observed_at,
            c.sentiment, c.scores, c.topic_id, c.topic_label,
            c.topic_model_version, c.topic_model_hash,
            c.sentiment_model_version, c.sentiment_model_hash,
            c.source_schema_version, c.pipeline_git_commit,
            $4::DOUBLE PRECISION,
            ARRAY['deterministic_uniform_sample']::TEXT[],
            'sample-v1',
            CONCAT_WS(
                ':', c.platform, c.topic_model_hash, c.topic_id,
                c.sentiment_model_hash, c.sentiment
            )
        FROM retention_candidates AS c
        WHERE c.platform = ANY($5::TEXT[])
          AND (
              ('x' || SUBSTR(
                  MD5(CONCAT_WS(
                      CHR(31), 'sample-v1', c.platform, c.id, c.symbol
                  )),
                  1,
                  8
              ))::BIT(32)::BIGINT / 4294967296.0
          ) < $6::DOUBLE PRECISION

        UNION ALL

        SELECT
            c.platform, c.id, c.symbol, 'challenge', c.text, c.timestamp,
            c.ingested_at, c.engagement, c.engagement_observed_at,
            c.sentiment, c.scores, c.topic_id, c.topic_label,
            c.topic_model_version, c.topic_model_hash,
            c.sentiment_model_version, c.sentiment_model_hash,
            c.source_schema_version, c.pipeline_git_commit,
            NULL::DOUBLE PRECISION,
            ARRAY_REMOVE(
                ARRAY[
                    CASE WHEN c.engagement >= $7
                        THEN 'high_engagement' END,
                    CASE WHEN ABS(c.signal) >= $8
                        THEN 'extreme_sentiment' END
                ],
                NULL
            )::TEXT[],
            'sample-v1',
            CONCAT_WS(
                ':', c.platform, c.topic_model_hash, c.topic_id,
                c.sentiment_model_hash, c.sentiment
            )
        FROM retention_candidates AS c
        WHERE c.platform = ANY($9::TEXT[])
          AND (c.engagement >= $10 OR ABS(c.signal) >= $11)
        ON CONFLICT (platform, source_post_id, symbol, cohort) DO NOTHING
        RETURNING 1
    ),
    deleted_posts AS (
        DELETE FROM posts AS p
        USING retention_candidates AS c
        WHERE p.post_pk = c.post_pk
        RETURNING
            p.symbol, p.platform, p.timestamp, p.sentiment, p.engagement,
            p.ingested_at, p.sentiment_scored_at, p.topic_id, p.topic_label,
            p.topic_model_version, p.topic_model_hash,
            p.sentiment_model_version, p.sentiment_model_hash,
            c.positive_probability, c.neutral_probability,
            c.negative_probability, c.signal, c.weight
    ),
    aggregated_posts AS (
        SELECT
            symbol,
            date_trunc('hour', timestamp, 'UTC') AS bucket_hour,
            platform,
            topic_id,
            topic_model_hash,
            sentiment_model_hash,
            1::SMALLINT AS agg_version,
            MAX(topic_model_version) AS topic_model_version,
            MAX(sentiment_model_version) AS sentiment_model_version,
            MAX(COALESCE(topic_label, 'Unassigned')) AS topic_label,
            COUNT(*) AS post_count,
            COUNT(*) FILTER (WHERE sentiment = 'positive') AS positive_count,
            COUNT(*) FILTER (WHERE sentiment = 'neutral') AS neutral_count,
            COUNT(*) FILTER (WHERE sentiment = 'negative') AS negative_count,
            SUM(positive_probability) AS positive_probability_sum,
            SUM(neutral_probability) AS neutral_probability_sum,
            SUM(negative_probability) AS negative_probability_sum,
            SUM(positive_probability * positive_probability)
                AS positive_probability_sq_sum,
            SUM(neutral_probability * neutral_probability)
                AS neutral_probability_sq_sum,
            SUM(negative_probability * negative_probability)
                AS negative_probability_sq_sum,
            SUM(signal) AS signal_sum,
            SUM(signal * signal) AS signal_sq_sum,
            SUM(GREATEST(engagement, 0)) AS engagement_sum,
            SUM(weight) AS weight_sum,
            SUM(weight * weight) AS weight_sq_sum,
            SUM(weight) FILTER (WHERE sentiment = 'positive')
                AS positive_weight_sum,
            SUM(weight) FILTER (WHERE sentiment = 'neutral')
                AS neutral_weight_sum,
            SUM(weight) FILTER (WHERE sentiment = 'negative')
                AS negative_weight_sum,
            SUM(weight * signal) AS weighted_signal_sum,
            SUM(weight * signal * signal) AS weighted_signal_sq_sum,
            MIN(timestamp) AS first_event_at,
            MAX(timestamp) AS last_event_at,
            MIN(ingested_at) AS first_ingested_at,
            MAX(ingested_at) AS last_ingested_at,
            MIN(sentiment_scored_at) AS first_scored_at,
            MAX(sentiment_scored_at) AS last_scored_at,
            MAX(ingested_at) AS input_watermark
        FROM deleted_posts
        GROUP BY
            symbol,
            date_trunc('hour', timestamp, 'UTC'),
            platform,
            topic_id,
            topic_model_hash,
            sentiment_model_hash
    ),
    legacy_aggregates AS (
        SELECT
            symbol,
            bucket_hour,
            SUM(positive_count) AS positive_count,
            SUM(neutral_count) AS neutral_count,
            SUM(negative_count) AS negative_count,
            COALESCE(SUM(positive_weight_sum), 0) AS positive_weighted,
            COALESCE(SUM(negative_weight_sum), 0) AS negative_weighted,
            COALESCE(SUM(neutral_weight_sum), 0) AS neutral_weighted,
            COALESCE(SUM(weight_sum), 0) AS total_weighted
        FROM aggregated_posts
        GROUP BY symbol, bucket_hour
    ),
    legacy_upserts AS (
        INSERT INTO hourly_sentiment_agg (
            symbol, bucket_hour,
            positive_count, neutral_count, negative_count,
            positive_weighted, negative_weighted, neutral_weighted,
            total_weighted, sentiment_index
        )
        SELECT
            symbol,
            bucket_hour,
            positive_count,
            neutral_count,
            negative_count,
            positive_weighted,
            negative_weighted,
            neutral_weighted,
            total_weighted,
            CASE
                WHEN total_weighted > 0
                THEN (positive_weighted - negative_weighted) / total_weighted
                ELSE 0.0
            END
        FROM legacy_aggregates
        ORDER BY symbol, bucket_hour
        ON CONFLICT (symbol, bucket_hour) DO UPDATE SET
            positive_count = hourly_sentiment_agg.positive_count
                + EXCLUDED.positive_count,
            neutral_count = hourly_sentiment_agg.neutral_count
                + EXCLUDED.neutral_count,
            negative_count = hourly_sentiment_agg.negative_count
                + EXCLUDED.negative_count,
            positive_weighted = hourly_sentiment_agg.positive_weighted
                + EXCLUDED.positive_weighted,
            negative_weighted = hourly_sentiment_agg.negative_weighted
                + EXCLUDED.negative_weighted,
            neutral_weighted = hourly_sentiment_agg.neutral_weighted
                + EXCLUDED.neutral_weighted,
            total_weighted = hourly_sentiment_agg.total_weighted
                + EXCLUDED.total_weighted,
            sentiment_index = CASE
                WHEN hourly_sentiment_agg.total_weighted
                     + EXCLUDED.total_weighted > 0
                THEN (
                    hourly_sentiment_agg.positive_weighted
                    + EXCLUDED.positive_weighted
                    - hourly_sentiment_agg.negative_weighted
                    - EXCLUDED.negative_weighted
                ) / (
                    hourly_sentiment_agg.total_weighted
                    + EXCLUDED.total_weighted
                )
                ELSE 0.0
            END
        RETURNING 1
    ),
    fact_upserts AS (
        INSERT INTO hourly_sentiment_facts (
            bucket_hour, symbol, platform, topic_id, topic_model_hash,
            sentiment_model_hash, agg_version, topic_model_version,
            sentiment_model_version, post_count, positive_count,
            neutral_count, negative_count, positive_probability_sum,
            neutral_probability_sum, negative_probability_sum,
            positive_probability_sq_sum, neutral_probability_sq_sum,
            negative_probability_sq_sum, signal_sum, signal_sq_sum,
            engagement_sum, weight_sum, positive_weight_sum,
            neutral_weight_sum, negative_weight_sum, weighted_signal_sum,
            weighted_signal_sq_sum, first_event_at, last_event_at,
            first_ingested_at, last_ingested_at, first_scored_at,
            last_scored_at, input_watermark, computed_at, finalized_at,
            topic_label, weight_sq_sum
        )
        SELECT
            a.bucket_hour, a.symbol, a.platform, a.topic_id,
            a.topic_model_hash, a.sentiment_model_hash, a.agg_version,
            a.topic_model_version, a.sentiment_model_version, a.post_count,
            a.positive_count, a.neutral_count, a.negative_count,
            a.positive_probability_sum, a.neutral_probability_sum,
            a.negative_probability_sum, a.positive_probability_sq_sum,
            a.neutral_probability_sq_sum, a.negative_probability_sq_sum,
            a.signal_sum, a.signal_sq_sum, a.engagement_sum, a.weight_sum,
            COALESCE(a.positive_weight_sum, 0),
            COALESCE(a.neutral_weight_sum, 0),
            COALESCE(a.negative_weight_sum, 0),
            a.weighted_signal_sum, a.weighted_signal_sq_sum,
            a.first_event_at, a.last_event_at, a.first_ingested_at,
            a.last_ingested_at, a.first_scored_at, a.last_scored_at,
            a.input_watermark, m.as_of, m.as_of, a.topic_label,
            COALESCE(a.weight_sq_sum, 0)
        FROM aggregated_posts AS a
        CROSS JOIN maintenance_run AS m
        ORDER BY
            a.bucket_hour, a.symbol, a.platform, a.topic_id,
            a.topic_model_hash, a.sentiment_model_hash
        ON CONFLICT (
            bucket_hour, symbol, platform, topic_id,
            topic_model_hash, sentiment_model_hash, agg_version
        ) DO UPDATE SET
            topic_model_version = EXCLUDED.topic_model_version,
            sentiment_model_version = EXCLUDED.sentiment_model_version,
            topic_label = EXCLUDED.topic_label,
            post_count = hourly_sentiment_facts.post_count
                + EXCLUDED.post_count,
            positive_count = hourly_sentiment_facts.positive_count
                + EXCLUDED.positive_count,
            neutral_count = hourly_sentiment_facts.neutral_count
                + EXCLUDED.neutral_count,
            negative_count = hourly_sentiment_facts.negative_count
                + EXCLUDED.negative_count,
            positive_probability_sum =
                hourly_sentiment_facts.positive_probability_sum
                + EXCLUDED.positive_probability_sum,
            neutral_probability_sum =
                hourly_sentiment_facts.neutral_probability_sum
                + EXCLUDED.neutral_probability_sum,
            negative_probability_sum =
                hourly_sentiment_facts.negative_probability_sum
                + EXCLUDED.negative_probability_sum,
            positive_probability_sq_sum =
                hourly_sentiment_facts.positive_probability_sq_sum
                + EXCLUDED.positive_probability_sq_sum,
            neutral_probability_sq_sum =
                hourly_sentiment_facts.neutral_probability_sq_sum
                + EXCLUDED.neutral_probability_sq_sum,
            negative_probability_sq_sum =
                hourly_sentiment_facts.negative_probability_sq_sum
                + EXCLUDED.negative_probability_sq_sum,
            signal_sum = hourly_sentiment_facts.signal_sum
                + EXCLUDED.signal_sum,
            signal_sq_sum = hourly_sentiment_facts.signal_sq_sum
                + EXCLUDED.signal_sq_sum,
            engagement_sum = hourly_sentiment_facts.engagement_sum
                + EXCLUDED.engagement_sum,
            weight_sum = hourly_sentiment_facts.weight_sum
                + EXCLUDED.weight_sum,
            weight_sq_sum = hourly_sentiment_facts.weight_sq_sum
                + EXCLUDED.weight_sq_sum,
            positive_weight_sum = hourly_sentiment_facts.positive_weight_sum
                + EXCLUDED.positive_weight_sum,
            neutral_weight_sum = hourly_sentiment_facts.neutral_weight_sum
                + EXCLUDED.neutral_weight_sum,
            negative_weight_sum = hourly_sentiment_facts.negative_weight_sum
                + EXCLUDED.negative_weight_sum,
            weighted_signal_sum =
                hourly_sentiment_facts.weighted_signal_sum
                + EXCLUDED.weighted_signal_sum,
            weighted_signal_sq_sum =
                hourly_sentiment_facts.weighted_signal_sq_sum
                + EXCLUDED.weighted_signal_sq_sum,
            first_event_at = LEAST(
                hourly_sentiment_facts.first_event_at,
                EXCLUDED.first_event_at
            ),
            last_event_at = GREATEST(
                hourly_sentiment_facts.last_event_at,
                EXCLUDED.last_event_at
            ),
            first_ingested_at = LEAST(
                hourly_sentiment_facts.first_ingested_at,
                EXCLUDED.first_ingested_at
            ),
            last_ingested_at = GREATEST(
                hourly_sentiment_facts.last_ingested_at,
                EXCLUDED.last_ingested_at
            ),
            first_scored_at = LEAST(
                hourly_sentiment_facts.first_scored_at,
                EXCLUDED.first_scored_at
            ),
            last_scored_at = GREATEST(
                hourly_sentiment_facts.last_scored_at,
                EXCLUDED.last_scored_at
            ),
            input_watermark = GREATEST(
                hourly_sentiment_facts.input_watermark,
                EXCLUDED.input_watermark
            ),
            computed_at = EXCLUDED.computed_at,
            finalized_at = EXCLUDED.finalized_at
        RETURNING hourly_sentiment_facts.*
    ),
    fact_snapshots AS (
        INSERT INTO hourly_sentiment_fact_snapshots
        SELECT m.run_id, m.as_of, f.*
        FROM fact_upserts AS f
        CROSS JOIN maintenance_run AS m
        RETURNING 1
    )
    SELECT
        (SELECT COUNT(*) FROM legacy_upserts) AS rolled_up_buckets,
        (SELECT COUNT(*) FROM deleted_posts) AS pruned_posts,
        (SELECT COUNT(*) FROM fact_upserts) AS canonical_facts,
        (SELECT COUNT(*) FROM fact_snapshots) AS fact_snapshots,
        (SELECT COUNT(*) FROM archived_candidates) AS staged_samples
"#;

pub const ROLLUP_AND_PRUNE_QUOTES_SQL: &str = r#"
    WITH maintenance_lock AS MATERIALIZED (
        SELECT pg_advisory_xact_lock($1)
    ),
    deleted_quotes AS (
        DELETE FROM stock_quotes
        WHERE timestamp < $2
          AND EXISTS (SELECT 1 FROM maintenance_lock)
        RETURNING symbol, timestamp, price, volume, market_session, provider
    ),
    hourly AS (
        SELECT
            symbol,
            date_trunc('hour', timestamp, 'UTC') AS bucket_hour,
            (ARRAY_AGG(price ORDER BY timestamp))[1] AS open_price,
            MAX(price) AS high_price,
            MIN(price) AS low_price,
            (ARRAY_AGG(price ORDER BY timestamp DESC))[1] AS close_price,
            (ARRAY_AGG(volume ORDER BY timestamp DESC))[1] AS last_volume,
            ARRAY_AGG(DISTINCT provider ORDER BY provider) AS providers,
            COUNT(*) AS observation_count,
            BOOL_OR(market_session = 'regular') AS had_regular_session,
            MIN(timestamp) AS first_observed_at,
            MAX(timestamp) AS last_observed_at
        FROM deleted_quotes
        GROUP BY symbol, date_trunc('hour', timestamp, 'UTC')
    ),
    hourly_upserts AS (
        INSERT INTO market_hourly_facts (
            symbol, bucket_hour, open_price, high_price, low_price,
            close_price, last_volume, observation_count,
            had_regular_session, first_observed_at, last_observed_at, providers
        )
        SELECT
            symbol, bucket_hour, open_price, high_price, low_price,
            close_price, last_volume, observation_count,
            had_regular_session, first_observed_at, last_observed_at, providers
        FROM hourly
        ORDER BY symbol, bucket_hour
        ON CONFLICT (symbol, bucket_hour) DO UPDATE SET
            open_price = CASE
                WHEN EXCLUDED.first_observed_at
                    < market_hourly_facts.first_observed_at
                THEN EXCLUDED.open_price
                ELSE market_hourly_facts.open_price
            END,
            high_price = GREATEST(
                market_hourly_facts.high_price,
                EXCLUDED.high_price
            ),
            low_price = LEAST(
                market_hourly_facts.low_price,
                EXCLUDED.low_price
            ),
            close_price = CASE
                WHEN EXCLUDED.last_observed_at
                    >= market_hourly_facts.last_observed_at
                THEN EXCLUDED.close_price
                ELSE market_hourly_facts.close_price
            END,
            last_volume = CASE
                WHEN EXCLUDED.last_observed_at
                    >= market_hourly_facts.last_observed_at
                THEN EXCLUDED.last_volume
                ELSE market_hourly_facts.last_volume
            END,
            observation_count = market_hourly_facts.observation_count
                + EXCLUDED.observation_count,
            providers = ARRAY(
                SELECT DISTINCT provider
                FROM unnest(
                    market_hourly_facts.providers || EXCLUDED.providers
                ) AS provider
                ORDER BY provider
            ),
            had_regular_session = market_hourly_facts.had_regular_session
                OR EXCLUDED.had_regular_session,
            first_observed_at = LEAST(
                market_hourly_facts.first_observed_at,
                EXCLUDED.first_observed_at
            ),
            last_observed_at = GREATEST(
                market_hourly_facts.last_observed_at,
                EXCLUDED.last_observed_at
            ),
            computed_at = NOW()
        RETURNING 1
    ),
    daily AS (
        SELECT
            symbol,
            (timestamp AT TIME ZONE 'America/New_York')::DATE AS bucket_day,
            (ARRAY_AGG(price ORDER BY timestamp))[1] AS open_price,
            MAX(price) AS high_price,
            MIN(price) AS low_price,
            (ARRAY_AGG(price ORDER BY timestamp DESC))[1] AS close_price,
            (ARRAY_AGG(volume ORDER BY timestamp DESC))[1] AS last_volume,
            ARRAY_AGG(DISTINCT provider ORDER BY provider) AS providers,
            COUNT(*) AS observation_count,
            BOOL_OR(market_session = 'regular') AS had_regular_session,
            MIN(timestamp) AS first_observed_at,
            MAX(timestamp) AS last_observed_at
        FROM deleted_quotes
        GROUP BY
            symbol,
            (timestamp AT TIME ZONE 'America/New_York')::DATE
    ),
    daily_upserts AS (
        INSERT INTO market_daily_facts (
            symbol, bucket_day, open_price, high_price, low_price,
            close_price, last_volume, observation_count,
            had_regular_session, first_observed_at, last_observed_at, providers
        )
        SELECT
            symbol, bucket_day, open_price, high_price, low_price,
            close_price, last_volume, observation_count,
            had_regular_session, first_observed_at, last_observed_at, providers
        FROM daily
        ORDER BY symbol, bucket_day
        ON CONFLICT (symbol, bucket_day) DO UPDATE SET
            open_price = CASE
                WHEN EXCLUDED.first_observed_at
                    < market_daily_facts.first_observed_at
                THEN EXCLUDED.open_price
                ELSE market_daily_facts.open_price
            END,
            high_price = GREATEST(
                market_daily_facts.high_price,
                EXCLUDED.high_price
            ),
            low_price = LEAST(
                market_daily_facts.low_price,
                EXCLUDED.low_price
            ),
            close_price = CASE
                WHEN EXCLUDED.last_observed_at
                    >= market_daily_facts.last_observed_at
                THEN EXCLUDED.close_price
                ELSE market_daily_facts.close_price
            END,
            last_volume = CASE
                WHEN EXCLUDED.last_observed_at
                    >= market_daily_facts.last_observed_at
                THEN EXCLUDED.last_volume
                ELSE market_daily_facts.last_volume
            END,
            observation_count = market_daily_facts.observation_count
                + EXCLUDED.observation_count,
            providers = ARRAY(
                SELECT DISTINCT provider
                FROM unnest(
                    market_daily_facts.providers || EXCLUDED.providers
                ) AS provider
                ORDER BY provider
            ),
            had_regular_session = market_daily_facts.had_regular_session
                OR EXCLUDED.had_regular_session,
            first_observed_at = LEAST(
                market_daily_facts.first_observed_at,
                EXCLUDED.first_observed_at
            ),
            last_observed_at = GREATEST(
                market_daily_facts.last_observed_at,
                EXCLUDED.last_observed_at
            ),
            computed_at = NOW()
        RETURNING 1
    )
    SELECT
        (SELECT COUNT(*) FROM hourly_upserts) AS hourly_facts,
        (SELECT COUNT(*) FROM daily_upserts) AS daily_facts,
        (SELECT COUNT(*) FROM deleted_quotes) AS pruned_quotes
"#;

pub(crate) struct ScoredBatchColumns<'a> {
    pub ids: Vec<&'a str>,
    pub symbols: Vec<&'a str>,
    pub platforms: Vec<&'a str>,
    pub texts: Vec<String>,
    pub timestamps: Vec<DateTime<Utc>>,
    pub sentiments: Vec<&'a str>,
    pub scores: Vec<serde_json::Value>,
    pub topic_ids: Vec<i32>,
    pub topic_labels: Vec<Option<String>>,
    pub engagements: Vec<i32>,
    pub ingested_ats: Vec<DateTime<Utc>>,
    pub cleaned_ats: Vec<DateTime<Utc>>,
    pub topic_scored_ats: Vec<DateTime<Utc>>,
    pub sentiment_scored_ats: Vec<DateTime<Utc>>,
    pub engagement_observed_ats: Vec<DateTime<Utc>>,
    pub source_schema_versions: Vec<i32>,
    pub pipeline_git_commits: Vec<&'a str>,
    pub topic_model_versions: Vec<&'a str>,
    pub topic_model_hashes: Vec<&'a str>,
    pub sentiment_model_versions: Vec<&'a str>,
    pub sentiment_model_hashes: Vec<&'a str>,
    pub author_hashes: Vec<Option<&'a str>>,
    pub source_publishers: Vec<Option<String>>,
    pub source_tiers: Vec<Option<i16>>,
    pub canonical_url_hashes: Vec<Option<&'a str>>,
    pub content_simhashes: Vec<Option<i64>>,
    pub native_sentiments: Vec<Option<&'a str>>,
}

pub(crate) fn prepare_scored_batch(posts: &[ScoredPost]) -> Result<ScoredBatchColumns<'_>> {
    let len = posts.len();
    let mut columns = ScoredBatchColumns {
        ids: Vec::with_capacity(len),
        symbols: Vec::with_capacity(len),
        platforms: Vec::with_capacity(len),
        texts: Vec::with_capacity(len),
        timestamps: Vec::with_capacity(len),
        sentiments: Vec::with_capacity(len),
        scores: Vec::with_capacity(len),
        topic_ids: Vec::with_capacity(len),
        topic_labels: Vec::with_capacity(len),
        engagements: Vec::with_capacity(len),
        ingested_ats: Vec::with_capacity(len),
        cleaned_ats: Vec::with_capacity(len),
        topic_scored_ats: Vec::with_capacity(len),
        sentiment_scored_ats: Vec::with_capacity(len),
        engagement_observed_ats: Vec::with_capacity(len),
        source_schema_versions: Vec::with_capacity(len),
        pipeline_git_commits: Vec::with_capacity(len),
        topic_model_versions: Vec::with_capacity(len),
        topic_model_hashes: Vec::with_capacity(len),
        sentiment_model_versions: Vec::with_capacity(len),
        sentiment_model_hashes: Vec::with_capacity(len),
        author_hashes: Vec::with_capacity(len),
        source_publishers: Vec::with_capacity(len),
        source_tiers: Vec::with_capacity(len),
        canonical_url_hashes: Vec::with_capacity(len),
        content_simhashes: Vec::with_capacity(len),
        native_sentiments: Vec::with_capacity(len),
    };

    for post in posts {
        columns.ids.push(post.clean.id.as_str());
        columns.symbols.push(post.clean.symbol.as_str());
        columns.platforms.push(post.clean.platform.as_str());
        columns.texts.push(post.clean.text.replace('\x00', ""));
        columns.timestamps.push(post.clean.timestamp);
        columns.sentiments.push(post.sentiment.as_str());
        columns.scores.push(serde_json::to_value(&post.scores)?);
        columns.topic_ids.push(post.clean.topic_id.unwrap_or(-2));
        columns.topic_labels.push(
            post.clean
                .topic_label
                .as_ref()
                .map(|l| l.replace('\x00', "")),
        );
        columns.engagements.push(post.clean.engagement);
        columns.ingested_ats.push(post.clean.ingested_at);
        columns.cleaned_ats.push(post.clean.cleaned_at);
        columns.topic_scored_ats.push(post.clean.topic_scored_at);
        columns.sentiment_scored_ats.push(post.sentiment_scored_at);
        columns
            .engagement_observed_ats
            .push(post.clean.engagement_observed_at);
        columns
            .source_schema_versions
            .push(post.clean.source_schema_version);
        columns
            .pipeline_git_commits
            .push(post.clean.pipeline_git_commit.as_str());
        columns
            .topic_model_versions
            .push(post.clean.topic_model_version.as_str());
        columns
            .topic_model_hashes
            .push(post.clean.topic_model_hash.as_str());
        columns
            .sentiment_model_versions
            .push(post.sentiment_model_version.as_str());
        columns
            .sentiment_model_hashes
            .push(post.sentiment_model_hash.as_str());
        columns
            .author_hashes
            .push(post.clean.author_hash.as_deref());
        columns.source_publishers.push(
            post.clean
                .source_publisher
                .as_ref()
                .map(|s| s.replace('\x00', "")),
        );
        columns.source_tiers.push(post.clean.source_tier);
        columns
            .canonical_url_hashes
            .push(post.clean.canonical_url_hash.as_deref());
        columns.content_simhashes.push(post.clean.content_simhash);
        columns
            .native_sentiments
            .push(post.clean.native_sentiment.as_deref());
    }

    Ok(columns)
}

pub struct DatabaseService {
    pool: PgPool,
}

impl DatabaseService {
    pub async fn connect(dsn: &str) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .min_connections(2)
            .max_connections(10)
            .connect(dsn)
            .await?;
        Ok(Self { pool })
    }

    pub fn batch_platform(posts: &[ScoredPost]) -> String {
        let platforms: HashSet<&str> = posts.iter().map(|p| p.clean.platform.as_str()).collect();
        if platforms.len() == 1 {
            platforms.into_iter().next().unwrap().to_string()
        } else {
            "mixed".to_string()
        }
    }

    pub async fn insert_scored_batch(&self, posts: &[ScoredPost]) -> Result<u64> {
        if posts.is_empty() {
            return Ok(0);
        }

        let columns = prepare_scored_batch(posts)?;

        let mut tx = self.pool.begin().await?;
        let res = sqlx::query(INSERT_POSTS_BULK_SQL)
            .bind(&columns.ids)
            .bind(&columns.symbols)
            .bind(&columns.platforms)
            .bind(&columns.texts)
            .bind(&columns.timestamps)
            .bind(&columns.sentiments)
            .bind(&columns.scores)
            .bind(&columns.topic_ids)
            .bind(&columns.topic_labels)
            .bind(&columns.engagements)
            .bind(&columns.ingested_ats)
            .bind(&columns.cleaned_ats)
            .bind(&columns.topic_scored_ats)
            .bind(&columns.sentiment_scored_ats)
            .bind(&columns.engagement_observed_ats)
            .bind(&columns.source_schema_versions)
            .bind(&columns.pipeline_git_commits)
            .bind(&columns.topic_model_versions)
            .bind(&columns.topic_model_hashes)
            .bind(&columns.sentiment_model_versions)
            .bind(&columns.sentiment_model_hashes)
            .bind(&columns.author_hashes)
            .bind(&columns.source_publishers)
            .bind(&columns.source_tiers)
            .bind(&columns.canonical_url_hashes)
            .bind(&columns.content_simhashes)
            .bind(&columns.native_sentiments)
            .execute(&mut *tx)
            .await?;

        let inserted_count = res.rows_affected();
        let duplicate_count = (posts.len() as u64).saturating_sub(inserted_count);
        if duplicate_count > 0 {
            let platform = Self::batch_platform(posts);
            sqlx::query(UPSERT_PIPELINE_QUALITY_SQL)
                .bind(platform)
                .bind(duplicate_count as i64)
                .execute(&mut *tx)
                .await?;
        }

        tx.commit().await?;
        Ok(inserted_count)
    }

    pub async fn rollup_and_prune_posts(
        &self,
        cutoff_ts: DateTime<Utc>,
        archive_platforms: &[String],
        sample_rate: f64,
        challenge_engagement: i32,
        challenge_abs_signal: f64,
    ) -> Result<(i64, i64)> {
        let maintenance_run_id = Uuid::new_v4();

        // Preflight partition creation check
        sqlx::query(
            r#"
            SELECT
                pg_advisory_xact_lock($1),
                ensure_hourly_analytical_partitions(
                    COALESCE(
                        (SELECT MIN(timestamp) FROM posts WHERE timestamp < $2),
                        $3
                    ),
                    NOW() + INTERVAL '3 months'
                )
            "#,
        )
        .bind(POST_RETENTION_ADVISORY_LOCK_KEY)
        .bind(cutoff_ts)
        .bind(cutoff_ts)
        .execute(&self.pool)
        .await?;

        let row = sqlx::query(ROLLUP_AND_PRUNE_POSTS_SQL)
            .bind(POST_RETENTION_ADVISORY_LOCK_KEY)
            .bind(maintenance_run_id)
            .bind(cutoff_ts)
            .bind(sample_rate)
            .bind(archive_platforms)
            .bind(sample_rate)
            .bind(challenge_engagement)
            .bind(challenge_abs_signal)
            .bind(archive_platforms)
            .bind(challenge_engagement)
            .bind(challenge_abs_signal)
            .fetch_one(&self.pool)
            .await?;

        let rolled_up: i64 = row.try_get("rolled_up_buckets")?;
        let pruned: i64 = row.try_get("pruned_posts")?;

        Ok((rolled_up, pruned))
    }

    pub async fn rollup_and_prune_quotes(
        &self,
        cutoff_ts: DateTime<Utc>,
    ) -> Result<(i64, i64, i64)> {
        let row = sqlx::query(ROLLUP_AND_PRUNE_QUOTES_SQL)
            .bind(QUOTE_RETENTION_ADVISORY_LOCK_KEY)
            .bind(cutoff_ts)
            .fetch_one(&self.pool)
            .await?;

        let hourly_facts: i64 = row.try_get("hourly_facts")?;
        let daily_facts: i64 = row.try_get("daily_facts")?;
        let pruned_quotes: i64 = row.try_get("pruned_quotes")?;

        Ok((hourly_facts, daily_facts, pruned_quotes))
    }

    pub async fn prune_global_context(
        &self,
        hourly_cutoff: DateTime<Utc>,
        daily_cutoff: DateTime<Utc>,
        event_cutoff: DateTime<Utc>,
    ) -> Result<(u64, u64, u64)> {
        let mut tx = self.pool.begin().await?;

        let res_h =
            sqlx::query("DELETE FROM global_market_bars WHERE interval = '1h' AND ends_at < $1")
                .bind(hourly_cutoff)
                .execute(&mut *tx)
                .await?;

        let res_d =
            sqlx::query("DELETE FROM global_market_bars WHERE interval = '1d' AND ends_at < $1")
                .bind(daily_cutoff)
                .execute(&mut *tx)
                .await?;

        let res_e = sqlx::query("DELETE FROM global_event_signals WHERE occurred_at < $1")
            .bind(event_cutoff)
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;

        Ok((
            res_h.rows_affected(),
            res_d.rows_affected(),
            res_e.rows_affected(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use social_sentiment_core::schemas::CleanPost;
    use std::collections::HashMap;

    fn sample_scored_post(id: &str, symbol: &str, platform: &str, ts: DateTime<Utc>) -> ScoredPost {
        let mut scores = HashMap::new();
        scores.insert("positive".to_string(), 0.7);
        scores.insert("neutral".to_string(), 0.2);
        scores.insert("negative".to_string(), 0.1);
        ScoredPost {
            clean: CleanPost {
                id: id.to_string(),
                symbol: symbol.to_string(),
                platform: platform.to_string(),
                text: "Apple\x00 beats guidance".to_string(),
                timestamp: ts,
                topic_id: None,
                topic_label: Some("Earnings\x00 & Guidance".to_string()),
                engagement: 42,
                ingested_at: ts,
                engagement_observed_at: ts,
                source_schema_version: 2,
                pipeline_git_commit: "abc1234".to_string(),
                cleaned_at: ts,
                topic_scored_at: ts,
                topic_model_version: "zero-shot-onnx-v1".to_string(),
                topic_model_hash: "a".repeat(64),
                author_hash: Some("author-hash".to_string()),
                source_publisher: Some("Reu\x00ters".to_string()),
                source_tier: Some(1),
                canonical_url_hash: Some("url-hash".to_string()),
                content_simhash: Some(123456789),
                native_sentiment: Some("positive".to_string()),
                headline: Some("Headline".to_string()),
                scoring_text: None,
                matched_symbol_count: 1,
            },
            sentiment: "positive".to_string(),
            scores,
            sentiment_scored_at: ts,
            sentiment_model_version: "finbert-news-onnx-v1".to_string(),
            sentiment_model_hash: "b".repeat(64),
        }
    }

    #[test]
    fn prepare_scored_batch_strips_nul_bytes_defaults_topic_and_maps_all_27_columns() {
        let ts = Utc.with_ymd_and_hms(2026, 8, 17, 14, 30, 0).unwrap();
        let p1 = sample_scored_post("p1", "AAPL", "finnhub", ts);
        let mut p2 = sample_scored_post("p2", "NVDA", "bluesky", ts);
        p2.clean.topic_id = Some(4);
        p2.clean.topic_label = None;

        let posts = [p1, p2];
        let cols = prepare_scored_batch(&posts).expect("prepare batch");
        assert_eq!(cols.ids, vec!["p1", "p2"]);
        assert_eq!(cols.symbols, vec!["AAPL", "NVDA"]);
        assert_eq!(cols.platforms, vec!["finnhub", "bluesky"]);
        assert_eq!(cols.texts[0], "Apple beats guidance");
        assert_eq!(cols.topic_ids, vec![-2, 4]);
        assert_eq!(cols.topic_labels[0].as_deref(), Some("Earnings & Guidance"));
        assert_eq!(cols.topic_labels[1], None);
        assert_eq!(cols.source_publishers[0].as_deref(), Some("Reuters"));
        assert_eq!(cols.source_tiers, vec![Some(1), Some(1)]);
        assert_eq!(
            cols.author_hashes,
            vec![Some("author-hash"), Some("author-hash")]
        );
        assert_eq!(
            cols.canonical_url_hashes,
            vec![Some("url-hash"), Some("url-hash")]
        );
        assert_eq!(
            cols.content_simhashes,
            vec![Some(123456789), Some(123456789)]
        );
        assert_eq!(
            cols.native_sentiments,
            vec![Some("positive"), Some("positive")]
        );
        assert_eq!(cols.scores[0]["positive"], 0.7);
        assert_eq!(cols.topic_model_versions[0], "zero-shot-onnx-v1");
        assert_eq!(cols.topic_model_hashes[0], "a".repeat(64));
        assert_eq!(cols.sentiment_model_versions[0], "finbert-news-onnx-v1");
        assert_eq!(cols.sentiment_model_hashes[0], "b".repeat(64));
    }

    #[tokio::test]
    async fn insert_scored_batch_empty_short_circuits_without_db() {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/test")
            .expect("lazy pool");
        let db = DatabaseService { pool };
        assert_eq!(db.insert_scored_batch(&[]).await.unwrap(), 0);
    }

    #[test]
    fn batch_platform_returns_single_or_mixed() {
        let ts = Utc.with_ymd_and_hms(2026, 8, 17, 14, 30, 0).unwrap();
        let finnhub_1 = sample_scored_post("1", "AAPL", "finnhub", ts);
        let finnhub_2 = sample_scored_post("2", "MSFT", "finnhub", ts);
        let bluesky = sample_scored_post("3", "AAPL", "bluesky", ts);

        assert_eq!(
            DatabaseService::batch_platform(&[finnhub_1.clone(), finnhub_2]),
            "finnhub"
        );
        assert_eq!(
            DatabaseService::batch_platform(&[finnhub_1, bluesky]),
            "mixed"
        );
        assert_eq!(DatabaseService::batch_platform(&[]), "mixed");
    }

    #[test]
    fn insert_posts_bulk_sql_binds_all_27_columns_and_ignores_conflicts() {
        for idx in 1..=27 {
            let marker = format!("${idx}::");
            assert!(
                INSERT_POSTS_BULK_SQL.contains(&marker),
                "missing placeholder {marker}"
            );
        }
        assert!(INSERT_POSTS_BULK_SQL.contains("FROM UNNEST("));
        assert!(INSERT_POSTS_BULK_SQL.contains("ON CONFLICT (platform, id, symbol) DO NOTHING"));
    }

    #[test]
    fn rollup_and_prune_posts_sql_preserves_tier_weights_and_additive_merges() {
        assert!(ROLLUP_AND_PRUNE_POSTS_SQL.contains("pg_advisory_xact_lock($1)"));
        assert!(ROLLUP_AND_PRUNE_POSTS_SQL
            .contains("('finnhub', 'alpaca', 'press_wire', 'yahoo_rss', 'sec_edgar')"));
        assert!(ROLLUP_AND_PRUNE_POSTS_SQL.contains("WHEN 1 THEN 3.0"));
        assert!(ROLLUP_AND_PRUNE_POSTS_SQL.contains("WHEN 2 THEN 1.8"));
        assert!(ROLLUP_AND_PRUNE_POSTS_SQL.contains("LN(501.0)"));
        assert!(ROLLUP_AND_PRUNE_POSTS_SQL.contains("DELETE FROM posts"));
        assert!(ROLLUP_AND_PRUNE_POSTS_SQL.contains("INSERT INTO hourly_sentiment_agg"));
        assert!(ROLLUP_AND_PRUNE_POSTS_SQL.contains("INSERT INTO hourly_sentiment_facts"));
        assert!(ROLLUP_AND_PRUNE_POSTS_SQL
            .contains("weight_sq_sum = hourly_sentiment_facts.weight_sq_sum"));
        assert!(ROLLUP_AND_PRUNE_POSTS_SQL.contains("INSERT INTO hourly_sentiment_fact_snapshots"));
    }

    #[test]
    fn rollup_and_prune_quotes_sql_preserves_ohlc_merge_and_ny_daily_buckets() {
        assert!(ROLLUP_AND_PRUNE_QUOTES_SQL.contains("pg_advisory_xact_lock($1)"));
        assert!(ROLLUP_AND_PRUNE_QUOTES_SQL.contains("America/New_York"));
        assert!(ROLLUP_AND_PRUNE_QUOTES_SQL.contains("INSERT INTO market_hourly_facts"));
        assert!(ROLLUP_AND_PRUNE_QUOTES_SQL.contains("INSERT INTO market_daily_facts"));
        assert!(ROLLUP_AND_PRUNE_QUOTES_SQL.contains("EXCLUDED.first_observed_at"));
        assert!(ROLLUP_AND_PRUNE_QUOTES_SQL.contains("EXCLUDED.last_observed_at"));
        assert!(ROLLUP_AND_PRUNE_QUOTES_SQL.contains("GREATEST("));
        assert!(ROLLUP_AND_PRUNE_QUOTES_SQL.contains("LEAST("));
        assert!(ROLLUP_AND_PRUNE_QUOTES_SQL
            .contains("market_hourly_facts.providers || EXCLUDED.providers"));
    }

    #[test]
    fn upsert_pipeline_quality_sql_accumulates_duplicate_counts() {
        assert!(UPSERT_PIPELINE_QUALITY_SQL.contains("hourly_pipeline_quality_facts"));
        assert!(UPSERT_PIPELINE_QUALITY_SQL
            .contains("count = hourly_pipeline_quality_facts.count + EXCLUDED.count"));
    }

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_DSN"]
    async fn live_postgres_insert_dedup_and_rollup_roundtrip() {
        let dsn = std::env::var("TEST_DATABASE_DSN").expect("TEST_DATABASE_DSN must be set");
        let db = DatabaseService::connect(&dsn).await.expect("connect db");
        let suffix = Uuid::new_v4().simple().to_string();
        let symbol = format!("TST{}", &suffix[..6]).to_uppercase();
        let post_id = format!("storage-it-{suffix}");
        let ts = Utc.with_ymd_and_hms(2025, 1, 15, 15, 0, 0).unwrap();
        let cutoff = Utc.with_ymd_and_hms(2025, 1, 16, 0, 0, 0).unwrap();

        let post = sample_scored_post(&post_id, &symbol, "finnhub", ts);
        let inserted = db
            .insert_scored_batch(&[post.clone(), post])
            .await
            .expect("insert deduplicated batch");
        assert_eq!(inserted, 1);

        let (rolled_up, pruned) = db
            .rollup_and_prune_posts(cutoff, &[], 0.0, 100, 0.8)
            .await
            .expect("rollup and prune");
        assert!(rolled_up >= 1);
        assert!(pruned >= 1);

        sqlx::query("DELETE FROM hourly_sentiment_fact_snapshots WHERE symbol = $1")
            .bind(&symbol)
            .execute(&db.pool)
            .await
            .expect("cleanup snapshots");
        sqlx::query("DELETE FROM hourly_sentiment_facts WHERE symbol = $1")
            .bind(&symbol)
            .execute(&db.pool)
            .await
            .expect("cleanup facts");
        sqlx::query("DELETE FROM hourly_sentiment_agg WHERE symbol = $1")
            .bind(&symbol)
            .execute(&db.pool)
            .await
            .expect("cleanup legacy agg");
    }
}
