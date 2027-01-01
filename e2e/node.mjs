// A tiny chain behind an HTTP endpoint. Tests change `chain` to make things go wrong.
import { readFileSync } from 'node:fs'
import { createServer } from 'node:http'
import { createRequire } from 'node:module'
import path from 'node:path'

const root = path.resolve(import.meta.dirname, '../..')
export const electron = createRequire(path.join(root, 'saf0o/package.json'))
const { keccak256, AbiCoder, namehash } = electron('ethers')

// Nothing may ask the real services. `listenWeb` puts a fake one here.
process.env.SAF0O_FAKE_WEB = 'http://127.0.0.1:9'

const AMBIRE_CODE = readFileSync(path.join(import.meta.dirname, 'ambire-code.hex'), 'utf8').trim()

export const chain = {}
const known = new Set()
export const reset = () =>
  Object.assign(chain, { id: '0x1', nonce: 5, balance: 10n ** 18n, block: 100, code: { '0x5a7fc11397e9a8ad41bf10bf13f22b0a63f96f6d': AMBIRE_CODE }, estimate: '0x5208', refuse: null, mined: [], receipts: {}, noReceipts: false, missing: null, simulate: null, privileges: {}, logs: [], allowance: 0n, held: 0n, ens: {}, reverse: {}, call: {}, chain: [], fork: 0, baseFee: '0x40' })
reset()

export const word = (value) => BigInt(value).toString(16).padStart(64, '0')
const text = (value) => '0x' + word(32) + word(value.length) + Buffer.from(value).toString('hex').padEnd(64, '0')
const receiptOf = (hash) => {
  const tx = chain.chain.find((tx) => tx.hash === hash)
  if (tx) return { transactionHash: tx.hash, blockNumber: '0x' + tx.block.toString(16), status: '0x1', logs: tx.logs }
  return chain.receipts[hash] ?? null
}
const answer = (method, params) => {
  switch (method) {
    case 'eth_chainId': return chain.id
    // `chain.chain` holds transactions { block, from, to, value, input, logs } that others sent.
    case 'eth_getBlockByNumber': {
      const number = Number(params[0])
      const transactions = chain.chain.filter((tx) => tx.block === number)
      return { number: params[0], hash: keccak256('0x' + word(number) + word(chain.fork)), timestamp: '0x' + Math.floor(Date.now() / 1000).toString(16), transactions }
    }
    case 'eth_getTransactionByHash': {
      const tx = chain.chain.find((tx) => tx.hash === params[0])
      if (tx) return { ...tx, blockHash: '0x' + word(tx.block) }
      return chain.receipts[params[0]] ? { hash: params[0], blockHash: chain.receipts[params[0]].blockHash } : null
    }
    case 'eth_getBlockReceipts': {
      const others = chain.chain.filter((tx) => '0x' + word(tx.block) === params[0]).map((tx) => receiptOf(tx.hash))
      return [...others, ...Object.values(chain.receipts).filter((receipt) => receipt.blockHash === params[0])]
    }
    case 'eth_blockNumber': return '0x' + chain.block.toString(16)
    case 'eth_getBalance': return '0x' + chain.balance.toString(16)
    case 'eth_getTransactionCount': return '0x' + chain.nonce.toString(16)
    case 'eth_getCode': return chain.code[params[0].toLowerCase()] ?? '0x'
    case 'eth_feeHistory': return { oldestBlock: '0x1', baseFeePerGas: Array(3).fill(chain.baseFee), gasUsedRatio: [0.5, 0.5], reward: [['0x3', '0x5'], ['0x3', '0x5']] }
    case 'eth_gasPrice': return '0x3b9aca00'
    case 'eth_estimateGas':
      if (chain.estimate === 'fail') throw { code: 3, message: 'execution reverted: nope' }
      return chain.estimate
    case 'eth_getLogs':
      return [...chain.logs, ...chain.chain.filter((tx) => tx.block >= Number(params[0].fromBlock) && tx.block <= Number(params[0].toBlock)).flatMap((tx) => tx.logs.map((log) => ({ ...log, transactionHash: tx.hash, blockNumber: '0x' + tx.block.toString(16) })))]
    case 'eth_call':
      if (params[0].data.startsWith('0x82ad56cb')) {
        const [calls] = AbiCoder.defaultAbiCoder().decode(['(address,bool,bytes)[]'], '0x' + params[0].data.slice(10))
        const results = calls.map(([to, , data]) => [true, answer(method, [{ to, data }, params[1]])])
        return AbiCoder.defaultAbiCoder().encode(['(bool,bytes)[]'], [results])
      }
      if (chain.call?.[params[0].to?.toLowerCase()]) return chain.call[params[0].to.toLowerCase()](params[0].data)
      if (['0x0178b8bf', '0x3b3b57de', '0x691f3431'].includes(params[0].data.slice(0, 10))) {
        const node = '0x' + params[0].data.slice(10)
        const address = Object.entries(chain.ens).find(([name]) => namehash(name) === node)?.[1]
        const name = Object.entries(chain.reverse).find(([owner]) => namehash(`${owner.slice(2)}.addr.reverse`) === node)?.[1]
        if (params[0].data.startsWith('0x691f3431')) return text(name)
        return '0x' + word(params[0].data.startsWith('0x0178b8bf') ? (address || name ? 1 : 0) : (address ?? 0))
      }
      if (params[0].data.startsWith('0x4d2301cc')) {
        const owner = '0x' + params[0].data.slice(-40)
        const paid = chain.chain.filter((tx) => tx.block <= Number(params[1]) && tx.to === owner)
        return '0x' + word(paid.reduce((sum, tx) => sum + BigInt(tx.value), 0n))
      }
      if (params[0].data.startsWith('0xdd62ed3e')) return '0x' + word(chain.allowance)
      if (params[0].data.startsWith('0x70a08231')) return '0x' + word(chain.held)
      if (params[0].data.startsWith('0xc066a5b1')) return '0x' + word(chain.privileges[params[0].data.slice(-40)] ?? 0)
      return params[0].data === '0x95d89b41' ? text('USDX') : params[0].data === '0x313ce567' ? '0x' + word(6) : '0x' + word(0)
    case 'eth_simulateV1':
      if (!chain.simulate) throw { code: -32601, message: 'no such method' }
      return [{ calls: params[0].blockStateCalls[0].calls.map(chain.simulate) }]
    case 'eth_sendRawTransaction': {
      // The wallet sends a refused transaction again later, which can be in the middle of another test.
      const again = known.has(params[0])
      known.add(params[0])
      if (chain.refuse) throw { code: -32000, message: chain.refuse }
      if (!again) chain.mined.push(params[0])
      return keccak256(params[0])
    }
    case 'eth_getTransactionReceipt':
      if (chain.noReceipts) throw { code: -32602, message: 'Archive requests require a personal token' }
      return receiptOf(params[0])
    default: throw { code: -32601, message: method }
  }
}

