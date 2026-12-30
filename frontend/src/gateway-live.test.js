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
  const dependencies = {
    react: React,
    './api': { ...api, api: async url => url.endsWith('/session') ? session : { initialized: true } },
    './key-login': { readStoredKey: () => null },
    './route-persist': routes,
    './settings': settings,
    './translation': { localeOf: () => 'en' },
    './theme': { applyTheme() {} },
    './display-format': { syncDisplayPrefs() {} },
    './read-cache': { readCache: { clear() { clears++ } } },
    './components/WorkspaceToast': { useWorkspaceToast: () => ({ notify: text => notifications.push(text) }) },
  }
  const window = { HTMLIFrameElement: class {}, matchMedia: () => ({ matches: false }) }
  for (const [name, code] of modules) {
    const exports = {}
    runInNewContext(code, {
      exports, require: id => dependencies[id.replace(/\.ts$/, '')],
      window, document, EventSource, fetch, AbortController, DOMException, TypeError,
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
    tick, unmount, source,
    hint: (...domains) => source().onmessage({ data: JSON.stringify({ domains }) }),
    hide(hidden) {
      document.hidden = hidden
      for (const listener of listeners) listener()
    },
  }
}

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
  const oldSource = g.source()
  const done = g.current().run(() => write.promise, ['settings'])
  g.hint('settings')
  await g.tick(400)
  await React.act(async () => g.current().logout())
  assert.equal(g.calls[0].signal?.aborted, true)
  g.replies.settings = { workspace_name: 'New session' }
  await React.act(async () => g.current().checkGateway())
  g.calls.length = 0
  oldSource.onopen()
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
