import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import { runInNewContext } from 'node:vm'
import * as React from 'react'
import { createRoot } from 'react-dom/client'
import ts from 'typescript'
import * as api from './api.ts'
import * as settings from './settings.ts'
import * as routes from './route-persist.ts'

const modules = ['workspace-data', 'live-refresh', 'gateway-workspace'].map(name => {
  const source = readFileSync(new URL(`./${name}.ts`, import.meta.url), 'utf8')
  const { outputText } = ts.transpileModule(source, {
    compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.CommonJS },
  })
  return [`./${name}`, outputText]
})

async function mount(t, initial = {}) {
  const replies = {
    providers: [{ id: 1, name: 'Alpha', models: [] }],
    analytics: { requests: 1, by_provider: [{ provider_id: 1, requests: 1 }] },
    settings: { workspace_name: 'Initial' },
    version: { version: '1' },
    'model-groups': { groups: [] },
    ...initial,
  }
  const calls = []
  const fetch = async (url, init) => {
    const part = url.split('/').pop().split('?')[0]
    if (part === 'session' || part === 'status') {
      const reply = gateway[part]
      return typeof reply === 'function' ? reply(init) : Response.json(await reply)
    }
    calls.push({ part, url, signal: init?.signal })
    const reply = replies[part] ?? []
    return typeof reply === 'function' ? reply() : Response.json(reply)
  }
  const sources = new Set()
  class EventSource {
    constructor() { sources.add(this) }
    close() { sources.delete(this) }
  }
  const listeners = new Set()
  const document = {
    hidden: false,
    addEventListener: (_, fn) => listeners.add(fn),
    removeEventListener: (_, fn) => listeners.delete(fn),
  }
  const timers = new Set()
  let now = 0
  const notifications = []
  let clears = 0
  const session = { username: 'operator', role: 'admin', can_edit: true }
  const gateway = { session, status: { initialized: true } }
  const dependencies = {
    react: React,
    './api': { ...api, api: api.apiClient(fetch) },
    './key-login': { readStoredKey: () => null },
    './route-persist': routes,
    './settings': settings,
    './translation': { localeOf: () => 'en' },
    './theme': { applyTheme() {} },
    './display-format': { syncDisplayPrefs() {} },
    './read-cache': { readCache: { clear() { clears++ } } },
    './components/WorkspaceToast': { useWorkspaceToast: () => ({ notify: text => notifications.push(text) }) },
  }
  const window = Object.assign(new EventTarget(), { HTMLIFrameElement: class {}, matchMedia: () => ({ matches: false }) })
  for (const [name, code] of modules) {
    const exports = {}
    runInNewContext(code, {
      exports, require: id => dependencies[id.replace(/\.ts$/, '')],
      window, document, EventSource, fetch, AbortController, DOMException, Error, TypeError,
      Date: class extends Date { static now() { return now } },
      setTimeout(fn, ms) {
        const timer = { fn, due: now + ms }
        timers.add(timer)
        return timer
      },
      clearTimeout: timer => timers.delete(timer),
    })
    dependencies[name] = exports
  }
  let workspace
  function Probe() {
    const value = dependencies['./gateway-workspace'].useGatewayWorkspace()
    React.useLayoutEffect(() => { workspace = value })
    return null
  }
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  globalThis.window = window
  const root = createRoot({ nodeType: 1, tagName: 'DIV', addEventListener() {}, ownerDocument: { addEventListener() {} } })
  const flush = () => new Promise(resolve => setImmediate(resolve))
  const tick = async ms => {
    const end = now + ms
    await React.act(async () => {
      await flush()
      for (;;) {
        const timer = [...timers].sort((a, b) => a.due - b.due)[0]
        if (!timer || timer.due > end) break
        timers.delete(timer)
        now = timer.due
        timer.fn()
        await flush()
      }
      now = end
    })
  }
  const unmount = () => React.act(async () => root.unmount())
  t.after(async () => {
    await unmount()
    delete globalThis.window
    delete globalThis.IS_REACT_ACT_ENVIRONMENT
    assert.equal(sources.size, 0)
    assert.equal(listeners.size, 0)
    assert.equal(timers.size, 0)
  })
  await React.act(async () => root.render(React.createElement(React.StrictMode, null, React.createElement(Probe))))
  const source = () => [...sources][0]
  if (!Object.keys(initial).length) {
    assert.equal(workspace.status, 'ready')
    assert.equal(sources.size, 1)
    source().onopen()
    await tick(400)
    assert.equal(timers.size, 0)
    calls.length = 0
  }
  return {
    current: () => workspace, replies, calls, timers, notifications, clears: () => clears,
    tick, unmount, source, gateway,
    hint: (...domains) => source().onmessage({ data: JSON.stringify({ domains }) }),
    hide(hidden) {
      document.hidden = hidden
      for (const listener of listeners) listener()
    },
  }
}

