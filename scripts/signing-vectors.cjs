// Writes core/tests/fixtures/signing.json: what the Electron app's own signer code produces.
// Usage: node scripts/signing-vectors.cjs <saf0o checkout, compiled>
const path = require('path')
const fs = require('fs')
const root = path.resolve(process.argv[2]) // a built checkout of the tag `electron`
const compiled = (file) => require(path.join(root, 'compiled', file))
process.send = () => {}
const Worker = compiled('main/signers/hot/HotSigner/worker.js')
const { parseTypedMessage } = compiled('resources/domain/typedData.js')
const eip7702 = compiled('main/transaction/eip7702.js')
const { encryptSecret } = compiled('main/signers/hot/crypto.js')
const dep = (name) => require(require.resolve(name, { paths: [root] }))
const { HDKey } = dep('@scure/bip32')
const { computeAddress, hexlify } = dep('ethers')
const bip39 = dep('bip39')
const crypto = require('crypto')

// Deterministic, so a rerun gives the same file.
let state = 0x5af0
const next = () => (state = (Math.imul(state ^ (state >>> 15), 0x2c1b3c6d) + 0x9e3779b9) >>> 0)
const below = (n) => next() % n
const pick = (list) => list[below(list.length)]
const bytes = (n) => Buffer.from(Array.from({ length: n }, () => below(256)))
const hex = (n) => '0x' + bytes(n).toString('hex')
const quantity = (maxBytes) => '0x' + BigInt(hex(1 + below(maxBytes))).toString(16)

const worker = new Worker()
const key = Buffer.from('4c0883a69102937d6231471b5dbb6204fe5129617082792ae468d01a3f362318', 'hex')
const call = (method, ...args) => {
  let outcome
  try {
    worker[method](key, ...args, (error, result) => (outcome = error ? { error: String(error.message || error) } : { result }))
  } catch (error) {
    outcome = { error: error.message }
  }
  return outcome
}

const messages = ['0x', '0x00', '0x' + Buffer.from('hello saf0o').toString('hex'), hex(32), hex(300)].map((message) => ({
  message, ...call('signMessage', message)
}))

const transactions = []
for (let i = 0; i < 160; i++) {
  const type = pick(['0x0', '0x1', '0x2'])
  const tx = {
    type, chainId: pick(['0x1', '0xa', '0x38', '0x2105', '0xa4b1', '0x89', '0x1237', '0x7a69']),
    nonce: pick(['0x0', '0x1', '0x7f', '0x80', '0x1234']), gasLimit: pick(['0x5208', '0x1c9c380', '0xffff']),
    value: pick(['0x0', '0x1', quantity(12)]), data: pick(['0x', '0x00', '0x7f', hex(4), hex(60), hex(300)])
  }
  if (below(6)) tx.to = hex(20)
  if (type === '0x2') {
    tx.maxPriorityFeePerGas = pick(['0x0', quantity(4)])
    tx.maxFeePerGas = '0x' + (BigInt(tx.maxPriorityFeePerGas) + BigInt(quantity(5))).toString(16)
  } else tx.gasPrice = pick(['0x0', quantity(5)])
  if (type !== '0x0' && below(2)) {
    tx.accessList = Array.from({ length: below(3) }, () => ({
      address: hex(20), storageKeys: Array.from({ length: below(3) }, () => hex(32))
    }))
  }
  transactions.push({ tx, ...call('signTransaction', tx) })
}