/** Answers for outside services by `host/path`. Tests fill `web`; everything else fails. */
export const web = { replies: {}, asked: [] }
export const listenWeb = async () => {
  const server = createServer(async (incoming, response) => {
    let body = ''
    for await (const chunk of incoming) body += chunk
    const url = new URL(incoming.url, 'http://x')
    web.asked.push({ place: url.pathname.slice(1), query: Object.fromEntries(url.searchParams), body })
    const reply = Object.entries(web.replies).find(([place]) => url.pathname.slice(1).startsWith(place))?.[1]
    const read = () => (body.startsWith('{') ? JSON.parse(body) : body)
    let value = typeof reply === 'function' ? reply(Object.fromEntries(url.searchParams), read()) : reply
    if (value?.httpStatus) [response.statusCode, value] = [value.httpStatus, value.reply]
    if (value?.location) [response.statusCode, value] = [302, (response.setHeader('location', value.location), null)]
    if (Buffer.isBuffer(value)) return response.end(value)
    if (value === undefined) response.statusCode = 404
    response.end(JSON.stringify(value ?? null))
  }).listen(0, '127.0.0.1')
  await new Promise((resolve) => server.once('listening', resolve))
  process.env.SAF0O_FAKE_WEB = `http://127.0.0.1:${server.address().port}`
  return server
}

/** Starts the node. Returns the HTTP server. */
export const listen = async () => {
  const server = createServer(async (incoming, response) => {
    let body = ''
    for await (const chunk of incoming) body += chunk
    const { id, method, params } = JSON.parse(body)
    if (method === chain.missing) return response.writeHead(404).end('Not Found')
    try {
      response.end(JSON.stringify({ id, jsonrpc: '2.0', result: answer(method, params) }))
    } catch (error) {
      response.end(JSON.stringify({ id, jsonrpc: '2.0', error }))
    }
  }).listen(0, '127.0.0.1')
  await new Promise((resolve) => server.once('listening', resolve))
  return server
}

/** Makes a stored profile use only this node, for chain 1. */
export const pointAt = (state, server) => {
  for (const [id, network] of Object.entries(state.networks.ethereum)) {
    network.on = id === '1'
    network.connection.endpoints = [{ id: 'a', on: true, current: 'custom', custom: `http://127.0.0.1:${server.address().port}` }]
  }
  return state
}

export const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms))
export const until = async (read, accept = Boolean, tries = 200) => {
  for (let i = 0; i < tries; i++) {
    const value = await read()
    if (accept(value)) return value
    await pause(20)
  }
  throw new Error('timed out')
}
