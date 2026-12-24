// Runs the companion's own client code against the native wallet. Needs both sibling checkouts:
// saf0o-companion for the client and saf0o for the `ws` package.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { createHash, generateKeyPairSync, randomBytes, randomUUID, sign, verify } from 'node:crypto'
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { createServer, request as httpRequest } from 'node:http'
import { createRequire } from 'node:module'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { createInterface } from 'node:readline'
import { after, before, test } from 'node:test'

const root = path.resolve(import.meta.dirname, '../..')
const companion = createRequire(path.join(root, 'saf0o-companion/package.json'))
const { AuthenticatedSocket } = companion('./src/authenticated-socket')
const { CredentialStore } = companion('./src/credential-store')
const WebSocket = createRequire(path.join(root, 'saf0o/package.json'))('ws')

const CHROME = 'chrome-extension://dkbkgeampccigheoijopoaeneajeenhm'
const ACCOUNT = '0x1111111111111111111111111111111111111111'
const PAGE = 'https://app.example'
const binary = path.resolve(import.meta.dirname, '../target/debug/examples/headless')

let directory, node, wallet
const nodeCalls = []

class Memory {
  async get() { return this.value }
  async set(value) { this.value = value }
}

async function start() {
  const child = spawn(binary, [directory], { stdio: ['pipe', 'pipe', 'inherit'] })
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]()
  const read = async () => JSON.parse((await lines.next()).value)
  const { port } = await read()
  const command = (text) => (child.stdin.write(`${text}\n`), read())
  const until = async (text, accept) => {
    for (let i = 0; i < 100; i++) {
      const value = await command(text)
      if (accept(value)) return value
      await new Promise((resolve) => setTimeout(resolve, 20))
    }
    assert.fail(`timed out waiting for "${text}"`)
  }
  const stop = () => new Promise((resolve) => (child.once('exit', resolve), child.stdin.end()))
  return { port, command, until, stop }
}

const raw = (query, headers) => new WebSocket(`ws://127.0.0.1:${wallet.port}/${query}`, { headers })

class Client {
  constructor(role, storage) {
    this.store = new CredentialStore({ storage })
    const socket = raw(`?identity=frame-extension&role=${role}`, { origin: CHROME })
    this.statuses = []
    this.events = []
    this.pending = new Map()
    this.next = 1
    this.socket = new AuthenticatedSocket({
      socket, credentialStore: this.store, channelRole: role, onStatus: (status) => this.statuses.push(status)
    })
    this.opened = new Promise((resolve) => this.socket.addEventListener('open', resolve))
    this.closed = new Promise((resolve) => this.socket.addEventListener('close', resolve))
    this.socket.addEventListener('message', ({ data }) => {
      const body = JSON.parse(data)
      if (body.method === 'eth_subscription') this.events.push(body.params)
      else this.pending.get(body.id)?.(body)
    })
  }
  request(method, params = [], extra = {}) {
    const id = this.next++
    this.socket.send(JSON.stringify({ id, jsonrpc: '2.0', method, params, ...extra }))
    return new Promise((resolve) => this.pending.set(id, resolve))
  }
  page(method, params, extra) { return this.request(method, params, { __frameOrigin: PAGE, ...extra }) }
  async event(accept = () => true) {
    for (let i = 0; i < 100; i++) {
      const index = this.events.findIndex(accept)
      if (index >= 0) return this.events.splice(index, 1)[0]
      await new Promise((resolve) => setTimeout(resolve, 20))
    }
    assert.fail('no subscription event')
  }
}

const storage = new Memory()
let control, page

before(async () => {
  directory = await mkdtemp(path.join(tmpdir(), 'saf0o-e2e-'))
  node = createServer(async (request, response) => {
    let text = ''
    for await (const chunk of request) text += chunk
    const { id, method, params } = JSON.parse(text)
    nodeCalls.push(method)
    const chain = request.url === '/10' ? '0xa' : '0x1'
    const results = {
      eth_chainId: chain, eth_blockNumber: '0x10', eth_getBalance: '0x5',
      eth_getTransactionByHash: { hash: params?.[0], maxFeePerGas: '0x7' }
    }
    const reply = method in results
      ? { result: results[method] }
      : { error: { code: -32601, message: 'nope', data: '0x01' } }
    response.end(JSON.stringify({ id, jsonrpc: '2.0', ...reply }))
  }).listen(0, '127.0.0.1')
  await new Promise((resolve) => node.once('listening', resolve))

  // First run creates the profile, then its networks are pointed at the mock node.
  wallet = await start()
  await wallet.stop()
  const file = path.join(directory, 'state.json')
  const state = JSON.parse(await readFile(file))
  for (const [id, chain] of Object.entries(state.networks.ethereum)) {
    chain.on = id === '1' || id === '10'
    chain.connection.endpoints = [
      { id: 'wrong', on: true, current: 'custom', custom: `http://127.0.0.1:${node.address().port}/${id === '1' ? 10 : 1}` },
      { id: 'right', on: true, current: 'custom', custom: `http://127.0.0.1:${node.address().port}/${id}` }
    ]
  }
  await writeFile(file, JSON.stringify(state))
  wallet = await start()
})

