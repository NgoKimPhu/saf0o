// The whole path of a transaction and a signature: app → review → signature → node → result.
// A web origin talks to the wallet directly here; the companion path has its own tests.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { createInterface } from 'node:readline'
import { after, before, beforeEach, test } from 'node:test'

import { chain, electron, listen, listenWeb, pause, pointAt, reset, until, web, word } from './node.mjs'

const WebSocket = electron('ws')
const { AbiCoder, Interface, dnsEncode, Transaction, getCreateAddress, verifyMessage, verifyTypedData, verifyAuthorization, id } = electron('ethers')

const KEY = '4c0883a69102937d6231471b5dbb6204fe5129617082792ae468d01a3f362318'
const PASSWORD = 'correct-horse'
const PAGE = 'https://app.example'
const TOKEN = '0x' + '11'.repeat(20)
const OTHER = '0x' + '22'.repeat(20)
const AMBIRE = '0x5A7FC11397E9a8AD41BF10bf13F22B0a63f96f6d'
const DELEGATED = '0xef0100' + AMBIRE.slice(2).toLowerCase()

let directory, outside, server, wallet, socket, account
const waiting = new Map()

const start = async () => {
  const child = spawn(path.resolve(import.meta.dirname, '../target/debug/examples/headless'), [directory], { stdio: ['pipe', 'pipe', 'inherit'] })
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]()
  const read = async () => JSON.parse((await lines.next()).value)
  const { port } = await read()
  return {
    port,
    command: (line) => (child.stdin.write(`${line}\n`), read()),
    stop: () => new Promise((resolve) => (child.once('exit', resolve), child.stdin.end()))
  }
}
let next = 1
const request = (method, params, extra) => {
  const id = next++
  socket.send(JSON.stringify({ id, jsonrpc: '2.0', method, params, ...extra }))
  return new Promise((resolve) => waiting.set(id, resolve))
}
const review = () => until(() => wallet.command('review'))
const receipt = (hash, status) => ({ transactionHash: hash, status, blockHash: '0x' + '0'.repeat(64), blockNumber: '0x65', gasUsed: '0x5208', effectiveGasPrice: '0x43', logs: [] })

before(async () => {
  directory = await mkdtemp(path.join(tmpdir(), 'saf0o-e2e-'))
  server = await listen()
  outside = await listenWeb()
  wallet = await start()
  await wallet.stop()
  const file = path.join(directory, 'state.json')
  await writeFile(file, JSON.stringify(pointAt(JSON.parse(await readFile(file)), server)))
  wallet = await start()
  account = await wallet.command(`import-key ${KEY} ${PASSWORD}`)
  socket = new WebSocket(`ws://127.0.0.1:${wallet.port}/`, { headers: { origin: PAGE } })
  socket.on('message', (data) => {
    const reply = JSON.parse(data)
    waiting.get(reply.id)?.(reply)
  })
  await new Promise((resolve) => socket.once('open', resolve))
  await until(async () => (await request('eth_blockNumber')).result)
  const access = request('eth_requestAccounts')
  await until(() => wallet.command('requests'), (list) => list.length)
  await wallet.command('answer yes')
  assert.deepEqual((await access).result, [account])
})
beforeEach(reset)
after(async () => {
  socket.close()
  await wallet.stop()
  server.close()
  outside.close()
  await rm(directory, { recursive: true })
})

test('messages and typed data are signed by the account', async () => {
  const message = request('personal_sign', ['0x' + Buffer.from('hello').toString('hex'), account])
  assert.deepEqual(await review(), { text: 'hello', warnings: [] })
  assert.equal(await wallet.command('approve no'), null)
  assert.equal(verifyMessage('hello', (await message).result).toLowerCase(), account)

  const types = { Mail: [{ name: 'to', type: 'address' }] }
  const domain = { chainId: 1 }
  const data = { types: { EIP712Domain: [{ name: 'chainId', type: 'uint256' }], ...types }, primaryType: 'Mail', domain, message: { to: OTHER } }
  const typed = request('eth_signTypedData_v4', [account, JSON.stringify(data)])
  await review()
  await wallet.command('approve no')
  assert.equal(verifyTypedData(domain, types, data.message, (await typed).result).toLowerCase(), account)
})

test('a declined or withdrawn request gives no signature', async () => {
  const message = request('personal_sign', ['0x00', account])
  assert.equal((await review()).warnings.length, 0)
  await wallet.command('decline')
  assert.equal((await message).error.code, 4001)
  assert.equal(await wallet.command('review'), null)
})

test('a transaction is priced, signed, sent and followed to its receipt', async () => {
  const sent = request('eth_sendTransaction', [{ from: account, to: OTHER, value: '0x5' }])
  const { operation, problem } = await review()
  assert.equal(problem, null)
  assert.deepEqual(operation.gas_limits, [31500])
  assert.deepEqual(operation.fees, { max: '0x54', priority: '0x3' })
  assert.equal(await wallet.command('approve no'), null)
  const { result: hash } = await sent
  const tx = Transaction.from(chain.mined[0])
  assert.equal(tx.hash, hash)
  assert.deepEqual([tx.from.toLowerCase(), tx.to, tx.value, tx.nonce, tx.type, tx.maxFeePerGas], [account, OTHER, 5n, 5, 2, 0x54n])

  // The node has not counted it yet, so the next one must not reuse the nonce.
  const second = request('eth_sendTransaction', [{ to: OTHER }])
  await review()
  await wallet.command('approve no')
  assert.equal(Transaction.from(chain.mined[1]).nonce, 6)
  const hash2 = (await second).result
  chain.receipts[hash] = receipt(hash, '0x1')
  chain.receipts[hash2] = receipt(hash2, '0x0')
  chain.nonce = 7
  chain.block++
  const history = await until(() => wallet.command('history'), (list) => list.every(({ state }) => state !== 'Pending'), 1000)
  assert.deepEqual(Object.fromEntries(history.map((r) => [r.sent[0].hash, r.state])), { [hash]: 'Confirmed', [hash2]: 'Failed' })
})

