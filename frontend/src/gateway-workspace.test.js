import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import { runInNewContext } from 'node:vm'
import * as React from 'react'
import * as workspaceData from './workspace-data.ts'
import { ApiError, apiClient } from './api.ts'
import * as settings from './settings.ts'
import { createRoot } from 'react-dom/client'
import ts from 'typescript'
import { LiveRefreshCoalescer, parseLiveEvent } from './live-refresh.ts'

const source = readFileSync(new URL('./gateway-workspace.ts', import.meta.url), 'utf8')
const { outputText } = ts.transpileModule(source, {
  compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.CommonJS },
})

async function mount(t, browserOrRole, roleOrEffects = false) {
  const browser = typeof browserOrRole === 'string' ? undefined : browserOrRole
  const role = typeof browserOrRole === 'string' ? browserOrRole :
    (typeof roleOrEffects === 'string' ? roleOrEffects : 'admin')
  const withEffects = Boolean(browser) || (typeof browserOrRole === 'string' && roleOrEffects === true)
  const username = crypto.randomUUID()
  const gateway = { expired: false, status: { initialized: true }, role, calls: [], clears: 0 }
  let reads = 0
  const fetch = async input => {
    const url = String(input)
    gateway.calls.push(url)
    if (url.endsWith('/auth/session')) {
      reads++
      if (gateway.expired) {
        gateway.on401?.()
        return Response.json({}, { status: 401 })
      }
      return Response.json({ username, role: gateway.role, can_edit: gateway.role !== 'viewer', site_role: 'primary' })
    }
    if (url.endsWith('/auth/status')) return Response.json(await gateway.status)
    const override = await gateway.respond?.(url)
    if (override) return override
    if (url.endsWith('/keys')) return Response.json([{ id: 7 }])
    if (url.endsWith('/settings')) return Response.json({ shared_theme_enabled: true, shared_theme_mode: 'light', max_attempts: 9 })
    if (url.endsWith('/version')) return Response.json({ version: '0.1.3' })
    if (url.endsWith('/model-groups')) return Response.json({ groups: [] })
    if (url.includes('/analytics')) return Response.json(workspaceData.emptyAnalytics)
    return Response.json([])
  }
  const window = browser?.window ?? {
    matchMedia: () => ({ matches: false }),
    addEventListener(name, callback) { if (name === 'focus') gateway.focus = callback },
    removeEventListener(name) { if (name === 'focus') gateway.focus = undefined },
  }
  const document = browser?.document ?? new EventTarget()
  const EventSource = browser?.EventSource ?? class { static CLOSED = 2; close() {} }
  const modules = {
    react: withEffects ? React : { ...React, useEffect() {} },
    './api': { ApiError, api: apiClient(fetch) },
    './key-login': {
      readStoredKey: () => null,
      clearStoredKey() {},
      handleKeyRestoreError: () => null,
      keyPanelRequest: () => ({}),
      storeKey() {},
    },
    './route-persist': { RouteUpdateQueue: class {} },
    './settings': settings,
    './translation': { localeOf: () => 'en' },
    './display-format.ts': { syncDisplayPrefs() {} },
    './read-cache.ts': { readCache: { clear() { gateway.clears++ } } },
    './components/WorkspaceToast': { useWorkspaceToast: () => ({}) },
    './theme': { applyTheme() {} },
    './live-refresh': {
      parseLiveEvent,
      LiveRefreshCoalescer: class extends LiveRefreshCoalescer {
        hint(domains) { browser?.refreshes.push(domains) }
      },
    },
    './workspace-data': workspaceData,
  }
  const exports = {}
  runInNewContext(outputText, {
    exports, AbortController, DOMException, Response,
    setTimeout: browser?.setTimeout ?? setTimeout,
    clearTimeout: browser?.clearTimeout ?? clearTimeout,
    require: id => modules[id] ?? {}, fetch, window, document, EventSource,
  })
  let workspace
  function Probe() {
    const value = exports.useGatewayWorkspace()
    React.useLayoutEffect(() => { workspace = value })
    return null
  }

  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  globalThis.window = { HTMLIFrameElement: class {} }
  const root = createRoot({ nodeType: 1, tagName: 'DIV', addEventListener() {}, ownerDocument: { addEventListener() {} } })
  t.after(async () => {
    await React.act(async () => root.unmount())
    delete globalThis.window
    delete globalThis.IS_REACT_ACT_ENVIRONMENT
  })
  await React.act(async () => root.render(React.createElement(React.StrictMode, null, React.createElement(Probe))))
  if (!withEffects) await React.act(async () => { await workspace.checkGateway() })
  else await React.act(async () => {})
  return { current: () => workspace, reads: () => reads, gateway }
}