async function deferSession(g) {
  const session = Promise.withResolvers()
  g.gateway.session = session.promise
  let checking
  await React.act(async () => { checking = g.current().checkGateway() })
  return { session, checking }
}

for (const [order, sse] of [
  ['late 401'], ['early 401'], ['late identity change'],
  ['late 401', true], ['late identity change', true],
]) {
  test(`public status failure remains retryable after ${sse ? 'SSE success and ' : ''}${order}`, async t => {
    const g = await mount(t)
    const original = g.current().session
    const status = Promise.withResolvers()
    g.gateway.status = status.promise
    const { session, checking } = await deferSession(g)
    const invalidate = () => React.act(async () => {
      if (order === 'late identity change') session.resolve({ ...original, username: original.username + '-changed' })
      else session.reject(new api.ApiError('expired', 401))
    })
    if (order === 'early 401') {
      await invalidate()
      assert.equal(g.current().providers.length, 0)
    }
    const failure = new api.ApiError('status unavailable', 503)
    await React.act(async () => {
      status.reject(failure)
      await assert.rejects(checking, error => error === failure)
    })
    assert.equal(g.current().status, 'error')
    if (sse) {
      g.hint('requests')
      await g.tick(400)
      assert.deepEqual(g.calls.map(c => c.part), ['requests'])
      assert.equal(g.current().status, 'error')
      assert.equal(g.current().error, failure.message)
    }
    if (order !== 'early 401') await invalidate()
    await g.tick(60000)
    assert.equal(g.current().status, 'error')
    assert.equal(g.current().error, failure.message)
    assert.ok(!g.current().session)
    assert.equal(g.current().providers.length, 0)
    assert.equal(g.current().version, '')
    assert.equal(g.source(), undefined)
    assert.equal(g.calls.length, sse ? 1 : 0)

    g.gateway.status = { initialized: true }
    g.gateway.session = original
    await React.act(async () => g.current().checkGateway())
    assert.equal(g.current().status, 'ready')
    assert.equal(g.current().error, '')
    assert.equal(g.current().providers.length, 1)
  })
}

test('a late 401 after a failed check cannot invalidate a successful retry', async t => {
  const g = await mount(t)
  const original = g.current().session
  const status = Promise.withResolvers()
  g.gateway.status = status.promise
  const { session, checking } = await deferSession(g)
  await React.act(async () => {
    status.reject(new api.ApiError('status unavailable', 503))
    await assert.rejects(checking, { status: 503 })
  })
  g.gateway.status = { initialized: true }
  g.gateway.session = original
  await React.act(async () => g.current().checkGateway())
  const retried = g.current().session
  assert.deepEqual(retried, original)
  await React.act(async () => session.reject(new api.ApiError('expired', 401)))
  assert.equal(g.current().status, 'ready')
  assert.ok(g.current().session === retried)
  assert.equal(g.current().providers.length, 1)
})

test('ten SSE windows behind a slow read cost only one trailing read per domain', async t => {
  const g = await mount(t)
  const slow = Promise.withResolvers()
  g.replies.requests = () => slow.promise
  g.hint('requests')
  await g.tick(400)
  for (let i = 0; i < 10; i++) {
    g.hint('requests')
    if (i === 3) g.hint('settings')
    await g.tick(400)
  }
  assert.equal(g.calls.length, 1)
  g.replies.requests = []
  slow.resolve(Response.json([]))
  await g.tick(0)
  assert.deepEqual(g.calls.map(c => c.part), ['requests', 'requests', 'settings'])
})

