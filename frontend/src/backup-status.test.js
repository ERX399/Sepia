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
