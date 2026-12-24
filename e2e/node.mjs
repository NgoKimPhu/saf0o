// A tiny chain behind an HTTP endpoint. Tests change `chain` to make things go wrong.
import { createServer } from 'node:http'
import { createRequire } from 'node:module'
import path from 'node:path'

const root = path.resolve(import.meta.dirname, '../..')
export const electron = createRequire(path.join(root, 'saf0o/package.json'))
const { keccak256, AbiCoder, namehash } = electron('ethers')

// Nothing may ask the real services. `listenWeb` puts a fake one here.
process.env.SAF0O_FAKE_WEB = 'http://127.0.0.1:9'

export const chain = {}
export const reset = () =>
  Object.assign(chain, { nonce: 5, balance: 10n ** 18n, block: 100, code: {}, estimate: '0x5208', refuse: null, mined: [], receipts: {}, simulate: null, privileges: {}, logs: [], allowance: 0n, ens: {}, reverse: {} })
reset()

export const word = (value) => BigInt(value).toString(16).padStart(64, '0')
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
    case 'eth_getLogs': return chain.logs
    case 'eth_call':
      if (params[0].data.startsWith('0x82ad56cb')) {
        const [calls] = AbiCoder.defaultAbiCoder().decode(['(address,bool,bytes)[]'], '0x' + params[0].data.slice(10))
        const results = calls.map(([to, , data]) => [true, answer(method, [{ to, data }])])
        return AbiCoder.defaultAbiCoder().encode(['(bool,bytes)[]'], [results])
      }
      if (['0x0178b8bf', '0x3b3b57de', '0x691f3431'].includes(params[0].data.slice(0, 10))) {
        const node = '0x' + params[0].data.slice(10)
        const address = Object.entries(chain.ens).find(([name]) => namehash(name) === node)?.[1]
        const name = Object.entries(chain.reverse).find(([owner]) => namehash(`${owner.slice(2)}.addr.reverse`) === node)?.[1]
        if (params[0].data.startsWith('0x691f3431')) return text(name)
        return '0x' + word(params[0].data.startsWith('0x0178b8bf') ? (address || name ? 1 : 0) : (address ?? 0))
      }
      if (params[0].data.startsWith('0xdd62ed3e')) return '0x' + word(chain.allowance)
      if (params[0].data.startsWith('0xc066a5b1')) return '0x' + word(chain.privileges[params[0].data.slice(-40)] ?? 0)
      return params[0].data === '0x95d89b41' ? text('USDX') : params[0].data === '0x313ce567' ? '0x' + word(6) : '0x' + word(0)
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

/** Answers for outside services by `host/path`. Tests fill `web`; everything else fails. */
export const web = { replies: {}, asked: [] }
export const listenWeb = async () => {
  const server = createServer(async (incoming, response) => {
    let body = ''
    for await (const chunk of incoming) body += chunk
    const url = new URL(incoming.url, 'http://x')
    web.asked.push({ place: url.pathname.slice(1), query: Object.fromEntries(url.searchParams), body })
    const reply = Object.entries(web.replies).find(([place]) => url.pathname.slice(1).startsWith(place))?.[1]
    const value = typeof reply === 'function' ? reply(Object.fromEntries(url.searchParams), body && JSON.parse(body)) : reply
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
