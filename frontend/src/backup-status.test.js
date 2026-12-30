import assert from 'node:assert/strict'
import { setImmediate } from 'node:timers/promises'
import test from 'node:test'
import { createBackupStatusReader } from './backup-status.ts'
import { activeChecks, activeCreation, finishedChecks, parseBackupStatus, pendingBackups } from './backup.ts'

const idle = parseBackupStatus({})
const creating = parseBackupStatus({ creations: [{ started_at: 'T', phase: 'archiving' }] })
const uploading = parseBackupStatus({ backups: [{ id: 'archive', remote: 'pending' }] })
const checking = parseBackupStatus({ backups: [{ id: 'archive', check: { started_at: 'C', phase: 'checking' } }] })

function setup(t, overrides = {}) {
  const reads = []
  const accepted = []
  const errors = []
  const loading = []
  let now = 0
  const timers = new Map()
  const clock = {
    setTimeout(callback, ms) {
      timers.set(callback, now + ms)
      return callback
    },
    clearTimeout(callback) { timers.delete(callback) },
  }
  async function advance(ms) {
    now += ms
    for (const [callback, due] of timers) {
      if (due <= now && timers.delete(callback)) callback()
    }
    await setImmediate()
  }
  const reader = createBackupStatusReader({
    read: signal => new Promise((resolve, reject) => {
      reads.push({ signal, resolve, reject }) // The transport ignores cancellation.
    }),
    accept: next => accepted.push(next),
    isActive: next => !!(activeCreation(next.creations) || activeChecks(next.backups).length || pendingBackups(next.backups).length),
    hasWatch: () => false,
    setLoading: value => loading.push(value),
    setError: error => errors.push(error),
    ...overrides,
  }, clock)
  t.after(() => {
    reader.dispose()
    assert.equal(timers.size, 0)
  })
  return { ...reader, accepted, reads, loading, errors, advance, timers }
}

test('B01 only the latest GET can commit or schedule, even when the old GET resolves last', async t => {
  const { refresh, reads, accepted, errors, advance } = setup(t)
  const manual = refresh('manual')
  const mutation = refresh('mutation')
  await manual
  assert.equal(reads[0].signal.aborted, true)
  reads[1].resolve(creating)
  await mutation
  reads[0].resolve(idle)
  await advance(1999)
  assert.deepEqual(accepted, [creating])
  assert.deepEqual(errors, [null])
  assert.equal(reads.length, 2)
  await advance(1)
  assert.equal(reads.length, 3)
})

test('B02 superseded writes stop waiting and late rejection cannot clear inherited loading', async t => {
  const { refresh, reads, accepted, loading, errors } = setup(t)
  const initial = refresh('initial')
  const first = refresh('mutation')
  const last = refresh('mutation')
  await Promise.all([initial, first])
  reads[0].reject(new Error('obsolete'))
  reads[1].resolve(creating)
  await setImmediate()
  assert.deepEqual([accepted, errors, loading], [[], [], [true]])
  reads[2].resolve(idle)
  await last
  assert.deepEqual([accepted, errors, loading], [[idle], [null], [true, false]])
})

test('B03 only a current response with matching record and start can finish a check', async t => {
  const watched = [{ id: 'archive', started_at: 'C' }]
  const outcomes = []
  const { refresh, reads } = setup(t, {
    accept: next => outcomes.push(...finishedChecks(watched, next.backups)),
  })
  const result = started_at => parseBackupStatus({ backups: [{ id: 'archive', check: { started_at, phase: 'done' } }] })
  const stale = refresh('manual')
  const current = refresh('mutation')
  reads[1].resolve(result('another'))
  await current
  reads[0].resolve(result('C'))
  await stale
  await setImmediate()
  assert.equal(outcomes.length, 0)
  const matching = refresh('manual')
  reads[2].resolve(result('C'))
  await matching
  assert.equal(outcomes.length, 1)
})

test('B07 an already queued wake cannot preempt a manual read or restart after disposal', async t => {
  const { refresh, reads, timers, advance, dispose, accepted, loading } = setup(t)
  const first = refresh('initial')
  reads[0].resolve(creating)
  await first
  const [wake] = timers.keys()
  await advance(1999)
  const manual = refresh('manual')
  wake()
  await advance(3000)
  assert.equal(reads.length, 2)
  assert.equal(reads[1].signal.aborted, false)
  dispose()
  await manual
  assert.equal(reads[1].signal.aborted, true)
  reads[1].resolve(uploading)
  wake()
  await refresh('manual')
  await advance(20000)
  assert.equal(reads.length, 2)
  assert.deepEqual(accepted, [creating])
  assert.deepEqual(loading, [true, false, true])
})

const unavailable = status => Object.assign(new Error('unavailable'), { status })

