import { workspaceDomains, type WorkspaceDomain } from './workspace-data.ts'

/** Domains named by a live event; `'all'` asks for a full workspace read. */
export type LiveRefreshDomains = readonly WorkspaceDomain[] | 'all'

export type LiveRefreshHandler = (
  domains: LiveRefreshDomains,
  background: boolean,
) => Promise<void>

const knownDomains = new Set<string>(workspaceDomains)

/**
 * Parses one `/api/v1/events` data frame. An empty domain list comes from the
 * gateway when a subscriber lagged behind the broadcast channel, so it means
 * "refresh everything" just like an explicit `"all"`. Malformed or wholly
 * unknown frames yield `null` and are dropped.
 */
export function parseLiveEvent(raw: string): LiveRefreshDomains | null {
  let payload: unknown
  try {
    payload = JSON.parse(raw)
  } catch {
    return null
  }
  if (typeof payload !== 'object' || payload === null) return 'all'
  if (!('domains' in payload)) return 'all'
  const domains = payload.domains
  if (!Array.isArray(domains) || domains.length === 0) return 'all'
  if (domains.includes('all')) return 'all'
  const selected: WorkspaceDomain[] = []
  for (const domain of domains) {
    if (typeof domain === 'string' && knownDomains.has(domain) && !selected.includes(domain as WorkspaceDomain)) {
      selected.push(domain as WorkspaceDomain)
    }
  }
  return selected.length > 0 ? selected : null
}

export const liveRefreshDelayMs = 400

type Waiter = { domains: LiveRefreshDomains; resolve: () => void; reject: (cause: unknown) => void }
type Batch = {
  domains: Set<WorkspaceDomain>
  everything: boolean
  background: boolean
  waiters: Waiter[]
  ready: boolean
  timer?: ReturnType<typeof setTimeout>
}

/** One submitted batch (including its time in the FIFO) and one fixed trailing window. */
export class LiveRefreshCoalescer {
  private active?: Batch
  private pending?: Batch
  private generation = 0
  private readonly handler: LiveRefreshHandler
  private readonly delayMs: number

  constructor(handler: LiveRefreshHandler, delayMs = liveRefreshDelayMs) {
    this.handler = handler
    this.delayMs = delayMs
  }

  hint(domains: LiveRefreshDomains) {
    this.enqueue(domains, true)
  }

  schedule(domains: LiveRefreshDomains, background = true): Promise<void> {
    const batch = this.enqueue(domains, background)
    return new Promise<void>((resolve, reject) => {
      batch.waiters.push({ domains: domains === 'all' ? 'all' : [...domains], resolve, reject })
    })
  }

  private enqueue(domains: LiveRefreshDomains, background: boolean): Batch {
    if (!this.pending) {
      const batch: Batch = { domains: new Set(), everything: false, background: true, waiters: [], ready: false }
      this.pending = batch
      batch.timer = setTimeout(() => {
        if (this.pending !== batch) return
        batch.ready = true
        void this.drain()
      }, this.delayMs)
    }
    const batch = this.pending
    if (domains === 'all') batch.everything = true
    else for (const domain of domains) batch.domains.add(domain)
    batch.background &&= background
    return batch
  }

  /** Only the live batch that actually observed expiry owns its error. */
  cancel(activeError?: unknown) {
    ++this.generation
    const { active, pending } = this
    this.active = this.pending = undefined
    clearTimeout(pending?.timer)
    for (const waiter of active?.waiters ?? []) {
      if (activeError !== undefined) waiter.reject(activeError)
      else waiter.resolve()
    }
    for (const waiter of pending?.waiters ?? []) waiter.resolve()
  }

  private async drain() {
    if (this.active || !this.pending?.ready) return
    const generation = this.generation
    const batch = this.pending
    this.active = batch
    this.pending = undefined
    try {
      await this.handler(batch.everything ? 'all' : [...batch.domains], batch.background)
      if (this.active === batch) for (const waiter of batch.waiters) waiter.resolve()
    } catch (cause) {
      if (this.active === batch) for (const waiter of batch.waiters) waiter.reject(cause)
    } finally {
      if (generation === this.generation && this.active === batch) {
        this.active = undefined
        void this.drain()
      }
    }
  }
}
