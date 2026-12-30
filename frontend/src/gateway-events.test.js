import assert from 'node:assert/strict'
import test from 'node:test'
import { act } from 'react'
import { ApiError } from './api.ts'
import * as workspace from './workspace-data.ts'
import { createGateway } from './gateway-probe.js'
import { mountProbe } from './react-probe.js'

async function mount(t) {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  const { useGatewayWorkspace, sources, document, listeners, reads, gateway } = createGateway()
  const probe = await mountProbe(t, useGatewayWorkspace)
  assert.equal(probe.current().status, 'ready')
  assert.equal(sources.length, 1)
  reads.length = 0
  gateway.authReads.length = 0
  return {
    ...probe, sources, document, listeners, reads, gateway,
    tick: ms => act(async () => t.mock.timers.tick(ms)),
  }
}

test('only CLOSED retries, with one bounded backoff that resets on open', async t => {
  const { sources, tick, reads } = await mount(t)
  const first = sources[0]
  // Retiring a stream clears its handlers; keep them to fire the old ones late.
  const { onopen: staleOpen, onmessage: staleMessage } = first
  first.fail(0) // CONNECTING is already retrying natively.
  await tick(60000)
  assert.equal(sources.length, 1)
  for (const delay of [1000, 2000, 4000, 8000, 16000, 30000, 30000]) {
    const count = sources.length
    const source = sources.at(-1)
    source.fail()
    source.fail()
    await tick(delay - 1)
    assert.equal(sources.length, count)
    await tick(1)
    assert.equal(sources.length, count + 1)
    assert.ok(source.closed)
  }
  staleOpen()
  staleMessage({ data: '{"domains":["settings"]}' })
  first.fail()
  await tick(60000)
  assert.equal(sources.length, 8)
  assert.deepEqual(reads, [])
  sources.at(-1).onopen()
  await tick(400)
  assert.equal(reads.filter(part => part === 'providers').length, 1)
  assert.equal(reads.length, workspace.workspaceDomains.length)
  sources.at(-1).fail()
  await tick(1000)
  assert.equal(sources.length, 9)
})

test('hidden reconnection coalesces a full refresh and logout cancels the next retry', async t => {
  const { sources, tick, reads, document, listeners, current } = await mount(t)
  document.hidden = true
  sources[0].onmessage({ data: '{"domains":["routes"]}' })
  sources[0].fail()
  await tick(1000)
  assert.equal(sources.length, 2)
  sources[1].onopen()
  await tick(400)
  assert.deepEqual(reads, [])
  document.hidden = false
  listeners.forEach(fn => fn())
  await tick(400)
  assert.equal(reads.length, workspace.workspaceDomains.length)
  sources[1].fail()
  await act(async () => current().logout())
  await tick(60000)
  assert.equal(listeners.size, 0)
  assert.equal(sources.length, 2)
})

test('transient and delayed session checks cannot stall recovery or expire a successor', async t => {
  const { sources, tick, gateway, current } = await mount(t)
  gateway.probe = async () => { throw new ApiError('offline', 502) }
  await act(async () => sources[0].fail())
  await tick(1000)
  assert.equal(current().status, 'ready')
  const pending = Promise.withResolvers()
  let signal
  gateway.probe = value => { signal = value; return pending.promise }
  sources[1].fail()
  await tick(2000)
  assert.equal(sources.length, 3)
  assert.ok(signal.aborted)
  const revision = current().providersRevision
  sources[2].onopen()
  await tick(400)
  assert.equal(current().providersRevision, revision + 1)
  gateway.expired = true
  await act(async () => pending.reject(new ApiError('expired', 401)))
  assert.equal(current().status, 'ready')
  assert.equal(sources[2].closed, undefined)
})

test('a newer session check supersedes a pending probe even before reconnect', async t => {
  const { sources, tick, gateway, current } = await mount(t)
  const pending = Promise.withResolvers()
  gateway.probe = () => pending.promise
  sources[0].fail()
  await act(async () => { await current().checkGateway() })
  await act(async () => pending.reject(new ApiError('expired', 401)))
  await tick(1000)
  assert.equal(current().status, 'ready')
  assert.equal(sources.length, 2)
})

test('a probe 401 retires the stream without a second session read that could outlive backoff', async t => {
  const { sources, tick, gateway, current } = await mount(t)
  const recheck = Promise.withResolvers()
  gateway.session = recheck.promise
  gateway.probe = async () => { throw new ApiError('expired', 401) }
  await act(async () => sources[0].fail())
  await tick(1000)
  assert.deepEqual(gateway.authReads, ['/api/v1/auth/session'])
  assert.equal(sources.length, 1)
  assert.equal(current().status, 'login')
  await act(async () => recheck.resolve({ username: 'operator' }))
  assert.equal(current().session, null)
})

test('expiry ignores a stalled public status read and retires in-flight workspace reads', async t => {
  const { sources, tick, gateway, current, listeners } = await mount(t)
  const revision = current().providersRevision
  const providers = Promise.withResolvers()
  gateway.responses.providers = providers.promise
  const refresh = current().refresh(undefined, ['providers'], { background: true })
  await tick(0)
  gateway.status = Promise.withResolvers().promise
  gateway.expired = true
  await act(async () => sources[0].fail())
  assert.equal(current().status, 'login')
  await act(async () => {
    providers.resolve(Response.json([]))
    await refresh
  })
  await tick(60000)
  assert.equal(current().providersRevision, revision)
  assert.equal(current().status, 'login')
  assert.equal(sources.length, 1)
  assert.equal(listeners.size, 0)
})

test('unmount discards queued events, delayed reconnects and the visibility listener', async t => {
  const { sources, tick, reads, unmount, listeners } = await mount(t)
  sources[0].fail()
  await unmount()
  sources[0].onerror?.()
  await tick(60000)
  assert.deepEqual(reads, [])
  assert.equal(sources.length, 1)
  assert.equal(listeners.size, 0)
})