test('an ignored abort cannot hold the queue past the deadline or commit late', async t => {
  const g = await mount(t)
  const slow = Promise.withResolvers()
  g.replies.settings = () => slow.promise
  g.hint('settings')
  await g.tick(400)
  g.replies.settings = { workspace_name: 'New' }
  g.hint('settings')
  await g.tick(14999)
  assert.equal(g.calls.length, 1)
  await g.tick(1)
  assert.equal(g.calls.length, 2)
  assert.equal(g.calls[0].signal.aborted, true)
  slow.resolve(Response.json({ workspace_name: 'Old' }))
  await g.tick(0)
  assert.equal(g.current().settings.workspace, 'New')
  assert.equal(g.timers.size, 0)
})

test('logout, same-name re-entry and unmount retire reads and delayed write callbacks', async t => {
  const g = await mount(t)
  const slow = Promise.withResolvers()
  const write = Promise.withResolvers()
  const result = {}
  g.replies.settings = () => slow.promise
  // Retiring the stream clears its handlers; keep the old ones to fire them late.
  const staleOpen = g.source().onopen
  const done = g.current().run(() => write.promise, ['settings'])
  g.hint('settings')
  await g.tick(400)
  await React.act(async () => g.current().logout())
  assert.equal(g.calls[0].signal?.aborted, true)
  g.replies.settings = { workspace_name: 'New session' }
  await React.act(async () => g.current().checkGateway())
  g.calls.length = 0
  staleOpen()
  write.resolve(result)
  slow.resolve(Response.json({ workspace_name: 'Old session' }))
  await g.tick(500)
  assert.equal(await done, result)
  assert.equal(g.current().settings.workspace, 'New session')
  assert.equal(g.calls.length, 0)
  assert.equal(g.notifications.length, 0)
  g.replies.settings = () => new Promise(() => {})
  g.hint('settings')
  await g.tick(400)
  await g.unmount()
  assert.equal(g.calls[0].signal.aborted, true)
})

test('workspace expiry aborts siblings immediately and the outer gateway check preserves login', async t => {
  const g = await mount(t)
  const expired = new api.ApiError('expired', 401)
  g.replies.settings = () => { throw expired }
  g.replies.requests = () => new Promise(() => {})
  await React.act(async () => {
    await assert.rejects(g.current().checkGateway(), error => error === expired)
  })
  assert.equal(g.current().status, 'login')
  assert.equal(g.current().session, null)
  assert.equal(g.clears(), 1)
  assert.equal(g.calls.find(c => c.part === 'requests').signal.aborted, true)
  assert.equal(g.timers.size, 0)
})

test('demotion before the first complete snapshot retries all non-admin domains', async t => {
  const g = await mount(t, { settings: unavailable })
  assert.equal(g.current().status, 'error')
  g.calls.length = 0
  g.replies.settings = { shared_theme_enabled: true, shared_theme_mode: 'light', max_attempts: 9 }
  g.replies.keys = () => {
    g.gateway.session = { ...g.gateway.session, role: 'viewer', can_edit: false }
    return new Response(null, { status: 403 })
  }
  await React.act(async () => g.current().checkGateway())
  assert.equal(g.current().status, 'ready')
  assert.equal(g.current().session.role, 'viewer')
  assert.equal(g.current().version, '1')
  assert.equal(g.current().settings.themeMode, 'light')
  assert.equal(g.current().settings.retries, settings.defaultSettings.retries)
  assert.equal(g.calls.filter(call => call.part === 'keys').length, 1)
})

test('a stalled session recheck after keys denial releases the queue and clears admin data', async t => {
  const g = await mount(t, { keys: [{ id: 7 }] })
  assert.equal(g.current().clientKeys.length, 1)
  const session = g.gateway.session
  let signal
  g.gateway.session = init => {
    signal = init.signal
    return new Promise(() => {})
  }
  g.replies.keys = () => new Response(null, { status: 403 })
  const refresh = g.current().refresh(undefined, ['keys'], { background: true })
  const rejected = assert.rejects(refresh, { name: 'TimeoutError' })
  await g.tick(14999)
  assert.equal(signal.aborted, false)
  await g.tick(1)
  assert.equal(signal.aborted, true)
  await rejected
  assert.equal(g.current().status, 'error')
  assert.equal(g.current().clientKeys.length, 0)

  g.gateway.session = session
  g.replies.keys = [{ id: 8 }]
  await React.act(async () => g.current().checkGateway())
  assert.equal(g.current().status, 'ready')
  assert.equal(g.current().clientKeys[0].id, 8)
})

