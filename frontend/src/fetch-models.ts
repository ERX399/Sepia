// Pure helpers for the provider "fetch models" dialog. Detection runs against
// every key of the provider's first address (unified channels share one model
// catalog across addresses); results are merged into a union and kept per key.

export type KeyDetection = { keyId: number; models: string[] | null; error: string | null }

/** How many keys the console asks at once when it detects models, tests keys
 *  or probes inference. It matches the gateway's own limit for the hourly
 *  model sync, so one click never opens one request per key. */
export const KEY_PROBE_CONCURRENCY = 4
const KEY_PROBE_TIMEOUT_MS = 60_000

type ProbePool = { active: number; waiting: Set<() => void> }
// A reopened editor shares the provider's slots until the old requests settle.
// New drafts use null. Callers without a provider argument get a private pool.
const pools = new Map<number | null, ProbePool>()

/** Report results as they land, then return them in input order. Cancellation
 *  discards the run. An unexpected rejection stops dispatch and rejects it. */
export function runWithConcurrency<T, R>(
  items: readonly T[], limit: number, task: (item: T) => Promise<R>, onResult: (result: R) => void,
  signal?: AbortSignal, providerId?: number | null,
): Promise<R[]> {
  if (!items.length || signal?.aborted) return Promise.resolve([])
  const shared = providerId !== undefined
  const pool = (shared && pools.get(providerId)) || { active: 0, waiting: new Set<() => void>() }
  if (shared) pools.set(providerId, pool)

  return new Promise((resolve, reject) => {
    const results: R[] = new Array(items.length)
    let next = 0
    let completed = 0
    let stopped = false
    const stop = () => {
      stopped = true
      pool.waiting.delete(startNext)
      signal?.removeEventListener('abort', cancel)
    }
    const cancel = () => {
      stop()
      resolve([])
    }
    const startNext = async () => {
      const index = next++
      if (next === items.length) pool.waiting.delete(startNext)
      pool.active++
      try {
        const result = await task(items[index])
        if (stopped) return
        results[index] = result
        onResult(result)
        if (++completed === items.length) {
          stop()
          resolve(results)
        }
      } catch (cause) {
        if (stopped) return
        stop()
        reject(cause)
      } finally {
        pool.active--
        const resume = pool.waiting.values().next().value
        if (resume) resume()
        else if (shared && !pool.active) pools.delete(providerId)
      }
    }
    signal?.addEventListener('abort', cancel)
    pool.waiting.add(startNext)
    while (pool.active < Math.max(1, limit) && pool.waiting.has(startNext)) void startNext()
  })
}

// A numeric kind identifies an independent, single-row scope detection.
export type ProbeKind = 'check' | 'probe' | 'fetch' | number
export type ProbeRun = { id: number; kind: ProbeKind; ids: Set<number> }
type ProbeInput = 'config' | 'target' | number

/** One session per editor. Stamp edits and runs on the same clock so even an
 *  edit followed by a revert invalidates work started before the edit. */
export function createProbeSession(onChange: (runs: ProbeRun[]) => void, onError: (cause: unknown) => void) {
  let sequence = 0
  const revisions = new Map<ProbeInput, number>()
  const active = new Map<ProbeKind, { run: ProbeRun; controller: AbortController; current: () => boolean }>()
  const publish = () => onChange(Array.from(active.values(), ({ run }) => run))
  const cancel = (kind: ProbeKind) => {
    const batch = active.get(kind)
    if (!batch) return
    active.delete(kind)
    batch.controller.abort()
    publish()
  }
  // Cleanup also runs on unmount. The next editor starts with no running jobs.
  const reset = () => {
    for (const batch of active.values()) batch.controller.abort()
    active.clear()
    revisions.clear()
  }
  const revise = (input: ProbeInput) => {
    revisions.set(input, ++sequence)
    for (const [kind, batch] of active) {
      if (!batch.current()) cancel(kind)
    }
  }
  const run = async <Key extends { id: number }, Result>(
    kind: ProbeKind, providerId: number | null, keys: Key[],
    task: (key: Key, signal: AbortSignal) => Promise<Result>,
    onResult: (result: Result) => void,
    onComplete?: (results: Result[]) => void,
  ) => {
    cancel(kind)
    const id = ++sequence
    const controller = new AbortController()
    const ids = new Set(keys.map((key) => key.id))
    const unchanged = (input: ProbeInput) => (revisions.get(input) ?? 0) < id
    const current = () => active.get(kind)?.run.id === id && !controller.signal.aborted &&
      unchanged('config') && (kind !== 'probe' || unchanged('target')) && keys.every((key) => unchanged(key.id))
    active.set(kind, { run: { id, kind, ids }, controller, current })
    publish()
    try {
      const results = await runWithConcurrency(keys, KEY_PROBE_CONCURRENCY,
        // Start the deadline on dispatch. Fetch also observes it while reading the body.
        (key) => task(key, AbortSignal.any([controller.signal, AbortSignal.timeout(KEY_PROBE_TIMEOUT_MS)])),
        (result) => {
          if (current()) onResult(result)
        }, controller.signal, providerId)
      if (current()) onComplete?.(results)
    } catch (cause) {
      if (current()) onError(cause)
    } finally {
      if (current()) {
        active.delete(kind)
        publish()
      }
    }
  }
  return { run, cancel, reset, revise }
}

