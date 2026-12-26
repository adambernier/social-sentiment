from pathlib import Path

from schema_migrations import MIGRATIONS

MIGRATION_SQL = (
    Path(__file__).resolve().parents[1] / "schema-migrate" / "0002_global_context.sql"
).read_text()


def test_global_context_migration_is_registered_after_baseline():
    assert [migration.version for migration in MIGRATIONS] == [
        "0001_baseline",
        "0002_global_context",
        "0003_analytical_facts",
        "0004_fact_topic_labels",
        "0005_provenance_and_quality",
        "0006_analytical_constraints",
        "0007_stock_metrics_constraints",
        "0008_index_optimization",
        "0009_signal_history",
        "0010_nlp_ingestion_quality",
        "0011_earnings_calendar",
        "0012_sec_filings",
        "0013_signal_ledger",
        "0014_options_implied_vol",
        "0015_signal_ledger_meta_prob",
        "0016_us_equity_key_cleanup",
    ]


def test_schema_uses_stable_keys_and_retention_indexes():
    normalized = " ".join(MIGRATION_SQL.lower().split())

    assert "instrument_key text primary key" in normalized
    assert "primary key (instrument_key, interval, starts_at)" in normalized
    assert "global_market_bars_retention_idx" in normalized
    assert "global_event_signals_occurred_at_idx" in normalized
    assert "references tracked_symbols(symbol) on delete cascade" in normalized
    assert "provider_aliases jsonb" in normalized
    assert "unique (symbol, name)" in normalized


def test_seed_contains_the_complete_initial_universe_and_fx_orientation():
    for key in (
        "index:nikkei-225",
        "index:hang-seng",
        "index:csi-300",
        "index:taiwan-weighted",
        "index:kospi",
        "index:nifty-50",
        "fx:usd-jpy",
        "fx:usd-cnh",
        "fx:usd-krw",
        "fx:usd-twd",
        "fx:usd-inr",
        "commodity:gold",
        "commodity:brent-crude",
        "commodity:copper",
    ):
        assert f"'{key}'" in MIGRATION_SQL

    assert MIGRATION_SQL.count("'local_currency_per_usd'") == 5
    assert "ON CONFLICT (instrument_key) DO NOTHING" in MIGRATION_SQL
