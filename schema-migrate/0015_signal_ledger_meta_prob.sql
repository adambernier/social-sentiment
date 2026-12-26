-- Add nullable shadow-mode L2 logistic meta-model probability (`meta_prob`) to `signal_ledger`.
-- Logged alongside `prod_v3_score` without affecting `conformal_tier` or live alert gating.

ALTER TABLE signal_ledger
    ADD COLUMN IF NOT EXISTS meta_prob DOUBLE PRECISION;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1
        FROM pg_constraint
        WHERE conname = 'signal_ledger_meta_prob_ck'
    ) THEN
        ALTER TABLE signal_ledger
            ADD CONSTRAINT signal_ledger_meta_prob_ck CHECK (
                meta_prob IS NULL OR (
                    meta_prob >= 0.0
                    AND meta_prob <= 1.0
                    AND meta_prob <> 'NaN'::double precision
                )
            );
    END IF;
END $$;

COMMENT ON COLUMN signal_ledger.meta_prob IS
    'Shadow-mode compact 12-feature L2 logistic meta-labeling win probability in [0, 1] logged for live calibration tracking.';
