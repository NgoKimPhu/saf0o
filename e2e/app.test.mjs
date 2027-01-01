// The real app on a virtual screen, used with mouse and keyboard. Build it first with scripts/pictures.sh or cargo.
// Needs Xvfb and xdotool, and port 1248 must be free.
import assert from 'node:assert/strict'
import { execFileSync, spawn } from 'node:child_process'
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { after, before, test } from 'node:test'

import { chain, electron, listen, pause, pointAt, until } from './node.mjs'

const WebSocket = electron('ws')
const { Transaction, MaxUint256, verifyMessage, verifyTypedData } = electron('ethers')
const KEY = '4c0883a69102937d6231471b5dbb6204fe5129617082792ae468d01a3f362318'
// Places in the review, in a window of 425 by 900, without the line of MetaSleuth, which is off in this profile.
const [NONCE, INCREASE] = [[240, 544], [381, 544]]
// The fake token has 6 decimals.
const [LIMIT, SET_LIMIT, WARNINGS_READ] = [[150, 548], [372, 548], [60, 808]]
const WATCHED = '0x' + 'ab'.repeat(20)
const PASSWORD = 'correct-horse'
const DISPLAY = ':87'
const target = (name) => path.resolve(import.meta.dirname, '../target/debug', name)
const env = { ...process.env, DISPLAY, WAYLAND_DISPLAY: '' }

let directory, server, screen, app, socket, account, window
const waiting = new Map()
const xdo = (...words) => execFileSync('xdotool', words, { env }).toString().trim()
const click = async (x, y) => {
  xdo('mousemove', '--window', window, x, y)
  await pause(60)
  xdo('click', '1')
  await pause(250)
}
let next = 1
const request = (method, params) => {
  const id = next++
  socket.send(JSON.stringify({ id, jsonrpc: '2.0', method, params }))
  return new Promise((resolve) => waiting.set(id, resolve))
}
// The main button of a review, in a 425 by 900 window.
const APPROVE = [320, 861]

before(async () => {
  directory = await mkdtemp(path.join(tmpdir(), 'saf0o-app-'))
  server = await listen()
  account = execFileSync(target('examples/headless'), [directory], { input: `account ${WATCHED}\nimport-key ${KEY} ${PASSWORD}\nset metasleuthLabels false\nsave\n` }).toString()
  account = JSON.parse(account.split('\n')[2])
  const file = path.join(directory, 'state.json')
  await writeFile(file, JSON.stringify(pointAt(JSON.parse(await readFile(file)), server)))
  screen = spawn('Xvfb', [DISPLAY, '-screen', '0', '1280x1000x24'], { stdio: 'ignore' })
  await pause(500)
  app = spawn(target('saf0o'), [directory, path.join(directory, 'none')], { env, stdio: 'ignore' })
  window = await until(() => {
    try {
      return xdo('search', '--onlyvisible', '--name', '^Saf0o$').split('\n')[0]
    } catch {
      return null
    }
  })
  xdo('windowsize', window, 425, 900)
  xdo('windowfocus', window)
  socket = new WebSocket('ws://127.0.0.1:1248/', { headers: { origin: 'https://app.example' } })
  socket.on('message', (data) => {
    const reply = JSON.parse(data)
    waiting.get(reply.id)?.(reply)
  })
  await new Promise((resolve, reject) => socket.once('open', resolve).once('error', reject))
  await until(async () => (await request('eth_blockNumber')).result)
})
after(async () => {
  socket?.close()
  app?.kill()
  await pause(200)
  screen?.kill()
  server?.close()
  await rm(directory, { recursive: true })
})

