-- Deactivate legacy lowercase `equity:*` US equity rows registered prior to aligning
-- `market-producer` on canonical `us-stock:{UPPER}` instrument keys.
DO $$
BEGIN
    IF to_regclass('global_instruments') IS NOT NULL THEN
        UPDATE global_instruments
        SET is_active = FALSE,
            updated_at = NOW()
        WHERE asset_class = 'us_equity'
          AND instrument_key LIKE 'equity:%'
          AND is_active = TRUE;
    END IF;
END
$$;
