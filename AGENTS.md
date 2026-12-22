# Working in `baro`

Deterministic guardrails (`Cargo.toml` workspace lints, `scripts/check-arch`, property tests, contract tests, and `scripts/check`) enforce structure, safety, and boundaries automatically. This guide covers only the judgment calls tools cannot check.

## Visual & UX Discipline

- Follow [DESIGN.md](DESIGN.md): calm Tufte/Few baseline, hairline `─` dividers, zero nested borders (`Block::bordered()`), and sentence-case labels everywhere (no ALL-CAPS eyebrows).
- Reserve amber/coral semantic color strictly for genuine saturation, stalls, throttling, or errors—healthy baselines stay quiet.
- Keep `baro` crisp down to narrow split panes (`< 70 cols`) without wrapping or truncated panics.

## Engineering Rules

- Run `./scripts/check` before concluding any change; it is the single source of truth for the fast verification gate (`fmt`, `check-arch`, `clippy -D warnings`, `test`). Pass `./scripts/check --release` when verifying release binaries (`cargo build --release`, which CI runs on `main` pushes and `v*` tags).
- Turn recurring bugs or regressions into types, lints, `scripts/check-arch` rules, or property/contract tests first rather than adding more prose here.
- Production code must never panic (`unwrap`, `expect`, `panic!`, `todo!`, `dbg!`). Keep invalid states unrepresentable using validated newtypes in `baro-core`.
- Any `#[allow(...)]`, `#![allow(...)]`, `#[expect(...)]`, or `cfg_attr` suppression inside `crates/**/*.rs` requires an adjacent `// REASON(YYYY-MM-DD): <why>` comment; `scripts/check-arch` rejects undated suppressions.
