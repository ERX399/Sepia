import assert from 'node:assert/strict'
import test from 'node:test'
import { LiveRefreshCoalescer, parseLiveEvent } from './live-refresh.ts'

test('parses known workspace domains and drops unknown ones', () => {
  assert.deepEqual(parseLiveEvent('{"domains":["requests","analytics"]}'), ['requests', 'analytics'])
  assert.deepEqual(parseLiveEvent('{"domains":["modelGroups","users","nope"]}'), ['modelGroups'])
  assert.deepEqual(parseLiveEvent('{"domains":["routes","routes"]}'), ['routes'])
})

test('empty, "all" and shapeless frames ask for a full refresh', () => {
  assert.equal(parseLiveEvent('{"domains":[]}'), 'all')
  assert.equal(parseLiveEvent('{"domains":["all"]}'), 'all')
  assert.equal(parseLiveEvent('{"domains":"routes"}'), 'all')
  assert.equal(parseLiveEvent('null'), 'all')
})

test('malformed and wholly unknown frames are ignored', () => {
  assert.equal(parseLiveEvent('not json'), null)
  assert.equal(parseLiveEvent('{"domains":["users","version"]}'), null)
})

test('coalesces a burst into one refresh with merged domains', async () => {
  const calls = []
  const coalescer = new LiveRefreshCoalescer(async (domains, background) => {
    calls.push({ domains, background })
  }, 5)
  const first = coalescer.schedule(['routes'])
  const second = coalescer.schedule(['providers', 'requests'])
  const third = coalescer.schedule(['routes'])
  await Promise.all([first, second, third])
  assert.deepEqual(calls, [{ domains: ['routes', 'providers', 'requests'], background: true }])
})

test('a full-refresh hint subsumes the collected domains', async () => {
  const calls = []
  const coalescer = new LiveRefreshCoalescer(async (domains, background) => {
    calls.push({ domains, background })
  }, 5)
  await Promise.all([coalescer.schedule(['keys']), coalescer.schedule('all')])
  assert.deepEqual(calls, [{ domains: 'all', background: true }])
})

test('any foreground caller turns the batch foreground and sees its errors', async () => {
  const calls = []
  const coalescer = new LiveRefreshCoalescer(async (domains, background) => {
    calls.push({ domains, background })
    throw new Error('gateway offline')
  }, 5)
  const background = coalescer.schedule(['keys'])
  background.catch(() => {})
  const foreground = coalescer.schedule(['keys'], false)
  await assert.rejects(foreground, /gateway offline/)
  await assert.rejects(background, /gateway offline/)
  assert.deepEqual(calls, [{ domains: ['keys'], background: false }])
})

test('cancel drops a pending batch and releases its waiters', async () => {
  let calls = 0
  const coalescer = new LiveRefreshCoalescer(async () => {
    calls += 1
  }, 5)
  const pending = coalescer.schedule(['settings'])
  coalescer.cancel()
  await pending
  await new Promise((resolve) => setTimeout(resolve, 20))
  assert.equal(calls, 0)
})

test('slow handler accumulates only one trailing union across ten windows', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  const calls = []
  const first = Promise.withResolvers()
  const live = new LiveRefreshCoalescer(async domains => {
    calls.push(domains)
    if (calls.length === 1) await first.promise
  })
  const started = live.schedule(['requests'])
  t.mock.timers.tick(400)
  for (let i = 0; i < 10; ++i) {
    live.hint(['requests'])
    if (i === 4) live.hint(['settings'])
    t.mock.timers.tick(400)
  }
  assert.deepEqual(calls, [['requests']])
  first.resolve()
  await started
  assert.deepEqual(calls, [['requests'], ['requests', 'settings']])
})

for (const elapsed of [250, 500]) {
  test(`trailing waiters keep their own window and foreground priority after ${elapsed}ms`, async t => {
    t.mock.timers.enable({ apis: ['setTimeout'] })
    const calls = []
    const reads = [Promise.withResolvers(), Promise.withResolvers()]
    const live = new LiveRefreshCoalescer((domains, background) => {
      calls.push([domains, background])
      return reads[calls.length - 1].promise
    })
    const first = live.schedule(['requests'])
    t.mock.timers.tick(400)
    let settled = 0
    const a = live.schedule(['requests']).then(() => ++settled)
    t.mock.timers.tick(150)
    const b = live.schedule('all', false).then(() => ++settled)
    t.mock.timers.tick(elapsed - 150)
    assert.equal(calls.length, 1)
    reads[0].resolve()
    await first
    if (elapsed < 400) {
      t.mock.timers.tick(399 - elapsed)
      assert.equal(calls.length, 1)
      t.mock.timers.tick(1)
    }
    assert.deepEqual(calls, [[['requests'], true], ['all', false]])
    assert.equal(settled, 0)
    reads[1].resolve()
    await Promise.all([a, b])
    assert.equal(settled, 2)
  })
}

test('cancel releases active and pending waiters and fences late handlers across reuse', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  const reads = [Promise.withResolvers(), Promise.withResolvers(), Promise.withResolvers()]
  let calls = 0
  const live = new LiveRefreshCoalescer(() => {
    if (calls === reads.length) throw new Error('sync failure')
    return reads[calls++].promise
  })
  const start = () => {
    const waiting = live.schedule(['settings'])
    t.mock.timers.tick(400)
    return waiting
  }
  const a = start()
  const tail = live.schedule('all')
  live.cancel()
  await Promise.all([a, tail])
  const b = start()
  const expired = new Error('expired')
  live.cancel(expired)
  await assert.rejects(b, error => error === expired)
  const c = start()
  reads[0].resolve()
  reads[1].reject(new Error('late'))
  await Promise.resolve()
  const d = start()
  assert.equal(calls, 3)
  reads[2].resolve()
  await c
  await assert.rejects(d, /sync failure/)
  await assert.rejects(start(), /sync failure/)
})

test('each waiter receives only its original domains, with stable ordering and 403 priority', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  const { ApiError } = await import('./api.ts')
  const denied = new ApiError('denied', 403)
  const busy = new ApiError('busy', 503)
  const offline = new TypeError('offline')
  const failed = new Map([['analytics', busy], ['requests', offline], ['routes', denied]])
  const live = new LiveRefreshCoalescer(async () => ({ failed, retry: [] }))
  const mutable = ['settings']
  const success = live.schedule(mutable)
  mutable.push('analytics')
  const results = Promise.all([
    success,
    assert.rejects(live.schedule(['analytics']), e => e === busy),
    assert.rejects(live.schedule(['analytics', 'requests']), e => e === offline),
    assert.rejects(live.schedule(['analytics', 'routes']), e => e === denied),
    assert.rejects(live.schedule('all'), e => e === denied),
  ])
  t.mock.timers.tick(400)
  await results
})
