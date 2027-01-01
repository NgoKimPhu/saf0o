# What is left to port

Owner's decisions, 2026-12-24: port **all** features, and add Ledger and Trezor (there is no device here, so test against
recorded exchanges or an emulator and say that no real device was used). Still dropped, by an earlier decision: Lattice and
embedded dapp windows. Unlisted things in the Electron app count too: the list comes from its folders, store keys and screen texts, not from
a line-by-line read. Paths are in the tag `electron`. Read the source and its entry in `PATCHES.md` first, carry security rules over as
tests, then tick the item.

## 0. Defects in what exists, found by reading the code. Fix first
- [x] Signer files the import could not read are only logged (`app/src/main.rs`, `on_import_profile`). Show them to the user.
- [x] "Browsers cannot connect" is set as `message`, but the home screen does not show `message`.
- [x] Approving a downgrade does not check again that the account has no active Ambire keys (saf0o: `assertRevocable`).
- [x] Receipts on Arbitrum and Optimism. Their default node (publicnode, without a key) refuses `eth_getTransactionReceipt` with
      -32602 "Archive requests require a personal token", but answers `eth_getBlockReceipts` (tried on 2026-12-25). So
      `Chains::receipt` asks for those when a single receipt is refused
- [x] A node that answers HTTP 404 for a receipt (reported for rpc.mevblocker.io/fast on 2027-01-01). `Chains::receipt` then asks
      publicnode, which learns the hash and the IP address. Networks that `publicnode` does not list have no such fallback
- [ ] On Windows the owner uses it since 2026-12-24. Still to try: see "Known limits" in `AGENTS.md`. Measured on
      2026-12-24 with `scripts/measure.ps1`, window open, one watched account: 8.7 MB private, 63 MB working set, 0 % CPU over
      30 s (limits: 60 MB, 0.1 % of a core). Hidden (`-Hide`): 9.2 MB private, 65 MB working set, 0 % CPU. macOS showed 0.3 % with the window open.

## 1. Daily use
- [x] Token allowances: list, refresh, revoke, clear (`main/tokenApprovals`, `app/tray/Account/Approvals`)
- [x] Contacts: add, edit, delete, save a contract from a review (`main/addressBook`, `app/dash/AddressBook`)
- [x] Contacts: import and export a file (`main/addressBook/files.ts`)
- [x] Recent recipients and look-alike address warnings (`main/recentRecipients`, `main/addressSafety`, `outboundAddressMemory`)
- [x] ENS names in Send, contacts, watched accounts and reviews (`main/nebula`, `resolveEnsName`)
- [x] ENS names that live on other servers, such as `*.base.eth` (CCIP read, wildcards). Tried with real servers. Only for a name
      the user types: reviews never ask such a server, because a stranger could learn who looks at their address
- [x] ENS names of the own accounts, also the one chosen for all networks (ENSIP-19). Other servers are asked only for accounts
      this wallet can sign for
- [x] ENS names with other letters than a-z: `core/src/names.rs`, tables from `scripts/name-tables.mjs`
- [x] Desktop notifications for finished transactions. Windows: `Shell_NotifyIconW` with an own hidden window, because Slint
      keeps its tray icon private (`main/notifications`, `transactionNotifications`)
- [x] Older activity from the imported profile, account activity from the chain (`main/accountActivity`, `activity`).
      Unlike the old app it reads balances and token logs, not every block, and it leaves out transfers of nothing (address
      poisoning). It finds coins that came by a plain payment, like the old app, not those a contract paid out
- [x] Edit a token approval amount in the review (`TransactionRequest/TxAction`)
- [x] Decoded calls and contract names in reviews (`main/reveal`, `main/contracts`). Proxies are followed through the user's node
- [x] Reputation labels, each with its setting (`main/reputation`, `etherscanReputation`, `metasleuthLabels`)
- [x] MetaSleuth on by default, as in the old app
- [x] Swap-loss warning: when every token in a review has a trusted price and it receives less than 95 % of what it sends.
      Trusted is a DefiLlama price with a confidence of 0.9, at most two hours old. It does not stop the signature