function eventBrowser() {
  const sources = []
  const timers = new Map()
  class EventSource {
    static CLOSED = 2
    readyState = 0
    constructor(url) {
      assert.equal(url, '/api/v1/events')
      sources.push(this)
    }
    close() { this.closed = true }
    fail() { this.readyState = EventSource.CLOSED; this.onerror?.() }
  }
  return {
    sources, timers, EventSource, refreshes: [],
    document: new EventTarget(),
    window: {
      matchMedia: () => ({ matches: false }),
      addEventListener() {},
      removeEventListener() {},
    },
    setTimeout(fn, delay) { timers.set(fn, delay); return fn },
    clearTimeout(fn) { timers.delete(fn) },
    retry() {
      assert.equal(timers.size, 1)
      const [[fn, delay]] = timers
      timers.delete(fn)
      fn()
      return delay
    },
  }
}

test('a terminal SSE failure retries once without competing with native reconnect or surviving logout', async t => {
  const browser = eventBrowser()
  const { current } = await mount(t, browser)
  const { sources, timers, refreshes, document } = browser
  assert.equal(sources.length, 1)
  const [initial] = sources
  const { onopen, onmessage, onerror } = initial
  initial.fail() // e.g. HTTP 502 before the first open
  onerror?.()
  assert.equal(sources.length, 1)
  assert.ok(browser.retry() > 0)
  assert.equal(initial.closed, true)
  assert.equal(sources.length, 2)
  onopen()
  onmessage({ data: '{"domains":["keys"]}' })
  onerror?.()
  const next = sources[1]
  next.onerror() // CONNECTING: the browser is retrying
  assert.equal(timers.size, 0)
  document.hidden = true
  next.onopen()
  assert.deepEqual(refreshes, [])
  document.hidden = false
  document.dispatchEvent(new Event('visibilitychange'))
  next.onmessage({ data: '{"domains":["keys"]}' })
  assert.deepEqual(refreshes, ['all', ['keys']])
  next.fail()
  assert.equal(timers.size, 1)
  await React.act(async () => current().logout())
  assert.equal(next.closed, true)
  assert.equal(timers.size, 0)
})

test('repeated CLOSED errors back off to a cap and an open resets the delay', async t => {
  const browser = eventBrowser()
  await mount(t, browser)
  const retryDelays = []
  for (let i = 0; i < 8; i++) {
    browser.sources.at(-1).fail()
    retryDelays.push(browser.retry())
  }
  assert.deepEqual(retryDelays, [1000, 2000, 4000, 8000, 16000, 30000, 30000, 30000])
  browser.sources.at(-1).onopen()
  browser.sources.at(-1).fail()
  assert.equal(browser.retry(), retryDelays[0])
})

test('a new login retires the old SSE retry even when logout and login commit together', async t => {
  const browser = eventBrowser()
  const { current } = await mount(t, browser)
  browser.sources[0].fail()
  const [staleRetry] = browser.timers.keys()
  const signedIn = current()
  await React.act(async () => {
    await signedIn.logout()
    await signedIn.login(signedIn.session.username)
  })
  assert.equal(browser.timers.size, 0)
  assert.equal(browser.sources.length, 2)
  staleRetry()
  assert.equal(browser.sources.length, 2)
  await React.act(async () => current().logout())
  assert.equal(browser.sources[1].closed, true)
})

