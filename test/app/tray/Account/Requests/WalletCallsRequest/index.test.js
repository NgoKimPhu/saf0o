import Restore from 'react-restore'
import { SigningDecisionSummary } from '../../../../../../app/tray/Footer/SigningDecisionSummary'
import { cleanup, render, screen } from '../../../../../componentSetup'
import {
  preparationData,
  WalletCallsRequest
} from '../../../../../../app/tray/Account/Requests/WalletCallsRequest'
import { createWalletCallsDraft } from '../../../../../../app/tray/Account/Requests/WalletCallsRequest/adjustment'
import link from '../../../../../../resources/link'

jest.mock('../../../../../../resources/link', () => ({ send: jest.fn(), invoke: jest.fn(), rpc: jest.fn() }))
jest.mock('../../../../../../app/tray/Account/Requests/TransactionRequest/TxAction', () => ({
  __esModule: true,
  default: ({ action, req, readOnly }) => (
    <div data-testid='tx-action'>{`${action.id} on ${req.data.to}${readOnly ? ' read-only' : ''}`}</div>
  )
}))

const account = '0x1111111111111111111111111111111111111111'
const target = '0x2222222222222222222222222222222222222222'
const quantity = (value) => `0x${BigInt(value).toString(16)}`

function request(calls) {
  return {
    handlerId: 'wallet-calls-request',
    type: 'walletCalls',
    account,
    chainId: '0x1',
    atomic: false,
    calls,
    preparation: { status: 'pending' },
    simulation: { status: 'pending', calls: [] }
  }
}

function preparedRequest() {
  const req = request([
    { to: target, value: '0x0', data: '0xa9059cbb' },
    { to: target, value: '0x1', data: '0x095ea7b3' }
  ])
  const fees = [21_000n * 1_000_000_000n, 50_000n * 2_000_000_000n]
  req.preparation = {
    status: 'succeeded',
    maxFee: quantity(fees[0] + fees[1]),
    calls: req.calls.map((call, index) => ({
      transaction: {
        from: account,
        chainId: '0x1',
        nonce: quantity(5 + index),
        type: '0x2',
        gasLimit: quantity(index ? 50_000 : 21_000),
        maxFeePerGas: quantity(index ? 2_000_000_000 : 1_000_000_000),
        maxPriorityFeePerGas: quantity(500_000_000),
        to: call.to,
        data: call.data,
        value: call.value
      },
      maxFee: quantity(fees[index])
    }))
  }
  req.simulation = {
    status: 'succeeded',
    source: 'eth_simulateV1',
    calls: req.calls.map(() => ({ status: 'succeeded', source: 'eth_simulateV1' }))
  }
  return req
}

beforeEach(() => link.send.mockReset())

it('shows the approved hierarchy, ordered call identities, values, and disclosed calldata', async () => {
  const req = preparedRequest()
  req.callDetails = [{ label: 'USD Coin (USDC)', source: 'Token contract', method: 'transfer' }, null]
  const { user } = render(
    <WalletCallsRequest
      accountName='Main account'
      originName='example.test'
      chainData={{ chainName: 'Ethereum', nativeCurrencySymbol: 'ETH', nativeCurrencyDecimals: 18 }}
      req={req}
    />
  )

  expect(screen.getByRole('heading', { name: '2 transactions' })).toBeTruthy()
  expect(screen.queryByText(/Saf0o will submit these calls in order/)).toBeNull()
  expect(screen.getByText('example.test')).toBeTruthy()
  expect(screen.getByText('Ethereum')).toBeTruthy()
  expect(screen.queryByText('Main account')).toBeNull()
  expect(screen.getByText('USD Coin (USDC)')).toBeTruthy()
  // The method name is styled apart from the word "call", so the action reads first.
  expect(screen.getByText('transfer').className).toBe('walletCallsMethod')
  expect(screen.getByText('transfer').parentElement.textContent).toBe('transfer call')
  expect(screen.getByText('Contract call')).toBeTruthy()
  expect(screen.getByText('Value · 0 ETH')).toBeTruthy()
  expect(screen.getByText('Value · <0.000001 ETH')).toBeTruthy()
  expect(screen.queryByText('Gas limit · 21,000')).toBeNull()
  await user.click(screen.getByRole('button', { name: 'Call 1 details' }))
  expect(screen.getByText(/Gas limit · 21,000/)).toBeTruthy()
  expect(screen.getByText(/Max rate · 1 Gwei/)).toBeTruthy()
  expect(screen.getByText('0xa9059cbb')).toBeTruthy()

  await user.click(screen.getByRole('button', { name: /USD Coin.*0x2222/i }))
  expect(link.send).toHaveBeenCalledWith('tray:clipboardData', target)
  expect(screen.getByText('Address copied')).toBeTruthy()
})