// Random but valid type graphs, plus values that are only sometimes valid.
const value = (type, types, depth) => {
  const array = type.match(/^(.*)\[(\d*)\]$/)
  if (array) return Array.from({ length: array[2] ? Number(array[2]) : below(4) }, () => value(array[1], types, depth + 1))
  if (types[type]) {
    if (depth > 5 || !below(12)) return null
    return Object.fromEntries(types[type].map((field) => [field.name, value(field.type, types, depth + 1)]))
  }
  if (type === 'address') return pick([hex(20), hex(20), hex(20), '0x0', '0x', 'not an address', hex(21), 7, null])
  if (type === 'bool') return pick([true, false, true, false, 'true', 'false', 1, null])
  if (type === 'string') return pick(['', 'plain', 'naïve ☃ 🦊', '0x1234', '\u0000', null, 5])
  if (type === 'bytes') return pick(['0x', hex(1), hex(40), hex(5), '0x123', 'text', null])
  const size = Number(type.match(/\d+$/)?.[0] ?? 256)
  if (type.startsWith('bytes')) return pick([hex(size), hex(size), hex(size), '0x', hex(1), hex(33), 'ab', null])
  const max = 2n ** BigInt(size) - 1n
  return pick([
    '0', '1', 1, 0, '0x10', String(max), '0x' + max.toString(16), String(2n ** BigInt(size - 1) - 1n), hex(size / 8),
    String(max + 1n), '-1', -1, String(-(2n ** BigInt(size - 1))), String(-max), 1.5, 1e18, 2 ** 53 + 2, 1e25, '', ' 7 ', 'x', null, true
  ])
}
const atoms = ['address', 'bool', 'string', 'bytes', 'bytes4', 'bytes32', 'uint8', 'uint256', 'int8', 'int128', 'int256']
const typed = []
const record = (data, version) => {
  let text = JSON.stringify(data)
  let outcome
  try {
    parseTypedMessage(JSON.parse(text), version)
    outcome = call('signTypedData', { data: JSON.parse(text), version })
  } catch (error) {
    outcome = { error: error.message || String(error) }
  }
  typed.push({ version, data: text, ...outcome })
}
const DOMAIN = [
  { name: 'name', type: 'string' }, { name: 'version', type: 'string' },
  { name: 'chainId', type: 'uint256' }, { name: 'verifyingContract', type: 'address' }
]
for (let i = 0; i < 1500; i++) {
  const names = ['Mail', 'Person', 'Asset', 'B_2', 'a'].slice(0, 1 + below(5))
  const types = { EIP712Domain: DOMAIN.slice(0, below(5)) }
  names.forEach((name, index) => {
    types[name] = Array.from({ length: below(5) }, (_, field) => {
      const refs = names.slice(index + (below(8) ? 1 : 0))
      return { name: pick(['x', 'to', 'value']) + field, type: pick([...atoms, ...refs, ...refs]) + pick(['', '', '', '[]', '[2]', '[][]']) }
    })
  })
  const version = pick(['V4', 'V4', 'V3'])
  if (version === 'V3') for (const fields of Object.values(types)) for (const field of fields) field.type = field.type.replace(/\[.*$/, '')
  const primaryType = pick([names[0], names[0], names[0], 'EIP712Domain'])
  const domain = { name: 'Test', version: '1', chainId: pick([1, '0x1', '10']), verifyingContract: hex(20) }
  let message = value(names[0], types, 0) || {}
  if (!below(10)) delete message[Object.keys(message)[0]]
  record({ types, primaryType, domain, message }, version)
}
record({
  types: { EIP712Domain: DOMAIN.slice(0, 1), 'HyperliquidTransaction:Approve': [{ name: 'hash', type: 'bytes32' }] },
  primaryType: 'HyperliquidTransaction:Approve', domain: { name: 'H' }, message: { hash: hex(32) }
}, 'V4')
record({
  types: { EIP712Domain: [], A: [{ name: 'b', type: 'B$c' }], B$c: [{ name: 'x', type: 'uint256' }] },
  primaryType: 'A', domain: {}, message: { b: { x: 1 } }
}, 'V4')
for (let i = 0; i < 300; i++) {
  record(Array.from({ length: 1 + below(4) }, (_, n) => {
    const type = pick([...atoms, 'uint', 'int']) + pick(['', '', '', '[]', '[2]'])
    return { type, name: 'f' + n, value: value(type, {}, 0) }
  }), 'V1')
}

const account = computeAddress(hexlify(key))
const delegate = eip7702.EIP7702_REVOKE_DELEGATE
const ambire = '0x5A7FC11397E9a8AD41BF10bf13F22B0a63f96f6d'
const delegations = []
for (let i = 0; i < 24; i++) {
  const upgrade = i % 2 === 1
  const priority = BigInt(quantity(4))
  const input = {
    authority: account, chainId: pick([1n, 10n, 8453n, 42161n]), nonce: BigInt(pick([0, 1, 126, 127, 255, 5000])),
    gasLimit: 46000n + BigInt(below(500000)), maxPriorityFeePerGas: priority, maxFeePerGas: priority + BigInt(quantity(5)) + 1n,
    ...(upgrade && { delegate: ambire, data: pick(['0x', hex(4), hex(200)]) })
  }
  const request = upgrade ? eip7702.createEip7702UpgradeRequest(input) : eip7702.createEip7702RevokeRequest(input)
  const result = upgrade ? eip7702.signEip7702UpgradeRequest(key, request) : eip7702.signEip7702RevokeRequest(key, request)
  delegations.push({ request: { ...request, delegate: upgrade ? ambire : delegate }, result })
}

const phrase = 'test test test test test test test test test test test junk'
const seed = bip39.mnemonicToSeedSync(phrase).toString('hex')
const wallet = HDKey.fromMasterSeed(Buffer.from(seed, 'hex'))
const addresses = Array.from({ length: 100 }, (_, i) => computeAddress(hexlify(wallet.derive(`m/44'/60'/0'/0/${i}`).publicKey)))
// Written by the format's version 1 code, which only the decryption side of the app still knows.
const legacy = (text, password) => {
  const [salt, iv] = [bytes(16), bytes(16)]
  const cipher = crypto.createCipheriv('aes-256-cbc', crypto.scryptSync(password, salt, 32, { N: 32768, r: 8, p: 1, maxmem: 36_000_000 }), iv)
  return [salt, iv, Buffer.concat([cipher.update(text), cipher.final()])].map((part) => part.toString('hex')).join(':')
}
const password = 'pässword 🦊'
const { stringToKey } = compiled('main/crypt/index.js')
const secrets = {
  phrase, seed, password, addresses, id: stringToKey(addresses.join()).toString('hex'),
  invalidPhrases: ['test '.repeat(12).trim(), phrase + ' junk', phrase.toUpperCase(), 'zzz ' + phrase],
  validPhrases: Array.from({ length: 10 }, (_, i) => bip39.entropyToMnemonic(bytes(16 + 4 * (i % 5)).toString('hex')))
    .map((words) => ({ words, seed: bip39.mnemonicToSeedSync(words).toString('hex') })),
  envelope: encryptSecret(seed, password), legacy: legacy(seed, password)
}

const output = path.join(__dirname, '../core/tests/fixtures/signing.json')
const list = (rows) => '[\n' + rows.map((row) => JSON.stringify(row)).join(',\n') + '\n]'
fs.writeFileSync(output, `{"key":"${key.toString('hex')}","address":"${account}",\n"messages":${list(messages)},\n` +
  `"transactions":${list(transactions)},\n"typed":${list(typed)},\n"delegations":${list(delegations)},\n"secrets":${JSON.stringify(secrets)}}\n`)
const count = (rows) => `${rows.filter((row) => row.result).length} signed, ${rows.filter((row) => row.error).length} refused`
console.log('transactions', count(transactions), '| typed', count(typed), '| V1', count(typed.filter((row) => row.version === 'V1')))
process.exit(0)