test('a transaction finishes on a node that gives only the receipts of whole blocks', async () => {
  // publicnode on Arbitrum and Optimism. Without this the transaction stays pending forever.
  chain.noReceipts = true
  const sent = request('eth_sendTransaction', [{ to: OTHER, value: '0x77' }])
  await review()
  await wallet.command('approve no')
  const hash = (await sent).result
  const state = async () => (await wallet.command('history')).find((record) => record.sent[0].hash === hash).state
  assert.equal(await state(), 'Pending')
  const other = '0x' + 'ab'.repeat(32)
  Object.assign(chain.receipts, { [other]: receipt(other, '0x0'), [hash]: receipt(hash, '0x1') })
  chain.nonce = Transaction.from(chain.mined[0]).nonce + 1
  chain.block++
  await until(state, (now) => now === 'Confirmed', 1000)
})

test('a transaction finishes on publicnode when the own node answers 404 for its receipt', async () => {
  // rpc.mevblocker.io/fast. Apps that wait for the receipt got the error too.
  chain.missing = 'eth_getTransactionReceipt'
  const sent = request('eth_sendTransaction', [{ to: OTHER, value: '0x78' }])
  await review()
  await wallet.command('approve no')
  const hash = (await sent).result
  assert.match((await request('eth_getTransactionReceipt', [hash])).error?.message ?? 'null', /^null$/, 'pending is not an error')
  const state = async () => (await wallet.command('history')).find((record) => record.sent[0].hash === hash).state
  // Mined, but publicnode is a block behind: that must not look like a replaced transaction.
  let block = chain.block
  let mined = null
  web.replies['ethereum-rpc.publicnode.com'] = (_, { id, method }) => ({ id, jsonrpc: '2.0', result: method === 'eth_blockNumber' ? '0x' + block.toString(16) : mined })
  chain.nonce = Transaction.from(chain.mined[0]).nonce + 1
  chain.block++
  await pause(1500)
  assert.equal(await state(), 'Pending')
  block = chain.block
  mined = receipt(hash, '0x1')
  await until(state, (now) => now === 'Confirmed', 1000)
  assert.equal((await request('eth_getTransactionReceipt', [hash])).result.transactionHash, hash)
  delete web.replies['ethereum-rpc.publicnode.com']
})

test('nothing is signed without unlock, funds, a stable contract or the confirmation', async () => {
  chain.code[TOKEN] = '0x6001'
  chain.code[OTHER] = '0x6002'
  const approve = '0x095ea7b3' + word(OTHER) + 'f'.repeat(64)
  const sent = request('eth_sendTransaction', [{ to: TOKEN, data: approve }])
  const { operation } = await review()
  assert.match(operation.warnings.join(), /may take all your USDX/)
  assert.match(await wallet.command('approve no'), /Confirm the warnings/)
  await wallet.command('lock')
  assert.match(await wallet.command('approve confirmed'), /locked/)
  assert.equal(await wallet.command('unlock wrong-password'), false)
  assert.equal(await wallet.command(`unlock ${PASSWORD}`), true)
  chain.balance = 1n
  assert.match(await wallet.command('approve confirmed'), /Not enough balance/)
  chain.balance = 10n ** 18n
  chain.code[OTHER] = '0x6003'
  assert.match(await wallet.command('approve confirmed'), /code of an involved address changed/)
  assert.deepEqual(chain.mined, [])
  chain.code[OTHER] = '0x6002'
  assert.equal(await wallet.command('approve confirmed'), null)
  assert.match((await sent).result, /^0x/)
})

test('a failing estimate needs a gas limit from the user', async () => {
  chain.estimate = 'fail'
  chain.code[OTHER] = '0x6001'
  const sent = request('eth_sendTransaction', [{ to: OTHER, data: '0x01' }])
  const { operation, problem } = await review()
  assert.match(operation.warnings[0], /probably fail: execution reverted: nope/)
  assert.match(problem, /gas limit/)
  assert.match(await wallet.command('approve confirmed'), /gas limit/)
  await wallet.command('decline')
  assert.equal((await sent).error.code, 4001)
})

test('a refused broadcast is reported with its hash and stays watched', async () => {
  chain.refuse = 'replacement transaction underpriced'
  const sent = request('eth_sendTransaction', [{ to: OTHER, nonce: '0x32' }])
  await review()
  await wallet.command('approve no')
  const { error } = await sent
  assert.equal(error.message, chain.refuse)
  assert.equal(error.data.code, 'submission-unconfirmed')
  const record = (await wallet.command('history')).find(({ sent }) => sent[0].hash === error.data.hash)
  assert.deepEqual([record.state, record.sent[0].accepted], ['Pending', false])
})

test('speed-up and cancel reuse the nonce and pay more', async () => {
  const first = request('eth_sendTransaction', [{ to: OTHER, nonce: '0x64', value: '0x7' }])
  await review()
  await wallet.command('approve no')
  const { result } = await first
  const { id } = (await wallet.command('history')).find(({ sent }) => sent[0].hash === result)
  for (const kind of ['speed-up', 'cancel']) {
    assert.equal(await wallet.command(`replace ${id} ${kind}`), null)
    await review()
    assert.equal(await wallet.command('approve no'), null)
    await until(() => wallet.command('review'), (value) => value === null)
  }
  const [original, faster, cancel] = chain.mined.map((raw) => Transaction.from(raw))
  assert.deepEqual([faster.nonce, faster.value, faster.to], [100, 7n, original.to])
  assert.deepEqual([cancel.nonce, cancel.value, cancel.to.toLowerCase()], [100, 0n, account])
  for (const tx of [faster, cancel]) {
    assert.ok(tx.maxFeePerGas * 10n >= original.maxFeePerGas * 11n)
    assert.ok(tx.maxPriorityFeePerGas > original.maxPriorityFeePerGas)
  }
})

const send = (calls, more) => request('wallet_sendCalls', [{ version: '2.0.0', chainId: '0x1', atomicRequired: false, calls, ...more }])

test('a batch without account code runs as separate transactions when it may', async () => {
  chain.simulate = () => ({ status: '0x1', gasUsed: '0x5208', logs: [] })
  // An account that already runs unknown code cannot be upgraded.
  chain.code[account] = '0x6001'
  const sent = send([{ to: OTHER, value: '0x1' }, { to: OTHER, value: '0x2' }], { id: 'two' })
  await review()
  await wallet.command('approve confirmed')
  assert.deepEqual((await sent).result, { id: 'two' })
  const [a, b] = chain.mined.map((raw) => Transaction.from(raw))
  assert.deepEqual([b.nonce - a.nonce, a.value, b.value], [1, 1n, 2n])
  assert.equal((await request('wallet_getCallsStatus', ['two'])).result.status, 100)
  assert.equal((await send([{ to: OTHER }], { id: 'two' })).error.code, 5720)
  assert.equal((await send([{ to: OTHER }], { atomicRequired: true })).error.code, 5760)
  assert.equal((await request('wallet_getCallsStatus', ['three'])).error.code, 5730)
})