after(async () => {
  await wallet.stop()
  node.close()
  await rm(directory, { recursive: true })
})

test('upgrades from other hosts, paths, extensions and origins are refused', async () => {
  const refused = (query, headers) => new Promise((resolve) => {
    const socket = raw(query, headers)
    socket.on('unexpected-response', (_, response) => resolve(response.statusCode))
    socket.on('open', () => resolve('open'))
    socket.on('error', () => {})
  })
  const id = '?identity=frame-extension&role=control'
  assert.equal(await refused('', { origin: PAGE, host: 'evil.example' }), 401)
  assert.equal(await refused('rpc', { origin: PAGE }), 401)
  assert.equal(await refused(id, { origin: 'chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' }), 401)
  assert.equal(await refused(id, { origin: PAGE }), 401)
  assert.equal(await refused(`${id}&role=page`, { origin: CHROME }), 401)
  assert.equal(await refused('', {}), 401)
  assert.equal(await refused('', { origin: 'null' }), 401)
})

test('a page channel cannot pair', async () => {
  const early = new Client('page', new Memory())
  await early.closed
  assert.equal(await wallet.command('pairing'), null)
})

test('pairing shows the same code on both sides and survives a reconnect', async () => {
  control = new Client('control', storage)
  const code = await wallet.until('pairing', Boolean)
  assert.equal(control.statuses.find(({ status }) => status === 'pairing').pairingCode, code)
  assert.equal(await wallet.command('pair 000000x yes'), false)
  assert.equal(await wallet.command(`pair ${code} yes`), true)
  await control.opened
  page = new Client('page', storage)
  await page.opened
  assert.equal(await wallet.command('pairing'), null)
})

test('closing the browser withdraws the pairing question', async () => {
  const other = new Client('control', new Memory())
  await wallet.until('pairing', Boolean)
  other.socket.close()
  await wallet.until('pairing', (code) => code === null)
})

test('a declined companion is not asked about again', async () => {
  const memory = new Memory()
  const first = new Client('control', memory)
  await wallet.command(`pair ${await wallet.until('pairing', Boolean)} no`)
  await first.closed
  assert.equal(first.statuses.at(-1).code, 'denied')
  const second = new Client('control', memory)
  await second.closed
  assert.equal(second.statuses.at(-1).code, 'denied')
})

test('the control channel lists networks and summons, but carries no page origin', async () => {
  for (let i = 0; i < 100; i++) {
    const { result } = await control.request('wallet_getEthereumChains')
    if (result.every((chain) => chain.connected)) break
    await new Promise((resolve) => setTimeout(resolve, 50))
  }
  const { result } = await control.request('wallet_getEthereumChains')
  // The first endpoint of each network serves the wrong chain, so this also proves failover.
  assert.deepEqual(result.map(({ chainId, connected }) => [chainId, connected]), [[1, true], [10, true]])
  assert.equal(result[0].nativeCurrency.symbol, 'ETH')
  assert.equal((await control.page('eth_chainId')).error.code, -32600)
  assert.equal((await page.request('eth_chainId')).error.code, -32600)
  assert.equal((await page.request('eth_chainId', [], { __frameOrigin: `${PAGE}/x` })).error.code, -32600)
})

test('an unapproved page sees no account and cannot sign', async () => {
  assert.equal((await page.page('personal_sign', ['0x00', ACCOUNT])).error.message, 'No Saf0o account selected')
  await wallet.command(`account ${ACCOUNT}`)
  assert.deepEqual((await page.page('eth_accounts')).result, [])
  assert.equal((await page.page('eth_coinbase')).result, null)
  assert.equal((await page.page('personal_sign', ['0x00', ACCOUNT])).error.code, 4100)
  assert.deepEqual((await page.page('wallet_getPermissions')).result, [])
})

