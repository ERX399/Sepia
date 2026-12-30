import type { api, ApiProxyRefreshJob, ApiProxySubscription } from './api'
import {
  mapProxySubscriptionRefresh,
  mapProxySubscriptionRefreshAnswer,
  proxySubscriptionRefreshRunning,
  type ProxySubscriptionRefresh,
} from './proxy-pool.ts'

type TrackedRefresh = ProxySubscriptionRefresh | { phase: 'starting'; poolId: number }
export type ProxyRefreshJobs = Record<number, TrackedRefresh>

export function runningProxyRefresh(job: TrackedRefresh | undefined) {
  return job && job.phase !== 'starting' && proxySubscriptionRefreshRunning(job) ? job : null
}

type RefreshOptions = {
  request: typeof api
  onChange: (jobs: ProxyRefreshJobs) => void
  onSettled: (job: ProxySubscriptionRefresh) => Promise<void>
  notify: (message: string) => void
}

const refreshPath = (poolId: number, id: number) => `/api/v1/proxy-pools/${poolId}/subscriptions/${id}/refresh`

// Compare the original timestamp strings. Two runs can start within one millisecond.
function sameRun(a: ProxySubscriptionRefresh, b: ProxySubscriptionRefresh) {
  return a.poolId === b.poolId && a.subscriptionId === b.subscriptionId && a.startedAt === b.startedAt
}

export function createProxyRefreshTracker({ request, onChange, onSettled, notify }: RefreshOptions) {
  let jobs: ProxyRefreshJobs = {}
  // One GET per subscription and run. A cancelled run may stay unresolved
  // while its replacement and its peers continue on their own schedules.
  const inFlightGets = new Map<number, ProxySubscriptionRefresh>()
  const reportError = (cause: unknown) => notify(cause instanceof Error ? cause.message : String(cause))

  function update(id: number, job: TrackedRefresh | null) {
    jobs = { ...jobs }
    if (job === null) delete jobs[id]
    else jobs[id] = job
    onChange(jobs)
  }

  function isCurrent(job: ProxySubscriptionRefresh) {
    const current = runningProxyRefresh(jobs[job.subscriptionId])
    return current !== null && sameRun(current, job)
  }

  async function track(job: ProxySubscriptionRefresh) {
    // Mark terminal jobs before reloading. A concurrent poll and cancel can both see the end.
    update(job.subscriptionId, job)
    if (proxySubscriptionRefreshRunning(job)) return
    try {
      await onSettled(job)
    } catch (cause) {
      if (jobs[job.subscriptionId] === job) reportError(cause)
    } finally {
      if (jobs[job.subscriptionId] === job) update(job.subscriptionId, null)
    }
  }

  async function start(poolId: number, id: number) {
    if (jobs[id]) return
    const starting = { phase: 'starting', poolId } as const
    update(id, starting)
    let job: ProxySubscriptionRefresh
    try {
      const answer = await request<ApiProxyRefreshJob | ApiProxySubscription>(refreshPath(poolId, id), { method: 'POST' })
      job = mapProxySubscriptionRefreshAnswer(answer)
    } catch (cause) {
      if (jobs[id] !== starting) return
      update(id, null)
      reportError(cause)
      return
    }
    if (jobs[id] !== starting) return
    if (job.poolId !== poolId || job.subscriptionId !== id) return update(id, null)
    await track(job)
  }

  async function follow(job: ProxySubscriptionRefresh, method: 'GET' | 'DELETE') {
    if (!isCurrent(job)) return
    const id = job.subscriptionId
    if (method === 'GET') {
      const inFlight = inFlightGets.get(id)
      if (inFlight && sameRun(inFlight, job)) return
      inFlightGets.set(id, job)
    }
    const path = refreshPath(job.poolId, id)
    let raw: ApiProxyRefreshJob | null
    try {
      raw = method === 'DELETE'
        ? await request<ApiProxyRefreshJob>(path, { method: 'DELETE' })
        : await request<ApiProxyRefreshJob | null>(path, { cache: 'no-store' })
    } catch (cause) {
      if (method === 'GET' && inFlightGets.get(id) === job) inFlightGets.delete(id)
      if (!isCurrent(job)) return
      if (method === 'GET') update(id, null)
      reportError(cause)
      return
    }
    if (method === 'GET' && inFlightGets.get(id) === job) inFlightGets.delete(id)
    // A late response must never change the state of a subsequent run.
    if (!isCurrent(job)) return
    const next = raw === null ? null : mapProxySubscriptionRefresh(raw)
    // The gateway exposes only the latest run. A removed or replaced run is no longer observable.
    if (!next || !sameRun(job, next)) {
      update(id, null)
      return
    }
    // A slow list reload after settlement must not delay polling the other subscriptions.
    void track(next)
  }

  async function poll() {
    const started = Object.values(jobs).filter((job) => job.phase !== 'starting')
    // Do not await every subscription. One old GET must never hold the next
    // timer, and the in-flight map prevents that row from being duplicated.
    for (const job of started) void follow(job, 'GET')
  }

  // Retire even a pending start. Late replies must not restore a deleted row.
  function forget(poolId: number, subscriptionId?: number) {
    for (const [id, job] of Object.entries(jobs)) {
      if (job.poolId === poolId && (subscriptionId === undefined || Number(id) === subscriptionId)) {
        inFlightGets.delete(Number(id))
        update(Number(id), null)
      }
    }
  }

  return {
    forget,
    start,
    poll,
    cancel: (job: ProxySubscriptionRefresh) => follow(job, 'DELETE'),
    clear: () => { jobs = {}; inFlightGets.clear() },
  }
}