- [x] Failed batches: retry, or run the calls separately (`retryWalletCallsRequest`, `runWalletCallsSeparately`)

## 2. Hardware wallets
**No real device was used.** The USB part (`core/src/hardware/usb.rs`) compiles for Windows and Linux and never ran with a
device: an owner of one must try it first. No new crate was needed.
- [x] Ledger: accounts, derivation paths, all signature types. `e2e/ledger.test.mjs` plays the device and compares every command
      with the ones of the official library
- [x] Trezor: PIN, passphrase, typed data, EIP-7702 on firmware 2.12.5+. `e2e/devices/trezor.mjs` signs with the official
      emulators of the Safe 5, Model T (2.12.5) and One (1.14.0), which run the real firmware
- [x] Show an address on the device
- Skipped for now (owner, 2026-12-24): the Trezor Safe 7. It needs a key exchange (X25519) that no crate here offers, so it
  would need a new crate such as `x25519-dalek`
- Not there: macOS (needs IOKit and a Mac), a Trezor One with firmware from before 2019 (it has no WebUSB), names of tokens
  on the Ledger screen (Ledger's own servers would learn each transaction)

## 3. Accounts and protection
- [x] Import a keystore file (version 3; version 1 of 2015 is dropped), create a single key (`createFromKeystore`, `generatedWallet.js`)
- [x] Password strength rule: at least 8, confirm below 12 characters or digits only
- [x] Profile backup and restore (`main/profileBackup.ts`, `app/dash/Settings/Recovery`). Reads backups of the old app too
- [x] Dapp guardrails (`main/provider/dappGuardrail*.ts`, `DappGuardrailEditor`): `core/src/guard.rs`. Token amounts are typed in tokens, not base units
- [x] App details, per-app chain (`app/dash/Dapps/DappDetails`). Dropped: `mute`, because the dialogs it silences do not exist here
- [x] Outbound allowlist (`main/egress`): `core/src/web.rs`, and `clippy.toml` forbids other HTTP clients
- [x] The sweep (`main/provider/managedSweep.ts`). Dropped: `main/signatures/erc1271.ts`, which nothing in the old app calls

## 4. Networks and tokens
- [x] Add a network by hand, look one up on chainlist.org, edit, delete (`app/dash/Chains`, `main/chains`)
- [x] Token management: custom list, import from Alchemy (`app/dash/Tokens`, `main/tokenImport`). Dropped: hiding (nothing in the old app calls `omitToken`) and own names for tokens (the contract names them)
- [x] Simulation through dRPC when the node cannot simulate (`main/transaction/simulation.ts`, `simulationRpcKeys`). Only `eth_simulateV1`. Not tried with a real key
- [x] Gas price prediction on chains without a fee market (`PATCHES.md` entry 18)
- Dropped: collectibles (`app/tray/Account/Inventory`). Nothing in the old app fills that screen

## 5. Tools
- [x] Deploy a contract: `core/src/tools.rs`. The normal review shows gas, simulation and the future address
- [x] Contract verification: `core/src/publish.rs`, on Sourcify and with the user's key on Etherscan. Tested with fake services; no real contract was published
- [x] Transaction and calldata inspector: `core/src/tools.rs`. It shows the normal review, outside the queue, so nothing can approve it
- [x] Command palette (`app/dash/Command`): it is only the title bar of the old control window. Each page here has its own
- [x] Found on 2026-12-25 by comparing the texts of all screens, not only the folders: the nonce in a review, the amount of a signed
      permit, the order of RPC addresses, search in balances and contacts, declining all requests, the warning about much money
      behind a key on this computer, reset, color and icon of a network, the link to the companion, waiting requests in the
      account list, copy buttons, how a contact was checked
- [x] New, not from the old app (owner, 2026-12-25): a network without a mark or a chosen icon shows the icon of its explorer,
      `core/src/favicon.rs`. The explorer learns the user's IP address, so only networks that are on ask. Explorers behind
      Cloudflare often refuse programs (sonicscan.org, apescan.io); do not work around that, the network keeps its dot
- [x] Local HTTP API and paired native clients: `core/src/api/http.rs`, `native_auth.rs`
- [x] The arrangement of the screens: the wallet panel (`app/tray`) and the control panel beside it (`app/dash`), gas prices, the QR
      code to receive, hidden balances, logos of tokens and networks, the search in the account list, the slides between panels
      and pages, and transparency of only the background

## 6. App shell
- [x] Settings: shortcut, start at login, lock on close, show at the screen edge, interface scale, window transparency.
      On macOS the transparency fades the text too, so 100 is still readable
- [x] Hiding when the user works in another window, also during a review and when the panel never had the focus: Windows often
      gives none to a panel that a request opened. `Watch` in `app/src/main.rs`. The window library shows the panel without the
      focus, so `platform::take_focus` asks for it, except when the mouse at the screen edge opened the panel. Only a pairing code keeps the panel open
- [x] Gas price in the menu bar (`menubarGasPrice`, macOS only)
- Dropped: `colorway` (the old app has no control for it), `showLocalNameWithENS` (the wallet always shows the user's own name)
- [x] Tell the user when another app holds the shortcut
- [x] Updater: `core/src/update.rs`, `scripts/release.sh`. It reads the releases of `NgoKimPhu/saf0o`. The key is in
      `~/.config/saf0o-release/update-key.pem`. Builds without it never update
- [x] macOS: panel at the screen edge, global shortcut, lock before sleep. **Only type-checked, on Linux. Nobody ran it on a Mac.**
      The macOS workflow links it, runs the tests and takes pictures

## 7. Replace the old app (owner, 2026-12-24: "just ordinary update", no migration step for the user)
- [x] First start converts the existing `saf0o` profile by itself: no welcome question, same passwords. Keep the old files
      untouched until the owner says otherwise. Show the user only what could not be read
- [x] Same name, exe, folder and profile place as the old app, so shortcuts and the companion pairing keep working. Its files
      are in `saf0o/native` of the old profile, and the first start takes over the newest state
- [x] Every old setting is either used or listed here as dropped (compared with `main/store/state/index.ts`). Dropped, besides
      the ones above: `mute.*` (dialogs that do not exist here), `lattice*`, `hardwareDerivation` and `ledger.liveAccountLimit` (the page shows five accounts and has a "Next" button)

The switch was made on 2026-12-24, in the repo and on the owner's computer. `scripts/install.sh` kept the Electron app in
`Saf0o.electron`.

## Working notes
- Open: `cargo audit`, and so `scripts/check.sh`, fails since 2026-12-30 on `zbus` 5.19.0 (RUSTSEC-2026-0740, -0724) and `zvariant`
  5.15.1 (RUSTSEC-2026-0741). Only Linux builds use them, through `accesskit_unix`. Fixed in 5.19.2 and 5.15.2: update
  when these are 7 days old and the owner agrees.
- Order inside a feature: core with tests, `examples/headless.rs` command, `e2e/`, screen, `scripts/pictures.sh`, look at it.
- Build on Linux: `export PKG_CONFIG_PATH=$PWD/target/fontconfig` (the folder is made by `scripts/pictures.sh`).
- Full check: `scripts/check.sh`, about 45 s. It runs lint (Linux, Windows, macOS), unit tests, `e2e/` and `cargo audit` at the
  same time; only the audit needs the network. Lint has its own folders, such as `target/clippy`: the first run there compiles
  everything and takes 3 min. A change of features in a dependency rebuilds everything, over 10 min.
- Windows build and install: `scripts/install.sh`, about 8 min. Signed release: `scripts/release.sh`.
- If WSL cannot start Windows programs ("UtilAcceptVsock ... accept4 failed 110"), wait: it recovered by itself on 2026-12-24.
  Do not run `wsl --shutdown`: other sessions run here. Ask the owner.
- macOS CI: `gh workflow run macos.yml`. GitHub often has no free Mac for it (about 1 in 10 works, says the owner).
- Callbacks from the window run outside tokio. The `on!` macro in `app/src/main.rs` enters the runtime; keep it that way.
