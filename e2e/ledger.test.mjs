// A device that acts like the Ethereum app of a Ledger: it checks every command against the ones the official library
// sends, and signs with ethers. No real device is involved.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import dgram from 'node:dgram'
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { createInterface } from 'node:readline'
import { after, before, beforeEach, test } from 'node:test'

import { chain, electron, listen, listenWeb, pointAt, reset, until } from './node.mjs'

const WebSocket = electron('ws')
const { HDNodeWallet, Mnemonic, Transaction, TypedDataEncoder, hashMessage, keccak256, verifyMessage, verifyTypedData } = electron('ethers')
const Eth = electron('@ledgerhq/hw-app-eth').default

const root = HDNodeWallet.fromMnemonic(Mnemonic.fromPhrase(Array(12).fill('all').join(' ')), 'm')
const PLACE = "44'/60'/1'/0/0"
const key = root.derivePath(PLACE)
const account = key.address.toLowerCase()
const TOKEN = '0x' + '11'.repeat(20)

/** What the user does with the device, and the commands it got. */
const device = { refuse: null, version: [1, 14, 0], commands: [], digest: null }

// ---- the device
const socket = dgram.createSocket('udp4')
let parts = []
socket.on('message', (packet, from) => {
  // A packet: channel, tag 5, counter, content. The content of all starts with its length.
  assert.equal(packet.length, 64)
  assert.deepEqual([packet.readUInt16BE(0), packet[2], packet.readUInt16BE(3)], [0x0101, 5, parts.length])
  parts.push(packet.subarray(5))
  const content = Buffer.concat(parts)
  if (content.length < 2 + content.readUInt16BE(0)) return
  parts = []
  const command = content.subarray(2, 2 + content.readUInt16BE(0))
  const send = (bytes) => {
    const all = Buffer.concat([Buffer.from([bytes.length >> 8, bytes.length & 255]), bytes])
    for (let at = 0; at < all.length; at += 59) {
      const block = Buffer.alloc(64)
      block.set([1, 1, 5, 0, at / 59])
      all.copy(block, 5, at, at + 59)
      socket.send(block, from.port, from.address)
    }
  }
  const status = (code) => send(Buffer.from([code >> 8, code & 255]))
  const [, instruction, first] = command
  const data = command.subarray(5)
  assert.equal(command[4], data.length)
  if (instruction === 6) return send(Buffer.from([1, ...device.version, 0x90, 0]))
  if (instruction === 2) {
    const steps = Array.from({ length: data[0] }, (_, at) => data.readUInt32BE(1 + 4 * at))
    const place = steps.map((step) => (step >= 2 ** 31 ? `${step - 2 ** 31}'` : step)).join('/')
    const child = root.derivePath(place)
    if (first) device.commands.push(`show ${place}`)
    const publicKey = Buffer.from(child.signingKey.publicKey.slice(2), 'hex')
    return send(Buffer.concat([Buffer.from([65]), publicKey, Buffer.from([40]), Buffer.from(child.address.slice(2)), Buffer.from([0x90, 0])]))
  }
  device.commands.push(command.toString('hex'))
  if (device.refuse) return status(device.refuse)
  if (instruction === 4) {
    // The device does not say where a transaction ends, so this answers each part. The last answer counts.
    device.payload = Buffer.concat([...(first ? [device.payload] : []), first ? data : data.subarray(21)])
    device.digest = keccak256(device.payload)
  }
  const { r, s, yParity } = key.signingKey.sign(device.digest)
  send(Buffer.concat([Buffer.from([yParity]), Buffer.from(r.slice(2) + s.slice(2), 'hex'), Buffer.from([0x90, 0])]))
})

/** The commands of the official library for the same work. */
const official = async (work) => {
  const commands = []
  const transport = {
    decorateAppAPIMethods: () => {},
    send: async (...parts) => {
      const data = parts[4] ?? Buffer.alloc(0)
      commands.push(Buffer.concat([Buffer.from([...parts.slice(0, 4), data.length]), data]).toString('hex'))
      // The library checks the first byte, v, for the old format.
      return Buffer.alloc(67, 37)
    }
  }
  await work(new Eth(transport))
  return commands
}

// ---- the wallet
let directory, server, outside, wallet, page
const start = async () => {
  const env = { ...process.env, SAF0O_FAKE_DEVICE: `127.0.0.1:${socket.address().port}` }
  const child = spawn(path.resolve(import.meta.dirname, '../target/debug/examples/headless'), [directory], { env, stdio: ['pipe', 'pipe', 'inherit'] })
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]()
  const read = async () => JSON.parse((await lines.next()).value)
  const { port } = await read()
  const command = (line) => (child.stdin.write(`${line}\n`), read())
  return { port, command, stop: () => new Promise((resolve) => (child.once('exit', resolve), child.stdin.end())) }
}
const waiting = new Map()
let next = 1
const request = (method, params = []) => {
  const id = next++
  page.send(JSON.stringify({ id, jsonrpc: '2.0', method, params }))
  return new Promise((resolve) => waiting.set(id, resolve))
}
const sign = async (method, params) => {
  const answer = request(method, params)
  await until(() => wallet.command('review'))
  const problem = await wallet.command('approve confirmed')
  if (problem) await wallet.command('decline')
  return { problem, ...(await answer) }
}