/** Retrying one action leaves the other panel and unrelated scopes intact. */
export function clearKeyResults<Key extends { id: number; check: unknown; probe: unknown; scopeError: string | null }>(
  keys: Key[], kind: 'check' | 'probe' | 'scope' | 'all', targets?: Key[],
): Key[] {
  const ids = targets && new Set(targets.map((key) => key.id))
  return keys.map((key) => {
    if (ids && !ids.has(key.id)) return key
    if (kind === 'probe') return { ...key, probe: null }
    if (kind === 'check') return { ...key, check: null }
    if (kind === 'scope') return { ...key, scopeError: null }
    return { ...key, check: null, probe: null, scopeError: null }
  })
}

/** New rows added during a run do not count as pending or completed. */
export function keyProgress<Key extends { id: number; check: { ok: boolean } | null; probe: { ok: boolean } | null }>(
  keys: Key[], kind: 'check' | 'probe', run?: ProbeRun,
) {
  const rows = keys.filter((key) => run ? run.ids.has(key.id) : key[kind] !== null)
  const count = rows.filter((key) => key[kind] !== null).length
  const waiting = count < rows.length
  const passed = !waiting && count > 0 && rows.every((key) => key[kind]?.ok)
  return { rows, count, waiting, passed }
}

/** An empty catalog is conclusive only once every key has answered. */
export function catalogProgress(results: KeyDetection[], fetching: boolean) {
  const models = mergeDetectedModels(results)
  return {
    models,
    showUnion: !fetching || models.length > 0,
    failed: !fetching && results.length > 0 && !models.length,
  }
}

/** Union of every successful key's catalog, de-duplicated, first-seen order. */
export function mergeDetectedModels(results: KeyDetection[]): string[] {
  const seen: string[] = []
  for (const result of results) {
    for (const model of result.models || []) {
      if (!seen.includes(model)) seen.push(model)
    }
  }
  return seen
}

/** Case-insensitive substring filter shared by the union and per-key lists. */
export function filterModels(models: string[], query: string): string[] {
  const needle = query.trim().toLowerCase()
  if (!needle) return models
  return models.filter((model) => model.toLowerCase().includes(needle))
}

/** Show matches as they arrive, but defer all empty states until the batch ends. */
export function searchCatalog(models: string[], query: string, fetching: boolean) {
  const visible = filterModels(models, query)
  return { visible, showEmpty: !fetching && !visible.length }
}

/** Merge a selection into the configured list without duplicates, keeping order. */
export function addSelectedModels(current: string[], selected: string[]): string[] {
  const merged = [...current]
  for (const model of selected) {
    if (!merged.includes(model)) merged.push(model)
  }
  return merged
}

/**
 * How many of `selected` are actually missing from `current`: what an add
 * action really appends. The fetch results preselect models the list already
 * has, so the selected count alone overstates the change (issue #593).
 */
export function countAddedModels(current: string[], selected: string[]): number {
  return selected.filter((model) => !current.includes(model)).length
}