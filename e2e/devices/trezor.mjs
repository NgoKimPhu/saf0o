// Signs with the official Trezor emulators, which run the real firmware, and checks every signature with ethers.
// Not part of `scripts/check.sh`, because the emulators are large downloads. No real device is involved.
//
// Usage: node e2e/devices/trezor.mjs <emulator file>...
// Get them from https://data.trezor.io/dev/firmware/releases/emulators-new/, for example
// T2T1/trezor-emu-core-T2T1-v2.12.5 and T1B1/trezor-emu-legacy-T1B1-v1.14.0. SAF0O_LIBRARIES names a folder with
// libraries they miss. The Trezor One hangs under WSL in `sync()`: preload a library where that does nothing.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import dgram from 'node:dgram'
import { mkdtemp, readFile, rename, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { createInterface } from 'node:readline'

import { chain, electron, listen, listenWeb, pause, pointAt, reset, until, web } from '../node.mjs'

const WebSocket = electron('ws')
const { HDNodeWallet, Mnemonic, Transaction, verifyAuthorization, verifyMessage, verifyTypedData } = electron('ethers')

const WORDS = Array(12).fill('all').join(' ')
const TOKEN = '0x' + '11'.repeat(20)
const AMBIRE = '0x5A7FC11397E9a8AD41BF10bf13F22B0a63f96f6d'
// The next one is for the buttons. Two runs at once need different ones, but the Trezor One knows only these.
const PORT = Number(process.env.SAF0O_TREZOR_PORT ?? 21324)
const root = path.resolve(import.meta.dirname, '../..')

// ---- just enough of the wire format to set the emulator up and press its buttons
const varint = (value) => (value > 127 ? [(value & 127) | 128, ...varint(value >>> 7)] : [value])
const number = (field, value) => [...varint(field << 3), ...varint(value)]
const text = (field, value) => [...varint((field << 3) | 2), ...varint(Buffer.byteLength(value)), ...Buffer.from(value)]
const connect = async (port) => {
  const socket = dgram.createSocket('udp4')
  await new Promise((resolve) => socket.connect(port, '127.0.0.1', resolve))
  const packets = []
  let wake = () => {}
  socket.on('message', (packet) => (packets.push(packet), wake()))
  socket.on('error', () => {})
  const next = async (ms) => {
    if (!packets.length) await Promise.race([new Promise((resolve) => (wake = resolve)), pause(ms)])
    return packets.shift()
  }
  const send = (kind, body = []) => {
    const head = Buffer.alloc(8)
    head.write('##')
    head.writeUInt16BE(kind, 2)
    head.writeUInt32BE(body.length, 4)
    const data = Buffer.concat([head, Buffer.from(body)])
    for (let at = 0; at < data.length; at += 63) {
      const packet = Buffer.alloc(64)
      packet[0] = 0x3f
      data.copy(packet, 1, at, at + 63)
      socket.send(packet)
    }
  }
  const call = async (kind, body, ms = 5000) => {
    send(kind, body)
    for (;;) {
      const packet = await next(ms)
      if (!packet) throw new Error(`no answer to message ${kind}`)
      if (packet.subarray(0, 3).toString() !== '?##') continue
      const answer = packet.readUInt16BE(3)
      const parts = [packet.subarray(9)]
      for (let left = packet.readUInt32BE(5) - 55; left > 0; left -= 63) parts.push((await next(ms)).subarray(1))
      if (answer === 3) throw new Error(`message ${kind} failed: ${packet.subarray(9).toString().replace(/[^ -~]/g, '')}`)
      if (answer !== 26) return Buffer.concat(parts)
      send(27)
    }
  }
  return { call, send, close: () => socket.close() }
}

const typed = {
  types: {
    EIP712Domain: [{ name: 'name', type: 'string' }, { name: 'chainId', type: 'uint256' }, { name: 'verifyingContract', type: 'address' }],
    Person: [{ name: 'name', type: 'string' }, { name: 'wallets', type: 'address[]' }],
    Mail: [{ name: 'from', type: 'Person' }, { name: 'to', type: 'Person[2]' }, { name: 'change', type: 'int16' }, { name: 'id', type: 'bytes4' }, { name: 'raw', type: 'bytes' }, { name: 'urgent', type: 'bool' }, { name: 'amount', type: 'uint96' }]
  },
  primaryType: 'Mail',
  domain: { name: 'Mail', chainId: 1, verifyingContract: TOKEN },
  message: { from: { name: 'Ann', wallets: [TOKEN, AMBIRE] }, to: [{ name: 'Bö', wallets: [] }, { name: 'Cy', wallets: [TOKEN] }], change: -300, id: '0x01020304', raw: '0xdeadbeef00', urgent: true, amount: '123456789012345678901' }
}

const run = async (emulator) => {
  const one = path.basename(emulator).includes('T1B1')
  const folder = await mkdtemp(path.join(tmpdir(), 'saf0o-trezor-'))
  const env = { ...process.env, SDL_VIDEODRIVER: 'dummy', SDL_AUDIODRIVER: 'dummy', TREZOR_PROFILE_DIR: folder, TREZOR_UDP_PORT: String(PORT) }
  // The files name a loader that exists only where they were built.
  const libraries = [process.env.SAF0O_LIBRARIES, '/usr/lib/x86_64-linux-gnu'].filter(Boolean).join(':')
  const options = one ? [] : ['-O0', '-X', 'heapsize=20M', '-m', 'main']
  const device = spawn('/lib64/ld-linux-x86-64.so.2', ['--library-path', libraries, path.resolve(emulator), ...options], { cwd: folder, env, stdio: ['ignore', 'pipe', 'pipe'] })
  process.once('exit', () => device.kill('SIGKILL'))
  let log = ''
  for (const stream of [device.stdout, device.stderr]) stream.on('data', (data) => (log = (log + data).slice(-3000)))
  const server = await listen()
  const fakeWeb = await listenWeb()
  let wallet, debug, press, socket
  try {
    const wire = await connect(PORT)
    await until(() => wire.call(0, [], 500).catch(() => false))
    debug = await connect(PORT + 1)
    press = setInterval(() => debug.send(100, number(1, 1)), 250)
    await wire.call(5).catch(() => {})
    await wire.call(0)
    await wire.call(13, [...text(1, WORDS), ...number(7, 1), ...text(6, 'test')])
    if (!one) await wire.call(25, number(10, 1))
    wire.close()

    process.env.SAF0O_FAKE_DEVICE = `127.0.0.1:${PORT}`
    const profile = path.join(folder, 'profile')
    const start = async () => {
      const child = spawn(path.join(root, 'target/debug/examples/headless'), [profile], { stdio: ['pipe', 'pipe', 'inherit'] })
      const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]()
      const read = async () => JSON.parse((await lines.next()).value)
      const { port } = await read()
      const command = (line) => (child.stdin.write(`${line}\n`), read())
      return { port, command, stop: () => new Promise((resolve) => (child.once('exit', resolve), child.stdin.end())) }
    }
    wallet = await start()
    await wallet.stop()
    const file = path.join(profile, 'state.json')
    await writeFile(file, JSON.stringify(pointAt(JSON.parse(await readFile(file)), server)))
    wallet = await start()

    const key = (at) => HDNodeWallet.fromMnemonic(Mnemonic.fromPhrase(WORDS), at)
    const { Ok: accounts, Err } = await wallet.command("device-accounts trezor 44'/60'/0'/0/7 0")
    assert.equal(Err, undefined)
    assert.deepEqual(accounts.map(([, address]) => address), [0, 1, 2, 3, 4].map((index) => key(`m/44'/60'/0'/0/${index}`).address.toLowerCase()))
    const [place, account] = accounts[1]
    await wallet.command(`add-device-account trezor ${place} ${account}`)
    assert.equal(await wallet.command(`show-on-device ${account}`), null)
    console.log('  accounts, address on the device')

    socket = new WebSocket(`ws://127.0.0.1:${wallet.port}`, { headers: { origin: 'https://app.example' } })
    const waiting = new Map()
    socket.on('message', (data) => { const answer = JSON.parse(data); waiting.get(answer.id)?.(answer) })
    await new Promise((resolve, reject) => (socket.once('open', resolve), socket.once('error', reject)))
    let id = 0
    const ask = (method, params = []) => new Promise((resolve) => (waiting.set(++id, resolve), socket.send(JSON.stringify({ jsonrpc: '2.0', id, method, params }))))
    const allowed = ask('eth_requestAccounts')
    await until(() => wallet.command('requests'), (list) => list.length)
    await wallet.command('answer yes')
    await allowed
    const sign = async (method, params) => {
      const answer = ask(method, params)
      await until(() => wallet.command('requests'), (list) => list.length)
      const problem = await wallet.command('approve confirmed')
      if (problem) await wallet.command('decline')
      return { problem, result: (await answer).result }
    }

    const long = '0x' + 'ab'.repeat(3000)
    const access = [{ address: TOKEN, storageKeys: ['0x' + '01'.repeat(32), '0x' + '02'.repeat(32)] }]
    for (const [name, tx] of Object.entries({
      plain: { to: TOKEN, value: '0x2386f26fc10000' },
      long: { to: TOKEN, data: long },
      access: { to: TOKEN, data: '0x01', accessList: access },
      create: { data: '0x6001600155' },
      legacy: { to: TOKEN, value: '0x1', data: long }
    })) {
      chain.mined = []
      // Without a base fee the network has only the old format.
      chain.baseFee = name === 'legacy' ? '0x0' : '0x40'
      const { problem } = await sign('eth_sendTransaction', [{ from: account, ...tx }])
      assert.equal(problem, null, name)
      const sent = chain.mined.map((raw) => Transaction.from(raw)).sort((a, b) => b.nonce - a.nonce)[0]
      assert.equal(sent.type, name === 'legacy' ? 0 : 2)
      assert.deepEqual([sent.from.toLowerCase(), sent.to, sent.data], [account, tx.to ?? null, tx.data ?? '0x'], name)
      console.log(`  transaction: ${name}`)
    }
    chain.baseFee = '0x40'
    const message = 'Hello\nTrezor ✓'
    const signed = await sign('personal_sign', ['0x' + Buffer.from(message).toString('hex'), account])
    assert.equal(signed.problem, null)
    assert.equal(verifyMessage(message, signed.result).toLowerCase(), account)
    console.log('  message')
    const data = await sign('eth_signTypedData_v4', [account, JSON.stringify(typed)])
    assert.equal(data.problem, null)
    const { EIP712Domain, ...types } = typed.types
    assert.equal(verifyTypedData(typed.domain, types, typed.message, data.result).toLowerCase(), account)
    console.log('  typed data')

    // The device signs only what it holds the key for: this account is of another phrase.
    await wallet.command(`add-device-account trezor ${place} ${TOKEN}`)
    assert.match(await wallet.command(`show-on-device ${TOKEN}`), /holds other accounts/)
    await wallet.command(`add-device-account trezor ${place} ${account}`)

    // The app in use was offered the other account.
    await until(() => wallet.command('requests'), (list) => list.length)
    await wallet.command('answer no')

    chain.code[AMBIRE.toLowerCase()] = (await readFile(path.join(root, 'e2e/ambire-code.hex'), 'utf8')).trim()
    chain.mined = []
    const upgrade = await wallet.command(`upgrade 1 ${account}`)
    assert.equal(upgrade, null)
    const problem = await wallet.command('approve confirmed')
    if (one) assert.match(problem, /firmware 2.12.5/)
    else {
      assert.equal(problem, null)
      const sent = chain.mined.map((raw) => Transaction.from(raw)).sort((a, b) => b.nonce - a.nonce)[0]
      const [authorization] = sent.authorizationList
      assert.deepEqual([sent.type, sent.from.toLowerCase(), sent.data, authorization.address], [4, account, '0x', AMBIRE])
      assert.equal(verifyAuthorization(authorization, authorization.signature).toLowerCase(), account)
    }
    console.log(`  upgrade${one ? ' refused' : ''}`)

    // With a passphrase the same device holds other accounts.
    const again = await connect(PORT)
    await again.call(0)
    await again.call(25, number(3, 1))
    again.close()
    await wallet.command('lock')
    await wallet.command('device-answer sésame')
    const { Ok: hidden } = await wallet.command("device-accounts trezor 44'/60'/0'/0/7 0")
    const other = HDNodeWallet.fromMnemonic(Mnemonic.fromPhrase(WORDS, 'sésame'.normalize('NFKD')), "m/44'/60'/0'/0/0")
    assert.equal(hidden[0][1], other.address.toLowerCase())
    const more = await wallet.command("device-accounts trezor 44'/60'/0'/0/7 5")
    assert.equal(more.Ok.length, 5, 'the passphrase is typed only once')
    console.log('  passphrase')

    // The Trezor One shows the digits at changing places, and the user types the places.
    if (one) {
      const wire = await connect(PORT)
      await wire.call(5)
      await wire.call(13, [...text(1, WORDS), ...text(3, '1379'), ...number(7, 1)])
      await wire.call(24)
      wire.close()
      const pin = path.join(folder, 'pin')
      await wallet.command('lock')
      await wallet.command(`device-answer ${pin}`)
      const unlocked = wallet.command("device-accounts trezor 44'/60'/0'/0/7 0")
      await pause(1500)
      clearInterval(press)
      const state = (await debug.call(101)).toString('latin1')
      const [, matrix] = state.match(/\x1a\x09([1-9]{9})/)
      await writeFile(`${pin}.new`, [...'1379'].map((digit) => matrix.indexOf(digit) + 1).join(''))
      await rename(`${pin}.new`, pin)
      assert.equal((await unlocked).Ok?.[1][1], account)
      console.log('  PIN')
    }
  } catch (error) {
    if (process.env.SAF0O_DEVICE_LOG) console.error(log)
    throw error
  } finally {
    clearInterval(press)
    socket?.close()
    debug?.close()
    await wallet?.stop()
    device.kill('SIGKILL')
    server.close()
    fakeWeb.close()
    await rm(folder, { recursive: true, force: true })
  }
}

process.once('SIGTERM', () => process.exit(1))
for (const emulator of process.argv.slice(2)) {
  console.log(path.basename(emulator))
  reset()
  web.replies = {}
  await run(emulator)
}