test('an atomic batch upgrades a plain account in the same transaction', async () => {
  chain.estimate = '0x10000'
  const sent = send([{ to: OTHER, value: '0x1' }, { to: OTHER, value: '0x2' }], { atomicRequired: true })
  const { operation } = await review()
  assert.match(operation.warnings.join(), /upgrades your account/)
  assert.equal(await wallet.command('approve confirmed'), null)
  assert.ok((await sent).result.id)
  const tx = Transaction.from(chain.mined[0])
  assert.deepEqual([tx.type, tx.to.toLowerCase(), tx.value], [4, account, 0n])
  const [authorization] = tx.authorizationList
  assert.deepEqual([authorization.address, authorization.chainId, authorization.nonce], [AMBIRE, 1n, BigInt(tx.nonce + 1)])
  assert.equal(verifyAuthorization(authorization, authorization.signature).toLowerCase(), account)
})

test('an account is never upgraded to code that is not the known Ambire code', async () => {
  // The authorization names only an address. Whatever code is there would control the account.
  for (const code of ['0x', '0x6001']) {
    chain.code[AMBIRE.toLowerCase()] = code
    assert.equal((await send([{ to: OTHER }, { to: OTHER }], { atomicRequired: true })).error.code, 5760)
  }
})

test('a batch can refuse the upgrade only when the app allows it', async () => {
  chain.simulate = () => ({ status: '0x1', gasUsed: '0x5208', logs: [] })
  const calls = [{ to: OTHER, value: '0x1' }, { to: OTHER, value: '0x2' }]
  const atomic = send(calls, { atomicRequired: true })
  await review()
  assert.match(await wallet.command('separately'), /cannot run as separate/)
  await wallet.command('decline')
  await atomic
  const loose = send(calls)
  assert.equal((await review()).operation.mode, 'Upgrade')
  assert.equal(await wallet.command('separately'), null)
  const { operation } = await review()
  assert.deepEqual([operation.mode, operation.gas_limits.length], ['Direct', 2])
  assert.doesNotMatch(operation.warnings.join(), /upgrades your account/)
  assert.equal(await wallet.command('approve confirmed'), null)
  assert.ok((await loose).result.id)
  assert.deepEqual(chain.mined.map((raw) => Transaction.from(raw).value), [1n, 2n])
})

test('a review can be checked again after the account got money', async () => {
  chain.balance = 1n
  const sent = request('eth_sendTransaction', [{ to: OTHER, value: '0x5' }])
  assert.match((await review()).problem, /Not enough/)
  chain.balance = 10n ** 18n
  assert.equal(await wallet.command('check-again'), null)
  assert.equal((await review()).problem, null)
  await wallet.command('decline')
  await sent
})

test('a review says when a contract gets other code, whose code answers, and what a spender may take already', async () => {
  const [proxy, fresh, logic] = ['7a', '7b', '7c'].map((byte) => '0x' + byte.repeat(20))
  chain.code[TOKEN] = '0x6001'
  chain.code[proxy] = '0x6001'
  chain.code[OTHER] = '0xef0100' + logic.slice(2)
  const upgraded = (address) => ({ address, topics: [id('Upgraded(address)'), '0x' + word(logic)], data: '0x' })
  chain.simulate = () => ({ status: '0x1', gasUsed: '0x5208', logs: [upgraded(proxy), upgraded(fresh)] })
  const look = async (tx) => {
    const sent = request('eth_sendTransaction', [tx])
    const { operation } = await review()
    await wallet.command('decline')
    await sent
    return [operation.warnings.join().toLowerCase(), operation.notes.join().toLowerCase()]
  }
  const [warnings, notes] = await look({ to: OTHER, value: '0x1' })
  assert.match(warnings, new RegExp(`replaces the code of the contract ${proxy} with ${logic}`))
  assert.doesNotMatch(warnings, new RegExp(fresh), 'a contract that this transaction creates is not replaced')
  assert.match(notes, new RegExp(`runs the code of ${logic}`))

  const approve = { to: TOKEN, data: '0x095ea7b3' + word(OTHER) + word(5) }
  assert.doesNotMatch((await look(approve))[1], /already/)
  chain.allowance = 2_500_000n
  assert.match((await look(approve))[1], /may take 2\.5 of your usdx already/)
})

test('a batch that nobody could simulate needs a yes to that', async () => {
  chain.code[account] = '0x6001'
  const calls = [{ to: OTHER, value: '0x1' }, { to: OTHER, value: '0x2' }]
  const ask = async () => {
    const sent = send(calls)
    const { operation } = await review()
    await wallet.command('decline')
    await sent
    return operation.warnings.join()
  }
  assert.match(await ask(), /could not simulate/)
  chain.simulate = () => ({ status: '0x1', gasUsed: '0x5208', logs: [] })
  assert.doesNotMatch(await ask(), /simulate/)
})

test('the user can lower an approval before signing it', async () => {
  chain.code[TOKEN] = '0x6001'
  chain.code[OTHER] = '0x6001'
  const sent = request('eth_sendTransaction', [{ to: TOKEN, data: '0x095ea7b3' + word(OTHER) + 'f'.repeat(64) }])
  assert.match((await review()).operation.warnings.join(), /may take all/)
  assert.equal(await wallet.command('limit 0 250'), null)
  assert.doesNotMatch((await review()).operation.warnings.join(), /may take all/)
  assert.equal(await wallet.command('approve confirmed'), null)
  await sent
  assert.equal(Transaction.from(chain.mined[0]).data, '0x095ea7b3' + word(OTHER) + word(250))
})

