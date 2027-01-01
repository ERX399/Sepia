import assert from 'node:assert/strict'
import test from 'node:test'
import { act } from 'react'
import { ApiError, mapProvider, needsEndpointEdit } from './api.ts'
import * as models from './fetch-models.ts'
import * as drafts from './key-drafts.ts'
import * as keyEvents from './key-events.ts'
import * as rewrite from './rewrite.ts'
import * as management from './management-list.ts'
import { completeWorkspaceMutation } from './workspace-data.ts'
import { componentTest } from './component-test.js'

async function mount(t, { overview = false, create = false } = {}) {
  const writes = [], reads = [], refreshes = [], notices = []
  const providers = ['A', 'B'].map((name, index) => mapProvider({
    id: index + 1, name, enabled: true, protocol: 'openai', models: ['m'], endpoint: 'https://example.invalid',
  }))
  const workspace = {
    providers, routes: [], plugins: [], channelGroups: [], requests: [], settings: {}, session: { can_edit: true },
    notify: message => notices.push(message),
    run: (operation, domains, current) => completeWorkspaceMutation(operation, () => {
      const refresh = Promise.withResolvers()
      refreshes.push(refresh)
      return refresh.promise
    }, () => notices.push('refresh error'), current),
  }
  const api = (path, options) => {
    if (path.endsWith('/proxy-pools')) return Promise.resolve([])
    const pending = Promise.withResolvers()
    if (options?.method) writes.push({ ...pending, method: options.method, path })
    else reads.push(pending)
    return pending.promise
  }
  const ui = componentTest(t, workspace, {
    api: { api, ApiError, needsEndpointEdit, providerInput: () => ({}) },
    'fetch-models': models, 'key-drafts': drafts, 'key-events': keyEvents, rewrite, 'management-list': management,
    'use-live-read': { useLiveRead: () => ({}) }, nav: { resolveHashPage: () => 'Overview' },
    'self-update': { formatVersion: () => '' },
  })
  ui.imports['use-provider-editor'] = ui.load('use-provider-editor.ts')
  if (!overview && !create) ui.imports.Provider = ui.load('components/Provider.tsx')
  const View = overview ? ui.load('App.tsx').default : ui.load('views/ProvidersView.tsx').ProvidersView
  const render = () => ui.render(View, {}, true)
  await render()
  const edit = name => act(async () => ui.one('button', node => node.label === 'editNamed-' + name).onClick())
  const name = () => ui.one('Field', node => node.label === 'channelName')
  const actions = () => ui.one('DialogActions', node => node.label === 'saveProvider')
  const submit = () => ui.one('form', node => node.className === 'channel-form').onSubmit({ preventDefault() {} })
  return { ...ui, unmount: () => ui.render(null), render, edit, name, actions, submit, workspace, notices, writes, reads, refreshes }
}

for (const outcome of ['write success', 'write error', 'refresh error']) {
  test('a late provider ' + outcome + ' cannot close or notify the next editor', async t => {
    const ui = await mount(t)
    await ui.edit('A')
    await act(async () => { void ui.submit() })
    assert.equal(ui.writes[0].method, 'PUT')
    if (outcome === 'refresh error') await act(async () => ui.writes[0].resolve())
    await act(async () => ui.actions().onClose())
    await ui.edit('B')
    await act(async () => ui.name().onChange('B draft'))
    await act(async () => {
      if (outcome === 'write error') ui.writes[0].reject(new Error('old error'))
      else if (outcome === 'refresh error') ui.refreshes[0].reject(new Error('read failed'))
      else ui.writes[0].resolve()
    })
    if (outcome === 'write success') await act(async () => ui.refreshes[0].resolve())
    assert.equal(ui.all('Field').find(node => node.label === 'channelName')?.value, 'B draft')
    assert.deepEqual(ui.notices, [])
    assert.equal(ui.actions().disabled, false)
  })
}

test('same provider reopened owns its busy state, retry and close', async t => {
  const ui = await mount(t)
  await ui.edit('A')
  await act(async () => { void ui.submit(); void ui.submit() })
  assert.equal(ui.writes.length, 1)
  assert.equal(ui.actions().disabled, true)
  await act(async () => ui.actions().onClose())
  await ui.edit('A')
  await act(async () => { void ui.submit() })
  await act(async () => ui.writes[0].reject(new Error('old error')))
  assert.equal(ui.actions().disabled, true)
  assert.deepEqual(ui.notices, [])
  await act(async () => ui.writes[1].reject(new Error('retry')))
  assert.equal(ui.actions().disabled, false)
  assert.deepEqual(ui.notices, ['retry'])
  await act(async () => { void ui.submit() })
  await act(async () => ui.writes[2].resolve())
  await act(async () => ui.refreshes[0].resolve())
  assert.deepEqual(ui.notices, ['retry', 'providerUpdated-A'])
  assert.equal(ui.all('form').length, 0)
})

for (const exit of ['delete', 'permission loss', 'unmount']) {
  test('provider save is retired on ' + exit, async t => {
    const ui = await mount(t)
    await ui.edit('A')
    await act(async () => { void ui.submit() })
    if (exit === 'unmount') await ui.unmount()
    if (exit === 'delete') await act(async () => ui.one('button', node => node.label === 'removeProvider').onClick())
    if (exit === 'permission loss') {
      ui.workspace.session.can_edit = false
      await ui.render()
      ui.workspace.session.can_edit = true
      await ui.render()
      assert.equal(ui.all('form').length, 0)
    }
    await act(async () => ui.writes[0].resolve())
    await act(async () => ui.refreshes[0].reject(new Error('read failed')))
    assert.deepEqual(ui.notices, [])
  })
}