test('connect, unlock and sign, then send', { timeout: 15000 }, async () => {
  const access = request('eth_requestAccounts')
  await pause(800)
  await click(...APPROVE)
  assert.deepEqual((await access).result, [account])

  const message = request('personal_sign', ['hello', account])
  await pause(800)
  // The account is locked, so there is a password field above the buttons.
  await click(200, 806)
  xdo('type', 'wrong-password')
  await click(...APPROVE)
  await pause(1500)
  // The error moved the field up.
  await click(200, 757)
  xdo('type', PASSWORD)
  await click(...APPROVE)
  assert.equal(verifyMessage('hello', (await message).result).toLowerCase(), account)

  const sent = request('eth_sendTransaction', [{ to: '0x' + '22'.repeat(20), value: '0x5' }])
  await pause(800)
  await click(...APPROVE)
  assert.equal(Transaction.from(chain.mined[0]).hash, (await sent).result)
})

test('the nonce and the permit amount the user sets are the ones that get signed', { timeout: 30000 }, async () => {
  const before = chain.mined.length
  const sent = request('eth_sendTransaction', [{ to: '0x' + '22'.repeat(20), value: '0x5' }])
  await pause(800)
  await click(...NONCE)
  xdo('type', '76')
  // Signing now would silently use another nonce than the one on the screen.
  await click(...APPROVE)
  await pause(300)
  assert.equal(chain.mined.length, before)
  await click(...INCREASE)
  await click(...APPROVE)
  assert.equal(Transaction.from(chain.mined[before]).hash, (await sent).result)
  assert.equal(Transaction.from(chain.mined[before]).nonce, 77)

  const field = (name, type) => ({ name, type })
  const domain = { chainId: 1, verifyingContract: '0x' + '33'.repeat(20) }
  const types = { Permit: [field('owner', 'address'), field('spender', 'address'), field('value', 'uint256')] }
  const message = { owner: account, spender: '0x' + '44'.repeat(20), value: MaxUint256.toString() }
  const EIP712Domain = [field('chainId', 'uint256'), field('verifyingContract', 'address')]
  const data = { domain, message, primaryType: 'Permit', types: { ...types, EIP712Domain } }
  const signed = request('eth_signTypedData_v4', [account, JSON.stringify(data)])
  await pause(800)
  await click(...LIMIT)
  xdo('type', '50')
  await click(...SET_LIMIT)
  await click(...WARNINGS_READ)
  await click(...APPROVE)
  const { result } = await signed
  assert.equal(verifyTypedData(domain, types, { ...message, value: 50_000_000n }, result).toLowerCase(), account)
})

test('a second click does not answer the request that comes next', { timeout: 15000 }, async () => {
  const first = request('personal_sign', ['first', account])
  await pause(800)
  let answered = false
  const second = request('personal_sign', ['second', account])
  second.then(() => (answered = true))
  xdo('mousemove', '--window', window, ...APPROVE)
  await pause(60)
  xdo('click', '1')
  await first
  await pause(150)
  xdo('click', '1')
  await pause(200)
  assert.equal(answered, false, 'nobody could have read it')
  await pause(400)
  xdo('click', '1')
  assert.equal(verifyMessage('second', (await second).result).toLowerCase(), account)
})

test('a request is never hidden behind the control panel', { timeout: 15000 }, async () => {
  // In a narrow window the control panel covers the wallet, so it must give way.
  await click(28, 32)
  const covered = request('personal_sign', ['one', account])
  await pause(800)
  await click(...APPROVE)
  assert.equal(verifyMessage('one', (await covered).result).toLowerCase(), account)

  // In a wide one it stays open, and the request opens beside it.
  xdo('windowsize', window, 850, 900)
  await pause(300)
  await click(28, 32)
  const beside = request('personal_sign', ['two', account])
  await pause(800)
  await click(APPROVE[0] + 425, APPROVE[1])
  assert.equal(verifyMessage('two', (await beside).result).toLowerCase(), account)
  // The cross at the top right of the control panel, which is still there.
  await click(397, 30)
  xdo('windowsize', window, 425, 900)
  await pause(300)
})