for (const status of [401, 403]) {
  for (const mode of ['stalled', 'interrupted']) {
    test(`live HTTP ${status} keeps its session and retry semantics when the body is ${mode}`, async t => {
      const g = await mount(t)
      const original = g.current().session
      const value = {}
      let body
      g.replies.settings = () => new Response(new ReadableStream({
        start(controller) { body = controller },
      }), { status })
      g.replies.analytics = { requests: 7 }
      const done = g.current().run(async () => value, ['settings'])
      g.hint('analytics')
      await g.tick(400)
      if (mode === 'stalled') {
        const { signal } = g.calls.find(c => c.part === 'settings')
        await g.tick(14999)
        assert.equal(signal.aborted, false)
        assert.equal(g.current().analytics.requests, 1)
        await g.tick(1)
        assert.equal(signal.aborted, true)
        body.close()
      } else {
        body.error(new TypeError('connection lost'))
      }
      await g.tick(60000)
      assert.equal(await done, value)
      if (status === 401) {
        assert.equal(g.current().status, 'login')
        assert.ok(!g.current().session)
        assert.equal(g.clears(), 1)
        assert.equal(g.current().analytics.requests, 0)
        assert.equal(g.notifications.length, 0)
      } else {
        assert.equal(g.current().status, 'ready')
        assert.ok(g.current().session === original)
        assert.equal(g.current().analytics.requests, 7)
        assert.equal(g.notifications.length, 1)
        assert.match(g.notifications[0], /403/)
      }
      assert.deepEqual(g.calls.map(c => c.part), ['analytics', 'settings'])
    })
  }
}

const unavailable = () => Response.json({}, { status: 503 })

for (const failed of ['providers', 'routes']) {
  test(`a failed ${failed} read keeps the configuration pair, applies traffic and retries only the pair`, async t => {
    const g = await mount(t)
    const before = g.current()
    const renamed = [{ id: 1, name: 'Beta', models: [] }]
    const routes = [{ id: 2, candidates: [[1, 'a']] }]
    g.replies.providers = renamed
    g.replies.routes = routes
    g.replies.analytics = { requests: 7, by_provider: [{ provider_id: 1, requests: 7 }] }
    g.replies[failed] = unavailable
    g.hint('analytics', 'providers')
    await g.tick(400)
    assert.equal(g.current().providersRevision, before.providersRevision)
    assert.equal(g.current().routes, before.routes)
    assert.equal(g.current().providers[0].name, 'Alpha')
    assert.equal(g.current().providers[0].requests, '7')
    g.replies.providers = renamed
    g.replies.routes = routes
    await g.tick(1400)
    assert.equal(g.current().providersRevision, before.providersRevision + 1)
    assert.equal(g.current().providers[0].requests, '7')
    assert.equal(g.current().routes[0].candidates[0].provider, 'Beta')
    g.hint('routes')
    await g.tick(400)
    assert.equal(g.current().providersRevision, before.providersRevision + 1)
    assert.deepEqual(g.calls.map(c => c.part), ['providers', 'routes', 'analytics', 'providers', 'routes', 'routes'])
  })
}

test('one write per caller, one read batch, and notifications only for interested waiters', async t => {
  const g = await mount(t)
  g.replies.analytics = unavailable
  g.replies.settings = { workspace_name: 'Changed' }
  let writes = 0
  const value = {}
  const operation = async () => { writes++; return value }
  const results = Promise.all([
    g.current().run(operation, ['settings']),
    g.current().run(operation, ['analytics']),
    g.current().run(operation, undefined),
    g.current().run(operation, ['analytics'], () => false),
  ])
  await g.tick(400)
  for (const result of await results) assert.equal(result, value)
  assert.equal(writes, 4)
  assert.equal(g.notifications.length, 2)
  assert.equal(g.current().settings.workspace, 'Changed')
  assert.equal(g.current().status, 'ready')
  assert.equal(g.calls.filter(c => c.part === 'analytics').length, 1)
  await g.tick(20000)
  assert.equal(writes, 4)
  assert.equal(g.notifications.length, 2)
})

