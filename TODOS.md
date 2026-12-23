# TODOS

- Sign messages and typed data with an added Ambire key. Transactions work (`PATCHES.md`, "sign with an added Ambire key").
  `AmbireAccount.isValidSignature` accepts a key with privilege `0x…01` only through a protected signature mode, so this needs
  that signature format, and the app must verify through EIP-1271.
