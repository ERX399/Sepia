import assert from 'node:assert/strict'
import test from 'node:test'
import { setImmediate as tick } from 'node:timers/promises'
import {
  addSelectedModels, catalogProgress, clearKeyResults, countAddedModels, createProbeSession, filterModels,
  KEY_PROBE_CONCURRENCY, keyProgress, mergeDetectedModels, runWithConcurrency, searchCatalog,
} from './fetch-models.ts'

test('merges per-key catalogs into a de-duplicated union, first-seen order', () => {
  const results = [
    { keyId: 1, models: ['gpt-a', 'gpt-b'], error: null },
    { keyId: 2, models: ['gpt-b', 'gpt-c'], error: null },
    { keyId: 3, models: null, error: 'upstream HTTP 401' },
  ]
  assert.deepEqual(mergeDetectedModels(results), ['gpt-a', 'gpt-b', 'gpt-c'])
  assert.deepEqual(mergeDetectedModels([{ keyId: 1, models: null, error: 'offline' }]), [])
  assert.deepEqual(mergeDetectedModels([]), [])
})

test('one search query filters both the union and per-key lists case-insensitively', () => {
  const models = ['gpt-4o', 'claude-sonnet', 'GPT-4o-mini', 'gemini-flash']
  assert.deepEqual(filterModels(models, 'gpt'), ['gpt-4o', 'GPT-4o-mini'])
  assert.deepEqual(filterModels(models, '  CLAUDE  '), ['claude-sonnet'])
  assert.deepEqual(filterModels(models, ''), models)
  assert.deepEqual(filterModels(models, '   '), models)
  assert.deepEqual(filterModels(models, 'no-match'), [])
})

test('adding a selection keeps configured order and never duplicates', () => {
  assert.deepEqual(addSelectedModels(['gpt-a'], ['gpt-a', 'gpt-b', 'gpt-b']), ['gpt-a', 'gpt-b'])
  assert.deepEqual(addSelectedModels([], ['x', 'y']), ['x', 'y'])
  assert.deepEqual(addSelectedModels(['x'], []), ['x'])
})

test('the added count is what the merge appends, not the selection size', () => {
  // Fetch results preselect models the list already has (#593): the notice
  // must count only the genuinely new ones, and zero means "already in list".
  assert.equal(countAddedModels(['demo-a'], ['demo-a']), 0)
  assert.equal(countAddedModels(['demo-a'], ['demo-a', 'demo-b']), 1)
  assert.equal(countAddedModels([], ['demo-b']), 1)
  assert.equal(countAddedModels(['demo-a'], ['demo-a', 'demo-a', 'demo-b']), 1)
})

test('a bounded run keeps at most `limit` tasks in flight and reports each result as it lands', async () => {
  let inFlight = 0
  let peak = 0
  const pending = []
  const reported = []
  const tick = () => new Promise((resolve) => setImmediate(resolve))
  const run = runWithConcurrency([1, 2, 3, 4, 5], 2, (item) => new Promise((resolve) => {
    inFlight += 1
    peak = Math.max(peak, inFlight)
    pending.push(() => { inFlight -= 1; resolve(item * 10) })
  }), (result) => reported.push(result))
  assert.equal(pending.length, 2, 'only `limit` tasks start before any of them lands')
  assert.deepEqual(reported, [])
  // The second key answers first: its result is reported at once and the
  // third key starts in the freed slot.
  pending[1]()
  await tick()
  assert.deepEqual(reported, [20])
  assert.equal(pending.length, 3)
  while (pending.length) {
    pending.shift()()
    await tick()
  }
  assert.deepEqual(await run, [10, 20, 30, 40, 50])
  assert.deepEqual(reported, [20, 10, 30, 40, 50])
  assert.equal(peak, 2)
})

test('a bounded run with a limit at or above the item count behaves like Promise.all', async () => {
  const reported = []
  assert.deepEqual(await runWithConcurrency([], KEY_PROBE_CONCURRENCY, async () => 1, (result) => reported.push(result)), [])
  assert.deepEqual(reported, [])
  assert.deepEqual(await runWithConcurrency(['a', 'b'], 4, async (item) => item.toUpperCase(), (result) => reported.push(result)), ['A', 'B'])
  assert.deepEqual(reported, ['A', 'B'])
})

test('a rejected task rejects the bounded run', async () => {
  await assert.rejects(runWithConcurrency([1, 2, 3], 2, async (item) => { if (item === 2) throw new Error('offline'); return item }, () => {}), /offline/)
})

