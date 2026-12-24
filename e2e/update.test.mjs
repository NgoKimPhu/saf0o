import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { createHash, generateKeyPairSync, sign } from 'node:crypto'
import { mkdtemp, readFile, rm, stat, writeFile } from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { createInterface } from 'node:readline'
import test from 'node:test'
import { listenWeb, web } from './node.mjs'

const RELEASES = 'github.com/NgoKimPhu/saf0o/releases'
const { publicKey, privateKey } = generateKeyPairSync('ed25519')

test('an update is installed only when the owner signed exactly this file', async (t) => {
  const directory = await mkdtemp(path.join(os.tmpdir(), 'saf0o-update-'))
  const server = await listenWeb()
  process.env.SAF0O_UPDATE_KEY = publicKey.export({ type: 'spki', format: 'der' }).subarray(-32).toString('base64')
  const child = spawn(path.resolve(import.meta.dirname, '../target/debug/examples/headless'), [path.join(directory, 'profile')], { stdio: ['pipe', 'pipe', 'inherit'] })
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]()
  const read = async () => JSON.parse((await lines.next()).value)
  await read()
  const wallet = {
    command: (line) => (child.stdin.write(`${line}\n`), read()),
    stop: () => new Promise((resolve) => (child.once('exit', resolve), child.stdin.end()))
  }
  t.after(async () => { await wallet.stop(); server.close(); await rm(directory, { recursive: true }) })
  const program = path.join(directory, 'app')
  await writeFile(program, 'old program', { mode: 0o755 })

  const file = Buffer.from('new program')
  const system = `${{ darwin: 'macos', win32: 'windows' }[process.platform] ?? process.platform}-${{ arm64: 'aarch64' }[process.arch] ?? 'x86_64'}`
  const publish = (sent, version = '1.1.0') => {
    const files = { [system]: { name: 'app.bin', size: file.length, sha256: createHash('sha256').update(file).digest('hex') } }
    const list = Buffer.from(JSON.stringify({ app: 'saf0o', version, files }))
    web.replies = {
      [`${RELEASES}/latest/download/update.json.sig`]: sign(null, list, privateKey),
      [`${RELEASES}/latest/download/update.json`]: { location: 'https://release-assets.githubusercontent.com/list' },
      'release-assets.githubusercontent.com/list': list,
      [`${RELEASES}/download/v${version}/app.bin`]: sent
    }
  }
  const check = async (asked) => (await wallet.command(`check-update 1.0.0 ${asked}`)).Ok
  const install = () => wallet.command(`install-update ${program}`)

  assert.match(await install(), /no update/)
  publish(Buffer.from('bad program'))
  assert.equal(await check('-'), '1.1.0')
  assert.match(await install(), /not the signed one/)
  publish({ location: 'https://evil.example/app.bin' })
  assert.match(await install(), /could not be downloaded/)
  assert.equal(await readFile(program, 'utf8'), 'old program')

  publish(file)
  await wallet.command('skip-update')
  assert.equal(await check('-'), null, 'a skipped version stays away')
  assert.equal(await check('asked'), '1.1.0', 'unless the user asks')
  assert.equal(await install(), null)
  assert.equal(await readFile(program, 'utf8'), 'new program')
  assert.equal((await stat(program)).mode & 0o777, 0o755)
  assert.equal(await readFile(`${program}.old`, 'utf8'), 'old program')
})