test('visiting a page does not list it as an app', async () => {
  const probe = { __frameOrigin: 'https://visited.example', __extensionConnecting: true }
  assert.equal((await page.request('eth_chainId', [], probe)).result, '0x1')
  await wallet.command('save')
  const state = await readFile(path.join(directory, 'state.json'), 'utf8')
  assert.ok(!state.includes('visited.example'))
  assert.ok(state.includes(PAGE))
})

test('access needs one answer, reaches subscribers and can be revoked', async () => {
  const subscription = (await page.page('eth_subscribe', ['accountsChanged'])).result
  const asked = [page.page('eth_requestAccounts'), page.page('eth_requestAccounts')]
  assert.deepEqual(await wallet.until('requests', (list) => list.length), [PAGE])
  await wallet.command('answer yes')
  for (const answer of asked) assert.deepEqual((await answer).result, [ACCOUNT])
  assert.deepEqual(await page.event(), { subscription, result: [ACCOUNT] })
  const [permission] = (await page.page('wallet_getPermissions')).result
  assert.equal(permission.invoker, PAGE)
  assert.deepEqual(permission.caveats[0].value.chains, ['0x1', '0xa'])
})

test('node calls pass through, signing calls never do', async () => {
  assert.equal((await page.page('eth_getBalance', [ACCOUNT, 'latest'])).result, '0x5')
  assert.equal((await page.page('eth_getTransactionByHash', ['0x1'])).result.gasPrice, '0x7')
  assert.deepEqual((await page.page('eth_nope')).error, { code: -32601, message: 'nope', data: '0x01' })
  nodeCalls.length = 0
  for (const method of ['eth_signTransaction', 'personal_unlockAccount']) {
    assert.equal((await page.page(method)).error.code, 4200)
  }
  assert.deepEqual(nodeCalls.filter((method) => method !== 'eth_blockNumber'), [])
})

test('switching chains notifies the page', async () => {
  await page.page('eth_subscribe', ['chainChanged'])
  assert.equal((await page.page('wallet_switchEthereumChain', [{ chainId: '0xa' }])).result, null)
  assert.equal((await page.event()).result, '0xa')
  assert.equal((await page.page('eth_chainId')).result, '0xa')
  assert.equal((await page.page('eth_chainId', [], { chainId: '0x1' })).result, '0x1')
  assert.equal((await page.page('wallet_switchEthereumChain', [{ chainId: '0x89' }])).error.code, 4901)
  assert.equal((await page.page('wallet_switchEthereumChain', [{ chainId: '0x539' }])).error.code, 4902)
  assert.equal((await page.page('eth_chainId', [], { chainId: '0x01' })).error.code, -32602)
})

test('an unsubscribed topic stays silent and foreign ids are not ours to cancel', async () => {
  const { result } = await page.page('eth_subscribe', ['chainsChanged'])
  assert.equal((await page.page('eth_unsubscribe', ['0x1234'])).result, false)
  assert.equal((await page.page('eth_unsubscribe', [result])).result, true)
  page.events.length = 0
  await wallet.command('chain 10 off')
  await page.page('net_version', [], { chainId: '0x1' })
  assert.deepEqual(page.events, [])
  assert.equal((await page.page('eth_getBalance')).error.code, 4901)
  await wallet.command('chain 10 on')
})

test('leaving the page withdraws its open request', async () => {
  await wallet.command('account 0x2222222222222222222222222222222222222222')
  // The wallet offers the new account to the open page by itself. That question does not belong to the visitor.
  await wallet.until('requests', (list) => list.length === 1)
  await wallet.command('answer no')
  const visitor = new Client('page', storage)
  await visitor.opened
  visitor.page('eth_requestAccounts')
  await wallet.until('requests', (list) => list.length === 1)
  visitor.socket.close()
  await wallet.until('requests', (list) => list.length === 0)
})

test('Never is remembered for that account', async () => {
  const asked = page.page('eth_requestAccounts')
  await wallet.until('requests', (list) => list.length === 1)
  await wallet.command('answer never')
  assert.equal((await asked).error.code, 4001)
  assert.equal((await page.page('eth_requestAccounts')).error.code, 4001)
  assert.deepEqual(await wallet.command('requests'), [])
})

test('trust and access survive a restart, and revoking ends both', async () => {
  await wallet.command(`account ${ACCOUNT}`)
  await wallet.command('save')
  await wallet.stop()
  wallet = await start()
  page = new Client('page', storage)
  await page.opened
  assert.deepEqual((await page.page('eth_accounts')).result, [ACCOUNT])
  assert.equal(await wallet.command('revoke-companions'), 1)
  assert.equal((await page.closed).reason, 'Extension credential revoked')
  const again = new Client('page', storage)
  await again.closed
})