for (const elapsed of [100, 400]) {
  for (const part of ['session', 'status']) {
    for (const stage of ['headers', 'body']) {
      test(`recheck deadline releases a write at ${elapsed}ms with stalled ${part} ${stage}`, async t => {
        const g = await mount(t)
        const original = g.gateway[part]
        const headers = Promise.withResolvers()
        let signal, body
        // Ignore abort so the deadline must also bound the client promise.
        g.gateway[part] = init => {
          signal = init?.signal
          if (stage === 'headers') return headers.promise
          return new Response(new ReadableStream({ start(controller) { body = controller } }))
        }
        g.replies.groups = () => new Promise(() => {})
        const value = {}
        let writes = 0, result, failure, checking
        const done = g.current().run(async () => { writes++; return value }, ['groups'])
          .then(saved => { result = saved })
        await g.tick(elapsed)
        await React.act(async () => {
          checking = g.current().checkGateway().catch(error => { failure = error })
        })
        await g.tick(14999)
        assert.equal(result, undefined)
        assert.equal(failure, undefined)
        assert.equal(signal?.aborted, false)
        assert.equal(g.calls.length, elapsed === 400 ? 1 : 0)
        if (elapsed === 400) assert.equal(g.calls[0].signal.aborted, true)
        await g.tick(1)
        assert.equal(result, value)
        assert.equal(failure?.name, 'TimeoutError')
        await Promise.all([checking, done])
        assert.equal(signal.aborted, true)
        assert.equal(g.current().status, 'error')
        assert.equal(g.current().error, failure.message)
        assert.equal(g.timers.size, 0)

        await g.tick(3_600_000)
        assert.equal(g.current().status, 'error')
        const late = part === 'session' ? { ...original, username: original.username + '-changed' } : { initialized: false }
        if (stage === 'headers') headers.resolve(Response.json(late))
        else {
          body.enqueue(new TextEncoder().encode(JSON.stringify(late)))
          body.close()
        }
        await g.tick(0)
        assert.equal(g.current().status, 'error')
        assert.equal(g.current().initialization, true)
        assert.equal(g.current().providers.length, 1)
        assert.equal(g.calls.length, elapsed === 400 ? 1 : 0)
        assert.equal(g.notifications.length, 0)
        g.gateway[part] = original
        g.replies.groups = []
        await React.act(async () => g.current().checkGateway())
        assert.equal(g.current().status, 'ready')
        assert.equal(writes, 1)
      })
    }
  }

  for (const failed of ['groups', 'settings']) {
    test(`same-session recheck at ${elapsed}ms keeps the groups waiter scoped when ${failed} fails`, async t => {
      const g = await mount(t)
      const original = g.current().session
      const value = {}
      const replacement = Promise.withResolvers()
      g.replies.groups = () => new Promise(() => {})
      let writes = 0, settled = false, checks = 0
      const done = g.current().run(async () => { writes++; return value }, ['groups'], () => {
        checks++
        return true
      }).then(result => { settled = true; return result })
      await g.tick(elapsed)
      const { session, checking } = await deferSession(g)
      assert.equal(g.calls.length, elapsed === 400 ? 1 : 0)
      if (elapsed === 400) assert.equal(g.calls[0].signal.aborted, true)
      assert.equal(settled, false)

      const failure = new api.ApiError('unavailable ' + failed, 503)
      g.replies.groups = () => replacement.promise
      if (failed === 'settings') g.replies.settings = () => { throw failure }
      await React.act(async () => session.resolve(original))
      assert.equal(g.calls.filter(c => c.part === 'groups').length, elapsed === 400 ? 2 : 1)
      assert.equal(settled, false)
      await React.act(async () => {
        if (failed === 'groups') replacement.reject(failure)
        else replacement.resolve(Response.json([]))
        await assert.rejects(checking, error => error === failure)
      })
      assert.equal(await done, value)
      await g.tick(10000)
      assert.equal(writes, 1)
      assert.equal(checks, failed === 'groups' ? 1 : 0)
      assert.deepEqual(g.notifications, failed === 'groups' ? [failure.message] : [])
      assert.equal(g.calls.filter(c => c.part === 'settings').length, 1)
      assert.equal(g.calls.filter(c => c.part === 'groups').length, elapsed === 400 ? 2 : 1)
    })
  }
}

