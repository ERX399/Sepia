import { workspaceDomains, workspaceFailure, type ReadPart, type ReadReport, type WorkspaceDomain } from './workspace-data.ts'

/** Domains named by a live event; `'all'` asks for a full workspace read. */
export type LiveRefreshDomains = readonly WorkspaceDomain[] | 'all'

export type LiveResult = Pick<ReadReport, 'failed' | 'retry'>

export type LiveRefreshHandler = (
  domains: LiveRefreshDomains,
  background: boolean,
) => Promise<void | LiveResult>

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
  automatic: Set<WorkspaceDomain>
  superseded?: Set<ReadPart>
  everything: boolean
  background: boolean
  waiters: Waiter[]
  ready: boolean
  timer?: ReturnType<typeof setTimeout>
}

const retryDelays = [1000, 4000]

function settleWaiters(waiters: Waiter[], result: LiveResult | void) {
  for (const waiter of waiters) {
    const failure = result && workspaceFailure(result.failed, waiter.domains)
    if (failure) waiter.reject(failure.cause)
    else waiter.resolve()
  }
}

function covers(batch: Batch | undefined, domain: WorkspaceDomain): boolean {
  if (!batch) return false
  return batch.everything || batch.domains.has(domain) || batch.automatic.has(domain) ||
    (domain === 'routes' && (batch.domains.has('providers') || batch.automatic.has('providers')))
}

/** One submitted batch (including its time in the FIFO) and one fixed trailing window. */
export class LiveRefreshCoalescer {
  private active?: Batch
  private pending?: Batch
  private recheckWaiters: Waiter[] = []
  private generation = 0
  private hidden = false
  private readonly retries = new Map<WorkspaceDomain, { attempts: number; due?: number }>()
  private retryTimer?: ReturnType<typeof setTimeout>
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
      if (batch.ready) void this.drain()
    })
  }

  setHidden(hidden: boolean) {
    this.hidden = hidden
    // Merge overdue work before releasing an already elapsed window.
    if (!hidden) this.enqueueDueRetries()
    this.armRetryTimer()
    if (!hidden) void this.drain()
  }

  /** A direct read supersedes automatic work. Only success resets its budget. */
  supersede(parts: Iterable<ReadPart>, resetBudget = false) {
    if (!this.retries.size && !this.active) return
    const pending = this.pending
    const covered = new Set(parts)
    if (covered.has('providers')) covered.add('routes')
    // A live batch ahead of this direct read in the FIFO may still fail.
    if (!resetBudget && this.active) {
      const superseded = this.active.superseded ??= new Set<ReadPart>()
      for (const part of covered) superseded.add(part)
    }
    for (const [domain, retry] of this.retries) {
      if (!covered.has(domain)) continue
      if (resetBudget) this.retries.delete(domain)
      else retry.due = undefined
      pending?.automatic.delete(domain)
    }
    if (pending && !pending.everything && !pending.domains.size && !pending.automatic.size && !pending.waiters.length) {
      clearTimeout(pending.timer)
      this.pending = undefined
    }
    this.armRetryTimer()
  }

  private armRetryTimer() {
    clearTimeout(this.retryTimer)
    this.retryTimer = undefined
    if (this.hidden) return
    let earliest = Infinity
    for (const retry of this.retries.values()) earliest = Math.min(earliest, retry.due ?? Infinity)
    if (earliest === Infinity) return
    const timer = setTimeout(() => {
      if (timer !== this.retryTimer) return
      this.enqueueDueRetries()
      this.armRetryTimer()
    }, Math.max(0, earliest - Date.now()))
    this.retryTimer = timer
  }

  private enqueueDueRetries() {
    const now = Date.now()
    for (const [domain, retry] of this.retries) {
      if (retry.due === undefined || retry.due > now) continue
      retry.due = undefined
      if (!covers(this.pending, domain) && !covers(this.active, domain)) {
        this.enqueue([domain], true, true)
      }
    }
  }

  private recordResult(batch: Batch, result: LiveResult | void) {
    for (const domain of workspaceDomains) {
      if (!covers(batch, domain)) continue
      if (!result?.failed.has(domain)) {
        this.retries.delete(domain)
        continue
      }
      const retry = this.retries.get(domain) ?? { attempts: 0 }
      retry.due = undefined
      if (batch.background && result.retry.includes(domain) && retry.attempts < retryDelays.length &&
          !batch.superseded?.has(domain) && !covers(this.pending, domain)) {
        retry.due = Date.now() + retryDelays[retry.attempts]
      }
      this.retries.set(domain, retry)
    }
    this.armRetryTimer()
  }

  private enqueue(domains: LiveRefreshDomains, background: boolean, automatic = false): Batch {
    if (!this.pending) {
      const batch: Batch = {
        domains: new Set(), automatic: new Set(), everything: false, background: true, waiters: [], ready: false,
      }
      this.pending = batch
      batch.timer = setTimeout(() => {
        if (this.pending !== batch) return
        batch.ready = true
        void this.drain()
      }, this.delayMs)
    }
    const batch = this.pending
    if (domains === 'all') batch.everything = true
    else {
      const target = automatic ? batch.automatic : batch.domains
      for (const domain of domains) target.add(domain)
    }
    batch.background &&= background
    return batch
  }

  private detachBatches() {
    ++this.generation
    clearTimeout(this.retryTimer)
    this.retryTimer = undefined
    const { active, pending } = this
    this.active = this.pending = undefined
    clearTimeout(pending?.timer)
    return { active, pending }
  }

  /** A newer check inherits these subscriptions until identity is known. */
  pauseForRecheck() {
    const { active, pending } = this.detachBatches()
    for (const retry of this.retries.values()) retry.due = undefined
    for (const batch of [active, pending]) {
      if (batch) this.recheckWaiters.push(...batch.waiters)
    }
  }

  finishRecheck(result?: LiveResult) {
    settleWaiters(this.recheckWaiters, result)
    this.recheckWaiters = []
  }

  /** Only the live batch that actually observed expiry owns its error. */
  cancel(activeError?: unknown) {
    const { active, pending } = this.detachBatches()
    this.retries.clear()
    this.finishRecheck()
    for (const waiter of active?.waiters ?? []) {
      if (activeError !== undefined) waiter.reject(activeError)
      else waiter.resolve()
    }
    for (const waiter of pending?.waiters ?? []) waiter.resolve()
  }

  private async drain() {
    if (this.active || !this.pending?.ready) return
    if (this.hidden && !this.pending.waiters.length) return
    const generation = this.generation
    const batch = this.pending
    this.active = batch
    this.pending = undefined
    for (const domain of batch.automatic) {
      const retry = this.retries.get(domain)
      if (retry) retry.attempts++
    }
    try {
      const domains = batch.everything ? 'all' : [...new Set([...batch.domains, ...batch.automatic])]
      const result = await this.handler(domains, batch.background)
      if (this.active !== batch) return
      this.recordResult(batch, result)
      settleWaiters(batch.waiters, result)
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