it('shows the net balance preview above the call list only when the request carries one', () => {
  const chainData = { chainName: 'Ethereum', nativeCurrencySymbol: 'ETH', nativeCurrencyDecimals: 18 }
  const req = preparedRequest()
  const { rerender } = render(
    <WalletCallsRequest originName='example.test' chainData={chainData} req={req} />
  )
  expect(screen.queryByRole('group', { name: 'Net balance changes' })).toBeNull()

  req.balancePreview = {
    key: 'k',
    assessedAt: 0,
    enriched: true,
    tokens: {},
    changes: [{ asset: 'native', standard: 'native', delta: '-1000000000000000000', usd: -3000 }]
  }
  rerender(<WalletCallsRequest originName='example.test' chainData={chainData} req={req} />)
  expect(screen.getByRole('group', { name: 'Net balance changes' })).toBeTruthy()
  expect(screen.getAllByText('−$3,000.00').length).toBeGreaterThan(0)
})

it('shows full lookalike destinations with highlighted ends and an inline warning', () => {
  const req = preparedRequest()
  req.calls = [req.calls[0]]
  req.preparation.calls = [req.preparation.calls[0]]
  req.preparation.maxFee = req.preparation.calls[0].maxFee
  req.simulation.calls = [req.simulation.calls[0]]
  req.addressSafety = {
    assessedAt: 1,
    fingerprint: 'lookalike',
    targets: [{ address: target, state: 'lookalike' }]
  }
  render(
    <WalletCallsRequest
      originName='example.test'
      chainData={{ chainName: 'Ethereum', nativeCurrencySymbol: 'ETH', nativeCurrencyDecimals: 18 }}
      req={req}
    />
  )

  expect(screen.getByRole('alert').textContent).toContain(
    'Possible address poisoning. Verify the full address. Its first and last four characters match a destination you used before.'
  )
})

it('shows the reputation of a called contract next to the call', () => {
  const req = preparedRequest()
  req.calls = [req.calls[0]]
  req.preparation.calls = [req.preparation.calls[0]]
  req.preparation.maxFee = req.preparation.calls[0].maxFee
  req.simulation.calls = [req.simulation.calls[0]]
  req.reputation = {
    chainId: 1,
    assessedAt: 1_800_000_000_000,
    targets: [
      {
        address: target,
        state: 'done',
        level: 'caution',
        signals: { lookalike: false, source: { ok: true, value: { verified: false, proxy: false } } }
      }
    ]
  }
  render(
    <WalletCallsRequest
      originName='example.test'
      chainData={{ chainName: 'Ethereum', nativeCurrencySymbol: 'ETH', nativeCurrencyDecimals: 18 }}
      req={req}
    />
  )

  expect(screen.getByRole('alert').textContent).toBe('Caution' + 'unverified')
})

it('keeps aggregate fees and adjustment beside the decision while per-call fees remain in details', async () => {
  const req = preparedRequest()
  const localStore = Restore.create(
    {
      main: {
        accounts: { [account]: { name: 'Main account', activeRequestId: req.handlerId } },
        networks: { ethereum: { 1: { name: 'Ethereum' } } },
        networksMeta: { ethereum: { 1: { nativeCurrency: { symbol: 'ETH', decimals: 18 } } } }
      }
    },
    {}
  )
  const Summary = Restore.connect(SigningDecisionSummary, localStore)
  const { user } = render(
    <>
      <WalletCallsRequest
        originName='example.test'
        chainData={{ chainName: 'Ethereum', nativeCurrencySymbol: 'ETH', nativeCurrencyDecimals: 18 }}
        req={req}
      />
      <Summary req={req} />
    </>
  )
  expect(screen.getByText('Maximum network fees')).toBeTruthy()
  expect(screen.getByText('0.000121 ETH')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: 'Call 1 details' }))
  expect(screen.getByText(/Maximum fee · 0.000021 ETH/)).toBeTruthy()
  await user.click(screen.getByRole('button', { name: 'Call 2 details' }))
  expect(screen.getByText(/Maximum fee · 0.0001 ETH/)).toBeTruthy()
  await user.click(screen.getByRole('button', { name: /Adjust/i }))
  expect(link.send).toHaveBeenCalledWith('nav:update', 'panel', {
    data: { step: 'adjustWalletCalls', walletCallsDraft: createWalletCallsDraft(req) }
  })
})