const keys = Array.from({ length: 6 }, (_, id) => ({ id }))

function editor() {
  const state = { runs: [], requests: [], reported: [], summaries: [], errors: [] }
  const session = createProbeSession((runs) => { state.runs = runs }, (error) => state.errors.push(error))
  const start = (kind, providerId = 71, targets = keys) => session.run(kind, providerId, targets,
    ({ id }, signal) => {
      // Simulate a server that ignores cancellation until we explicitly settle it.
      const request = Promise.withResolvers()
      state.requests.push({ ...request, id, signal })
      return request.promise
    },
    (result) => state.reported.push(result),
    (results) => state.summaries.push(results))
  return { session, state, start }
}

test('A02: cancelled work never refills slots, publishes results or finishes a reopened draft', async () => {
  for (const providerId of [null, 71]) {
    const { session, state, start } = editor()
    const old = start('fetch', providerId)
    const [{ id }] = state.runs
    assert.equal(state.requests.length, 4)
    session.cancel('fetch')
    assert.deepEqual(state.runs, [])
    assert.ok(state.requests.every(({ signal }) => signal.aborted))
    const retry = start('fetch', providerId, keys.slice(0, 2))
    assert.equal(state.requests.length, 4)
    await old
    assert.ok(state.runs[0].id > id, 'obsolete finally must not clear the retry')
    state.requests[0].reject(new Error('late failure'))
    await tick()
    assert.equal(state.requests.length, 5)
    assert.equal(state.requests[4].id, 0)
    for (const request of state.requests.slice(1, 4)) request.resolve('late')
    await tick()
    assert.deepEqual(state.requests.map((request) => request.id), [0, 1, 2, 3, 0, 1])
    assert.deepEqual(state.reported, [])
    assert.deepEqual(state.summaries, [])
    assert.deepEqual(state.errors, [])
    state.requests[5].resolve('second')
    await tick()
    assert.deepEqual(state.reported, ['second'])
    state.requests[4].resolve('first')
    await retry
    assert.deepEqual(state.summaries, [['first', 'second']])
    assert.deepEqual(state.runs, [])
  }
})

test('A02: unmount drops queued work and remounted scope rows share slots only with their provider', async () => {
  const old = editor()
  const pending = old.start('probe')
  old.session.reset()
  const next = editor()
  const skipped = next.start(4, 71, [keys[4]])
  const kept = next.start(5, 71, [keys[5]])
  next.session.cancel(4)
  await skipped
  const other = next.start('fetch', 72, [keys[0]])
  assert.deepEqual(next.state.requests.map(({ id }) => id), [0])
  assert.ok(old.state.requests.every(({ signal }) => signal.aborted))
  for (const request of old.state.requests) request.resolve('late')
  await pending
  await tick()
  assert.equal(old.state.requests.length, 4)
  assert.deepEqual(old.state.reported, [])
  assert.deepEqual(old.state.summaries, [])
  assert.deepEqual(next.state.requests.map(({ id }) => id), [0, 5])
  for (const request of next.state.requests) request.resolve(request.id)
  await Promise.all([kept, other])
  assert.deepEqual(next.state.runs, [])
})

test('A02: a rejected task stops sibling workers from reporting or dispatching more items', async () => {
  const held = Promise.withResolvers()
  const started = []
  const reported = []
  const run = runWithConcurrency([0, 1, 2, 3], 2, async (id) => {
    started.push(id)
    if (id === 0) throw new Error('offline')
    return held.promise
  }, (result) => reported.push(result))
  await assert.rejects(run, /offline/)
  held.resolve('late')
  await tick()
  assert.deepEqual(started, [0, 1])
  assert.deepEqual(reported, [])
})

test('A03: edits and reverts invalidate pending checks and probes, including their summaries', async () => {
  for (const kind of ['check', 'probe', 'fetch']) {
    for (const input of [0, 'config']) {
      const { session, state, start } = editor()
      const run = start(kind)
      state.requests[1].resolve('early')
      await tick()
      assert.deepEqual(state.reported, ['early'])
      session.revise(input)
      session.revise(input)
      assert.ok(state.requests.every(({ signal }) => signal.aborted))
      assert.deepEqual(state.runs, [])
      for (const request of state.requests) request.resolve('late')
      await run
      await tick()
      assert.equal(state.requests.length, 5)
      assert.deepEqual(state.reported, ['early'])
      assert.deepEqual(state.summaries, [])
    }
  }
  const previous = [{ id: 0, check: { ok: true }, probe: { ok: true }, scopeError: 'old' }]
  assert.deepEqual(clearKeyResults(previous, 'all'), [{ id: 0, check: null, probe: null, scopeError: null }])
})