test('a role callback survives a same-session read but retires before logout commits', async t => {
  const { current, reads } = await mount(t)
  const { recheckSession } = current()
  await React.act(async () => { await current().checkGateway() })
  const before = reads()
  await React.act(recheckSession)
  assert.equal(reads() - before, 1)

  const signedIn = current()
  await React.act(async () => {
    await signedIn.logout()
    assert.equal(current(), signedIn)
    const afterLogout = reads()
    await recheckSession()
    assert.equal(reads() - afterLogout, 0)
  })
})

test('batched logout and same-name login only allow the new role callback', async t => {
  const { current, reads } = await mount(t)
  const signedIn = current()
  await React.act(async () => {
    await signedIn.logout()
    await signedIn.login(signedIn.session.username)
    assert.equal(current(), signedIn)
  })
  assert.equal(current().session.username, signedIn.session.username)
  const before = reads()
  await React.act(signedIn.recheckSession)
  assert.equal(reads() - before, 0)
  await React.act(current().recheckSession)
  assert.equal(reads() - before, 1)
})

test('a session 401 retires old callbacks while public status is still pending', async t => {
  const { current, reads, gateway } = await mount(t)
  const { recheckSession, checkGateway } = current()
  const status = Promise.withResolvers()
  gateway.expired = true
  gateway.status = status.promise
  await React.act(async () => {
    const checking = checkGateway()
    await new Promise(resolve => setImmediate(resolve))
    const before = reads()
    const stale = recheckSession()
    status.resolve({ initialized: true })
    await Promise.all([checking, stale])
    assert.equal(reads() - before, 0)
  })
})

test('an old callback cannot read the session in the first microtask after a 401 is recognized', async t => {
  const { current, reads, gateway } = await mount(t)
  const { recheckSession, checkGateway } = current()
  const recognized = Promise.withResolvers()
  gateway.expired = true
  gateway.on401 = recognized.resolve
  await React.act(async () => {
    const checking = checkGateway()
    await recognized.promise
    const before = reads()
    await Promise.all([checking, recheckSession()])
    assert.equal(reads() - before, 0)
  })
})

for (const role of ['viewer', 'editor']) {
  test(role + ' loads version and shared theme without requesting keys', async t => {
    const { current, gateway } = await mount(t, role)
    assert.equal(current().version, '0.1.3')
    assert.equal(current().settings.themeMode, 'light')
    assert.equal(current().settings.retries, settings.defaultSettings.retries)
    assert.ok(gateway.calls.includes('/api/v1/providers'))
    assert.ok(!gateway.calls.includes('/api/v1/keys'))
    gateway.calls.length = 0
    await React.act(async () => { await current().refresh(undefined, ['keys'], { background: true }) })
    assert.equal(gateway.calls.length, 0)
    await React.act(async () => { await current().refresh(undefined, ['keys', 'settings']) })
    assert.deepEqual(gateway.calls, ['/api/v1/settings'])
  })
}

test('same-name demotion clears previous reads before late responses can commit', async t => {
  const { current, gateway, reads } = await mount(t)
  const previous = current()
  assert.equal(previous.clientKeys.length, 1)
  assert.equal(previous.settings.retries, '9')
  const entered = Promise.withResolvers()
  const delayed = Promise.withResolvers()
  gateway.respond = url => {
    if (url.endsWith('/keys')) {
      entered.resolve()
      return delayed.promise
    }
  }
  const before = gateway.clears
  let oldRead, checking
  await React.act(async () => {
    oldRead = previous.refresh()
    await entered.promise
    gateway.role = 'editor'
    checking = previous.checkGateway()
    await new Promise(resolve => setImmediate(resolve))
  })
  assert.equal(current().clientKeys.length, 0)
  assert.equal(current().settings.retries, settings.defaultSettings.retries)
  assert.ok(gateway.clears > before)
  const count = reads()
  await React.act(async () => {
    await previous.recheckSession()
    delayed.resolve(Response.json([{ id: 8 }]))
    await Promise.all([checking, oldRead])
  })
  assert.equal(reads(), count)
  assert.equal(current().clientKeys.length, 0)
  assert.equal(current().settings.retries, settings.defaultSettings.retries)
  assert.equal(current().status, 'ready')
})

