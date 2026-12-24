<p align="center"><img src="app/assets/tray/48.png" alt="" width="48" /></p>

# Saf0o

A desktop EVM wallet for reviewing and signing requests from browsers and native apps. One small program in Rust and Slint.

- Clear reviews: what a transaction, approval, permit or batch does, with the expected changes from your own node.
- Encrypted accounts on your computer, watched accounts, Ledger and Trezor.
- Each app has its own account permission, network and limits.
- Browsers connect through [Saf0o Companion](https://github.com/NgoKimPhu/saf0o-companion).

**State:** made for Windows. It also builds on Linux and macOS, where it had little testing. The hardware wallets were tested with
emulators only, not with real devices. No independent audit was done. macOS cannot use hardware wallets.

## Update from the Electron version

Versions up to 0.1.13 were an Electron app, a fork of [jorphex/wren](https://github.com/jorphex/wren); its last state is the tag
`electron`. This version takes over its profile at the first start and leaves the old files as they are.

## Build

`cargo build --release -p saf0o`, with a current stable Rust. `scripts/check.sh` runs every check. More in [AGENTS.md](AGENTS.md).

Licensed under the terms in [LICENSE](LICENSE). Report security problems as [SECURITY.md](SECURITY.md) says.
