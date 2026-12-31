import assert from 'node:assert/strict'
import test from 'node:test'
import { pollSyncJob } from './sync-poll.ts'

function follow(t, answers) {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  const events = []
  let reads = 0
  const stop = pollSyncJob(async () => {
    const answer = answers[reads++]
    if (answer instanceof Error) throw answer
    return answer
  }, (job) => {
    events.push(job)
    return job === 'running' || job === 'writing'
  }, () => events.push('unknown'))
  const tick = async () => {
    t.mock.timers.tick(1500)
    await new Promise((resolve) => setImmediate(resolve))
  }
  return { events, reads: () => reads, stop, tick }
}

test('a missing sync snapshot unlocks the UI without settling a successful job', async (t) => {
  const poll = follow(t, [null])
  await poll.tick()
  await poll.tick()
  assert.deepEqual(poll.events, ['unknown'])
  assert.equal(poll.reads(), 1)
})

test('sync polling retries temporary failures and resets the limit on progress', async (t) => {
  const failure = new Error('503')
  const poll = follow(t, [failure, failure, 'running', failure, 'done'])
  for (let i = 0; i < 6; i++) await poll.tick()
  assert.deepEqual(poll.events, ['running', 'done'])
  assert.equal(poll.reads(), 5)
})

test('sync polling keeps following while the catalog write is in progress', async (t) => {
  const poll = follow(t, ['writing', 'done'])
  await poll.tick()
  await poll.tick()
  assert.deepEqual(poll.events, ['writing', 'done'])
  assert.equal(poll.reads(), 2)
})

test('three consecutive sync read errors release the job and stop polling', async (t) => {
  const poll = follow(t, Array(3).fill(new Error('503')))
  for (let i = 0; i < 4; i++) await poll.tick()
  assert.deepEqual(poll.events, ['unknown'])
  assert.equal(poll.reads(), 3)
})

test('stopping polling during cancellation discards an in-flight read', async (t) => {
  const pending = Promise.withResolvers()
  const poll = follow(t, [pending.promise])
  await poll.tick()
  poll.stop()
  pending.resolve('running')
  await poll.tick()
  assert.deepEqual(poll.events, [])
  assert.equal(poll.reads(), 1)
})