it('fails closed for failed, malformed, mismatched, or stale preparation', () => {
  const failed = request([{ to: target, value: '0x0', data: '0x' }])
  failed.preparation = { status: 'failed', reason: 'RPC fee lookup failed' }
  render(<WalletCallsRequest originName='example.test' req={failed} />)
  expect(screen.getByRole('alert').textContent).toMatch(/RPC fee lookup failed/)
  cleanup()

  const mismatched = preparedRequest()
  mismatched.preparation.calls[0].transaction.to = account
  render(<WalletCallsRequest originName='example.test' req={mismatched} />)
  expect(screen.getByRole('alert').textContent).toMatch(/no longer match/i)
  cleanup()

  const malformed = preparedRequest()
  malformed.preparation.maxFee = '0x02'
  render(<WalletCallsRequest originName='example.test' req={malformed} />)
  expect(screen.getByRole('alert').textContent).toMatch(/fee evidence is invalid/i)
})

it('warns about non-atomic partial execution only when there is more than one transaction', () => {
  render(
    <WalletCallsRequest
      originName='example.test'
      chainData={{ chainName: 'Ethereum' }}
      req={request([
        { to: target, value: '0x0', data: '0x' },
        { to: target, value: '0x1', data: '0x' }
      ])}
    />
  )

  expect(screen.getByText('Partial execution possible')).toBeTruthy()
  expect(screen.getByText(/earlier transaction can succeed/i)).toBeTruthy()
  expect(screen.queryByText('Submit Batch')).toBeNull()

  cleanup()
  render(
    <WalletCallsRequest
      originName='example.test'
      chainData={{ chainName: 'Ethereum' }}
      req={request([{ to: target, value: '0x0', data: '0x' }])}
    />
  )
  expect(screen.queryByText('Partial execution possible')).toBeNull()
})

it('lists every call of an upgrade batch, announces the upgrade, and accepts its one self-call', () => {
  const req = preparedRequest()
  const wrapper = { ...req.preparation.calls[0].transaction, to: account, value: '0x0', data: '0x6171d1c9' }
  req.atomic = 'upgrade'
  req.preparation = {
    status: 'succeeded',
    maxFee: req.preparation.calls[0].maxFee,
    calls: [{ transaction: wrapper, maxFee: req.preparation.calls[0].maxFee }]
  }

  render(<WalletCallsRequest originName='example.test' chainData={{ chainName: 'Ethereum' }} req={req} />)

  expect(screen.getByText('Upgrades account to Ambire smart account')).toBeTruthy()
  expect(screen.getByText('Atomic execution in one transaction')).toBeTruthy()
  expect(screen.getAllByText(/^0[12]$/)).toHaveLength(2)
  expect(screen.queryByText('Partial execution possible')).toBeNull()
  expect(screen.queryByText(/no longer match this batch/)).toBeNull()
})

it('blocks delegated-account submission and reports unavailable delegation checks', () => {
  const delegated = preparedRequest()
  delegated.simulation.delegation = {
    status: 'delegated',
    source: 'eth_getCode',
    account,
    delegate: '0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'
  }
  render(<WalletCallsRequest originName='example.test' req={delegated} />)
  expect(
    screen.getByText(/Wallet-call batches from delegated sending accounts are not supported/)
  ).toBeTruthy()
  cleanup()

  const unavailable = preparedRequest()
  unavailable.simulation.accountCodeEvidence = {
    source: 'configured-rpc',
    sender: {
      status: 'unavailable',
      role: 'sender',
      account,
      reason: 'Account code check timed out'
    },
    targets: []
  }
  render(<WalletCallsRequest originName='example.test' req={unavailable} />)
  expect(screen.getByText(/Sending account delegation check unavailable/)).toBeTruthy()
  expect(screen.getByText(/Account code check timed out/)).toBeTruthy()
  expect(screen.queryByText(/Wallet-call batches from delegated sending accounts/)).toBeNull()
})