test('a status deadline after session expiry leaves loading with a retryable error', async t => {
  const g = await mount(t)
  g.gateway.session = () => Response.json({}, { status: 401 })
  g.gateway.status = () => new Promise(() => {})
  let failure, checking
  await React.act(async () => {
    checking = g.current().checkGateway().catch(error => { failure = error })
  })
  await g.tick(14999)
  assert.equal(g.current().status, 'loading')
  assert.equal(g.current().session, null)
  await g.tick(1)
  assert.equal(g.current().status, 'error')
  assert.equal(failure?.name, 'TimeoutError')
  await checking
  g.gateway.status = { initialized: true }
  await React.act(async () => g.current().checkGateway())
  assert.equal(g.current().status, 'login')
})

test('only the latest recheck settles both active and pending write subscribers', async t => {
  const g = await mount(t)
  const original = g.current().session
  g.replies.groups = () => new Promise(() => {})
  let settled = 0
  const write = domain => g.current().run(async () => domain, [domain]).finally(() => { settled++ })
  const active = write('groups')
  await g.tick(400)
  const pending = write('settings')
  await g.tick(100)
  const first = await deferSession(g)
  await g.tick(1000)
  const latest = await deferSession(g)
  assert.equal(g.timers.size, 1)
  await g.tick(14000)
  assert.equal(settled, 0)
  await React.act(async () => {
    first.session.reject(new api.ApiError('expired', 401))
    await first.checking
  })
  assert.equal(settled, 0)
  g.replies.groups = []
  g.replies.settings = unavailable
  await React.act(async () => {
    latest.session.resolve(original)
    await assert.rejects(latest.checking, { status: 503 })
  })
  assert.deepEqual(await Promise.all([active, pending]), ['groups', 'settings'])
  assert.equal(settled, 2)
  assert.equal(g.notifications.length, 1)
  assert.equal(g.calls.filter(c => c.part === 'settings').length, 1)
})

for (const outcome of ['identity change', 'unmount', 'session failure']) {
  test(`a recheck releases a pending write on ${outcome}`, async t => {
    const g = await mount(t)
    const original = g.current().session
    const value = {}
    let settled = false
    const done = g.current().run(async () => value, ['groups']).finally(() => { settled = true })
    await g.tick(100)
    const { session, checking } = await deferSession(g)
    assert.equal(settled, false)
    if (outcome === 'unmount') {
      await g.unmount()
      assert.equal(await done, value)
      session.resolve(original)
      await checking
    } else {
      await React.act(async () => {
        if (outcome === 'identity change') {
          g.replies.groups = unavailable
          session.resolve({ ...original, username: original.username + '-changed' })
        } else {
          session.reject(new api.ApiError('session unavailable', 503))
        }
        await assert.rejects(checking, { status: 503 })
      })
    }
    assert.equal(await done, value)
    assert.equal(g.notifications.length, 0)
  })
}

test('only two automatic retries, reset by success, merged on visibility restoration', async t => {
  const g = await mount(t)
  g.replies.analytics = unavailable
  g.hint('settings', 'analytics')
  await g.tick(400)
  await g.tick(1399)
  assert.equal(g.calls.length, 2)
  await g.tick(1)
  assert.equal(g.calls.length, 3)
  await g.tick(4399)
  assert.equal(g.calls.length, 3)
  await g.tick(1)
  await g.tick(30000)
  assert.deepEqual(g.calls.map(c => c.part), ['analytics', 'settings', 'analytics', 'analytics'])
  assert.equal(g.timers.size, 0)
  g.replies.analytics = { requests: 2 }
  g.hint('analytics')
  await g.tick(400)
  g.replies.analytics = () => { throw new TypeError('network unavailable') }
  g.hint('analytics')
  await g.tick(400)
  g.hide(true)
  g.hint('settings')
  await g.tick(10000)
  assert.equal(g.calls.length, 6)
  g.replies.analytics = { requests: 3 }
  g.hide(false)
  await g.tick(400)
  assert.equal(g.calls.length, 8)
  assert.equal(g.current().analytics.requests, 3)
  assert.equal(g.timers.size, 0)
})

