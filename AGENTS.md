# AGENTS.md: hosting-api

<!-- gen-agents-md v1 managed: begin (regenerate with scripts/gen-agents-md.py) -->
Generated 2026-12-09 from engineering-standards/estate.yml.

**What this is**: Control-plane API for the hosting platform: tenant state, backup triggers, metrics. Added 2026-10-05.

| Registry | |
|---|---|
| area | infra |
| status | infra |
| crates.io | none published |
| docs tier | k |

**Canon**: validation ladder and invariants live in engineering-standards/
AGENTS.md; fleet rules in ~/.config/opencode/instructions/; key pattern
in the estate-keys skill. Dogfood before writing: `gh search code --owner WyattAu`.
<!-- gen-agents-md v1 managed: end -->

<!-- hand-authored: preserved on regeneration -->
## Hard rules

- (repo-specific rules; what would break if an agent ignored them?)

## Known traps

- (lessons that cost real debugging time)
<!-- end hand-authored -->

## Where the truth lives

| Concern | File |
|---|---|
| Contract, hard rules, known traps | `AGENTS.md` |
| Requirements | `REQUIREMENTS.md` |
| Binary and crate entry points | `crates/hosting-api/src/main.rs`, `crates/hosting-api/src/lib.rs` |
| Tenants, auth, passkeys | `crates/hosting-api/src/tenants.rs`, `crates/hosting-api/src/auth.rs`, `crates/hosting-api/src/passkeys.rs` |
| Ledger, usage, runtime metrics | `crates/hosting-api/src/ledger.rs`, `crates/hosting-api/src/usage.rs`, `crates/hosting-api/src/runtime_metrics.rs` |
| Backup and nightly jobs | `crates/hosting-api/src/backup.rs`, `crates/hosting-api/src/nightly.rs`, `crates/hosting-api/src/jobs.rs` |
| Security surface | `docs/SECURITY-SURFACE.md` |
| Metric budgets | `percentile-budgets.toml` |
