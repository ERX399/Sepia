import assert from 'node:assert/strict'
import test from 'node:test'
import { apiClient } from './api.ts'
import { createProxyRefreshTracker, runningProxyRefresh } from './proxy-refresh.ts'

const first = '2026-12-30T00:00:00.123001+00:00'
const second = '2026-12-30T00:00:00.123002+00:00'
const flush = () => new Promise((resolve) => setImmediate(resolve))

function snapshot(id, fields = {}) {
  return { subscription_id: id, pool_id: 1, started_at: first, phase: 'downloading', bytes_done: 0, bytes_total: 100, result: null, error: null, ...fields }
}

function setup(fetcher, onSettled) {
  const state = { jobs: {}, messages: [], settled: [] }
  const tracker = createProxyRefreshTracker({
    request: apiClient(fetcher),
    onChange: (jobs) => { state.jobs = jobs },
    onSettled: (job) => {
      state.settled.push(job)
      return onSettled ? onSettled(job) : Promise.resolve()
    },
    notify: (message) => state.messages.push(message),
  })
  return { tracker, state }
}

test('a 200 null stops only the deleted subscription while its peer progresses and finishes', async () => {
  const reads = []
  const pending = Promise.withResolvers()
  const { tracker, state } = setup((url, { method }) => {
    const id = Number(url.split('/').at(-2))
    if (method === 'POST') return Response.json(snapshot(id))
    reads.push(id)
    if (id === 4) return Response.json(null)
    if (reads.length === 2) return pending.promise
    return Response.json(snapshot(5, { phase: 'done', result: { id: 5 } }))
  })
  await Promise.all([tracker.start(1, 4), tracker.start(1, 5)])
  const poll = tracker.poll()
  assert.deepEqual(reads, [4, 5])
  pending.resolve(Response.json(snapshot(5, { bytes_done: 42 })))
  await poll
  await flush()
  assert.deepEqual(Object.keys(state.jobs), ['5'])
  assert.equal(state.jobs[5].bytesDone, 42)
  assert.equal(state.jobs[5].startedAt, first)
  assert.deepEqual(state.settled, [])
  await tracker.poll()
  await tracker.poll()
  await flush()
  assert.deepEqual(reads, [4, 5, 5])
  assert.deepEqual(state.jobs, {})
  assert.deepEqual(state.settled.map((job) => job.result.id), [5])
  assert.deepEqual(state.messages, [])
})

test('a snapshot for a different run, pool or subscription cannot supply progress or a result', async () => {
  for (const fields of [
    { started_at: second, phase: 'merging' },
    { started_at: second, phase: 'done', result: { id: 4 } },
    { pool_id: 2, phase: 'failed', error: 'unrelated failure' },
    { subscription_id: 5, phase: 'cancelled' },
  ]) {
    const { tracker, state } = setup((_, { method }) => Response.json(snapshot(4, method === 'POST' ? {} : fields)))
    await tracker.start(1, 4)
    await tracker.poll()
    await flush()
    assert.deepEqual(state.jobs, {})
    assert.deepEqual(state.settled, [])
    assert.deepEqual(state.messages, [])
  }
})

test('a late GET from the cancelled run cannot overwrite, settle or drop its successor', async () => {
  for (const response of [
    Response.json(snapshot(4, { phase: 'parsing' })),
    Response.json(snapshot(4, { phase: 'done', result: { id: 4 } })),
    Response.json(null),
    new Response(null, { status: 503 }),
  ]) {
    const pending = Promise.withResolvers()
    let startedAt = first
    const { tracker, state } = setup((_, { method }) => {
      if (method === 'POST') return Response.json(snapshot(4, { started_at: startedAt }))
      if (method === 'DELETE') return Response.json(snapshot(4, { phase: 'cancelled' }))
      return pending.promise
    })
    await tracker.start(1, 4)
    const poll = tracker.poll()
    await tracker.cancel(state.jobs[4])
    startedAt = second
    await tracker.start(1, 4)
    const current = state.jobs[4]
    assert.equal(current.startedAt, second)
    pending.resolve(response)
    await poll
    await flush()
    assert.equal(state.jobs[4], current)
    assert.deepEqual(state.settled.map((job) => job.phase), ['cancelled'])
    assert.deepEqual(state.messages, [])
  }
})

test('polling reports network and HTTP failures and frees only the failed row', async () => {
  for (const [fail, message] of [
    [() => { throw new TypeError('connection lost') }, 'connection lost'],
    [() => Response.json({ error: { message: 'offline' } }, { status: 503 }), 'offline'],
  ]) {
    const { tracker, state } = setup((url, { method }) => {
      if (url.endsWith('/5/refresh')) return Response.json(snapshot(5))
      return method === 'POST' ? Response.json(snapshot(4)) : fail()
    })
    await Promise.all([tracker.start(1, 4), tracker.start(1, 5)])
    await tracker.poll()
    await flush()
    assert.deepEqual(Object.keys(state.jobs), ['5'])
    assert.deepEqual(state.messages, [message])
    assert.deepEqual(state.settled, [])
  }
})

