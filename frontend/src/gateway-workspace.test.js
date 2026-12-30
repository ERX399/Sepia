import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import { runInNewContext } from 'node:vm'
import * as React from 'react'
import { createRoot } from 'react-dom/client'
import ts from 'typescript'

const source = readFileSync(new URL('./gateway-workspace.ts', import.meta.url), 'utf8')
const { outputText } = ts.transpileModule(source, {
  compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.CommonJS },
})

async function mount(t) {
  const username = crypto.randomUUID()
  class ApiError extends Error {
    get status() {
      gateway.on401?.()
      return 401
    }
  }
  const gateway = { expired: false, status: { initialized: true } }
  let reads = 0
  const modules = {
    // Keep real state and layout commits. Drive gateway reads explicitly without SSE or theme effects.
    react: { ...React, useEffect() {} },
    './api': {
      ApiError,
      api: async url => {
        if (url.endsWith('/session')) {
          reads++
          if (gateway.expired) throw new ApiError()
          return { username }
        }
        return gateway.status
      },
    },
    './key-login': { readStoredKey: () => null },
    // The route overlay queue is created on mount; its saves are not exercised here.
    './route-persist': { RouteUpdateQueue: class {} },
    './settings': { defaultSettings: {}, readBrowserSettings: () => ({}), showingSharedTheme: settings => settings },
    './translation': { localeOf: () => 'en' },
    './display-format.ts': { syncDisplayPrefs() {} },
    './read-cache.ts': { readCache: { clear() {} } },
    './components/WorkspaceToast': { useWorkspaceToast: () => ({}) },
    './live-refresh': { LiveRefreshCoalescer: class { cancel() {} pauseForRecheck() {} finishRecheck() {} supersede() {} } },
    './workspace-data': {
      readGatewayResource: (_, url) => modules['./api'].api(url),
      WorkspaceRefreshQueue: class { run(task) { return task() } },
      workspaceDomains: [],
      readWorkspaceBatch: async (_, current) => ({ next: current(), applied: new Set(), failed: new Map(), retry: [] }),
      workspaceFailure: () => undefined,
    },
  }
  const exports = {}
  runInNewContext(outputText, { exports, AbortController, require: id => modules[id] ?? {}, fetch() {} })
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
  await React.act(async () => { await workspace.checkGateway() })
  return { current: () => workspace, reads: () => reads, gateway }
}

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
