import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import { act, component } from './component-test.js'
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

const dialogFields = new Set([
  'backupRemoteKind', 'backupRemoteName', 'backupRemoteHost', 'backupRemotePort',
  'backupRemotePath', 'backupRemoteDirectory', 'backupRemoteHostKey', 'enabled',
])
const dialogControls = new Set([...dialogFields, 'cancel', 'backupRemoteSave', 'backupRemoteReadHostKey'])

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
    } else if (props.label === 'backupVerifyPhrase') {
      item = { name: props.label, change: props.onChange }
    } else if (props.label === 'backupScheduleTime' || dialogFields.has(props.label)) {
      const value = props.label === 'backupRemoteHostKey' && typeof props.value !== 'symbol' ? null : props.value
      item = { name: props.label, value, checked: props.checked, change: props.onChange }
    } else if (props.role) {
      item = { name: props.role, text }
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
      useTranslation: () => (key, params) => key === 'editNamed' ? 'edit ' + params.name : key,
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
  const find = name => [...controls].findLast(control => control.name === name &&
    (!dialogControls.has(name) || control.dialog))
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
  const { reads, writes, click, notices, advance, get } = await mount(t)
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
  assert.equal(get('backupNow').disabled, false)
  assert.equal(get('backupNowWithoutBodies').disabled, false)
})

async function assertCreationHeld({ get, writes }) {
  const buttons = [get('backupNow'), get('backupNowWithoutBodies')]
  assert.deepEqual(buttons.map(button => button.disabled), [true, true])
  // Bypass the view's disabled check to exercise the handler guard as well.
  await React.act(async () => buttons[1].click())
  assert.equal(writes.filter(write => write.path === backup.backupPath() && write.method === 'POST').length, 1)
}

async function assertFailureThenNextCreation({ reads, writes, get, click, notices, find }) {
  const failed = { started_at: 'T', phase: 'failed' }
  assert.deepEqual(notices, [])
  await reads.at(-1).ok({ ...idle, creations: [failed] })
  assert.equal(find('alert'), undefined)
  assert.deepEqual(notices, ['backupCreateFailed'])
  assert.equal(get('backupNow').disabled, false)
  await click('backupNowWithoutBodies')
  assert.equal(writes.length, 2)
  await writes[1].ok({ create: { started_at: 'B' } })
  const both = { ...idle, creations: [failed, { started_at: 'B', phase: 'done', record_id: 'second' }] }
  await reads.at(-1).ok(both)
  await click('refresh')
  await reads.at(-1).ok(both)
  assert.deepEqual(notices, ['backupCreateFailed', 'backupCreated'])
}

test('B02 a check refresh replacing the creation GET preserves the upload handoff', async t => {
  const page = await mount(t)
  const { reads, writes, change, click, get, notices, advance } = page
  await reads[0].ok({ ...idle, backups: [{ id: 'existing' }] })
  await change('backupVerifyPhrase', { trim: () => true, toJSON: () => undefined })
  await click('backupVerify')
  await click('backupNow')
  await writes[1].ok(started)
  await writes[0].ok({ check: { started_at: 'C' } })
  assert.equal(reads[1].signal.aborted, true)
  assert.equal(get('refresh').disabled, false)
  await assertCreationHeld(page)
  await reads[1].ok(idle)
  assert.deepEqual(notices, [])

  const existing = { id: 'existing', check: { started_at: 'C', phase: 'done' } }
  const snapshot = remote => ({ ...done, backups: [existing, { id: 'archive', remote }] })
  await reads[2].ok(snapshot('pending'))
  assert.deepEqual(notices, ['backupCreatedRemotePending'])
  assert.equal(get('backupNowWithoutBodies').disabled, false)
  await click('backupNow')
  await writes[2].ok({ create: { started_at: 'B' } })
  const creations = [...done.creations, { started_at: 'B', phase: 'done', record_id: 'second' }]
  await reads[3].ok({ ...snapshot('pending'), creations })
  await advance(2000)
  await reads[4].ok({ ...snapshot('failed'), creations })
  await click('refresh')
  await reads[5].ok({ ...snapshot('failed'), creations })
  assert.deepEqual(notices, ['backupCreatedRemotePending', 'backupCreated', 'backupCreatedRemoteFailed'])
})

