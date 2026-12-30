import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import { runInNewContext } from 'node:vm'
import * as React from 'react'
import { createRoot } from 'react-dom/client'
import * as jsx from 'react/jsx-runtime'
import ts from 'typescript'
import { needsEndpointEdit, providerInput } from './api.ts'
import * as fetchModels from './fetch-models.ts'
import * as drafts from './key-drafts.ts'
import * as rewrite from './rewrite.ts'

function compile(name) {
  return ts.transpileModule(readFileSync(new URL('./components/' + name + '.tsx', import.meta.url), 'utf8'), {
    compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX },
  }).outputText
}
const dialogSource = compile('Provider')
const dropdownSource = compile('Dropdown')
const pool = (id) => ({ id, name: 'Pool ' + id, entry_count: 2 })
const existing = (id = 1, proxyPoolId = 7) => ({
  id, name: 'Channel ' + id, proxyPoolId, endpoint: 'https://example.org', endpoints: [], modelsList: ['demo'],
})

function* elements(tree) {
  for (const node of React.Children.toArray(tree)) {
    if (!React.isValidElement(node)) continue
    yield node
    yield* elements(node.props.children)
  }
}

function renderedText(children) {
  return React.Children.toArray(children).map((child) =>
    React.isValidElement(child) ? renderedText(child.props.children) : child,
  ).join('')
}

async function mount(t, provider = existing()) {
  const requests = [], writes = [], notices = []
  const timers = new Map()
  const setTimeout = (fn, delay) => { timers.set(fn, delay); return fn }
  const clearTimeout = (fn) => timers.delete(fn)
  const api = (path, options) => {
    assert.equal(path, '/api/v1/proxy-pools')
    const request = Promise.withResolvers()
    requests.push({ ...request, signal: options?.signal })
    return request.promise // Deliberately ignore abort to exercise stale completions.
  }
  const workspace = { channelGroups: [], plugins: [], notify: (message) => notices.push(message) }
  let setRuns
  const modules = {
    react: React, 'react/jsx-runtime': jsx, '../api': { api, needsEndpointEdit }, '../rewrite': rewrite,
    '../fetch-models': {
      ...fetchModels,
      createProbeSession(onChange, onError) {
        setRuns = onChange
        return fetchModels.createProbeSession(onChange, onError)
      },
    },
    '../workspace': {
      useWorkspace: () => workspace, useTranslation: () => (key) => key,
      protocolOf: () => 'openai', openAIEndpointPolicies: {},
    },
    '../key-drafts': drafts,
  }
  const unused = new Proxy({}, { get: () => () => null })
  globalThis.window = { HTMLIFrameElement: class {}, setTimeout, clearTimeout }
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  const load = (source) => {
    const exports = {}
    runInNewContext(source, {
      exports, require: (name) => modules[name] ?? unused, window, document: new EventTarget(),
      AbortController, setTimeout, clearTimeout,
    })
    return exports
  }
  modules['./Dropdown'] = load(dropdownSource)
  const { ProviderDialog } = load(dialogSource)
  const root = createRoot({ nodeType: 1, tagName: 'DIV', addEventListener() {}, ownerDocument: { addEventListener() {} } })
  let tree, dropdown, closed = false
  const find = (predicate) => [...elements(tree)].find((node) => predicate(node.props))?.props
  const field = (label) => find((p) => p.label === label)
  const binding = () => field('proxyPoolBinding')
  const actions = () => field('saveProvider') ?? field('connectProvider')
  const form = () => find((p) => p.className === 'channel-form')
  const retry = () => find((p) => p.onClick && React.Children.toArray(p.children).includes('retry'))
  function PoolControl(props) {
    dropdown = modules['./Dropdown'].Dropdown(props)
    return null
  }
  function Probe(props) {
    tree = ProviderDialog({
      ...props, onClose: () => { closed = true },
      async onSave(saved, fields, removed) {
        const input = providerInput(saved, fields, props.provider ? removed : undefined)
        writes.push({ method: props.provider ? 'PUT' : 'POST', name: input.name, binding: input.proxy_pool_id })
      },
    })
    const control = [...elements(tree)].find((node) => node.props.label === 'proxyPoolBinding')
    return control && React.createElement(PoolControl, { ...control.props, key: control.key })
  }
  const render = (next, open = true) => React.act(async () => root.render(React.createElement(Probe, { provider: next, open })))
  const unmount = () => React.act(async () => root.unmount())
  t.after(async () => {
    await unmount()
    delete globalThis.window
    delete globalThis.IS_REACT_ACT_ENVIRONMENT
    assert.equal(timers.size, 0)
  })
  await render(provider)
  const submit = (entry = 'form') => React.act(async () => {
    if (entry === 'click' && actions().disabled) return
    let prevented = false
    await form().onSubmit({ preventDefault: () => { prevented = true }, nativeEvent: { key: entry } })
    assert.equal(prevented, true)
  })
  return {
    requests, writes, notices, timers, find, field, binding, actions, form, retry, submit, render, unmount,
    closed: () => closed,
    busy: (value) => React.act(async () => setRuns(value ? [{ kind: 'fetch' }] : [])),
    menu: () => [...elements(dropdown)].find((node) => node.props['aria-haspopup'] === 'listbox').props,
    change: (label, value) => React.act(async () => field(label).onChange(value)),
    select: (value) => React.act(async () => binding().onChange(value)),
    resolve: (value, index = requests.length - 1) => React.act(async () => requests[index].resolve(value)),
    reject: (index = requests.length - 1) => React.act(async () => requests[index].reject(new Error('503 private diagnostic'))),
    retryRead: () => React.act(async () => { retry().onClick() }),
  }
}