const post = async (route, body, headers = {}) => {
  const response = await fetch(`http://127.0.0.1:${wallet.port}${route}`, {
    method: 'POST', headers, body: typeof body === 'string' ? body : JSON.stringify(body)
  })
  return { status: response.status, headers: response.headers, body: await response.json() }
}
const rpc = (method, params = [], extra = {}) => ({ id: 1, jsonrpc: '2.0', method, params, ...extra })
// Node's fetch lets a program set Origin. A browser sets it itself.
const web = async (method, params, extra) => (await post('/', rpc(method, params, extra), { origin: PAGE })).body

// A local program written from the protocol alone. It shares no code with the wallet.
class LocalApp {
  constructor() {
    const { publicKey, privateKey } = generateKeyPairSync('ec', { namedCurve: 'P-256' })
    const { x, y } = publicKey.export({ format: 'jwk' })
    this.publicKey = { kty: 'EC', crv: 'P-256', x, y, ext: true, key_ops: ['verify'] }
    this.key = { key: privateKey, dsaEncoding: 'ieee-p1363' }
    this.hello = { installationId: randomUUID(), publicKey: this.publicKey, clientNonce: randomBytes(32).toString('base64url') }
  }
  sign(text) { return sign('sha256', Buffer.from(text), this.key).toString('base64url') }
  answer({ desktop, transcript, signature }) {
    const text = `saf0o-companion-auth-v3\0${JSON.stringify(transcript)}`
    const desktopKey = { key: desktop.publicKey, format: 'jwk', dsaEncoding: 'ieee-p1363' }
    assert.ok(verify('sha256', Buffer.from(text), desktopKey, Buffer.from(signature, 'base64url')))
    const response = { ...transcript, role: 'client-response' }
    return {
      protocol: transcript.protocol, version: 3, step: 'prove', transcript: response,
      signature: this.sign(`saf0o-companion-auth-v3\0${JSON.stringify(response)}`)
    }
  }
  proof(route, body) {
    const proof = {
      protocol: 'saf0o-companion-auth', version: 3, role: 'rpc', sessionId: this.sessionId,
      requestNonce: randomBytes(32).toString('base64url'), expiresAt: Date.now() + 20_000, path: route,
      bodySha256: createHash('sha256').update(body).digest('hex')
    }
    return { ...proof, signature: this.sign(`saf0o-native-request-v3\0${JSON.stringify(proof)}`) }
  }
  async connect() {
    const { body } = await post('/native/v3/challenge', this.hello)
    const done = await post('/native/v3/prove', this.answer(body))
    this.sessionId = done.body.sessionId
    return { code: body.pairingCode, ...done }
  }
  header(body) {
    const proof = JSON.stringify(this.proof('/native/v3/rpc', body))
    return { 'x-saf0o-native-proof': Buffer.from(proof).toString('base64url') }
  }
  async call(method, params, extra) {
    const body = JSON.stringify(rpc(method, params, extra))
    return (await post('/native/v3/rpc', body, this.header(body))).body
  }
}

test('plain HTTP serves web pages only, with the permissions of their origin', async () => {
  assert.equal((await post('/', rpc('eth_chainId'))).status, 401)
  assert.equal((await post('/', rpc('eth_chainId'), { origin: 'null' })).status, 401)
  assert.equal((await post('/other', rpc('eth_chainId'), { origin: PAGE })).status, 404)
  assert.equal((await post('/', '{', { origin: PAGE })).status, 400)
  assert.equal((await post('/', 'x'.repeat(1024 * 1024 + 1), { origin: PAGE })).status, 413)
  // The page was given access through the companion. Over HTTP it is another client.
  assert.deepEqual((await web('eth_accounts')).result, [])
  assert.equal((await web('personal_sign', ['0x00', ACCOUNT])).error.code, 4100)
  const answer = await post('/', rpc('eth_chainId'), { origin: PAGE })
  assert.equal(answer.headers.get('access-control-allow-origin'), '*')
  assert.equal(answer.body.result, '0x1')
  const preflight = await fetch(`http://127.0.0.1:${wallet.port}/`, { method: 'OPTIONS', headers: { origin: PAGE } })
  assert.equal(preflight.status, 200)
})