it('shows delegated execution evidence on each affected target', async () => {
  const delegate = '0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'
  const req = preparedRequest()
  req.simulation.accountCodeEvidence = {
    source: 'configured-rpc',
    sender: { status: 'no-code', role: 'sender', account },
    targets: [
      {
        status: 'delegated',
        role: 'target',
        account: target,
        callIndexes: [0, 1],
        delegate,
        delegateCodeStatus: 'contract'
      }
    ]
  }

  const { user } = render(<WalletCallsRequest originName='example.test' req={req} />)
  expect(screen.getAllByText(/Target delegates execution to/)).toHaveLength(2)
  expect(screen.getAllByRole('status')).toHaveLength(2)

  await user.click(screen.getAllByRole('button', { name: /details/i })[0])
  expect(screen.getByText(new RegExp(`This call runs code from ${delegate}`))).toBeTruthy()
})

it('qualifies empty delegate bytecode instead of implying that execution is impossible', async () => {
  const delegate = '0x0000000000000000000000000000000000000001'
  const req = preparedRequest()
  req.simulation.accountCodeEvidence = {
    source: 'configured-rpc',
    sender: { status: 'no-code', role: 'sender', account },
    targets: [
      {
        status: 'delegated',
        role: 'target',
        account: target,
        callIndexes: [0],
        delegate,
        delegateCodeStatus: 'no-code'
      }
    ]
  }

  const { user } = render(<WalletCallsRequest originName='example.test' req={req} />)
  expect(screen.getByText(/RPC returned empty code/)).toBeTruthy()
  await user.click(screen.getAllByRole('button', { name: /details/i })[0])
  expect(screen.getByText(/precompiles can execute without bytecode/i)).toBeTruthy()
})

it('keeps compact reverting-call evidence and puts raw token effects behind Details', async () => {
  const req = preparedRequest()
  req.simulation = {
    status: 'reverted',
    source: 'eth_simulateV1',
    calls: [
      {
        status: 'succeeded',
        source: 'eth_simulateV1',
        effects: [
          { type: 'transfer', standard: 'erc20', token: target, from: account, to: target, amount: '5' }
        ]
      },
      {
        status: 'reverted',
        source: 'eth_simulateV1',
        gasUsed: '0x5208',
        reason: 'execution reverted: denied'
      }
    ]
  }

  const { user } = render(<WalletCallsRequest originName='example.test' req={req} />)
  expect(screen.getByText(/Simulation: reverted · gas used 21,000 · execution reverted: denied/)).toBeTruthy()
  // Raw log evidence is technical detail; the review summary comes from the balance preview and action cards.
  expect(screen.queryByText('ERC-20 Send')).toBeNull()
  await user.click(screen.getByRole('button', { name: 'Call 1 details' }))
  expect(screen.getByText('ERC-20 Send')).toBeTruthy()
})

// A batch approve must read like the single-tx review (spend limit, spender), not as raw calldata.
// The card is read-only: editing the amount would change calldata the batch was reviewed with.
it('shows recognized actions per call as read-only cards for that call', () => {
  const req = preparedRequest()
  req.callActions = [[], [{ id: 'erc20:approve', data: {} }]]
  render(<WalletCallsRequest originName='example.test' req={req} />)
  expect(screen.getAllByTestId('tx-action').map((node) => node.textContent)).toEqual([
    `erc20:approve on ${target} read-only`
  ])
})

