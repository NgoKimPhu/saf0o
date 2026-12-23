import type { HotSignerAutoLock } from '../../resources/domain/signer'

interface PowerLockMonitor {
  on(event: 'lock-screen' | 'suspend', listener: () => void): unknown
  removeListener(event: 'lock-screen' | 'suspend', listener: () => void): unknown
  getSystemIdleTime(): number
}

const IDLE_CHECK_MS = 10_000

// 'system' locks on screen lock and sleep only. A number adds a system-idle limit in minutes.
// 'never' turns off all three, so a signer stays unlocked until quit, a manual lock or the close setting.
export function installSignerAutoLock(
  monitor: PowerLockMonitor,
  autoLock: () => HotSignerAutoLock,
  lock: (reason: string) => void
) {
  const onSystemEvent = (reason: string) => () => {
    if (autoLock() !== 'never') lock(reason)
  }
  const onSuspend = onSystemEvent('system suspend')
  const onLockScreen = onSystemEvent('screen lock')
  const idleCheck = setInterval(() => {
    const limit = autoLock()
    if (typeof limit === 'number' && monitor.getSystemIdleTime() >= limit * 60) lock('idle timeout')
  }, IDLE_CHECK_MS)
  idleCheck.unref?.()

  monitor.on('suspend', onSuspend)
  monitor.on('lock-screen', onLockScreen)

  return () => {
    clearInterval(idleCheck)
    monitor.removeListener('suspend', onSuspend)
    monitor.removeListener('lock-screen', onLockScreen)
  }
}