test('F06 loading and 503 block click, Enter and form submission while retaining the binding', async (t) => {
  const s = await mount(t)
  for (const status of ['status', 'alert']) {
    if (status === 'alert') await s.reject()
    for (const entry of ['click', 'Enter', 'form']) await s.submit(entry)
    assert.deepEqual(s.writes, [])
    assert.equal(s.actions().disabled, true)
    assert.equal(s.binding().disabled, true)
    assert.equal(s.binding().value, '7')
    assert.equal(s.binding().options.length, 0)
    await s.select('direct')
    assert.equal(s.binding().value, '7')
    const message = s.find((p) => p.role === status)
    assert.ok(message)
    assert.doesNotMatch(renderedText(message.children), /private diagnostic/)
  }
  assert.equal(s.retry().type, 'button')
  await React.act(async () => s.actions().onClose())
  assert.equal(s.closed(), true)
  assert.deepEqual(s.notices, [])
})

test('F06 retry reads only pools and keeps edits, then saves the unchanged ID once', async (t) => {
  const s = await mount(t)
  await s.change('channelName', 'Edited')
  await s.reject()
  await s.retryRead()
  assert.equal(s.requests.length, 2)
  await s.submit()
  assert.equal(s.writes.length, 0)
  await s.resolve([pool(7)])
  await s.submit('click')
  assert.deepEqual(s.writes, [{ method: 'PUT', name: 'Edited', binding: 7 }])
})

test('F07 reopen, change target and unmount retire reads even when abort is ignored', async (t) => {
  const s = await mount(t)
  await s.render(existing(), false)
  assert.equal(s.requests[0].signal.aborted, true)
  assert.equal(s.timers.size, 0)
  await s.render(existing())
  await s.render(existing(2, 8))
  assert.equal(s.requests[1].signal.aborted, true)
  assert.equal(s.binding().value, '8')
  await s.resolve([pool(8)])
  await s.resolve([pool(7)], 0)
  await s.reject(1)
  assert.deepEqual(Array.from(s.binding().options, (p) => p.value), ['direct', '8'])
  assert.equal(s.actions().disabled, false)
  assert.equal(s.retry(), undefined)
  await s.render(existing(3))
  await s.unmount()
  assert.equal(s.requests[3].signal.aborted, true)
  await s.reject(3)
  assert.equal(s.timers.size, 0)
  assert.deepEqual(s.notices, [])
})

test('F07 timeout retires its read, late success cannot replace the retry result', async (t) => {
  const s = await mount(t)
  assert.deepEqual([...s.timers.values()], [15000])
  const timeout = [...s.timers.keys()][0]
  await React.act(async () => { s.timers.delete(timeout); timeout() })
  assert.equal(s.requests[0].signal.aborted, true)
  assert.ok(s.find((p) => p.role === 'alert'))
  await s.retryRead()
  await s.resolve([pool(7)])
  await s.resolve([], 0)
  assert.equal(s.actions().disabled, false)
  assert.equal(s.timers.size, 0)
  assert.equal(s.binding().options[1].label, 'Pool 7')
})

