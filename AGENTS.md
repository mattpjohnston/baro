# Working in `baro`

Deterministic guardrails (`Cargo.toml` workspace lints, `scripts/check-arch`, property tests, contract tests, and `scripts/check`) enforce structure, safety, and boundaries automatically. This guide covers only the judgment calls tools cannot check.

## Three first-class interfaces

Give the native desktop GUI, interactive terminal UI and scriptable CLI equal priority in design, implementation, documentation, packaging and verification. For each shared task, let users finish it in their chosen interface. A CLI instruction in a GUI or TUI does not complete that workflow.

Keep domain behavior, validation and persistence shared. Use native controls for the GUI, discoverable keyboard flows for the TUI and predictable noninteractive commands for the CLI. Record the outcome and checks for each affected interface. Explain genuinely interface-specific behavior, such as a tray icon or shell pipeline, in the issue or PR.

## Technology choices

Follow the [technology and target policy](PLAN.md#technology-choices-and-release-targets). Prefer current stable tools and supported native APIs. Keep upgrades separate from unrelated changes and verify affected interfaces and platforms before changing support claims.

## Visual & UX Discipline

- Keep live controls, reading columns and interaction targets stable through updates and recovery. Exercise the [visual stability checks](docs/DESIGN.md#visual-stability) when changing a live surface.

- Follow [docs/DESIGN.md](docs/DESIGN.md): calm Tufte/Few baseline, hairline `─` dividers, zero nested borders (`Block::bordered()`), and sentence-case labels everywhere (no ALL-CAPS eyebrows).
- Reserve amber/coral semantic color strictly for genuine saturation, stalls, throttling, or errors—healthy baselines stay quiet.
- Keep `baro` crisp down to narrow split panes (`< 70 cols`) without wrapping or truncated panics.

## Engineering Rules

- Run `./scripts/check` before concluding any change; it is the single source of truth for the fast verification gate (`fmt`, `check-arch`, `clippy -D warnings`, `test`). Pass `./scripts/check --release` when verifying release binaries (`cargo build --release`, which CI runs on `main` pushes and `v*` tags).
- Use `.agents/skills/verify-baro/` (via `.agents/skills/verify-baro/scripts/verify-baro`) after changes to CLI subcommands, TUI workflows, `barod` behavior, lenses, hosts, incident reports, or Linux GUI controls to drive the real built app against isolated synthetic telemetry and capture preserved evidence. Run it before you open the PR. If the change makes any of its steps wrong, update them in the same PR.
- Turn recurring bugs or regressions into types, lints, `scripts/check-arch` rules, or property/contract tests first rather than adding more prose here.
- Production code must never panic (`unwrap`, `expect`, `panic!`, `todo!`, `dbg!`). Keep invalid states unrepresentable using validated newtypes in `baro-core`.
- Any `#[allow(...)]`, `#![allow(...)]`, `#[expect(...)]`, or `cfg_attr` suppression inside `crates/**/*.rs` requires an adjacent `// REASON(YYYY-MM-DD): <why>` comment; `scripts/check-arch` rejects undated suppressions.

Read [docs/PRODUCT.md](docs/PRODUCT.md), [docs/DESIGN.md](docs/DESIGN.md), and [docs/SECURITY.md](docs/SECURITY.md) for product scope, visual bar, and threat model.