test('an external read that covers a scheduled retry removes the redundant wakeup', async t => {
  const g = await mount(t)
  g.replies.requests = unavailable
  g.hint('requests')
  await g.tick(400)
  g.replies.requests = []
  await React.act(async () => g.current().refresh(undefined, ['requests']))
  await g.tick(3000)
  assert.equal(g.calls.length, 2)
})

for (const failure of [{ settings: unavailable }, { version: {} }]) {
  test(`no partial data or ready gate before a complete initial snapshot including ${Object.keys(failure)[0]}`, async t => {
    const g = await mount(t, failure)
    assert.equal(g.current().status, 'error')
    assert.equal(g.current().providersRevision, 0)
    assert.equal(g.current().providers.length, 0)
    g.hint('requests')
    await g.tick(400)
    assert.equal(g.current().status, 'error')
    assert.equal(g.timers.size, 0)
    g.replies.settings = { workspace_name: 'Recovered' }
    g.replies.version = { version: '2' }
    await React.act(async () => g.current().refresh())
    assert.equal(g.current().status, 'ready')
    assert.equal(g.current().version, '2')
    assert.equal(g.current().providersRevision, 1)
  })
}

test('a failed first read after same-name re-entry cannot expose the old session', async t => {
  const g = await mount(t)
  await React.act(async () => g.current().logout())
  g.replies.settings = unavailable
  await React.act(async () => {
    await assert.rejects(g.current().checkGateway(), { status: 503 })
  })
  assert.equal(g.current().status, 'error')
  assert.equal(g.current().version, '')
  assert.equal(g.current().providers.length, 0)
  assert.notEqual(g.current().settings.workspace, 'Initial')
})

test('period changes skip stale traffic but preserve independent settings and current local preferences', async t => {
  const g = await mount(t)
  const old = Promise.withResolvers()
  const fresh = Promise.withResolvers()
  g.replies.analytics = () => old.promise
  g.replies.settings = { workspace_name: 'Updated' }
  g.hint('analytics', 'settings')
  await g.tick(400)
  const before = g.current()
  await React.act(async () => before.setSettings(s => ({ ...s, chinaMode: !s.chinaMode })))
  g.replies.analytics = () => fresh.promise
  const next = g.current().refresh('7 days', ['analytics'])
  old.resolve(Response.json({ requests: 99, by_provider: [{ provider_id: 1, requests: 99 }] }))
  await g.tick(0)
  assert.equal(g.current().analytics, before.analytics)
  assert.equal(g.current().providers, before.providers)
  assert.equal(g.current().settings.workspace, 'Updated')
  assert.equal(g.current().settings.chinaMode, !before.settings.chinaMode)
  fresh.resolve(Response.json({ requests: 7 }))
  await React.act(async () => next)
  assert.equal(g.current().analyticsPeriod, '7 days')
  assert.equal(g.current().analytics.requests, 7)
  assert.equal(g.current().providersRevision, before.providersRevision)
})

test('route reconciliation preserves the original 403 and only foreground errors close the ready gate', async t => {
  const g = await mount(t)
  const denied = new api.ApiError('denied', 403)
  g.replies.routes = () => { throw denied }
  const reload = background => g.current().refresh(undefined, ['routes'], { background })
  await React.act(async () => assert.rejects(reload(true), e => e === denied))
  assert.equal(g.current().status, 'ready')
  g.hint('routes')
  await g.tick(10000)
  assert.equal(g.calls.length, 2)
  assert.equal(g.current().status, 'ready')
  await React.act(async () => assert.rejects(reload(false), e => e === denied))
  assert.equal(g.current().status, 'error')
  assert.equal(g.current().error, 'denied')
})

