import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import { runInNewContext } from 'node:vm'
import * as React from 'react'
import { jsx } from 'react/jsx-runtime'
import { createRoot } from 'react-dom/client'
import ts from 'typescript'
import { ApiError } from './api.ts'
import * as backup from './backup.ts'
import * as status from './backup-status.ts'

const { outputText } = ts.transpileModule(readFileSync(new URL('./components/BackupSection.tsx', import.meta.url), 'utf8'), {
  compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX },
})

const idle = { configured: true }
const started = { create: { started_at: 'T' } }
const running = { ...idle, creations: [{ started_at: 'T', phase: 'archiving' }] }
const done = { ...idle, creations: [{ started_at: 'T', phase: 'done', record_id: 'archive' }] }
const upload = remote => ({ ...done, backups: [{ id: 'archive', remote }] })
const check = (phase, started_at = 'C') => ({ ...idle, backups: [{ id: 'archive', check: { started_at, phase } }] })

// Keep the real component, React commit/cleanup and parser. Only the view leaves
// are replaced. Register controls after commit, never retain arbitrary props.
function views(controls) {
  const Dialog = React.createContext(false)
  function View({ item, children }) {
    const dialog = React.useContext(Dialog)
    React.useLayoutEffect(() => {
      if (!item) return
      const control = { ...item, dialog }
      controls.add(control)
      return () => controls.delete(control)
    }, [item, dialog])
    return item?.onClose ? jsx(Dialog.Provider, { value: true, children }) : children
  }
  const render = (type, props, key) => {
    if (!type) return null // icons
    const parts = React.Children.toArray(props.children)
    const text = parts.filter(part => typeof part === 'string').join('').trim()
    let item
    if (type === 'button') {
      item = { name: props['aria-label'] ?? props.title ?? text, click: props.onClick, disabled: !!props.disabled }
    } else if (type === 'Modal' || type === 'BackupRestoreDialog') {
      item = { name: 'dialog', onClose: props.onClose }
    } else if (props.label === 'backupScheduleTime') {
      item = { name: props.label, value: props.value, change: props.onChange }
    } else if (props.role || type === 'span' && text) {
      item = { name: props.role ?? text, text }
    }
    return jsx(View, { item, children: parts.filter(React.isValidElement) }, key)
  }
  return { Fragment: React.Fragment, jsx: render, jsxs: render }
}

async function mount(t, { strict = false } = {}) {
  const controls = new Set()
  const notices = []
  const reads = []
  const writes = []
  const api = (path, { method = 'GET', cache, signal }) => new Promise((resolve, reject) => {
    // Deliberately ignore abort. No request bodies are captured.
    const request = {
      path, method, cache, signal,
      ok: value => React.act(async () => { resolve(value) }),
      fail: cause => React.act(async () => { reject(cause) }),
    }
    if (method === 'GET') reads.push(request)
    else writes.push(request)
  })
  const timers = new Map()
  let now = 0
  const window = {
    HTMLIFrameElement: class {},
    setTimeout(callback, delay) {
      timers.set(callback, now + delay)
      return callback
    },
    clearTimeout(callback) { timers.delete(callback) },
  }
  const advance = ms => React.act(async () => {
    now += ms
    for (const [callback, due] of timers) {
      if (due <= now && timers.delete(callback)) callback()
    }
  })
  const modules = {
    react: React,
    'react/jsx-runtime': views(controls),
    '../api': { api, ApiError },
    '../backup': backup,
    '../backup-status': status,
    '../workspace': {
      useTranslation: () => key => key,
      useLocale: () => 'en',
      useWorkspace: () => ({ notify: message => notices.push(message) }),
    },
    './UI': { Field: 'Field', Modal: 'Modal', Toggle: 'Toggle' },
    './Dropdown': { Dropdown: 'Dropdown' },
    './BackupRestoreDialog': { BackupRestoreDialog: 'BackupRestoreDialog' },
  }
  const exports = {}
  runInNewContext(outputText, { exports, require: id => modules[id] ?? {}, window, AbortController, Error })
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  globalThis.window = window
  const root = createRoot({ nodeType: 1, tagName: 'DIV', addEventListener() {}, ownerDocument: { addEventListener() {} } })
  let mounted = true
  async function unmount() {
    if (mounted) await React.act(async () => root.unmount())
    mounted = false
  }
  t.after(async () => {
    await unmount()
    delete globalThis.window
    delete globalThis.IS_REACT_ACT_ENVIRONMENT
    assert.equal(controls.size, 0)
    assert.equal(timers.size, 0)
  })
  const component = React.createElement(exports.BackupSection)
  await React.act(async () => root.render(strict ? React.createElement(React.StrictMode, null, component) : component))
  const find = name => [...controls].findLast(control => control.name === name)
  const get = name => {
    const item = find(name)
    assert.ok(item, 'Missing control ' + name)
    return item
  }
  const click = name => React.act(async () => {
    const item = get(name)
    assert.equal(item.disabled, false, name + ' disabled')
    item.click()
  })
  const change = (name, value) => React.act(async () => { get(name).change(value) })
  return { find, get, click, change, notices, reads, writes, advance, unmount }
}

async function startDuringRefresh(t) {
  const page = await mount(t)
  await page.reads[0].ok(idle)
  await page.change('backupScheduleTime', '09:45')
  await page.click('refresh')
  await page.click('backupNow')
  await page.writes[0].ok(started)
  assert.equal(page.reads.length, 3)
  return page
}