before(async () => {
  directory = await mkdtemp(path.join(tmpdir(), 'saf0o-e2e-'))
  await new Promise((resolve) => socket.bind(0, '127.0.0.1', resolve))
  server = await listen()
  outside = await listenWeb()
  wallet = await start()
  await wallet.stop()
  const file = path.join(directory, 'state.json')
  await writeFile(file, JSON.stringify(pointAt(JSON.parse(await readFile(file)), server)))
  wallet = await start()
  const { Ok: accounts } = await wallet.command("device-accounts ledger 44'/60'/7'/0/0 0")
  assert.deepEqual(accounts.map(([, address]) => address), [0, 1, 2, 3, 4].map((at) => root.derivePath(`44'/60'/${at}'/0/0`).address.toLowerCase()))
  await wallet.command(`add-device-account ledger ${PLACE} ${account}`)
  page = new WebSocket(`ws://127.0.0.1:${wallet.port}/`, { headers: { origin: 'https://app.example' } })
  page.on('message', (data) => {
    const reply = JSON.parse(data)
    waiting.get(reply.id)?.(reply)
  })
  await new Promise((resolve) => page.once('open', resolve))
  await until(async () => (await request('eth_blockNumber')).result)
  const access = request('eth_requestAccounts')
  await until(() => wallet.command('requests'), (list) => list.length)
  await wallet.command('answer yes')
  assert.deepEqual((await access).result, [account])
})
beforeEach(() => {
  reset()
  Object.assign(device, { refuse: null, version: [1, 14, 0], commands: [] })
})
after(async () => {
  page.close()
  await wallet.stop()
  socket.close()
  server.close()
  outside.close()
  await rm(directory, { recursive: true })
})

test('transactions reach the Ledger exactly as the official library sends them', async () => {
  // The lengths around a full command are the ones that go wrong: an old app fails when a command starts within the
  // chain id at the end of the old format.
  for (const legacy of [false, true]) {
    for (const length of [0, 1, ...Array.from({ length: 14 }, (_, at) => 178 + at), 3000]) {
      chain.baseFee = legacy ? '0x0' : '0x40'
      chain.mined = []
      const data = '0x' + 'ab'.repeat(length)
      device.commands = []
      const { problem, result } = await sign('eth_sendTransaction', [{ from: account, to: TOKEN, value: '0x5', data }])
      assert.equal(problem, null, `${length} bytes`)
      const tx = chain.mined.map((raw) => Transaction.from(raw)).find((tx) => tx.hash === result)
      assert.deepEqual([tx.type, tx.from.toLowerCase(), tx.data], [legacy ? 0 : 2, account, data])
      const expected = await official((eth) => eth.signTransaction(PLACE, tx.unsignedSerialized.slice(2), null))
      assert.deepEqual(device.commands, expected, `${length} bytes`)
    }
  }
})

test('messages and typed data reach the Ledger as the official library sends them', async () => {
  for (const message of ['hi', 'long '.repeat(100)]) {
    device.commands = []
    device.digest = hashMessage(message)
    const hex = Buffer.from(message).toString('hex')
    const { result } = await sign('personal_sign', ['0x' + hex, account])
    assert.equal(verifyMessage(message, result).toLowerCase(), account)
    assert.deepEqual(device.commands, await official((eth) => eth.signPersonalMessage(PLACE, hex)))
  }

  const types = { Mail: [{ name: 'to', type: 'address' }] }
  const [domain, message] = [{ chainId: 1 }, { to: TOKEN }]
  const typed = { types: { EIP712Domain: [{ name: 'chainId', type: 'uint256' }], ...types }, primaryType: 'Mail', domain, message }
  device.commands = []
  device.digest = TypedDataEncoder.hash(domain, types, message)
  const { result } = await sign('eth_signTypedData_v4', [account, JSON.stringify(typed)])
  assert.equal(verifyTypedData(domain, types, message, result).toLowerCase(), account)
  const hashes = [TypedDataEncoder.hashDomain(domain), TypedDataEncoder.hashStruct('Mail', types, message)].map((hash) => hash.slice(2))
  assert.deepEqual(device.commands, await official((eth) => eth.signEIP712HashedMessage(PLACE, ...hashes)))
})

test('what the Ledger refuses is explained, and nothing is sent', async () => {
  device.digest = hashMessage('hi')
  for (const [code, text] of [[0x6985, /Declined on the device/], [0x5515, /Unlock the Ledger/], [0x6511, /Open the Ethereum app/], [0x6a80, /blind signing/]]) {
    device.refuse = code
    const { problem, error } = await sign('personal_sign', ['0x6869', account])
    assert.match(problem, text)
    assert.ok(error)
  }
  device.refuse = null
  // A signature of something else, for example by a changed device.
  device.digest = hashMessage('other')
  assert.match((await sign('personal_sign', ['0x6869', account])).problem, /signed something else/)
  device.version = [1, 8, 9]
  assert.match((await sign('personal_sign', ['0x6869', account])).problem, /Update the Ethereum app/)
})

test('the Ledger shows the address of an account, and only of its own', async () => {
  assert.equal(await wallet.command(`show-on-device ${account}`), null)
  assert.deepEqual(device.commands, [`show ${PLACE}`])
  await wallet.command(`add-device-account ledger ${PLACE} ${TOKEN}`)
  assert.match(await wallet.command(`show-on-device ${TOKEN}`), /holds other accounts/)
})