test('F07 switching with the menu open invalidates its options and old handlers', async (t) => {
  const s = await mount(t)
  await s.resolve([pool(7)])
  const previous = s.binding()
  const previousForm = s.form()
  await React.act(async () => s.menu().onClick())
  assert.equal(s.menu()['aria-expanded'], true)
  await s.render(existing(2, 8))
  assert.equal(s.binding().disabled, true)
  await React.act(async () => {
    previous.onChange('direct')
    await previousForm.onSubmit({ preventDefault() {} })
  })
  assert.equal(s.binding().value, '8')
  assert.deepEqual(s.writes, [])
  await s.resolve([pool(8)])
  assert.equal(s.menu()['aria-expanded'], false)
})

test('F08 empty is valid for direct, a missing binding requires retry or explicit choice', async (t) => {
  const s = await mount(t, existing(1, null))
  await s.resolve([])
  assert.ok(s.find((p) => p.children === 'proxyPoolEmpty'))
  assert.equal(s.actions().disabled, false)
  await s.render(existing(2, 7))
  await s.resolve([])
  assert.equal(s.binding().value, '7')
  assert.equal(s.actions().disabled, true)
  assert.ok(s.find((p) => p.role === 'alert'))
  await s.submit()
  await s.retryRead()
  await s.resolve([pool(8)])
  for (const value of ['', ' ', '0', '08', '8.0', '9']) await s.select(value)
  assert.equal(s.binding().value, '7')
  await s.submit()
  assert.deepEqual(s.writes, [])
  await s.select('8')
  await s.submit()
  await s.select('direct')
  await s.submit()
  assert.deepEqual(s.writes.map((write) => write.binding), [8, null])
})

test('F08 malformed pool responses fail closed', async (t) => {
  const s = await mount(t)
  for (const invalid of [
    {}, null, [null], [pool(0)], [pool(-1)], [pool(1.5)], [pool(Number.MAX_SAFE_INTEGER + 1)],
    [pool(7), pool(7)], [{ ...pool(7), name: 1 }], [{ ...pool(7), name: ' ' }],
    [{ ...pool(7), entry_count: '1' }], [{ ...pool(7), entry_count: -1 }],
  ]) {
    await s.resolve(invalid)
    assert.equal(s.actions().disabled, true)
    assert.ok(s.find((p) => p.role === 'alert'))
    await s.retryRead()
  }
  assert.deepEqual(s.writes, [])
})

test('F09 creation reaches the existing required-field checks only after a successful read', async (t) => {
  const s = await mount(t, null)
  await s.change('channelName', 'New')
  await s.change('baseUrl', 'https://example.org')
  await React.act(async () => s.find((p) => p['aria-label'] === 'modelIdPlaceholder').onChange({ target: { value: 'demo' } }))
  await React.act(async () => s.find((p) => p.onClick && React.Children.toArray(p.children).includes('addModel')).onClick())
  await s.submit()
  assert.equal(s.actions().disabled, true)
  await s.reject()
  await s.submit()
  assert.deepEqual(s.writes, [])
  assert.deepEqual(s.notices, ['modelAdded'])
  await s.retryRead()
  await s.resolve([pool(7)])
  assert.equal(s.actions().disabled, false)
  assert.equal(s.binding().value, 'direct')
  await s.select('7')
  assert.equal(s.binding().value, '7')
  // Stop at the real creation validation boundary without entering credentials.
  await s.submit('Enter')
  assert.deepEqual(s.notices, ['modelAdded', 'apiKeyRequired'])
  assert.deepEqual(s.writes, [])
})

test('F09 ready edits keep the original busy guard and serialize explicit changes', async (t) => {
  const s = await mount(t)
  await s.resolve([pool(7), pool(8)])
  await s.busy(true)
  assert.equal(s.actions().disabled, true)
  await s.select('direct')
  await s.submit()
  assert.equal(s.binding().value, '7')
  assert.deepEqual(s.writes, [])
  await s.busy(false)
  await s.select('8')
  await s.submit('Enter')
  await s.select('direct')
  await s.submit('click')
  assert.deepEqual(s.writes, [
    { method: 'PUT', name: 'Channel 1', binding: 8 },
    { method: 'PUT', name: 'Channel 1', binding: null },
  ])
})

test('F08 retry can restore a missing binding without changing the draft', async (t) => {
  const s = await mount(t)
  await s.resolve([pool(8)])
  await s.change('channelName', 'Still editing')
  await s.retryRead()
  assert.equal(s.binding().value, '7')
  await s.resolve([pool(7), pool(8)])
  assert.equal(s.retry(), undefined)
  await s.submit()
  assert.deepEqual(s.writes, [{ method: 'PUT', name: 'Still editing', binding: 7 }])
})