test('B02 Retry replacing the creation GET cannot free the buttons before settlement', async t => {
  const page = await mount(t)
  const { reads, writes, click } = page
  await reads[0].ok(idle)
  await click('refresh')
  await reads[1].fail(new ApiError('unavailable', 503))
  await click('backupNow')
  await writes[0].ok(started)
  await click('retry')
  assert.equal(reads[2].signal.aborted, true)
  await assertCreationHeld(page)
  await reads[2].ok(idle)
  await assertFailureThenNextCreation(page)
})

test('B07 a 15s deadline releases the write but protects the creation until retry settles it', async t => {
  const page = await mount(t)
  const { reads, writes, click, advance, get } = page
  await reads[0].ok(idle)
  await click('backupNow')
  await writes[0].ok(started)
  await advance(14999)
  assert.equal(reads[1].signal.aborted, false)
  await advance(1)
  assert.equal(reads[1].signal.aborted, true)
  assert.equal(get('refresh').disabled, false)
  assert.equal(get('retry').disabled, false)
  await assertCreationHeld(page)
  await reads[1].ok(idle)
  await advance(2000)
  assert.equal(reads.length, 3)
  await reads[2].ok(running)
  await assertCreationHeld(page)
  await advance(2000)
  await assertFailureThenNextCreation(page)
})

