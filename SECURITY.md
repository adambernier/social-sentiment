# Security Policy

## Supported Versions

Security fixes are applied to the `main` branch only. Older commits and feature branches are not backported.

| Version / Branch | Supported |
| ---------------- | --------- |
| `main`           | Yes       |
| Older commits    | No        |

## Reporting a Vulnerability

Please **do not** report security vulnerabilities through public GitHub issues or pull requests.

Instead, report them privately using GitHub's Private Vulnerability Reporting flow:

1. Go to the repository's **Security** tab → **Advisories** → **Report a vulnerability**.
2. Include:
   - A clear description of the vulnerability and its potential impact.
   - Affected file(s), endpoint(s), service(s), or dependency.
   - Minimal reproduction steps or proof-of-concept.
   - Any suggested remediation if known.

We aim to acknowledge reports within **3 business days** and provide a remediation timeline or status update within **7 business days**.

## Security Architecture & Supply-Chain Controls

This repository maintains the following baseline controls:

- **Automated security scanning (`.github/workflows/aegis-ci.yml`):** Runs [`adambernier/aegis-ci`](https://github.com/adambernier/aegis-ci) (`fail-on: high`) on pull requests, pushes to `main`, and a daily 06:00 UTC CVE/KEV watchdog schedule, uploading SARIF findings to GitHub Code Scanning.
- **Pinned dependencies & CI actions:**
  - All GitHub Actions `uses:` references are pinned to immutable 40-character commit SHAs and updated via `.github/dependabot.yml`.
  - Rust builds enforce `Cargo.lock` (`--locked`), and retained Python containers (`schema-migrate`, `archive-service`) install from SHA-256 hashed lockfiles (`pip install --require-hashes`, verified by `.github/workflows/lockfiles.yml`).
- **Least-privilege runtime containers:** Rust runtime images (`Dockerfile.rust`) run as a non-root user (`uid 10001`) on `debian:trixie-slim`, and Postgres/RabbitMQ/Prometheus ports bind strictly to `127.0.0.1` in `docker-compose.yml`.
- **Admin authentication & data minimization:**
  - Administrative API endpoints verify `ADMIN_API_KEY` using constant-time byte comparison (`crates/api-service/src/admin.rs`).
  - Author identifiers ingested for per-author spam caps are truncated SHA-256 hashes (`posts.author_hash`), raw post text is pruned after 14 days by default, and analytical Parquet archives support SSE-C encryption with separated WAL-G / analytics credentials (`docs/backups-and-analytics.md`).
- **Formal verification:** The pure mathematical kernel (`crates/social-sentiment-math`) is formally verified with Kani (`.github/workflows/kani.yml`) for panic freedom, overflow/NaN safety, and numerical invariants.

## Operator Responsibilities (Out of Scope)

When self-hosting `social-sentiment`, operators are responsible for:

- Replacing all development default credentials in `.env` (`POSTGRES_PASSWORD`, `RABBITMQ_PASS`, `ADMIN_API_KEY`, `GRAFANA_ADMIN_PASSWORD`, third-party API keys, and WAL-G / SSE-C encryption keys).
- Never committing `.env` or secret key material to version control.
- Restricting host firewall rules and keeping `CORS_ALLOW_ORIGINS` scoped to trusted origins in production.