it('edits the batch nonce and transaction fee fields only in the draft', async () => {
  const req = preparedRequest()
  const draft = createWalletCallsDraft(req)
  const { user } = render(
    <WalletCallsRequest
      step='adjustWalletCalls'
      requestData={{ walletCallsDraft: draft }}
      originName='example.test'
      chainData={{ chainName: 'Ethereum', nativeCurrencySymbol: 'ETH', nativeCurrencyDecimals: 18 }}
      req={req}
    />
  )

  expect(screen.queryByText('Nonce 5')).toBeNull()
  expect(screen.queryByText('Nonce 6')).toBeNull()
  expect(screen.queryByRole('button', { name: 'Decrease starting nonce' })).toBeNull()
  expect(screen.queryByRole('button', { name: 'Increase starting nonce' })).toBeNull()
  expect(screen.getAllByText('Gas limit')).toHaveLength(2)
  expect(screen.getAllByText('Max fee')).toHaveLength(2)
  expect(screen.getAllByText('Priority fee')).toHaveLength(2)
  expect(screen.queryByText('EIP-1559')).toBeNull()
  const startingNonce = screen.getByLabelText('Starting nonce')
  screen.getAllByLabelText(/gas limit$/i)
  screen.getAllByLabelText(/maximum fee per gas$/i)
  screen.getAllByLabelText(/priority fee$/i)

  await user.clear(startingNonce)
  await user.type(startingNonce, '9')

  expect(req.preparation.calls[0].transaction.nonce).toBe('0x5')
  expect(link.send).toHaveBeenLastCalledWith(
    'nav:update',
    'panel',
    expect.objectContaining({ data: expect.objectContaining({ walletCallsAdjustmentError: '' }) }),
    false
  )
})

// An app that allows non-atomic execution lets the user keep the account as is and run the calls one by one.
it('offers separate transactions on an upgrade batch only when the app does not require atomicity', async () => {
  const req = preparedRequest()
  req.atomic = 'upgrade'
  req.payload = { params: [{ atomicRequired: false }] }
  const { user, unmount } = render(<WalletCallsRequest originName='example.test' req={req} />)
  await user.click(screen.getByRole('button', { name: 'Run as separate transactions instead' }))
  expect(link.rpc).toHaveBeenCalledWith('runWalletCallsSeparately', req, expect.any(Function))
  unmount()

  req.payload = { params: [{ atomicRequired: true }] }
  render(<WalletCallsRequest originName='example.test' req={req} />)
  expect(screen.queryByRole('button', { name: 'Run as separate transactions instead' })).toBeNull()
})

// The per-call rows sit under the call that moves the assets, so a swap call shows what it sends and receives.
it('shows each call its own balance changes under that call', () => {
  const req = preparedRequest()
  req.balancePreview = {
    key: 'k',
    assessedAt: 1,
    enriched: true,
    tokens: { [target]: { symbol: 'TKN', decimals: 0, known: true } },
    changes: [{ asset: target, standard: 'erc20', delta: '5', usd: 1 }],
    calls: [[], [{ asset: target, standard: 'erc20', delta: '5', usd: 1 }]]
  }
  render(<WalletCallsRequest originName='example.test' req={req} />)
  const [, second] = document.querySelectorAll('.walletCall')
  expect(screen.getAllByRole('group', { name: 'Call balance changes' })).toHaveLength(1)
  expect(second.querySelector('[aria-label="Call balance changes"]').textContent).toContain('TKN')
})

// Both Ambire boxes belong together: the upgrade approval comes right after the upgrade notice,
// before any token-risk approval.
it('lists the account upgrade approval before token-risk approvals', () => {
  const req = preparedRequest()
  req.atomic = 'upgrade'
  req.approvals = [
    { type: 'approveBroadTokenAuthority', approved: false, data: { title: 'Broad Token Approvals' } },
    { type: 'approveAccountUpgrade', approved: false, data: { title: 'Upgrade to Ambire smart account' } }
  ]
  render(<WalletCallsRequest originName='example.test' req={req} />)
  const titles = [...document.querySelectorAll('.approveTransactionWarningTitle')].map(
    (node) => node.textContent
  )
  expect(titles).toEqual(['Upgrade to Ambire smart account', 'Broad Token Approvals'])
})

// The key, not the account, sends and pays, so the review must accept that sender and name it.
it('accepts a prepared transaction from the Ambire signing key only when the request names it', () => {
  const key = '0x4444444444444444444444444444444444444444'
  const req = request([{ to: target, value: '0x1', data: '0x' }])
  req.atomic = 'delegated'
  req.preparation = {
    status: 'succeeded',
    maxFee: quantity(21_000),
    calls: [
      { transaction: { from: key, to: account, value: '0x0', chainId: '0x1' }, maxFee: quantity(21_000) }
    ]
  }

  expect(preparationData(req).status).toBe('failed')
  expect(preparationData({ ...req, signingKey: key }).status).toBe('succeeded')
})
