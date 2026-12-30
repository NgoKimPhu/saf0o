# AGENTS.md: saf0o desktop

A desktop EVM wallet in Rust and Slint. Start here, then `PORTING.md`. The browser extension is a separate repo,
`saf0o-companion`.

It replaced the Electron app, a fork of jorphex/wren, on 2026-12-24. That app is the tag `electron` and everything before it
in the history: `git show electron:main/index.ts`. Its `AGENTS.md` and `PATCHES.md` there explain why it did things.

## Conventions
- One topic per commit, subject prefix `saf0o: `. Each commit carries a test that fails without the change and says why.
- Push `main` after verified work without asking (owner's standing approval). Never push `upstream` or other branches.
- After verified work also do the local install: `scripts/install.sh`. The owner approved force-killing a running app for it:
  `taskkill.exe /F /IM Saf0o.exe`, exact image name only. From WSL use `/mnt/c/Windows/System32/tasklist.exe`.
- Dependency changes need the owner's approval.
- The repo is public: never commit anything private. The update key stays in `~/.config/saf0o-release/`.

## Layout
- `core/`: wallet logic, no UI. `core/examples/headless.rs` drives it over stdin for tests; never give it a real profile.
- `app/`: the Slint app. `src/view.rs` turns the wallet's state into what the screens show, `src/main.rs` handles what the user
  does, `src/platform.rs` holds the Windows calls. The profile is the folder `native` in the
  Electron app's profile `saf0o`, whose own files stay untouched. `saf0o <profile> <old profile>` overrides both folders, for tests.
- Two panels, as in the Electron app. `page` is what the wallet panel shows, `side` what the control panel beside it shows.
  `Ui::go` knows which page belongs where. On Windows the window always has the width of both, and `platform::clip` hides the
  half that is closed, because resizing it shows a wrong picture for a moment. A narrow window shows one panel over the other.
- `e2e/`: `node --test e2e/*.test.mjs`. Uses the companion's real client code from `../saf0o-companion` and `ws`, `ethers` and
  Ledger's library from `../saf0o/node_modules`, which the Electron app left there. If it is gone: `pnpm install` in a checkout of `electron`.
  Build the binary first: `cargo build -p saf0o-core --example headless`.

- `Saf0oSans-*.ttf` are cut from the Electron app's `Recursive_VF_1.085.woff2` (MONO 0, CASL 0, CRSV 0) at weights 480 and 660,
  not 400 and 600: Slint draws light text on dark without the edge correction of Windows, so it looks thinner. Widths do not change.
  For the same reason `Saf0oMono-Medium.ttf` holds the SemiBold of the Electron app's Fira Code.
- On Windows, try the program under the name `Saf0o.exe`, as it is installed: Slint names its hidden tray window after the file.
- Logos: `core/src/logos.rs` downloads those of held tokens from CoinGecko into the profile's folder `logos`. Where they are is
  the last column of `core/assets/tokens.tsv`. Marks of networks and Yearn's logos are in `app/assets`.
  Other networks show the icon of their explorer (`core/src/favicon.rs`). A new mark also needs its id in `networks::has_mark`.
- `core/src/import.rs` copies an Electron profile (state version 77) and only reads the old one. To try it on a real profile,
  run `cargo run -p saf0o-core --example import_check <folder>` on Windows: it prints counts and writes nothing.

- The account list comes from `accounts` in the state, but an import is refused because of a file in `signers`. So
  `Wallet::list_lost_keys` lists every key file without an account at each start.
- `ensName` of an account is written by `ens::follow_names`, every hour. It is the primary name on Ethereum, not every name
  that points to the address, and not a name set only on Base.
- Reset (Settings, Advanced) writes a marker file `reset`; the next start deletes the profile's own files (`core/src/backup.rs`).
  The Electron app's files stay and are not taken over again. Try it only with a throwaway profile.

## Rules
- The profile JSON keeps the Electron app's `main` shape, and unknown fields are preserved.
- Protocol names with `saf0o-native` in them are fixed: local programs use them.
- Protocol bytes must match the companion: `core/tests/fixtures/v3-transcript.json` is the shared fixture.
- Scan every new crate first (OSV, release at least 14 days old). `.cargo/config.toml` makes cargo skip versions younger than
  7 days, and `scripts/check.sh` runs `cargo audit` (`cargo install cargo-audit --locked`).
- Never sign with `k256` or `p256` 0.13: their `crypto-bigint` 0.5 has a timing leak (RUSTSEC-2026-0387). It is in `Cargo.lock`
  only through an optional feature that nothing turns on, so `.cargo/audit.toml` ignores it. Lift that when a build uses it.
- MetaSleuth's Cloudflare check refuses HTTP/1.1 and accepts HTTP/2 with the same headers: keep reqwest's `http2` feature.

- `scripts/pictures.sh <folder>` renders every screen. The `glass-*` ones are see-through over a white page: look at them after a
  change of colors. Colors come from `Theme` in `app/ui/widgets.slint`, most with a second value for a see-through window. A new raw
  `Text` on a page needs `Theme.halo` as its `stroke`; `Label` and the others have it. Slint has no text shadow.
  The script also shows how to build on Linux without fontconfig headers.
- `SAF0O_FAKE_DEVICE=<address:port>` in a debug build talks to a hardware wallet over UDP instead of USB. `e2e/ledger.test.mjs` and
  `e2e/devices/trezor.mjs` use it. The second one is not in `scripts/check.sh`: run it after changes in `core/src/hardware`.
- The command `account` of `headless.rs` also selects the account. In `e2e/signing.test.mjs` a test that uses it goes last,
  or the tests after it wait forever for a review.
- `e2e/app.test.mjs` uses the real window through Xvfb and xdotool. After a layout change, its click positions may need an update.
- The `backend-winit-x11` feature keeps Wayland-only crates out of the tree. It changes nothing on Windows and macOS.
- `history` is this app's own record of sent transactions. The Electron app's activity lists stay untouched beside it.

## Differences from the Electron app, on purpose
- A transaction is written to disk before it is sent. If that fails, nothing is sent.
- Malformed quantities, odd-length data and typed data with out-of-range values are refused, not repaired.
- A socket without a companion identity, a local program's key or a real web origin is refused in the HTTP upgrade (401), not after the first message.
- Endpoints are retried from the first one after all of them failed.

- Compared with the Electron app's `THREAT_MODEL.md` on 2026-12-25. What stays different: limits of an app survive when its access is
  revoked, a copy of a signer file with the oldest encryption is not kept, and a proxy that changes its code without the standard
  `Upgraded` event is not noticed (the Electron app compared the storage, which needs a node that allows traces).

## Not ported
See `PORTING.md`: the ordered checklist.

## Known limits
- Messages and typed data cannot be signed with an added Ambire key; transactions can. The contract accepts such a key only
  through a protected signature mode, and the app must then verify through EIP-1271.
- macOS: panel, global shortcut, lock before the sleep and menu-bar gas price are only type-checked on Linux. Nobody ran them on a Mac.
- Not yet tried by a person on Windows: panel position, shortcut, hiding on focus loss, tray menu, lock before sleep.
