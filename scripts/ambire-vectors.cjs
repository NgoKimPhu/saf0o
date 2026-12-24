// Writes core/tests/fixtures/ambire.json from the Electron app's encoder. Usage: node scripts/ambire-vectors.cjs <saf0o>
const path = require('path')
const root = path.resolve(process.argv[2]) // a built checkout of the tag `electron`
const ambire = require(path.join(root, 'compiled/main/eip7702/ambire.js'))
const { Interface } = require(require.resolve('ethers', { paths: [root] }))
const to = (byte) => '0x' + byte.repeat(20)
const batches = [
  [{ to: to('11'), value: '0x0', data: '0x' }],
  [{ to: to('11'), value: '0x1', data: '0x' + 'ab'.repeat(33) }, { to: to('22'), value: '0xffffffffffffffffffff', data: '0x01020304' }],
  [{ to: to('11'), value: '0x0', data: '0x' + 'cd'.repeat(32) }, { to: to('22'), value: '0x0', data: '0x' }, { to: to('33'), value: '0x5', data: '0x00' }]
].map((calls) => ({ calls, data: ambire.encodeExecuteBySender(calls.map((c) => ({ ...c, value: BigInt(c.value) }))) }))
require('fs').writeFileSync(path.join(__dirname, '../core/tests/fixtures/ambire.json'), JSON.stringify({
  batches, setPrivilege: ambire.encodeSetAddrPrivilege(to('01'), '0x' + '0'.repeat(63) + '1'),
  l1Fee: new Interface(['function getL1Fee(bytes)']).encodeFunctionData('getL1Fee', ['0x010203'])
}, null, 1) + '\n')