for (const [name, snapshot] of Object.entries({ creating, uploading, checking })) {
  test('B04 ' + name + ' resumes after a 502 and stops at the terminal snapshot', async t => {
    const { refresh, reads, accepted, errors, loading, advance, timers } = setup(t)
    const initial = refresh('initial')
    reads[0].resolve(snapshot)
    await initial
    await advance(2000)
    const failure = unavailable(502)
    reads[1].reject(failure)
    await advance(0)
    assert.deepEqual(accepted, [snapshot])
    assert.deepEqual(errors, [null, failure])
    await advance(1999)
    assert.equal(reads.length, 2)
    await advance(1)
    assert.equal(reads.length, 3)
    reads[2].resolve(snapshot)
    await advance(0)
    assert.equal(errors.at(-1), null)
    await advance(2000)
    reads[3].resolve(idle)
    await advance(0)
    assert.deepEqual(accepted, [snapshot, snapshot, idle])
    assert.deepEqual(loading, [true, false])
    assert.equal(timers.size, 0)
  })
}

test('B05 a local check watch bridges an idle snapshot and a failed mutation read', async t => {
  let watching = false
  const { refresh, reads, accepted, advance, timers } = setup(t, { hasWatch: () => watching })
  const initial = refresh('initial')
  reads[0].resolve(idle)
  await initial
  watching = true
  const mutation = refresh('mutation')
  reads[1].reject(unavailable(503))
  await mutation
  await advance(2000)
  assert.equal(reads.length, 3)
  reads[2].resolve(checking)
  await advance(0)
  await advance(2000)
  reads[3].resolve(idle)
  await advance(0)
  assert.deepEqual(accepted, [idle, checking, idle])
  assert.equal(timers.size, 0, 'a remaining watch alone cannot prolong successful polling')
})

test('B06 four failures pause after 2/4/8 seconds and manual recovery resets the budget', async t => {
  const { refresh, reads, errors, advance, timers } = setup(t)
  const initial = refresh('initial')
  reads[0].resolve(creating)
  await initial
  await advance(2000)
  for (const delay of [2000, 4000, 8000]) {
    const count = reads.length
    reads.at(-1).reject(new TypeError('offline'))
    await advance(0)
    await advance(delay - 1)
    assert.equal(reads.length, count)
    await advance(1)
    assert.equal(reads.length, count + 1)
  }
  reads[4].reject(unavailable(504))
  await advance(0)
  await advance(60000)
  assert.equal(reads.length, 5)
  assert.equal(timers.size, 0)
  assert.equal(errors.at(-1).status, 504)
  const manual = refresh('manual')
  reads[5].reject(unavailable(503))
  await manual
  await advance(2000)
  reads[6].resolve(creating)
  await advance(0)
  assert.equal(errors.at(-1), null)
  await advance(2000)
  reads[7].reject(unavailable(502))
  await advance(0)
  await advance(2000)
  assert.equal(reads.length, 9, 'success also resets failures')
})

for (const status of [400, 401, 403, 404]) {
  test('B06 HTTP ' + status + ' pauses an active watch until explicit refresh', async t => {
    const { refresh, reads, accepted, advance, errors } = setup(t, { hasWatch: () => true })
    const initial = refresh('initial')
    reads[0].reject(unavailable(status))
    await initial
    await advance(60000)
    assert.equal(reads.length, 1)
    assert.equal(errors.at(-1).status, status)
    assert.deepEqual(accepted, [])
    const manual = refresh('manual')
    reads[1].resolve(uploading)
    await manual
    await advance(2000)
    assert.equal(reads.length, 3)
  })
}

test('B07 a deadline ends a hung read, late success cannot hide the alert or restart polling', async t => {
  const { refresh, reads, errors, loading, accepted, advance, timers } = setup(t)
  const initial = refresh('initial')
  reads[0].resolve(uploading)
  await initial
  const manual = refresh('manual')
  await advance(14999)
  assert.equal(reads[1].signal.aborted, false)
  await advance(1)
  assert.equal(reads[1].signal.aborted, true)
  await manual
  assert.ok(errors.at(-1) instanceof Error)
  assert.deepEqual(loading, [true, false, true, false])
  await advance(2000)
  reads[1].resolve(idle)
  await advance(5000)
  assert.equal(reads.length, 3)
  assert.deepEqual(accepted, [uploading])
  assert.equal(errors.length, 2)
  reads[2].resolve(uploading)
  await advance(0)
  assert.equal(errors.at(-1), null)
  assert.equal(timers.size, 1)
  await advance(1999)
  assert.equal(reads.length, 3)
  await advance(1)
  assert.equal(reads.length, 4)
})

test('B07 a new job replaces a queued retry with its own deadline and fresh budget', async t => {
  const { refresh, reads, advance, timers } = setup(t, { hasWatch: () => true })
  const first = refresh('mutation')
  reads[0].reject(unavailable(502))
  await first
  const [stale] = timers.keys()
  const second = refresh('mutation')
  stale()
  await advance(3000)
  assert.equal(reads.length, 2)
  reads[1].reject(unavailable(502))
  await second
  await advance(2000)
  assert.equal(reads.length, 3)
})