test('A03: inference target edits leave catalog tests and independent scope requests running', async () => {
  const { session, state, start } = editor()
  const check = start('check', 71, [keys[0]])
  const probe = start('probe', 71, [keys[0]])
  const scope = start(1, 71, [keys[1]])
  session.revise('target')
  assert.deepEqual(state.requests.map(({ signal }) => signal.aborted), [false, true, false])
  session.revise(1)
  assert.deepEqual(state.requests.map(({ signal }) => signal.aborted), [false, true, true])
  for (const request of state.requests) request.resolve(request.id)
  await Promise.all([check, probe, scope])
  assert.deepEqual(state.summaries, [[0]])
})

test('A04: retry starts pending, counts only its own rows and reports a mixed result', () => {
  for (const kind of ['check', 'probe']) {
    const targets = keys.slice(0, 2)
    const run = { kind, ids: new Set(targets.map(({ id }) => id)) }
    const previous = keys.map(({ id }) => ({ id, check: { ok: true }, probe: { ok: true }, scopeError: null }))
    const drafts = clearKeyResults(previous, kind, targets)
    assert.equal(drafts[0][kind === 'check' ? 'probe' : 'check'].ok, true)
    assert.equal(drafts[2][kind].ok, true)
    const progress = () => {
      const { rows, count, waiting, passed } = keyProgress(drafts, kind, run)
      assert.equal(rows.length, 2)
      return [count, waiting, passed]
    }
    assert.deepEqual(progress(), [0, true, false])
    drafts[1][kind] = { ok: true }
    assert.deepEqual(progress(), [1, true, false])
    drafts[0][kind] = { ok: false }
    assert.deepEqual(progress(), [2, false, false])
    drafts[0][kind] = { ok: true }
    assert.deepEqual(progress(), [2, false, true])
  }
})

test('A04: empty or failed early responses never conclude the catalog is empty', () => {
  const results = [{ keyId: 0, models: [], error: null }, { keyId: 1, models: null, error: 'offline' }]
  assert.deepEqual(catalogProgress(results, true), { models: [], showUnion: false, failed: false })
  assert.deepEqual(catalogProgress(results, false), { models: [], showUnion: true, failed: true })
  results.push({ keyId: 2, models: ['model'], error: null })
  assert.deepEqual(catalogProgress(results, true), { models: ['model'], showUnion: true, failed: false })
})

test('A03: an edit cancels a queued retry even when the previous requests have not settled', async () => {
  const { session, state, start } = editor()
  const old = start('check')
  const retry = start('check')
  const { ids } = state.runs[0]
  assert.equal(state.requests.length, 4)
  assert.ok(ids.has(5))
  session.revise(5)
  await Promise.all([old, retry])
  for (const request of state.requests) request.resolve('late')
  await tick()
  assert.equal(state.requests.length, 4)
  assert.deepEqual(state.runs, [])
  assert.deepEqual(state.reported, [])
  assert.deepEqual(state.summaries, [])
})

test('scope and batch retries only clear feedback for their own action and rows', () => {
  const rows = [1, 2].map((id) => ({
    id, scopeError: 'no match', check: { ok: false, error: 'offline' }, probe: { ok: true },
  }))
  for (const [kind, field] of [['scope', 'scopeError'], ['check', 'check'], ['probe', 'probe']]) {
    const [target, other] = clearKeyResults(rows, kind, [rows[0]])
    assert.deepEqual(target, { ...rows[0], [field]: null })
    assert.equal(other, rows[1])
  }
})

test('catalog search waits for the whole batch before reporting no matches', () => {
  const early = ['other']
  assert.deepEqual(searchCatalog(early, 'later', true), { visible: [], showEmpty: false })
  const union = [...early, 'later']
  assert.deepEqual(searchCatalog(union, 'later', true), { visible: ['later'], showEmpty: false })
  assert.deepEqual(searchCatalog(union, 'later', false), { visible: ['later'], showEmpty: false })
  assert.deepEqual(searchCatalog(early, 'later', false), { visible: [], showEmpty: true })
  assert.deepEqual(searchCatalog(union, 'absent', false), { visible: [], showEmpty: true })
})