test('B01 stale empty list cannot interrupt a newly running creation or reset the schedule', async t => {
  const { reads, notices, get, advance, click } = await startDuringRefresh(t)
  await reads[2].ok(running)
  await reads[1].ok(idle)
  assert.deepEqual(notices, [])
  assert.equal(get('status').text, 'backupCreatingArchiving')
  assert.equal(get('backupScheduleTime').value, '09:45')
  await advance(2000)
  await reads[3].ok(done)
  await click('refresh')
  await reads[4].ok(done)
  assert.deepEqual(notices, ['backupCreated'])
})

for (const late of ['success', 'error']) {
  test('B02 registration immediately excludes an old ' + late + ' before the new GET settles', async t => {
    const { reads, notices, get, find } = await startDuringRefresh(t)
    if (late === 'success') await reads[1].ok(idle)
    else await reads[1].fail(new Error('old failure'))
    assert.deepEqual(notices, [])
    assert.equal(find('alert'), undefined)
    assert.equal(reads[1].signal.aborted, true)
    assert.equal(get('refresh').disabled, true)
    await reads[2].ok(done)
    assert.equal(get('refresh').disabled, false)
    assert.deepEqual(notices, ['backupCreated'])
    for (const read of reads) {
      assert.equal(read.path, backup.backupPath())
      assert.equal(read.cache, 'no-store')
    }
  })
}

test('B03 creation hands off to upload once, a fresh missing creation still interrupts', async t => {
  const { reads, writes, click, notices, advance } = await mount(t)
  await reads[0].ok(idle)
  await click('backupNow')
  await writes[0].ok(started)
  await reads[1].ok(upload('pending'))
  await advance(2000)
  await reads[2].ok(upload('failed'))
  await click('refresh')
  await reads[3].ok(upload('failed'))
  assert.deepEqual(notices, ['backupCreatedRemotePending', 'backupCreatedRemoteFailed'])
  await click('backupNow')
  await writes[1].ok(started)
  await reads[4].ok(idle)
  assert.equal(notices.at(-1), 'backupCreateInterrupted')
})

test('B03 check cancellation reconciles a 409 with the latest listing', async t => {
  const { reads, writes, click, find, notices, advance } = await mount(t)
  await reads[0].ok(check('checking'))
  await click('backupCheckCancel')
  await writes[0].fail(new ApiError('ended', 409))
  await reads[1].ok(check('done'))
  assert.equal(find('backupCheckCancel'), undefined)
  assert.deepEqual(notices, [])
  await advance(5000)
  assert.equal(reads.length, 2)
})

test('B08 StrictMode retires the first reader, unmount retires a poll and pending POST', async t => {
  const { reads, writes, unmount, click, notices, advance } = await mount(t, { strict: true })
  assert.equal(reads.length, 2)
  await reads[1].ok(check('checking'))
  await reads[0].fail(new Error('retired'))
  await advance(2000)
  assert.equal(reads.length, 3)
  await click('backupNow')
  await unmount()
  await writes[0].ok(started)
  await reads[2].ok(done)
  await advance(20000)
  assert.equal(reads.length, 3)
  assert.deepEqual(notices, [])
  assert.equal(reads[0].signal.aborted, true)
  assert.equal(reads[2].signal.aborted, true)
})

for (const [name, active] of Object.entries({ creation: running, upload: upload('pending'), check: check('checking') })) {
  test('B04 ' + name + ' keeps the list during a 502 and resumes until idle', async t => {
    const { reads, notices, advance, find } = await mount(t)
    await reads[0].ok(active)
    await advance(2000)
    await reads[1].fail(new ApiError('unavailable', 502))
    assert.ok(find('alert'))
    assert.ok(find('refresh'))
    await advance(2000)
    assert.equal(reads.length, 3)
    await reads[2].ok(active)
    assert.equal(find('alert'), undefined)
    await advance(2000)
    await reads[3].ok(idle)
    await advance(30000)
    assert.equal(reads.length, 4)
    assert.deepEqual(notices, [])
  })
}

test('B05 creation registered after idle survives a failed first GET without another POST', async t => {
  const { reads, writes, click, notices, advance, get } = await mount(t)
  await reads[0].ok(idle)
  await click('backupNow')
  await writes[0].ok(started)
  await reads[1].fail(new TypeError('offline'))
  assert.equal(get('retry').disabled, false)
  assert.equal(get('refresh').disabled, false)
  await advance(2000)
  assert.equal(reads.length, 3)
  await reads[2].ok(running)
  await advance(2000)
  await reads[3].ok(done)
  assert.equal(writes.length, 1)
  assert.deepEqual(notices, ['backupCreated'])
})

test('B06 initial failure stays idle and retry also preempts a later backoff', async t => {
  const { reads, click, advance, find } = await mount(t)
  await reads[0].fail(new TypeError('offline'))
  await advance(60000)
  assert.equal(reads.length, 1)
  await click('retry')
  await reads[1].ok(running)
  await advance(2000)
  await reads[2].fail(new ApiError('unavailable', 503))
  await advance(1999)
  await click('retry')
  await advance(3000)
  assert.equal(reads.length, 4)
  await reads[3].ok(done)
  assert.equal(find('alert'), undefined)
  await advance(30000)
  assert.equal(reads.length, 4)
})

test('B07 manual refresh before the tick times out at 15s, then recovers without stale commits', async t => {
  const { reads, get, click, advance, find } = await mount(t)
  await reads[0].ok(running)
  await advance(1999)
  await click('refresh')
  await advance(14999)
  assert.equal(reads.length, 2)
  assert.equal(get('refresh').disabled, true)
  await advance(1)
  assert.equal(reads[1].signal.aborted, true)
  assert.equal(get('refresh').disabled, false)
  await reads[1].ok(idle)
  assert.ok(find('alert'))
  assert.ok(find('status'))
  await advance(2000)
  await reads[2].ok(done)
  assert.equal(find('status'), undefined)
  assert.equal(find('alert'), undefined)
})