for (const overview of [false, true]) {
  test('reopening create ignores the previous ' + (overview ? 'overview save' : '500 reconciliation'), async t => {
    const ui = await mount(t, { overview, create: true })
    const open = () => act(async () => overview
      ? ui.one('OverviewView').onAdd()
      : ui.one('button', node => node.className === 'button primary').onClick())
    const dialog = () => ui.one('ProviderDialog')
    await open()
    await act(async () => { void dialog().onSave({ name: 'C', id: 3 }, [], []) })
    assert.equal(ui.writes[0].method, 'POST')
    if (!overview) await act(async () => ui.writes[0].reject(new ApiError('partial', 500)))
    await act(async () => dialog().onClose())
    await open()
    await act(async () => {
      if (overview) ui.writes[0].resolve()
      else ui.reads[0].resolve([{ name: 'C' }])
    })
    await act(async () => ui.refreshes[0].resolve())
    assert.equal(dialog().open, true)
    assert.deepEqual(ui.notices, [])
  })
}

test('a confirmed create after a 500 refreshes once and closes the active editor', async t => {
  const ui = await mount(t, { create: true })
  await act(async () => ui.one('button', node => node.className === 'button primary').onClick())
  await act(async () => { void ui.one('ProviderDialog').onSave({ name: 'C', id: 3 }, [], []) })
  await act(async () => ui.writes[0].reject(new ApiError('partial', 500)))
  await act(async () => ui.reads[0].resolve([{ name: 'C' }]))
  await act(async () => ui.refreshes[0].resolve())
  assert.equal(ui.writes.length, 1)
  assert.equal(ui.refreshes.length, 1)
  assert.equal(ui.one('ProviderDialog').open, false)
  assert.deepEqual(ui.notices, ['partial'])
})

test('while a save is in flight, Enter, remove and clear cannot edit the model list', async t => {
  // Issue #594: the Add button honoured `busy` but Enter in the input (and the
  // chip remove / list clear buttons) did not, so edits made during the save
  // looked accepted, then vanished when the save closed the editor.
  const ui = await mount(t)
  await ui.edit('A')
  const input = () => ui.one('input', node => node.label === 'modelIdPlaceholder')
  // The Add button's children are an icon plus text, which the probe keeps
  // only as `text` when they are a bare string; identify it as the toolbar's
  // first secondary button (Fetch is the second, scope the third).
  const toolbar = () => ui.all('button').filter(node => node.className === 'button secondary')
  const addButton = () => toolbar()[0]
  const removeButtons = () => ui.all('button').filter(node => typeof node.label === 'string' && node.label.startsWith('removeModel'))
  const clearButton = () => ui.all('button').find(node => node.text === 'clear')
  assert.equal(input().disabled, false)
  await act(async () => input().onChange({ target: { value: 'demo-b' } }))
  await act(async () => { void ui.submit() })
  assert.equal(ui.writes.length, 1)
  // Saving: every model-list control is locked, Enter included.
  assert.equal(addButton().disabled, true)
  assert.equal(input().disabled, true)
  assert.equal(removeButtons()[0].disabled, true)
  assert.equal(clearButton().disabled, true)
  await act(async () => input().onKeyDown({ key: 'Enter', preventDefault() {} }))
  assert.deepEqual(ui.notices, [])
  await act(async () => removeButtons()[0].onClick())
  await act(async () => clearButton().onClick())
  assert.equal(removeButtons().length, 1)
  // Let the save finish: the list it submitted is the one it read.
  await act(async () => ui.writes[0].resolve())
  await act(async () => ui.refreshes[0].resolve())
  assert.equal(ui.all('form').length, 0)
})

test('an Enter that confirms an IME candidate does not add the unfinished text as a model', async t => {
  // Issue #599: typing `demo-moxing` under an IME, Enter picks the candidate;
  // the model list must not gain `demo-moxing`. A later plain Enter still adds.
  const ui = await mount(t)
  await ui.edit('A')
  const input = () => ui.one('input', node => node.label === 'modelIdPlaceholder')
  const models = () => ui.all('button').filter(node => typeof node.label === 'string' && node.label.startsWith('removeModel')).map(node => node.label.slice('removeModel-'.length))
  assert.deepEqual(models(), ['m'])
  await act(async () => input().onChange({ target: { value: 'demo-moxing' } }))
  await act(async () => input().onKeyDown({ key: 'Enter', keyCode: 229, nativeEvent: { isComposing: true }, preventDefault() {} }))
  assert.deepEqual(models(), ['m'], 'composing Enter must not add')
  assert.deepEqual(ui.notices, [])
  // The candidate is confirmed and the text settles; Enter now adds.
  await act(async () => input().onChange({ target: { value: 'demo-模型' } }))
  await act(async () => input().onKeyDown({ key: 'Enter', keyCode: 13, nativeEvent: { isComposing: false }, preventDefault() {} }))
  assert.deepEqual(models(), ['m', 'demo-模型'])
  assert.deepEqual(ui.notices, ['modelAdded-demo-模型'])
})