test('a slower direct read supersedes an older retry even if it outlasts the retry window', async t => {
  const g = await mount(t)
  g.replies.requests = unavailable
  g.hint('requests')
  await g.tick(400)
  const slow = Promise.withResolvers()
  g.replies.requests = () => slow.promise
  const direct = g.current().refresh(undefined, ['requests'])
  await g.tick(1500)
  slow.resolve(Response.json([]))
  await React.act(async () => direct)
  await g.tick(0)
  assert.equal(g.calls.length, 2)
})

test('a newer permanent failure cancels a pending transient retry', async t => {
  const g = await mount(t)
  g.replies.requests = unavailable
  g.hint('requests')
  await g.tick(400)
  g.replies.requests = () => Response.json({}, { status: 403 })
  await React.act(async () => {
    await assert.rejects(g.current().refresh(undefined, ['requests'], { background: true }), { status: 403 })
  })
  await g.tick(2000)
  assert.equal(g.calls.length, 2)
})

test('a same-session recheck cannot replenish an exhausted failure budget', async t => {
  const g = await mount(t)
  g.replies.analytics = unavailable
  g.hint('analytics')
  await g.tick(10000)
  await React.act(async () => {
    await assert.rejects(g.current().checkGateway(), { status: 503 })
  })
  g.hint('analytics')
  await g.tick(10000)
  assert.equal(g.calls.filter(call => call.part === 'analytics').length, 5)
})

test('a queued live batch uses the period at FIFO execution and never schedules an obsolete retry', async t => {
  const g = await mount(t)
  const first = Promise.withResolvers()
  g.replies.settings = () => first.promise
  const blocker = g.current().refresh(undefined, ['settings'])
  g.hint('analytics')
  await g.tick(400)
  const old = Promise.withResolvers()
  g.replies.analytics = () => old.promise
  const next = g.current().refresh('7 days', ['analytics'])
  first.resolve(Response.json({}))
  await React.act(async () => blocker)
  assert.equal(g.calls[1].url, '/api/v1/analytics?period=7%20days')
  const latest = g.current().refresh('24 hours', ['analytics'])
  g.replies.analytics = { requests: 24 }
  old.resolve(unavailable())
  await React.act(async () => { await Promise.all([next, latest]) })
  await g.tick(10000)
  assert.equal(g.calls.length, 4)
  assert.equal(g.current().analyticsPeriod, '24 hours')
  assert.equal(g.current().analytics.requests, 24)
  assert.equal(g.timers.size, 0)
})

test('a timed-out live read retries once after recovery and ignores its own late answer', async t => {
  const g = await mount(t)
  const slow = Promise.withResolvers()
  g.replies.settings = () => slow.promise
  g.hint('settings')
  await g.tick(15400)
  g.replies.settings = { workspace_name: 'Recovered' }
  await g.tick(1400)
  assert.equal(g.calls.length, 2)
  assert.equal(g.current().settings.workspace, 'Recovered')
  slow.resolve(Response.json({ workspace_name: 'Old' }))
  await g.tick(10000)
  assert.equal(g.calls.length, 2)
  assert.equal(g.current().settings.workspace, 'Recovered')
})

test('a direct read queued behind another domain also covers the automatic retry', async t => {
  const g = await mount(t)
  g.replies.requests = unavailable
  g.hint('requests')
  await g.tick(400)
  const slow = Promise.withResolvers()
  g.replies.settings = () => slow.promise
  g.replies.requests = []
  const reads = [g.current().refresh(undefined, ['settings']), g.current().refresh(undefined, ['requests'])]
  await g.tick(2000)
  slow.resolve(Response.json({}))
  await React.act(async () => { await Promise.all(reads) })
  await g.tick(0)
  assert.deepEqual(g.calls.map(c => c.part), ['requests', 'settings', 'requests'])
})

test('visibility restoration merges an elapsed live window with an overdue retry', async t => {
  const g = await mount(t)
  g.replies.analytics = unavailable
  g.hint('analytics')
  await g.tick(400)
  g.replies.analytics = { requests: 2 }
  g.hint('settings')
  g.hide(true)
  await g.tick(2000)
  assert.equal(g.calls.length, 1)
  g.hide(false)
  await g.tick(0)
  assert.deepEqual(g.calls.map(c => c.part), ['analytics', 'analytics', 'settings'])
  assert.equal(g.timers.size, 0)
})