test('a delegate with unexpected code is not trusted', async () => {
  chain.code[account] = DELEGATED
  chain.code[AMBIRE.toLowerCase()] = '0x6001'
  const { result } = await request('wallet_getCapabilities', [account])
  assert.deepEqual(result, { '0x1': { atomic: { status: 'unsupported' } } })
  assert.equal((await send([{ to: OTHER }], { atomicRequired: true })).error.code, 5760)
})

test('a suggested token shows its own name and is listed after a yes', async () => {
  const { getAddress } = electron('ethers')
  const asset = { type: 'ERC20', options: { address: getAddress('0x' + 'ab'.repeat(20)), symbol: 'FAKE', decimals: 2 } }
  assert.equal((await request('wallet_watchAsset', { ...asset, type: 'ERC721' })).error.code, -32602)
  const watched = request('wallet_watchAsset', asset)
  await until(() => wallet.command('requests'), (list) => list.length)
  assert.equal(await wallet.command('answer yes'), true)
  assert.equal((await watched).result, true)
  await wallet.command('save')
  const state = JSON.parse(await readFile(path.join(directory, 'state.json')))
  assert.deepEqual(state.tokens.custom.map(({ symbol, decimals }) => [symbol, decimals]), [['USDX', 6]])
})

test('assets are listed for the connected account only', async () => {
  assert.deepEqual(Object.keys((await request('wallet_getAssets', [])).result), ['nativeCurrency', 'erc20'])
  const { result } = await request('wallet_getAssets', [{ account, chainFilter: ['0x1'], assetTypeFilter: ['native'] }])
  assert.ok(result['0x1']?.every(({ type }) => type === 'native') ?? true)
  assert.equal((await request('wallet_getAssets', [{ account: OTHER }])).error.code, 4100)
  assert.equal((await request('wallet_getAssets', [{ account, extra: 1 }])).error.code, -32602)
})

test('adding a key says what it means, and active keys are listed', async () => {
  const { keccak256, readFileSync } = { ...electron('ethers'), ...(await import('node:fs')) }
  assert.match(await wallet.command(`add-key ${account} ${OTHER}`), /does not run Ambire code/)
  // Without the real contract code nothing is trusted, so the rest needs that code.
  const file = path.resolve(import.meta.dirname, 'ambire-code.hex')
  chain.code[account] = DELEGATED
  chain.code[AMBIRE.toLowerCase()] = readFileSync(file, 'utf8').trim()
  assert.equal(keccak256(chain.code[AMBIRE.toLowerCase()]).length, 66)
  assert.equal(await wallet.command(`add-key ${account} ${OTHER}`), null)
  const { operation } = await review()
  assert.match(operation.warnings.join(), /full control/)
  await wallet.command('decline')
  chain.privileges[OTHER.slice(2)] = 1
  assert.deepEqual(await wallet.command(`keys ${account}`), [1, true])
})

test('a key added after the review stops a downgrade', async () => {
  // The contract keeps its storage: the key would control the account again after the next upgrade.
  chain.code[account] = DELEGATED
  chain.code[AMBIRE.toLowerCase()] = (await readFile(path.resolve(import.meta.dirname, 'ambire-code.hex'), 'utf8')).trim()
  assert.equal(await wallet.command(`downgrade ${account}`), null)
  assert.equal((await review()).operation.mode, 'Downgrade')
  const { keccak256, toUtf8Bytes } = electron('ethers')
  const topics = [keccak256(toUtf8Bytes('LogPrivilegeChanged(address,bytes32)')), '0x' + word('0x' + '33'.repeat(20))]
  chain.logs = [{ address: account, topics }]
  chain.privileges['33'.repeat(20)] = 1
  assert.match(await wallet.command('approve no'), /active keys/)
  assert.deepEqual(chain.mined, [])
  chain.privileges = {}
  assert.equal(await wallet.command('approve no'), null)
  assert.equal(Transaction.from(chain.mined[0]).authorizationList[0].address, '0x' + '0'.repeat(40))
})

test('an allowance is listed with its current amount and can be revoked', async () => {
  chain.code[TOKEN] = '0x6001'
  const sent = request('eth_sendTransaction', [{ to: TOKEN, nonce: '0x96', data: '0x095ea7b3' + word(OTHER) + word(500) }])
  await review()
  assert.equal(await wallet.command('approve confirmed'), null)
  assert.match((await sent).result, /^0x/)
  // The amount comes from the chain: the spender may have used a part of it.
  chain.allowance = 300n
  const [[id, status]] = await wallet.command(`allowances ${account}`)
  assert.equal(status, 'Current(300)')
  assert.equal(await wallet.command(`revoke-allowance ${account} ${id}`), null)
  const { operation } = await review()
  assert.deepEqual([operation.calls[0].to, operation.calls[0].data], [TOKEN, '0x095ea7b3' + word(OTHER) + word(0)])
  assert.deepEqual(operation.warnings, [])
  await wallet.command('decline')
  chain.allowance = 0n
  assert.match(await wallet.command(`revoke-allowance ${account} ${id}`), /no allowance/)
})

test('an ENS name counts only when it points back to the address', async () => {
  chain.ens = { 'friend.eth': OTHER }
  assert.equal(await wallet.command('resolve Friend.eth'), OTHER)
  assert.match(await wallet.command('resolve nobody.eth'), /no address/)
  const names = async () => {
    request('eth_sendTransaction', [{ to: OTHER, value: '0x1' }])
    const { operation } = await review()
    await wallet.command('decline')
    return operation.names
  }
  chain.reverse = { [OTHER]: 'friend.eth' }
  assert.deepEqual(await names(), { [OTHER]: 'friend.eth' })
  // Anyone can claim a famous name for an own address.
  chain.ens['famous.eth'] = TOKEN
  chain.reverse = { [OTHER]: 'famous.eth' }
  assert.deepEqual(await names(), {})
})