test('the contact page closes with its back button and after saving', { timeout: 30000 }, async () => {
  const contacts = async () => Object.values(JSON.parse(await readFile(path.join(directory, 'state.json'))).addressBook ?? {}).map(({ name }) => name).sort()
  const named = (...names) => until(contacts, (list) => list.join() === names.join(), 300)
  const [BACK, NAME, ADDRESS, SAVE, ADD] = [[28, 30], [200, 120], [200, 205], [200, 407], [338, 30]]
  // In a wide window the review stays beside the contact page, so going to the review alone closed nothing.
  xdo('windowsize', window, 850, 900)
  await pause(300)
  for (const save of [false, true]) {
    const sent = request('eth_sendTransaction', [{ to: '0x' + '55'.repeat(20), value: '0x5' }])
    await pause(800)
    // "Save the address as a contact"
    await click(425, 296)
    if (save) {
      await click(...NAME)
      xdo('type', 'Bob')
      await click(...SAVE)
      await named('Bob')
    } else await click(...BACK)
    await pause(400)
    // Only when the page is closed the review has the whole width, with its decline button at the left.
    await click(150, 861)
    assert.ok((await sent).error)
  }
  xdo('windowsize', window, 425, 900)
  await pause(300)

  // An ENS name kept the page open, and saving again did too.
  chain.ens = { 'carol.eth': '0x' + '66'.repeat(20) }
  await click(28, 32)
  await click(120, 173)
  const add = async (name, address) => {
    await click(...ADD)
    await click(...NAME)
    xdo('type', name)
    await click(...ADDRESS)
    xdo('type', address)
    await click(...SAVE)
  }
  await add('Carol', 'carol.eth')
  await named('Bob', 'Carol')
  await add('Dave', '0x' + '77'.repeat(20))
  await named('Bob', 'Carol', 'Dave')
  await click(397, 30)
})

test('the search box of the account list picks an account from the keyboard', { timeout: 25000 }, async () => {
  const selected = async () => {
    const accounts = JSON.parse(await readFile(path.join(directory, 'state.json'), 'utf8')).accounts
    return Object.keys(accounts).find((id) => accounts[id].active)
  }
  for (const wanted of [WATCHED, account]) {
    await click(200, 32)
    xdo('type', wanted.slice(8, 20))
    await pause(200)
    xdo('key', 'Return')
    await until(async () => (await selected())?.toLowerCase() === wanted)
    // The connected site has no access to the watched account, so the wallet asks. Decline it.
    await pause(400)
    if (wanted === WATCHED) await click(165, 861)
  }
  // Escape closes the list. The wallet under it stays, and answers.
  await click(200, 32)
  xdo('key', 'Escape')
  await pause(300)
  assert.equal(xdo('search', '--onlyvisible', '--name', '^Saf0o$').split('\n')[0], window)
})

test('the first start takes over the profile of the Electron app without a question', async () => {
  const folder = await mkdtemp(path.join(tmpdir(), 'saf0o-update-'))
  const [old, fresh] = [path.join(folder, 'old'), path.join(folder, 'new')]
  const state = pointAt(JSON.parse(await readFile(path.join(directory, 'state.json'))), server)
  const config = JSON.stringify({ main: { __: { 77: { main: { ...state, _version: 77 } } } } })
  await mkdir(old)
  await writeFile(path.join(old, 'config.json'), config)
  const updated = spawn(target('saf0o'), [fresh, old], { env, stdio: 'ignore' })
  const taken = await until(async () => {
    const text = await readFile(path.join(fresh, 'state.json'), 'utf8').catch(() => null)
    return text && JSON.parse(text)
  })
  const ended = new Promise((resolve) => updated.once('exit', resolve))
  updated.kill()
  await ended
  assert.deepEqual(Object.keys(taken.accounts).sort(), [account, WATCHED])
  assert.equal(await readFile(path.join(old, 'config.json'), 'utf8'), config, 'the old profile must not change')
  await rm(folder, { recursive: true })
})