test('B06 a first 503 and exhausted retries keep creation protected until manual recovery', async t => {
  const page = await mount(t)
  const { reads, writes, click, advance, get } = page
  await reads[0].ok(idle)
  await click('backupNow')
  await writes[0].ok(started)
  await reads[1].fail(new ApiError('unavailable', 503))
  await assertCreationHeld(page)
  for (const delay of [2000, 4000, 8000]) {
    await advance(delay)
    await reads.at(-1).fail(new ApiError('unavailable', 503))
    await assertCreationHeld(page)
  }
  await advance(60000)
  assert.equal(reads.length, 5)
  assert.equal(get('retry').disabled, false)
  await assertCreationHeld(page)
  await click('refresh')
  await assertFailureThenNextCreation(page)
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

const destinations = {
  ...idle,
  remotes: ['A', 'B'].map(name => ({
    id: name, name, enabled: true, target: { kind: 'sftp', host: name + '.invalid', path: '/original' },
  })),
}
const readButton = 'backupRemoteReadHostKey'
const saveButton = 'backupRemoteSave'
const hostField = 'backupRemoteHostKey'

async function editDestination(t, snapshot = destinations) {
  const page = await mount(t)
  await page.reads[0].ok(snapshot)
  await page.click('edit A')
  return page
}

// Use identity only. No actual fingerprint or credential is needed.
test('B09 a valid probe patches only the fingerprint, preserving batched edits without saving', async t => {
  const { click, get, writes, notices } = await editDestination(t)
  await click(readButton)
  await React.act(async () => {
    get('backupRemoteName').change('updated')
    get('backupRemotePath').change('/changed')
    get('enabled').change()
  })
  const marker = Symbol()
  await writes[0].ok({ fingerprint: marker })
  assert.equal(get('backupRemoteName').value, 'updated')
  assert.equal(get('backupRemotePath').value, '/changed')
  assert.equal(get('enabled').checked, false)
  assert.equal(get(hostField).value, marker)
  assert.equal(get(saveButton).disabled, false)
  assert.deepEqual(notices, ['backupRemoteHostKeyRead'])
  assert.equal(writes.length, 1)
  assert.equal(writes[0].method, 'POST')
  assert.equal(writes[0].path, backup.backupRemotePath() + '/sftp-host-key')
})

for (const edit of ['host', 'port', 'host round trip', 'manual', 'kind']) {
  for (const late of ['success', 'failure']) {
    test('B10 changing ' + edit + ' invalidates late ' + late + ' and preserves new validation', async t => {
      const { get, find, change, click, writes, notices } = await editDestination(t)
      if (edit === 'kind') {
        await click('cancel')
        await click('backupRemoteAdd')
        await change('backupRemoteKind', 'sftp')
        await change('backupRemoteHost', 'A.invalid')
      }
      await click(readButton)
      const manual = Symbol()
      if (edit === 'host') await change('backupRemoteHost', 'other.invalid')
      if (edit === 'port') await change('backupRemotePort', '')
      if (edit === 'host round trip') {
        await React.act(async () => {
          get('backupRemoteHost').change('other.invalid')
          get('backupRemoteHost').change('A.invalid')
        })
      }
      if (edit === 'manual') await change(hostField, manual)
      if (edit === 'kind') await change('backupRemoteKind', 'local')
      await change('backupRemoteName', '')
      await click(saveButton)
      assert.equal(get('alert').text, 'backupRemoteNameInvalid')
      if (late === 'success') await writes[0].ok({ fingerprint: Symbol() })
      else await writes[0].fail(new Error('obsolete'))
      assert.deepEqual(notices, [])
      assert.equal(writes[0].signal.aborted, true)
      assert.equal(get('alert').text, 'backupRemoteNameInvalid')
      if (edit === 'kind') {
        assert.equal(get('backupRemoteKind').value, 'local')
        assert.equal(find(hostField), undefined)
      } else {
        assert.equal(get(hostField).value, edit === 'manual' ? manual : null)
        assert.equal(get('backupRemoteHost').value, edit === 'host' ? 'other.invalid' : 'A.invalid')
        assert.equal(get('backupRemotePort').value, edit === 'port' ? '' : '22')
      }
      assert.equal(writes.length, 1)
    })
  }
}

// The top button and outside dismissal both dispatch the shared Modal onClose.
for (const [exit, target] of [['onClose', 'A'], ['cancel', 'B']]) {
  for (const order of ['old first', 'old last']) {
    test('B11 ' + exit + ' then edit ' + target + ' isolates probes with ' + order, async t => {
      const { click, get, writes, notices } = await editDestination(t)
      await click(readButton)
      if (exit === 'cancel') await click('cancel')
      else await React.act(async () => { get('dialog').onClose() })
      await click('edit ' + target)
      await click(readButton)
      assert.equal(writes.length, 2)
      assert.equal(writes[0].signal.aborted, true)
      if (order === 'old first') await writes[0].fail(new Error('obsolete'))
      assert.equal(get(saveButton).disabled, true)
      assert.equal(get(readButton).disabled, true)
      assert.deepEqual(notices, [])
      const marker = Symbol()
      await writes[1].ok({ fingerprint: marker })
      if (order === 'old last') await writes[0].ok({ fingerprint: Symbol() })
      assert.equal(get(hostField).value, marker)
      assert.equal(get('backupRemoteName').value, target)
      assert.equal(get(saveButton).disabled, false)
      assert.deepEqual(notices, ['backupRemoteHostKeyRead'])
    })
  }
}

test('B11 closing then receiving a late success cannot reopen a new destination', async t => {
  const { reads, click, get, find, change, writes, notices } = await mount(t)
  await reads[0].ok(idle)
  await click('backupRemoteAdd')
  await change('backupRemoteKind', 'sftp')
  await change('backupRemoteHost', 'destination.invalid')
  await click(readButton)
  await React.act(async () => { get('dialog').onClose() })
  await writes[0].ok({ fingerprint: Symbol() })
  assert.equal(find('dialog'), undefined)
  assert.deepEqual(notices, [])
})

test('B11 unmount cancels a probe and ignores its late failure', async t => {
  const { click, notices, writes, unmount } = await editDestination(t)
  await click(readButton)
  await unmount()
  await writes[0].fail(new Error('late failure'))
  assert.equal(writes[0].signal.aborted, true)
  assert.deepEqual(notices, [])
})

test('B11 a retired probe cannot unlock or dismiss a pending save after switching kind', async t => {
  const { reads, writes, click, change, get, find, notices } = await mount(t)
  await reads[0].ok(idle)
  await click('backupRemoteAdd')
  await change('backupRemoteKind', 'sftp')
  await change('backupRemoteHost', 'destination.invalid')
  await click(readButton)
  await change('backupRemoteKind', 'local')
  await change('backupRemoteName', 'local')
  await change('backupRemoteDirectory', '/archive')
  await click(saveButton)
  assert.equal(writes.length, 2)
  await writes[0].fail(new Error('obsolete'))
  assert.equal(get('cancel').disabled, true)
  assert.equal(get(saveButton).disabled, true)
  await React.act(async () => { get('dialog').onClose() })
  assert.equal(get('backupRemoteKind').value, 'local')
  assert.deepEqual(notices, [])
  await writes[1].ok({})
  assert.equal(find('dialog'), undefined)
  assert.deepEqual(notices, ['backupRemoteSaved'])
  await reads[1].ok(idle)
  assert.equal(get('refresh').disabled, false)
})

test('B12 double click starts one probe, current failure releases it and polling stays independent', async t => {
  const { click, change, get, writes, notices, advance, reads } = await editDestination(t, { ...destinations, ...running })
  await React.act(async () => {
    get(readButton).click()
    get(readButton).click()
  })
  assert.equal(writes.length, 1)
  await writes[0].fail(new Error('probe failed'))
  assert.deepEqual(notices, ['probe failed'])
  assert.equal(get(saveButton).disabled, false)
  await click(readButton)
  await change('backupRemotePath', '/new')
  await advance(2000)
  await reads[1].ok(running)
  assert.equal(get(saveButton).disabled, true)
  assert.equal(writes[1].signal.aborted, false)
  const marker = Symbol()
  await writes[1].ok({ fingerprint: marker })
  assert.equal(get(hostField).value, marker)
  assert.equal(get('backupRemotePath').value, '/new')
  assert.deepEqual(notices, ['probe failed', 'backupRemoteHostKeyRead'])
  await advance(2000)
  assert.equal(reads.length, 3)
  assert.equal(writes.length, 2)
})

// The same section through the element-tree harness: a newer list read wins
// over an older one without hiding a record the dialog just imported.

const mountTree = component('./components/BackupSection.tsx', 'BackupSection')
// The reader schedules through `window`, which the element-tree harness leaves bare.
const readerClock = { setTimeout, clearTimeout }
const listing = (...backups) => ({ configured: true, backups })

async function pauseAndClose(t) {
  const reads = []
  let initial = true
  const view = await mountTree(t, {
    modules: {
      '../workspace': { useWorkspace: () => ({ notify: assert.fail }), useLocale: () => 'en', useTranslation: () => key => key },
      './BackupRestoreDialog': { BackupRestoreDialog: 'BackupRestoreDialog' },
      '../backup-status': { ...status, createBackupStatusReader: ports => status.createBackupStatusReader(ports, readerClock) },
    },
    api: (path, options) => {
      assert.equal(path, '/api/v1/backups')
      assert.equal(options.method ?? 'GET', 'GET')
      assert.equal(options.cache, 'no-store')
      if (initial) return Promise.resolve(listing())
      const read = Promise.withResolvers()
      reads.push(read)
      return read.promise
    },
  })
  initial = false
  const button = label => view.all('button').find(b => [b.children].flat().includes(label))
  await act(button('backupImportButton').onClick)
  const dialog = view.first('BackupRestoreDialog')
  await act(dialog.onImportUnknown)
  await act(dialog.onClose)
  assert.equal(reads.length, 2)
  const records = () => view.all('span').filter(s => s.className === 'backup-id').map(s => s.children)
  const hasError = () => view.all('div').some(d => d.role === 'alert')
  return { reads, records, hasError, button }
}

for (const outcome of ['resolves', 'rejects']) {
  test(`the imported backup stays visible when the earlier list ${outcome} after close`, async t => {
    const { reads: [paused, closed], records, hasError } = await pauseAndClose(t)
    await act(() => closed.resolve(listing({ id: 'imported' })))
    assert.deepEqual(records(), ['imported'])
    await act(() => outcome === 'resolves' ? paused.resolve(listing()) : paused.reject(new Error('offline')))
    assert.deepEqual(records(), ['imported'])
    assert.equal(hasError(), false)
  })
}

test('older lists cannot end a manual refresh or clear its error', async t => {
  const { reads, button, hasError } = await pauseAndClose(t)
  await act(button('refresh').onClick)
  await act(() => reads[0].resolve(listing()))
  assert.ok(button('refresh').disabled)
  await act(() => reads[2].reject(new Error('offline')))
  assert.equal(button('refresh').disabled, false)
  await act(() => reads[1].resolve(listing()))
  assert.ok(hasError())
})