test('a name below another one is asked at the server its owner chose, but never for a stranger', async () => {
  const coder = AbiCoder.defaultAbiCoder()
  const resolver = '0x' + '0'.repeat(39) + '1'
  const lookup = new Interface(['error OffchainLookup(address, string[], bytes, bytes4, bytes)', 'function resolve(bytes, bytes)'])
  const answered = coder.encode(['bytes'], [coder.encode(['address'], [OTHER])])
  chain.ens = { 'base.eth': TOKEN }
  chain.call = {
    [resolver]: (data) => {
      if (data.startsWith('0x01ffc9a7')) return '0x' + word(1)
      // The callback gets the server's answer and what the contract wanted to remember.
      if (data.startsWith('0x11223344')) {
        assert.deepEqual([...coder.decode(['bytes', 'bytes'], '0x' + data.slice(10))], ['0xbeef', '0x77'])
        return answered
      }
      const [name] = lookup.decodeFunctionData('resolve', data)
      assert.equal(name, dnsEncode('jesse.base.eth'))
      throw { code: 3, message: 'execution reverted', data: lookup.encodeErrorResult('OffchainLookup', [resolver, ['https://10.0.0.1/{data}', 'https://gateway.example/{sender}/{data}.json'], '0xabcd', '0x11223344', '0x77']) }
    }
  }
  web.replies = { [`gateway.example/${resolver}/0xabcd.json`]: { data: '0xbeef' } }
  const asked = () => web.asked.filter(({ place }) => place.startsWith('gateway') || place.startsWith('10.'))
  web.asked.length = 0
  assert.equal(await wallet.command('resolve Jesse.base.eth'), OTHER)
  assert.equal(asked().length, 1, 'an address in the own network is never asked')

  chain.call[resolver] = (data) => {
    if (data.startsWith('0x01ffc9a7')) return '0x' + word(1)
    throw { code: 3, message: 'execution reverted' }
  }
  assert.match(await wallet.command('resolve nobody.base.eth'), /no address/)

  chain.reverse = { [OTHER]: 'jesse.base.eth' }
  request('eth_sendTransaction', [{ to: OTHER, value: '0x1' }])
  const { operation } = await review()
  await wallet.command('decline')
  assert.deepEqual([operation.names, asked().length], [{}, 1])
})

test('switching to an unconnected account offers to connect it', async () => {
  await wallet.command(`account ${OTHER}`)
  await until(() => wallet.command('requests'), (list) => list.length === 1)
  await wallet.command('answer yes')
  assert.deepEqual((await until(() => request('eth_accounts'), ({ result }) => result.length)).result, [OTHER])
  await wallet.command(`account ${account}`)
})