test('a cancelled slow GET for A never delays B starting and finishing its own poll', async () => {
  const slowA = Promise.withResolvers()
  const reads = []
  const { tracker, state } = setup((url, { method }) => {
    const id = Number(url.split('/').at(-2))
    if (method === 'POST') return Response.json(snapshot(id))
    if (method === 'DELETE' && id === 4) return Response.json(snapshot(4, { phase: 'cancelled' }))
    reads.push(id)
    if (id === 4) return slowA.promise
    return Response.json(snapshot(5, { phase: 'done', result: { id: 5 } }))
  })

  await tracker.start(1, 4)
  tracker.poll()
  await tracker.start(1, 5)
  await tracker.cancel(state.jobs[4])
  tracker.poll()
  await flush()

  assert.deepEqual(reads, [4, 5])
  assert.deepEqual(state.settled.map((job) => [job.subscriptionId, job.phase]), [[4, 'cancelled'], [5, 'done']])
  assert.deepEqual(state.jobs, {})
  slowA.resolve(Response.json(null))
  await flush()
  assert.deepEqual(state.settled.map((job) => [job.subscriptionId, job.phase]), [[4, 'cancelled'], [5, 'done']])
})

test('a pending start cannot be duplicated and a legacy synchronous reply is never polled', async () => {
  const pending = Promise.withResolvers()
  const methods = []
  const { tracker, state } = setup((_, { method }) => {
    methods.push(method)
    return pending.promise
  })
  const start = tracker.start(1, 4)
  assert.equal(runningProxyRefresh(state.jobs[4]), null)
  await tracker.start(1, 4)
  await tracker.poll()
  pending.resolve(Response.json({ pool_id: 1, id: 4 }))
  await start
  await tracker.poll()
  assert.deepEqual(methods, ['POST'])
  assert.deepEqual(state.jobs, {})
  assert.equal(state.settled[0].startedAt, null)
  assert.equal(state.settled[0].phase, 'done')
})

test('poll and cancel can settle a run only once, even during an outstanding reload', async () => {
  const cancel = Promise.withResolvers()
  const reload = Promise.withResolvers()
  const { tracker, state } = setup((_, { method }) => {
    if (method === 'POST') return Response.json(snapshot(4))
    if (method === 'DELETE') return cancel.promise
    return Response.json(snapshot(4, { phase: 'done', result: { id: 4 } }))
  }, () => reload.promise)
  await tracker.start(1, 4)
  const cancelling = tracker.cancel(state.jobs[4])
  tracker.poll()
  await flush()
  assert.equal(runningProxyRefresh(state.jobs[4]), null)
  cancel.resolve(Response.json(snapshot(4, { phase: 'cancelled' })))
  await cancelling
  assert.deepEqual(state.settled.map((job) => job.phase), ['done'])
  assert.deepEqual(state.messages, [])
  reload.resolve()
  await reload.promise
  assert.deepEqual(state.jobs, {})
})

test('a failed cancellation leaves polling active and a foreign cancellation cannot settle it', async () => {
  let failed = true
  const { tracker, state } = setup((_, { method }) => {
    if (method !== 'DELETE') return Response.json(snapshot(4, { bytes_done: 10 }))
    if (failed) return new Response(null, { status: 503 })
    return Response.json(snapshot(4, { started_at: second, phase: 'cancelled' }))
  })
  await tracker.start(1, 4)
  await tracker.cancel(state.jobs[4])
  assert.equal(runningProxyRefresh(state.jobs[4]).startedAt, first)
  failed = false
  await tracker.cancel(state.jobs[4])
  assert.deepEqual(state.jobs, {})
  assert.deepEqual(state.settled, [])
  assert.deepEqual(state.messages, ['Request failed (503)'])
})

test('deleting a subscription or pool retires pending starts and polls without reviving them', async () => {
  const start = Promise.withResolvers()
  const poll = Promise.withResolvers()
  const { tracker, state } = setup((url, { method }) => {
    const id = Number(url.split('/').at(-2))
    if (method === 'GET' && id === 1) return poll.promise
    if (id === 3) return start.promise
    return Promise.resolve(Response.json(snapshot(id, { pool_id: id === 4 ? 2 : 1 })))
  })
  await tracker.start(1, 1)
  await tracker.start(1, 2)
  await tracker.start(2, 4)
  const pending = tracker.start(1, 3)
  await tracker.poll()
  tracker.forget(1, 1)
  assert.deepEqual(Object.keys(state.jobs), ['2', '3', '4'])
  tracker.forget(1)
  start.resolve(Response.json(snapshot(3)))
  poll.resolve(Response.json(snapshot(1, { phase: 'done' })))
  await pending
  await flush()
  assert.deepEqual(state.settled, [])
  assert.deepEqual(state.messages, [])
  assert.deepEqual(Object.keys(state.jobs), ['4'])
})
