import assert from 'node:assert/strict'
import test from 'node:test'
import { act } from 'react'
import { ApiError } from './api.ts'
import * as live from './live-refresh.ts'
import * as workspace from './workspace-data.ts'
import * as settings from './settings.ts'
import { loadModule, mountProbe } from './react-probe.js'

async function mount(t) {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  const sources = []
  class EventSource {
    static CLOSED = 2
    readyState = 0
    constructor() { sources.push(this) }
    close() { this.closed = true }
    fail(state = EventSource.CLOSED) {
      this.readyState = state
      this.onerror?.()
    }
  }
  const listeners = new Set()
  const document = {
    hidden: false,
    addEventListener: (_, fn) => listeners.add(fn),
    removeEventListener: (_, fn) => listeners.delete(fn),
  }
  const reads = []
  const gateway = { expired: false }
  const api = async (path, options) => {
    if (path.endsWith('/session')) {
      if (gateway.probe && options?.signal) return gateway.probe(options.signal)
      if (gateway.expired) throw new ApiError('expired', 401)
      return { username: 'operator' }
    }
    return { initialized: true }
  }
  const fetch = async url => {
    const part = url.split('/').pop().split('?')[0]
    reads.push(part)
    return Response.json(({ version: { version: '1' }, 'model-groups': { groups: [] }, settings: {}, analytics: {} })[part] ?? [])
  }
  const { useGatewayWorkspace } = loadModule('./gateway-workspace.ts', {
    './api': { api, ApiError }, './settings': settings, './live-refresh': live, './workspace-data': workspace,
    './route-persist': { RouteUpdateQueue: class {} },
    './translation': { localeOf: () => 'en' }, './theme': { applyTheme() {} },
    './key-login': { readStoredKey: () => null },
    './display-format.ts': { syncDisplayPrefs() {} }, './read-cache.ts': { readCache: { clear() {} } },
    './components/WorkspaceToast': { useWorkspaceToast: () => ({}) },
  }, { document, EventSource, fetch, window: { matchMedia: () => ({ matches: false }) } })
  const probe = await mountProbe(t, useGatewayWorkspace)
  assert.equal(probe.current().status, 'ready')
  assert.equal(sources.length, 1)
  reads.length = 0
  return {
    ...probe, sources, document, listeners, reads, gateway,
    tick: ms => act(async () => t.mock.timers.tick(ms)),
  }
}

test('only CLOSED retries, with one bounded backoff that resets on open', async t => {
  const { sources, tick, reads } = await mount(t)
  const first = sources[0]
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
  first.onopen()
  first.onmessage({ data: '{"domains":["settings"]}' })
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
  gateway.expired = true
  await act(async () => pending.reject(new ApiError('expired', 401)))
  assert.equal(current().status, 'ready')
})

test('a confirmed expired session retires the stream before retry', async t => {
  const { sources, tick, gateway, current, listeners } = await mount(t)
  gateway.expired = true
  await act(async () => sources[0].fail())
  await tick(60000)
  assert.equal(current().status, 'login')
  assert.equal(sources.length, 1)
  assert.equal(listeners.size, 0)
})

test('unmount discards queued events, delayed reconnects and the visibility listener', async t => {
  const { sources, tick, reads, unmount, listeners } = await mount(t)
  sources[0].fail()
  await unmount()
  sources[0].onopen()
  await tick(60000)
  assert.deepEqual(reads, [])
  assert.equal(sources.length, 1)
  assert.equal(listeners.size, 0)
})