test('keys refusal rechecks once, unrelated refusals still reject', async t => {
  const { current, gateway, reads } = await mount(t)
  const count = reads()
  gateway.role = 'viewer'
  gateway.calls.length = 0
  gateway.respond = url => url.endsWith('/keys') && new Response(null, { status: 403 })
  await React.act(async () => { await current().refresh() })
  assert.equal(reads(), count + 1)
  assert.equal(gateway.calls.filter(url => url.endsWith('/keys')).length, 1)
  assert.equal(current().session.role, 'viewer')
  assert.equal(current().clientKeys.length, 0)
  assert.equal(current().settings.retries, settings.defaultSettings.retries)
  assert.equal(current().settings.themeMode, 'light')
  gateway.respond = () => new Response(null, { status: 403 })
  await React.act(async () => { await assert.rejects(current().refresh(undefined, ['providers']), { status: 403 }) })
  assert.equal(reads(), count + 1)
})

test('a late keys refusal rechecks demotion without hiding an earlier background failure', async t => {
  const { current, gateway, reads } = await mount(t)
  assert.equal(current().clientKeys.length, 1)
  assert.equal(current().settings.retries, '9')
  const count = reads()
  const keys = Promise.withResolvers()
  gateway.role = 'viewer'
  gateway.calls.length = 0
  gateway.respond = url => {
    if (url.endsWith('/providers')) return new Response(null, { status: 500 })
    if (url.endsWith('/keys')) return keys.promise
  }
  await React.act(async () => {
    const refresh = current().refresh(undefined, ['providers', 'keys'], { background: true })
    const failed = assert.rejects(refresh, { status: 500 })
    await new Promise(resolve => setImmediate(resolve))
    keys.resolve(new Response(null, { status: 403 }))
    await failed
  })
  assert.equal(reads(), count + 1)
  assert.equal(gateway.calls.filter(url => url.endsWith('/providers')).length, 1)
  assert.equal(gateway.calls.filter(url => url.endsWith('/keys')).length, 1)
  assert.equal(current().session.role, 'viewer')
  assert.equal(current().clientKeys.length, 0)
  assert.equal(current().settings.retries, settings.defaultSettings.retries)
  assert.equal(current().status, 'ready')
})

test('session expiry and logout discard administrative data', async t => {
  const { current, gateway } = await mount(t)
  const { username } = current().session
  await React.act(async () => { await current().logout() })
  assert.equal(current().clientKeys.length, 0)
  assert.equal(current().settings.retries, settings.defaultSettings.retries)
  await React.act(async () => { await current().login(username) })
  assert.equal(current().clientKeys.length, 1)
  gateway.respond = () => new Response(null, { status: 401 })
  await React.act(async () => { await assert.rejects(current().refresh(), { status: 401 }) })
  assert.equal(current().status, 'login')
  assert.equal(current().clientKeys.length, 0)
  assert.equal(current().settings.retries, settings.defaultSettings.retries)
})

test('focus discovers a role change even without workspace events', async t => {
  const { current, gateway } = await mount(t, 'admin', true)
  assert.equal(current().clientKeys.length, 1)
  gateway.role = 'editor'
  gateway.calls.length = 0
  await React.act(async () => { await gateway.focus() })
  assert.equal(current().session.role, 'editor')
  assert.equal(current().clientKeys.length, 0)
  assert.ok(!gateway.calls.includes('/api/v1/keys'))
  assert.equal(current().settings.retries, settings.defaultSettings.retries)
  gateway.expired = true
  await React.act(async () => { await gateway.focus() })
  assert.equal(current().status, 'login')
})

test('a persistent keys refusal stops after one session check', async t => {
  const { current, gateway, reads } = await mount(t)
  const count = reads()
  gateway.respond = () => new Response(null, { status: 403 })
  await React.act(async () => {
    await assert.rejects(current().refresh(undefined, ['keys'], { background: true }), { status: 403 })
  })
  assert.equal(reads(), count + 1)
  assert.equal(current().clientKeys.length, 0)
  assert.equal(current().status, 'error')
})
