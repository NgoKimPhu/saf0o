// The whole path of a transaction and a signature: app → review → signature → node → result.
// A web origin talks to the wallet directly here; the companion path has its own tests.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { createServer } from 'node:http'
import { createRequire } from 'node:module'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { createInterface } from 'node:readline'
import { after, before, beforeEach, test } from 'node:test'

const root = path.resolve(import.meta.dirname, '../..')
const electron = createRequire(path.join(root, 'saf0o/package.json'))
const WebSocket = electron('ws')
const { Transaction, verifyMessage, verifyTypedData, verifyAuthorization, keccak256 } = electron('ethers')

const KEY = '4c0883a69102937d6231471b5dbb6204fe5129617082792ae468d01a3f362318'
const PASSWORD = 'correct-horse'
const PAGE = 'https://app.example'
const TOKEN = '0x' + '11'.repeat(20)
const OTHER = '0x' + '22'.repeat(20)
const AMBIRE = '0x5A7FC11397E9a8AD41BF10bf13F22B0a63f96f6d'
const DELEGATED = '0xef0100' + AMBIRE.slice(2).toLowerCase()

let directory, server, wallet, socket, account
let chain, calls
const waiting = new Map()

// A tiny chain. Tests change it to make things go wrong.
const reset = () => {
  chain = { nonce: 5, balance: 10n ** 18n, block: 100, code: {}, estimate: '0x5208', refuse: null, mined: [], receipts: {}, simulate: null }
  calls = []
}
const word = (value) => BigInt(value).toString(16).padStart(64, '0')
const text = (value) => '0x' + word(32) + word(value.length) + Buffer.from(value).toString('hex').padEnd(64, '0')
const answer = (method, params) => {
  switch (method) {
    case 'eth_chainId': return '0x1'
    case 'eth_blockNumber': return '0x' + chain.block.toString(16)
    case 'eth_getBalance': return '0x' + chain.balance.toString(16)
    case 'eth_getTransactionCount': return '0x' + chain.nonce.toString(16)
    case 'eth_getCode': return chain.code[params[0].toLowerCase()] ?? '0x'
    case 'eth_feeHistory': return { oldestBlock: '0x1', baseFeePerGas: Array(3).fill('0x40'), gasUsedRatio: [0.5, 0.5], reward: [['0x3', '0x5'], ['0x3', '0x5']] }
    case 'eth_estimateGas':
      if (chain.estimate === 'fail') throw { code: 3, message: 'execution reverted: nope' }
      return chain.estimate
    case 'eth_call': return params[0].data === '0x95d89b41' ? text('USDX') : params[0].data === '0x313ce567' ? '0x' + word(6) : '0x' + word(0)
    case 'eth_simulateV1':
      if (!chain.simulate) throw { code: -32601, message: 'no such method' }
      return [{ calls: params[0].blockStateCalls[0].calls.map(chain.simulate) }]
    case 'eth_sendRawTransaction':
      if (chain.refuse) throw { code: -32000, message: chain.refuse }
      chain.mined.push(params[0])
      return keccak256(params[0])
    case 'eth_getTransactionReceipt': return chain.receipts[params[0]] ?? null
    default: throw { code: -32601, message: method }
  }
}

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
const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms))
const until = async (read, accept = Boolean, tries = 200) => {
  for (let i = 0; i < tries; i++) {
    const value = await read()
    if (accept(value)) return value
    await pause(20)
  }
  assert.fail('timed out')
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
  reset()
  directory = await mkdtemp(path.join(tmpdir(), 'saf0o-e2e-'))
  server = createServer(async (incoming, response) => {
    let body = ''
    for await (const chunk of incoming) body += chunk
    const { id, method, params } = JSON.parse(body)
    calls.push(method)
    try {
      response.end(JSON.stringify({ id, jsonrpc: '2.0', result: answer(method, params) }))
    } catch (error) {
      response.end(JSON.stringify({ id, jsonrpc: '2.0', error }))
    }
  }).listen(0, '127.0.0.1')
  await new Promise((resolve) => server.once('listening', resolve))
  wallet = await start()
  await wallet.stop()
  const file = path.join(directory, 'state.json')
  const state = JSON.parse(await readFile(file))
  for (const [id, network] of Object.entries(state.networks.ethereum)) {
    network.on = id === '1'
    network.connection.endpoints = [{ id: 'a', on: true, current: 'custom', custom: `http://127.0.0.1:${server.address().port}` }]
  }
  await writeFile(file, JSON.stringify(state))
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

test('a delegate with unexpected code is not trusted', async () => {
  chain.code[account] = DELEGATED
  chain.code[AMBIRE.toLowerCase()] = '0x6001'
  const { result } = await request('wallet_getCapabilities', [account])
  assert.deepEqual(result, { '0x1': { atomic: { status: 'unsupported' } } })
  assert.equal((await send([{ to: OTHER }], { atomicRequired: true })).error.code, 5760)
})
