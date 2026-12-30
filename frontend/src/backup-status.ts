import type { BackupStatus } from './backup'

type RefreshReason = 'initial' | 'manual' | 'mutation'
export type BackupReader = {
  refresh(reason: RefreshReason): Promise<void>
  dispose(): void
}

type BackupReadPorts = {
  read(signal: AbortSignal): Promise<BackupStatus>
  accept(next: BackupStatus): void
  isActive(status: BackupStatus): boolean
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
  release(): void
}

// Each mount owns one reader. A write can supersede a slow manual read or
// poll synchronously, before a snapshot can settle the newly registered job.
export function createBackupStatusReader(ports: BackupReadPorts, clock: Clock = window): BackupReader {
  let issued = 0
  let active: Reading | null = null
  let disposed = false
  let wake: number | undefined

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

  function scheduleNext(id: number) {
    const handle = clock.setTimeout(() => {
      if (disposed || issued !== id || wake !== handle || active) return
      wake = undefined
      void start('poll')
    }, 2000)
    wake = handle
  }

  async function start(reason: RefreshReason | 'poll') {
    if (disposed) return
    const id = ++issued
    retire()
    if (disposed || id !== issued) return
    const request: Reading = { id, controller: new AbortController(), release() {} }
    const stopped = new Promise<null>(resolve => { request.release = () => resolve(null) })
    active = request
    if (reason === 'manual' || reason === 'initial') ports.setLoading(true)
    let poll = false
    try {
      const next = await Promise.race([ports.read(request.controller.signal), stopped])
      if (!next || !owns(request)) return
      ports.accept(next)
      ports.setError(null)
      poll = ports.isActive(next)
    } catch (cause) {
      if (owns(request)) ports.setError(cause)
    } finally {
      if (owns(request)) {
        ports.setLoading(false)
        active = null
        if (poll) scheduleNext(id)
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
