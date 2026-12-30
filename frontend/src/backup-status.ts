import type { BackupStatus } from './backup'

type RefreshReason = 'initial' | 'manual' | 'mutation'
type ScheduledReason = 'poll' | 'retry'
export type BackupReader = {
  refresh(reason: RefreshReason): Promise<void>
  dispose(): void
}

type BackupReadPorts = {
  read(signal: AbortSignal): Promise<BackupStatus>
  accept(next: BackupStatus): void
  isActive(status: BackupStatus): boolean
  hasWatch(): boolean
  setLoading(value: boolean): void
  setError(cause: unknown | null): void
}

type Clock = {
  setTimeout(callback: () => void, ms: number): number
  clearTimeout(handle: number): void
}

type Reading = {
  id: number
  controller: AbortController
  loading: boolean
  release(): void
}

const pollDelay = 2000
const retryDelays = [2000, 4000, 8000]
const readTimeout = 15000

function transient(cause: unknown) {
  const status = (cause as { status?: number } | null)?.status
  return status === undefined || status === 0 || status === 408 || status === 429 || (status >= 500 && status < 600)
}

// Each mount owns one reader. A write can supersede a slow manual read or
// poll synchronously, before a snapshot can settle the newly registered job.
export function createBackupStatusReader(ports: BackupReadPorts, clock: Clock = window): BackupReader {
  let issued = 0
  let active: Reading | null = null
  let disposed = false
  let wake: number | undefined
  let lastAccepted: BackupStatus | null = null
  let failures = 0

  function owns(request: Reading) {
    return !disposed && active === request && request.id === issued
  }

  function retire() {
    if (wake !== undefined) clock.clearTimeout(wake)
    wake = undefined
    const previous = active
    active = null
    if (previous) {
      // A transport may ignore abort. Release any enclosing write immediately.
      previous.release()
      previous.controller.abort()
    }
  }

  function scheduleNext(id: number, reason: ScheduledReason, delay: number) {
    const handle = clock.setTimeout(() => {
      if (disposed || issued !== id || wake !== handle || active) return
      wake = undefined
      void start(reason)
    }, delay)
    wake = handle
  }

  async function start(reason: RefreshReason | ScheduledReason) {
    if (disposed) return
    const id = ++issued
    const foreground = reason === 'manual' || reason === 'initial'
    const loading = foreground || !!active?.loading
    retire()
    if (disposed || id !== issued) return
    if (foreground || reason === 'mutation') failures = 0

    const controller = new AbortController()
    let timedOut = false
    const request: Reading = { id, controller, loading, release() {} }
    const stopped = new Promise<null>(resolve => {
      const deadline = clock.setTimeout(() => {
        if (!owns(request)) return
        timedOut = true
        resolve(null)
        controller.abort()
      }, readTimeout)
      request.release = () => {
        clock.clearTimeout(deadline)
        resolve(null)
      }
    })
    active = request
    if (foreground) ports.setLoading(true)
    let nextRead: ScheduledReason | undefined
    try {
      const next = await Promise.race([ports.read(controller.signal), stopped])
      if (!owns(request)) return
      if (timedOut) throw new Error('Backup status request timed out')
      if (!next) return
      ports.accept(next)
      lastAccepted = next
      failures = 0
      ports.setError(null)
      // A successful listing is authoritative, even if an older check watch
      // has not found a matching start time. Only failures need local watches.
      if (ports.isActive(next)) nextRead = 'poll'
    } catch (cause) {
      if (!owns(request)) return
      ports.setError(cause)
      if (transient(cause) && (ports.hasWatch() || (lastAccepted && ports.isActive(lastAccepted)))) {
        failures++
        if (failures <= retryDelays.length) nextRead = 'retry'
      }
    } finally {
      if (owns(request)) {
        request.release()
        if (request.loading) ports.setLoading(false)
        active = null
        if (nextRead) scheduleNext(id, nextRead, nextRead === 'poll' ? pollDelay : retryDelays[failures - 1])
      }
    }
  }

  return {
    refresh: start,
    dispose() {
      disposed = true
      retire()
    },
  }
}
