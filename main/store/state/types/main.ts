import { z } from 'zod'

import { AccountMetadataSchema, AccountSchema } from './account'
import { ActivitySchema } from './activity'
import { ActivityTransactionReferencesSchema } from './activityTransactionReference'
import { AddressBookSchema } from './addressBook'
import { BalanceSchema } from './balance'
import { ChainMetadataSchema, ChainSchema } from './chain'
import { ColorwayPrimarySchema } from './colors'
import { ContractVerificationJobsSchema } from './contractVerification'
import { DappSchema } from './dapp'
import { DappGuardrailsSchema } from './dappGuardrail'
import { ExtensionCredentialsSchema } from './extensionCredential'
import { OriginSchema } from './origin'
import { OperationLifecyclesSchema } from './operationLifecycle'
import { OutboundAddressMemorySchema } from './outboundAddressMemory'
import { RecentRecipientUsesSchema } from './recentRecipients'
import { DesktopAuthIdentitySchema } from '../../../api/desktopAuthIdentity'
import { NativePeerCredentialsSchema } from './peerCredential'
import { PermissionSchema } from './permission'
import { ShortcutSchema } from './shortcuts'
import { WalletCallBatchesSchema } from './walletCallBatch'
import { HOT_SIGNER_AUTO_LOCK } from '../../../../resources/domain/signer'
import { SIGNER_ID_PATTERN } from '../../../../resources/domain/signerId'
import { pruneObservedTokenApprovals } from '../../../../resources/domain/tokenApprovals'

const ShortcutsSchema = z.object({
  summon: ShortcutSchema
})

const UpdaterPreferencesSchema = z.object({
  dontRemind: z.array(z.string())
})

const PendingSignerRemovalSchema = z.object({
  addresses: z.array(z.string().regex(/^0x[0-9a-fA-F]{40}$/u)).max(1000),
  deviceId: z.string().min(1).max(256).optional(),
  kind: z.enum(['hardware', 'hot', 'lattice'])
})

const PendingSignerRemovalsSchema = z
  .record(z.string().min(1).max(256), PendingSignerRemovalSchema)
  .superRefine((removals, context) => {
    Object.entries(removals).forEach(([id, removal]) => {
      if (removal.kind === 'hot' && !SIGNER_ID_PATTERN.test(id)) {
        context.addIssue({ code: 'custom', message: 'Invalid hot signer identifier', path: [id] })
      }
    })
  })

// these are individual keys on the main state object
const PreferencesSchema = {
  launch: z.boolean().default(false).describe('Launch Saf0o on system start'),
  reveal: z.boolean().default(false).describe('Show Saf0o when user glides mouse to edge of screen'),
  glideSide: z.enum(['left', 'right']).default('right').describe('Display edge used by Glide'),
  interfaceScale: z
    .union([z.literal(1), z.literal(1.25), z.literal(1.5)])
    .default(1)
    .describe('Requested interface scale'),
  windowTransparency: z
    .number()
    .int()
    .min(0)
    .max(100)
    .default(30)
    .describe('Window background transparency in percent'),
  simulationRpcKeys: z
    .array(z.string().regex(/^[A-Za-z0-9_-]{16,128}$/u))
    .max(32)
    .default([])
    .describe('dRPC keys used to simulate transactions, tried in rotation'),
  autohide: z.boolean().default(false).describe('Automatically hide Saf0o when it loses focus'),
  metasleuthLabels: z
    .boolean()
    .default(true)
    .describe('Look up recipient and contract addresses in MetaSleuth labels'),
  etherscanReputation: z
    .boolean()
    .default(true)
    .describe(
      'Look up your address and recipient and contract addresses on Etherscan for reputation signals'
    ),
  transactionNotifications: z
    .boolean()
    .default(true)
    .describe('Show privacy-safe terminal transaction notifications while Saf0o is hidden'),
  rememberRecentRecipients: z
    .boolean()
    .default(false)
    .describe('Store successful outbound recipients only on this device'),
  accountCloseLock: z
    .boolean()
    .default(false)
    .describe("Lock an account when it's closed instead of when Saf0o restarts"),
  hotSignerAutoLock: z
    .literal(HOT_SIGNER_AUTO_LOCK)
    .default('system')
    .describe('When hot signers lock on their own: with the system, after idle minutes, or never'),
  showLocalNameWithENS: z.boolean(),
  menubarGasPrice: z.boolean().default(false).describe('Show gas price in menu bar'),
  hardwareDerivation: z.string()
}

const notificationTypes = z.enum([
  'alphaWarning',
  'welcomeWarning',
  'externalLinkWarning',
  'explorerWarning',
  'signerRelockChange',
  'gasFeeWarning',
  'betaDisclosure',
  'onboardingWindow',
  'signerCompatibilityWarning',
  // Read-only compatibility for profiles created before migration 53.
  'migrateToPylon'
])

export const MainSchema = z.object({
  _version: z.coerce.number(),
  instanceId: z.uuid(),
  networks: z.object({
    ethereum: z.record(z.coerce.number(), ChainSchema)
  }),
  networksMeta: z.object({
    ethereum: z.record(z.coerce.number(), ChainMetadataSchema)
  }),
  origins: z.record(z.string().describe('Origin Id'), OriginSchema),
  extensionCredentials: ExtensionCredentialsSchema,
  desktopAuthIdentity: DesktopAuthIdentitySchema,
  nativePeerCredentials: NativePeerCredentialsSchema,
  permissions: z.record(
    z.string().describe('Address'),
    z.record(z.string().describe('Origin Id'), PermissionSchema)
  ),
  accounts: z.record(z.string(), AccountSchema),
  pendingAccountRemovals: z.array(z.string().regex(/^0x[0-9a-fA-F]{40}$/u)).default([]),
  pendingSignerRemovals: PendingSignerRemovalsSchema.default({}),
  accountsMeta: z.record(z.string(), AccountMetadataSchema),
  activity: ActivitySchema,
  activityClearedAt: z.number().int().nonnegative().default(0),
  activityTransactionReferences: ActivityTransactionReferencesSchema,
  operationLifecycles: OperationLifecyclesSchema,
  contractVerificationJobs: ContractVerificationJobsSchema.default([]).catch([]),
  outboundAddressMemory: OutboundAddressMemorySchema,
  recentRecipientUses: RecentRecipientUsesSchema,
  observedTokenApprovals: z.unknown().transform((value) => pruneObservedTokenApprovals(value)),
  addressBook: AddressBookSchema,
  balances: z.record(z.string().describe('Address'), z.array(BalanceSchema)),
  dapps: z.record(z.string(), DappSchema),
  dappGuardrails: DappGuardrailsSchema,
  mute: z.partialRecord(notificationTypes, z.boolean()),
  colorway: z.literal('dark').default('dark'),
  colorwayPrimary: ColorwayPrimarySchema,
  shortcuts: ShortcutsSchema,
  updater: UpdaterPreferencesSchema,
  walletCallBatches: WalletCallBatchesSchema,
  ...PreferencesSchema
})

export type Main = z.infer<typeof MainSchema>