test('HTTP refuses a rebound host and reads a body sent in chunks', async () => {
  const send = (headers, chunks) => new Promise((resolve, reject) => {
    const request = httpRequest({ port: wallet.port, host: '127.0.0.1', method: 'POST', headers }, (response) => {
      let text = ''
      response.on('data', (data) => { text += data }).on('end', () => resolve([response.statusCode, JSON.parse(text)]))
    })
    request.on('error', reject)
    for (const chunk of chunks) request.write(chunk)
    request.end()
  })
  const text = JSON.stringify(rpc('eth_chainId'))
  assert.equal((await send({ origin: PAGE, host: 'evil.example' }, [text]))[0], 421)
  const [status, body] = await send({ origin: PAGE }, [text.slice(0, 9), text.slice(9)])
  assert.deepEqual([status, body.result], [200, '0x1'])
})

test('HTTP clients fetch their events, and only their own', async () => {
  const { result } = await web('eth_subscribe', ['chainChanged'], { pollId: 'tab-1' })
  assert.deepEqual((await web('eth_pollSubscriptions', ['tab-1', 'immediate'])).result, [])
  const waiting = web('eth_pollSubscriptions', ['tab-1'])
  const other = web('eth_pollSubscriptions', ['tab-2', 'immediate'])
  await web('wallet_switchEthereumChain', [{ chainId: '0xa' }])
  const [event] = (await waiting).result.map((text) => JSON.parse(text))
  assert.deepEqual(event.params, { subscription: result, result: '0xa' })
  assert.deepEqual((await other).result, [])
  assert.equal((await web('eth_subscribe', ['chainChanged'])).error.code, -32602)
  assert.equal((await web('eth_unsubscribe', [result], { chainId: '0x1' })).result, true)
  assert.equal((await web('eth_unsubscribe', [result], { chainId: '0x1' })).result, false)
})

test('a local program pairs once and signs each request', async () => {
  const app = new LocalApp()
  const paired = app.connect()
  const code = await wallet.until('pairing', Boolean)
  await wallet.command(`pair ${code} yes`)
  const { status, code: shown } = await paired
  assert.deepEqual([status, shown], [200, code])
  assert.equal((await app.call('eth_chainId')).result, '0x1')
  assert.equal((await app.call('personal_sign', ['0x00', ACCOUNT])).error.code, 4100)

  const body = JSON.stringify(rpc('eth_chainId'))
  const header = app.header(body)
  assert.equal((await post('/native/v3/rpc', body, header)).status, 200)
  assert.equal((await post('/native/v3/rpc', body, header)).status, 401, 'a copied request must not work twice')
  assert.equal((await post('/native/v3/rpc', body.replace('chainId', 'accounts'), app.header(body))).status, 401)
  assert.equal((await post('/native/v3/rpc', body)).status, 401)
  assert.equal((await post('/native/v3/rpc', body, { ...app.header(body), origin: PAGE })).status, 403)

  const known = await app.connect()
  assert.equal(known.status, 200)
  assert.equal(await wallet.command('pairing'), null)
  const thief = new LocalApp()
  const { body: challenge } = await post('/native/v3/challenge', app.hello)
  assert.equal((await post('/native/v3/prove', thief.answer(challenge))).status, 401)

  // The same key over a WebSocket.
  const socket = raw('?identity=saf0o-native&role=rpc&version=3', {})
  const closed = new Promise((resolve) => socket.once('close', (_, reason) => resolve(String(reason))))
  const next = () => new Promise((resolve) => socket.once('message', (data) => resolve(JSON.parse(data))))
  const say = (step) => { const reply = next(); socket.send(JSON.stringify({ type: 'saf0o-native-auth', version: 3, ...step })); return reply }
  await new Promise((resolve) => socket.once('open', resolve))
  const done = await say(app.answer(await say({ step: 'hello', ...app.hello })))
  assert.equal(done.step, 'authenticated')
  app.sessionId = done.sessionId
  const reply = next()
  socket.send(JSON.stringify({
    type: 'saf0o-native-rpc', version: 3, proof: app.proof('/native/v3/ws', body),
    payloadBase64: Buffer.from(body).toString('base64url')
  }))
  assert.equal((await reply).result, '0x1')

  assert.equal(await wallet.command('revoke-local-apps'), 1)
  assert.equal(await closed, 'Native credential revoked')
  assert.equal((await post('/native/v3/rpc', body, app.header(body))).status, 401)
})

test('a program that stops waiting withdraws the pairing question', async () => {
  const app = new LocalApp()
  const { body } = await post('/native/v3/challenge', app.hello)
  const leave = new AbortController()
  const asked = fetch(`http://127.0.0.1:${wallet.port}/native/v3/prove`, {
    method: 'POST', body: JSON.stringify(app.answer(body)), signal: leave.signal
  }).catch(() => {})
  await wallet.until('pairing', Boolean)
  leave.abort()
  await asked
  await wallet.until('pairing', (code) => code === null)
})
