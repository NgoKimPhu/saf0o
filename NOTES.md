# saf0o-native

Rust + Slint rewrite of the saf0o desktop wallet. Plan: `~/.cache/saf0o-check/plans/native-migration.md`.

## Layout
- `core/`: wallet logic, no UI. `core/examples/headless.rs` drives it over stdin for tests; never give it a real profile.
- `app/`: the Slint app. `src/view.rs` turns the wallet's state into what the screens show, `src/main.rs` handles what the user
  does, `src/platform.rs` holds the Windows calls. The profile is `saf0o-native` next to the Electron app's `saf0o`.
  `saf0o-native <profile> <old profile>` overrides both folders, for tests.
- `e2e/`: `node --test e2e/*.test.mjs`. Uses the companion's real client code from `../saf0o-companion` and `ws` from `../saf0o`.
  Build the binary first: `cargo build -p saf0o-core --example headless`.

- `core/src/import.rs` copies an Electron profile (state version 77) and only reads the old one. To try it on a real profile,
  run `cargo run -p saf0o-core --example import_check <folder>` on Windows: it prints counts and writes nothing.

## Rules
- The profile JSON keeps the Electron app's `main` shape, and unknown fields are preserved.
- Protocol bytes must match the companion: `core/tests/fixtures/v3-transcript.json` is the shared fixture.
- Scan every new crate first (OSV, release at least 14 days old). Never sign with `k256` or `p256` 0.13: their
  `crypto-bigint` 0.5 has a timing leak (RUSTSEC-2026-0387).

- `scripts/pictures.sh <folder>` renders every screen. It also shows how to build on Linux without fontconfig headers.
- `e2e/app.test.mjs` uses the real window through Xvfb and xdotool. After a layout change, its click positions may need an update.
- The `backend-winit-x11` feature keeps Wayland-only crates out of the tree. It changes nothing on Windows and macOS.
- `history` is this app's own record of sent transactions. The Electron app's activity lists stay untouched beside it.

## Differences from the Electron app, on purpose
- A transaction is written to disk before it is sent. If that fails, nothing is sent.
- Malformed quantities, odd-length data and typed data with out-of-range values are refused, not repaired.
- A socket without a companion identity or a real web origin is refused in the HTTP upgrade (401), not after the first message.
- Endpoints are retried from the first one after all of them failed.

## Not ported
- Ledger and Trezor signing. Such accounts are imported but only watched.
- The local HTTP API and paired native clients (`main/api/http.ts`, `nativeAuth.ts`), dapp guardrails.
- Contract verification, contract deployment from a file, the allowance overview, editing contacts (imported ones work in Send
  and in reviews), ENS names, token import from Alchemy, chainlist lookup, dRPC simulation, the updater, start at login.
- The outbound allowlist. The hosts are fixed in the code, but nothing stops a compromised crate.
- Lattice and embedded dapp windows (owner's decision).

## Known limits
- macOS: a normal window, no global shortcut, and keys are cleared within 5 s after waking up, not before the sleep.
- Not yet tried by a person on Windows: panel position, shortcut, hiding on focus loss, tray menu, lock before sleep.