test('a review names the contract, explains the call and warns about a flagged address without setup', async () => {
  const target = '0x' + '5a'.repeat(20)
  const { Interface } = electron('ethers')
  const contract = new Interface(['function stake(address pool, uint256 shares)'])
  chain.code[target] = '0x60'
  await wallet.command('service-key etherscan ABCDEFGHIJKLMNOP1234')
  web.replies = {
    'sourcify.dev/server/v2/contract/1/': { match: 'match', abi: JSON.parse(contract.formatJson()), compilation: { name: 'Staking' } },
    'api.etherscan.io/v2/api': ({ action }) => ({ status: '0', message: action === 'txlist' ? 'No transactions found' : 'NOTOK', result: action === 'txlist' ? [] : 'Max rate limit reached' }),
    'extension.blocksec.com/api/v1/address-label': (_, { addresses }) => [{ address: addresses[0], label: 'Fake_Phishing1' }],
    'extension.blocksec.com/api/v1/address-risk-score': (_, { address }) => ({ address, risk: 5 })
  }
  const data = contract.encodeFunctionData('stake', [OTHER, 7])
  const sent = request('eth_sendTransaction', [{ from: account, to: target, data }])
  await review()
  const seen = await until(() => wallet.command(`insight ${target}`), (seen) => seen?.contracts.length && !seen.standing.includes('Waiting'))
  assert.match(seen.standing, /^Assessed\(Danger/)
  assert.deepEqual(seen.contracts, ['Staking'])
  assert.deepEqual(seen.calls, [['stake', [['pool', OTHER], ['shares', '7']], true]])
  await wallet.command('decline')
  assert.equal((await sent).error.code, 4001)
  web.replies = {}
  await wallet.command('set metasleuthLabels false')
  await wallet.command('service-key etherscan ')
})

test('payments from others are found, worthless ones are not, and replaced blocks take them back', async () => {
  const stranger = '0x' + '77'.repeat(20)
  const padded = (address) => '0x' + address.slice(2).padStart(64, '0')
  const transfer = (amount) => ({ address: TOKEN, topics: ['0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef', padded(stranger), padded(account)], data: '0x' + word(amount) })
  const sent = (byte, block, fields) => ({ hash: '0x' + byte.repeat(32), block, from: stranger, to: TOKEN, value: '0x0', input: '0x', logs: [], ...fields })
  assert.equal(await wallet.command('scan'), null)
  // As publicnode does on Arbitrum and Optimism.
  chain.noReceipts = true
  chain.block += 60
  chain.chain = [
    sent('c1', chain.block - 40, { to: account, value: '0x5' }),
    sent('c2', chain.block - 20, { input: '0x01', logs: [transfer(7)] }),
    sent('c3', chain.block - 10, { input: '0x01', logs: [transfer(0)] })
  ]
  assert.equal(await wallet.command('scan'), null)
  const seen = await wallet.command('seen')
  assert.deepEqual(seen.map(({ hash }) => hash.slice(0, 4)).sort(), ['0xc1', '0xc2'])
  assert.deepEqual(seen.find(({ hash }) => hash.startsWith('0xc2')).changes, [{ token: TOKEN, item: null, gain: true, amount: '0x7' }])
  chain.block += 5
  chain.fork = 1
  chain.chain = []
  assert.equal(await wallet.command('scan'), null)
  assert.deepEqual(await wallet.command('seen'), [])
})

test('answers to apps are listed until the user clears them', async () => {
  const answered = request('personal_sign', ['0x' + Buffer.from('hi').toString('hex'), account])
  await review()
  await wallet.command('decline')
  await answered
  assert.deepEqual((({ type, outcome }) => ({ type, outcome }))((await wallet.command('answers'))[0]), { type: 'sign', outcome: 'declined' })
  await wallet.command('clear-activity')
  assert.deepEqual(await wallet.command('answers'), [])
})

test('contacts move through a file, and a taken name is left out', async () => {
  const file = path.join(directory, 'contacts.json')
  const entry = (address, name) => ({ address, name, note: '', provenance: { status: 'saved' }, createdAt: 1, updatedAt: 1 })
  const { getAddress } = electron('ethers')
  const entries = [entry(getAddress(TOKEN), 'Carol'), entry(getAddress('0x' + '88'.repeat(20)), 'carol')]
  await writeFile(file, JSON.stringify({ format: 'frame-address-book', version: 2, exportedAt: new Date().toISOString(), entries }))
  assert.deepEqual(await wallet.command(`import-contacts ${file}`), { Ok: [1, 1] })
  const { importAddressBookExport } = electron('./compiled/resources/domain/addressBook/index.js')
  const exported = JSON.parse(await wallet.command('export-contacts'))
  assert.equal(importAddressBookExport({}, exported).imported, 1, 'the Electron app must be able to read it')
})

test('limits of an app refuse or warn, and a limit set during the review counts', async () => {
  const send = (value) => request('eth_sendTransaction', [{ to: OTHER, value }])
  const limits = (form) => wallet.command(`limits ${JSON.stringify(form).replaceAll(' ', '\\u0020')}`)
  const form = { block: true, contracts: '', spenders: '', coins: '0.5', tokens: `${TOKEN} 1.5`, until: '2099-12-31 18:00' }
  assert.match((await limits({ ...form, contracts: 'x' })).Err, /not an address/)
  assert.deepEqual((await limits({ ...form, tokens: '' })).Ok.coins, '0.5')

  const refused = await send('0x' + (6n * 10n ** 17n).toString(16))
  assert.equal(refused.error.code, 4100)
  const fits = send('0x5')
  await review()
  await limits({ ...form, coins: '0', tokens: '' })
  assert.match(await wallet.command('approve confirmed'), /limits/)
  await limits({ ...form, coins: '0', tokens: '', block: false })
  assert.match(await wallet.command('approve no'), /Confirm the warnings/)
  assert.equal(await wallet.command('approve confirmed'), null)
  assert.ok((await fits).result)

  // The Electron app must be able to read what is stored.
  await limits(form)
  const { DappGuardrailsSchema } = electron('./compiled/resources/domain/dappGuardrails/index.js')
  const saved = await until(async () => JSON.parse(await readFile(path.join(directory, 'state.json'))).dappGuardrails, (all) => {
    const [guard] = Object.values(Object.values(Object.values(all ?? {})[0] ?? {})[0] ?? {})
    return guard?.tokenCeilings
  }, 600)
  assert.ok(DappGuardrailsSchema.parse(saved))
  await limits(null)
})

test('a sweep sends whole balances and leaves only the fee', async () => {
  chain.held = 7n
  chain.balance = 10n ** 18n
  assert.match(await wallet.command(`sweep ${account} coin`), /another address/)
  assert.equal(await wallet.command(`sweep ${OTHER} ${TOKEN} coin`), null)
  const { operation, problem } = await review()
  assert.equal(problem, null)
  const value = BigInt(operation.calls[1].value)
  const fee = operation.gas_limits.reduce((sum, gas) => sum + BigInt(gas) * BigInt(operation.fees.max), 0n)
  assert.equal(value + fee, chain.balance, 'nothing may stay behind but the fee')
  assert.equal(await wallet.command('approve confirmed'), null)
  // The wallet may send the same signed bytes again until the node confirms them, so a repeat is not another payment.
  const [token, coin, ...more] = [...new Set(chain.mined)].map((raw) => Transaction.from(raw))
  assert.deepEqual(more, [])
  assert.deepEqual([token.to, token.data.slice(-1)], [TOKEN, '7'])
  assert.deepEqual([coin.to, coin.value], [OTHER, value])
})

test('a network from the public list is added only when its node confirms the id', async () => {
  const node = `http://127.0.0.1:${server.address().port}`
  web.replies = { 'chainlist.org/rpcs.json': [{ chainId: 77, name: 'Test net', nativeCurrency: { symbol: 'TST', decimals: 18 }, rpc: ['https://node.example'], explorers: [{ url: 'https://scan.example' }], isTestnet: true }] }
  const png = Buffer.concat([Buffer.from('89504e470d0a1a0a0000000d49484452', 'hex'), Buffer.from('0000002000000020', 'hex')])
  web.replies['scan.example/icon.png'] = png
  web.replies['scan.example/'] = Buffer.from('<link rel="icon" sizes="32x32" href="/icon.png">')
  const json = (value) => JSON.stringify(value).replaceAll(' ', '\\u0020')
  const { Ok: form } = await wallet.command('look-up 77')
  assert.deepEqual([form.name, form.nodes, form.testnet], ['Test net', 'https://node.example', true])
  assert.match(await wallet.command(`create-network ${json({ ...form, nodes: node })}`), /different chain ID/)
  chain.id = '0x4d'
  assert.equal(await wallet.command(`create-network ${json({ ...form, nodes: node })}`), null)
  assert.match(await wallet.command(`create-network ${json({ ...form, nodes: node })}`), /already/)
  // It has no icon, so it gets the one of its explorer. Ethereum has a mark, so nobody asks etherscan.io.
  const icon = await until(() => readFile(path.join(directory, 'logos/site-scan.example')).catch(() => null))
  assert.deepEqual(icon, png)
  assert.ok(!web.asked.some(({ place }) => place.startsWith('etherscan.io/')))
  assert.equal((await request('wallet_switchEthereumChain', [{ chainId: '0x4d' }])).error, undefined)

  assert.equal(await wallet.command(`change-network ${json({ ...form, name: 'Renamed', symbol: 'NEW' })}`), null)
  assert.deepEqual(Object.values(await wallet.command('network 77')).slice(1, 3), ['Renamed', 'NEW'])
  assert.equal(await wallet.command('remove-network 77'), null)
  assert.equal((await request('eth_chainId')).result, '0x1', 'its apps must land on a network that exists')
  assert.match(await wallet.command('remove-network 1'), /cannot be removed/)
})

test('Alchemy finds tokens only with a key, and the user can remove one again', async () => {
  assert.match((await wallet.command('find-tokens')).Err, /API key/)
  await wallet.command('service-key alchemy ALCHEMYKEY1234567890')
  const token = { network: 'eth-mainnet', tokenAddress: TOKEN, tokenBalance: '0x5', tokenMetadata: { symbol: 'USDX', decimals: 6 } }
  const pages = [{ data: { tokens: [token], pageKey: 'more' } }, { data: { tokens: [{ ...token, tokenAddress: OTHER, tokenBalance: '0x0' }] } }]
  web.replies = { 'api.g.alchemy.com/data/v1/ALCHEMYKEY1234567890': (_, body) => pages[body.pageKey ? 1 : 0] }
  const { Ok: [found, silent] } = await wallet.command('find-tokens')
  assert.deepEqual([found.map(({ token }) => token), silent], [[TOKEN], []])
  assert.equal(await wallet.command(`add-token ${TOKEN}`), null)
  assert.deepEqual((await wallet.command('find-tokens')).Ok[0], [], 'it is shown already')
  assert.deepEqual((await wallet.command(`remove-token ${TOKEN}`)).filter(([, address]) => address === TOKEN), [])
})

test('dRPC simulates when the node cannot, but only with a key', async () => {
  const drpc = () => web.asked.filter(({ place }) => place.startsWith('lb.drpc.org')).length
  const word32 = (value) => '0x' + word(value)
  const transfer = { address: TOKEN, topics: ['0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef', word32(OTHER), word32(account)], data: word32(9) }
  web.replies = { 'lb.drpc.org/ogrpc': ({ dkey }) => (dkey.startsWith('GOOD') ? { result: [{ calls: [{ status: '0x1', gasUsed: '0x5208', logs: [transfer] }] }] } : { error: { code: 10 } }) }
  const changes = async () => {
    const sent = request('eth_sendTransaction', [{ to: OTHER }])
    const { operation } = await review()
    await wallet.command('decline')
    await sent
    return operation.changes.map(({ amount }) => amount)
  }
  assert.deepEqual([await changes(), drpc()], [[], 0])
  await wallet.command('service-key drpc EMPTYKEY123456789012,GOODKEY1234567890123')
  assert.deepEqual([await changes(), drpc()], [['0x9'], 2])
})

test('what a transaction brings gets a price, also a token the account never held', async () => {
  const fresh = '0x' + '5a'.repeat(20)
  const topics = ['0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef', '0x' + word(OTHER), '0x' + word(account)]
  chain.simulate = () => ({ status: '0x1', gasUsed: '0x5208', logs: [{ address: fresh, topics, data: '0x' + word(9) }] })
  web.replies = { 'coins.llama.fi/prices/current': { coins: { [`ethereum:${fresh}`]: { price: 2.5 } } } }
  const sent = request('eth_sendTransaction', [{ to: OTHER }])
  assert.equal((await review()).operation.changes[0].token, fresh)
  assert.equal(await until(() => wallet.command(`price ${fresh}`), (price) => price !== null), 2.5)
  await wallet.command('decline')
  await sent
})

test('the nonce steps from the next free one, and goes back to it', async () => {
  // Higher than what the wallet itself sent before.
  chain.nonce = 1000
  const sent = request('eth_sendTransaction', [{ to: OTHER }])
  await review()
  const step = async (by) => {
    await wallet.command(`step-nonce ${by}`)
    return (await wallet.command('review')).operation.nonce
  }
  assert.deepEqual([await step(1), await step(-1), await step(-1), await step(0)], [1001, 1000, 999, null])
  await wallet.command('decline')
  await sent
})

test('a contract is created with its arguments, and the review names its address', async () => {
  assert.match(await wallet.command('deploy 0x600 0x'), /pairs/)
  assert.match(await wallet.command(`deploy 0x${'00'.repeat(49153)} 0x`), /49153 bytes/)
  assert.equal(await wallet.command('deploy 0x6001 0xAB'), null)
  const { operation } = await review()
  assert.equal(await wallet.command('approve confirmed'), null)
  const sent = Transaction.from(chain.mined[0])
  assert.deepEqual([sent.to, sent.data], [null, '0x6001ab'])
  const address = getCreateAddress(sent)
  assert.ok(operation.notes.some((note) => note.includes(address)), 'the address follows from the nonce that is signed')
})

test('the inspector explains a pasted request, and nothing can approve it', async () => {
  const paste = (value, to = '-') => wallet.command(`inspect ${(typeof value === 'string' ? value : JSON.stringify(value)).replaceAll(' ', '\\u0020')} ${to}`)
  const data = '0xa9059cbb' + word(OTHER) + word(9)
  const bare = await paste(data, TOKEN)
  assert.deepEqual([bare.operation.calls[0].to, bare.operation.tokens[TOKEN].symbol], [TOKEN, 'USDX'])
  assert.match((await paste(data)).error, /contract/)

  const stranger = '0x' + '77'.repeat(20)
  const call = { jsonrpc: '2.0', id: 1, method: 'eth_call', params: [{ from: stranger, to: TOKEN, input: data }, '0x5'] }
  const seen = await paste(call)
  assert.equal(seen.operation.account, stranger)
  assert.ok(seen.operation.notes.some((note) => /block 0x5/.test(note)))
  // Another network than any that is on: still readable, only not simulated.
  assert.ok((await paste({ to: TOKEN, data, chainId: '0x2105' })).operation.notes.some((note) => /Not simulated/.test(note)))

  const permit = {
    types: { EIP712Domain: [{ name: 'name', type: 'string' }], Permit: [{ name: 'owner', type: 'address' }, { name: 'spender', type: 'address' }, { name: 'value', type: 'uint256' }, { name: 'nonce', type: 'uint256' }, { name: 'deadline', type: 'uint256' }] },
    primaryType: 'Permit', domain: { name: 'USDX' },
    message: { owner: stranger, spender: OTHER, value: String(2n ** 256n - 1n), nonce: '0', deadline: String(2n ** 256n - 1n) }
  }
  assert.ok((await paste(permit)).warnings.length > 0)
  assert.match((await paste({ method: 'personal_sign', params: [] })).error, /personal_sign/)
  assert.deepEqual(await wallet.command('requests'), [])
  assert.equal(await wallet.command('review'), null)
})

test('source code leaves only when it is the code on chain, and its state is followed', async () => {
  const id = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa'
  const file = path.join(directory, 'build.json')
  await writeFile(file, JSON.stringify({
    id: '1', solcLongVersion: '0.8.30+commit.73712a01',
    input: { language: 'Solidity', sources: { 'src/A.sol': { content: 'contract A {}' } }, settings: { optimizer: { enabled: true, runs: 7 } } },
    output: { contracts: { 'src/A.sol': { A: { evm: { deployedBytecode: { object: '6001' } } } } } }
  }))
  const publish = (where = '-') => wallet.command(`publish ${file} ${TOKEN} src/A.sol:A ${where}`)
  const out = () => web.asked.filter(({ body }) => body.includes('contract'))
  web.asked.length = 0
  assert.match(await publish(), /no contract/)
  chain.code[TOKEN] = '0x6002'
  assert.match(await publish(), /other code/)
  chain.code[TOKEN] = '0x6001'
  assert.match(await publish('etherscan'), /API key/)
  assert.equal(out().length, 0, 'a refused publication must not send the source')

  await wallet.command('service-key etherscan ETHERSCANKEY12345678901234567890AB')
  const status = { isJobCompleted: false, verificationId: id, contract: { chainId: '1', address: TOKEN, match: null } }
  web.replies = {
    'sourcify.dev/server/v2/verify/1/': { httpStatus: 202, reply: { verificationId: id } },
    [`sourcify.dev/server/v2/verify/${id}`]: () => status,
    'api.etherscan.io/v2/api': ({ action }) => action === 'verifysourcecode'
      ? { status: '1', message: 'OK', result: 'guid12345678' }
      : { status: '1', message: 'OK', result: 'Pass - Verified' }
  }
  assert.equal(await publish('etherscan'), null)
  const [first, second] = out()
  const [sourcify, etherscan] = first.place.startsWith('sourcify') ? [first, second] : [second, first]
  assert.equal(sourcify.place, `sourcify.dev/server/v2/verify/1/${TOKEN}`)
  assert.equal(JSON.parse(sourcify.body).contractIdentifier, 'src/A.sol:A')
  const fields = new URLSearchParams(etherscan.body)
  assert.deepEqual([fields.get('compilerversion'), fields.get('runs'), fields.get('optimizationUsed')], ['v0.8.30+commit.73712a01', '7', '1'])

  const states = async () => Object.fromEntries((await wallet.command('publications'))[0].destinations.map((place) => [place.destination, place.status]))
  assert.deepEqual(await states(), { sourcify: 'checking', 'etherscan-direct': 'verified' })
  Object.assign(status, { isJobCompleted: true, contract: { ...status.contract, match: 'exact_match' }, externalVerifications: { blockscout: { explorerUrl: 'https://eth.blockscout.com/address/x' } } })
  assert.equal((await states()).sourcify, 'published')
  const [job] = await wallet.command('publications')
  assert.equal(job.destinations.find(({ destination }) => destination === 'blockscout-forwarded').explorerUrl, 'https://eth.blockscout.com/address/x')
  assert.ok(!JSON.stringify(job).includes('contract A {}'), 'the source is not stored')
})

test('a swap that loses money is pointed out, but only at prices that can be trusted', async () => {
  const [sold, bought] = ['5b', '5c'].map((byte) => '0x' + byte.repeat(20))
  const log = (address, from, to, amount) => ({ address, topics: ['0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef', '0x' + word(from), '0x' + word(to)], data: '0x' + word(amount) })
  chain.simulate = () => ({ status: '0x1', gasUsed: '0x5208', logs: [log(sold, account, OTHER, 1000e6), log(bought, OTHER, account, 500e6)] })
  const now = Math.floor(Date.now() / 1000)
  const loss = async (quote) => {
    const good = { price: 1, confidence: 0.99, timestamp: now }
    // The price is asked for once for each review, so wait until it arrived.
    const before = web.asked.length
    web.replies = { 'coins.llama.fi/prices/current': { coins: { [`ethereum:${sold}`]: good, [`ethereum:${bought}`]: { ...good, ...quote } } } }
    const sent = request('eth_sendTransaction', [{ to: OTHER }])
    await review()
    await until(() => web.asked.slice(before).some((asked) => JSON.stringify(asked).includes('llama')))
    await pause(200)
    const percent = await wallet.command('swap-loss')
    await wallet.command('decline')
    await sent
    return percent
  }
  assert.equal(await loss({}), 50)
  assert.equal(await loss({ price: 1.95 }), null)
  // A made-up price must not fake a loss.
  assert.equal(await loss({ confidence: 0.5 }), null)
  assert.equal(await loss({ timestamp: now - 3 * 60 * 60 }), null)
})

test('an account gets the ENS name it chose, also one chosen for all networks', async () => {
  const [plain, everywhere, liar] = ['a1', 'a2', 'a3'].map((byte) => '0x' + byte.repeat(20))
  const coder = AbiCoder.defaultAbiCoder()
  const text = (name) => coder.encode(['string'], [name])
  chain.ens = { 'plain.eth': plain, 'every.eth': everywhere, 'famous.eth': TOKEN, reverse: TOKEN }
  chain.reverse = { [plain]: 'plain.eth', [liar]: 'famous.eth' }
  // Only the resolver of "reverse" knows the name for all networks. The registry has no record for that address.
  const resolver = '0x' + '0'.repeat(39) + '1'
  const wild = new Interface(['function resolve(bytes, bytes)'])
  chain.call = {
    [resolver]: (data) => {
      if (data.startsWith('0x01ffc9a7')) return '0x' + word(1)
      const [name, question] = wild.decodeFunctionData('resolve', data)
      const encoded = (owner) => dnsEncode(`${owner.slice(2)}.addr.reverse`)
      const claimed = { [encoded(plain)]: 'plain.eth', [encoded(everywhere)]: 'every.eth', [encoded(liar)]: 'famous.eth' }[name]
      if (question.startsWith('0x691f3431')) return coder.encode(['bytes'], [text(claimed ?? '')])
      const address = Object.entries(chain.ens).find(([known]) => dnsEncode(known) === name)?.[1]
      return coder.encode(['bytes'], ['0x' + word(address ?? 0)])
    }
  }
  // This selects another account, so it comes after the tests that sign.
  for (const address of [plain, everywhere, liar]) await wallet.command(`account ${address}`)
  const accounts = async () => {
    const { accounts } = JSON.parse(await readFile(path.join(directory, 'state.json')))
    return accounts[plain]?.ensName && accounts[everywhere]?.ensName && accounts
  }
  const saved = await until(accounts, Boolean, 1000)
  assert.deepEqual([plain, everywhere, liar].map((address) => saved[address].ensName), ['plain.eth', 'every.eth', undefined])
})
