import { EventEmitter } from 'events'

import { installSignerAutoLock } from '../../../main/security/signerLockLifecycle'

let idleSeconds = 0
let setting: Parameters<typeof installSignerAutoLock>[1] extends () => infer T ? T : never
let monitor: EventEmitter & { getSystemIdleTime: () => number }
let lock: jest.Mock
let remove: () => void

beforeEach(() => {
  jest.useFakeTimers()
  idleSeconds = 0
  setting = 'system'
  lock = jest.fn()
  monitor = Object.assign(new EventEmitter(), { getSystemIdleTime: () => idleSeconds })
  remove = installSignerAutoLock(monitor, () => setting, lock)
})

afterEach(() => {
  remove()
  jest.useRealTimers()
})

it('locks on suspend and screen lock, then removes both handlers', () => {
  monitor.emit('suspend')
  monitor.emit('lock-screen')
  expect(lock.mock.calls).toEqual([['system suspend'], ['screen lock']])

  remove()
  setting = 5
  idleSeconds = 3600
  monitor.emit('suspend')
  monitor.emit('lock-screen')
  jest.advanceTimersByTime(60_000)
  expect(lock).toHaveBeenCalledTimes(2)
})

it('locks once the system is idle for the chosen minutes, and follows a changed setting', () => {
  setting = 5
  idleSeconds = 299
  jest.advanceTimersByTime(10_000)
  expect(lock).not.toHaveBeenCalled()

  idleSeconds = 300
  setting = 15
  jest.advanceTimersByTime(10_000)
  expect(lock).not.toHaveBeenCalled()

  setting = 5
  jest.advanceTimersByTime(10_000)
  expect(lock).toHaveBeenCalledWith('idle timeout')
})

it('has no idle limit by default, so an update does not change when signers lock', () => {
  idleSeconds = 1_000_000
  jest.advanceTimersByTime(60_000)
  expect(lock).not.toHaveBeenCalled()
})

it('never locks on its own when set to never', () => {
  setting = 'never'
  idleSeconds = 1_000_000
  monitor.emit('suspend')
  monitor.emit('lock-screen')
  jest.advanceTimersByTime(60_000)
  expect(lock).not.toHaveBeenCalled()
})
