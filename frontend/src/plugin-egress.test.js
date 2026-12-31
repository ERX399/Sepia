import assert from 'node:assert/strict'
import test from 'node:test'
import { act } from 'react'
import { ApiError, mapPlugin } from './api.ts'
import { translations } from './i18n.ts'
import { mountView, submit } from './test-view.js'

const file = new File([], 'plugin.zip')
const digest = async bytes => Buffer.from(await crypto.subtle.digest('SHA-256', bytes)).toString('hex')
const installed = {
  name: 'Reader', id: 'reader', version: '1.0.0', enabled: false, permissions: ['http'],
  http_origins: ['https://one.example/', 'http://two.example:8080'], sha256: await digest(new Uint8Array([1])),
}
const candidate = {
  ...installed, version: '2.0.0', http_origins: ['https://new.example'], sha256: await digest(await file.arrayBuffer()),
}

function text(node) {
  if (Array.isArray(node)) return node.map(text).join(' ')
  if (node?.props) return text(node.props.children)
  return typeof node === 'string' ? node : ''
}

async function setup(t, row = installed, role = 'admin') {
  const calls = []
  const notices = []
  const workspace = {
    plugins: [mapPlugin(row)], session: { role, can_edit: true },
    notify: value => notices.push(value), run: operation => operation(), refresh: async () => {},
  }
  const { all, render } = await mountView(t, './views/PluginsView.tsx', 'PluginsView', workspace, (path, options) => {
    const pending = Promise.withResolvers()
    calls.push({ url: new URL(path, 'https://console.example'), options, ...pending })
    return pending.promise
  })
  const modal = () => all('Modal').find(m => m.open)
  const confirm = () => submit(all('form', modal().children)[0])
  const open = () => act(() => all('SectionHeading')[0].action.props.onClick())
  const select = value => act(() => all('input').find(input => input.type === 'file').onChange({ target: { files: [value] } }))
  const toggle = () => act(() => { all('Toggle')[0].onChange() })
  const card = () => text(all('article')[0].children)
  return { calls, notices, workspace, render, all, card, toggle, modal, confirm, open, select }
}

test('admin sees only canonical HTTP origins, including ports, with warnings for invalid declarations', async t => {
  const { workspace, card, render } = await setup(t, {
    ...installed, http_origins: [...installed.http_origins, 'https://other.example/path', 'https://other.example?x', 'https://other.example:443'],
  })
  assert.ok(card().includes('https://one.example'))
  assert.ok(card().includes('http://two.example:8080'))
  assert.ok(!card().includes('other.example'))
  assert.ok(card().includes(translations.pluginOriginsInvalid[0]))
  for (const [fields, key] of [
    [{ http_origins: [] }, 'pluginOriginsEmpty'],
    [{ http_origins: undefined }, 'pluginOriginsUnknown'],
    [{ permissions: [] }, 'pluginOriginsInactive'],
    [{ http_origins: [], http_origins_invalid: true }, 'pluginOriginsInvalid'],
  ]) {
    workspace.plugins = [mapPlugin({ ...installed, ...fields })]
    await render()
    assert.ok(card().includes(translations[key][0]))
  }
  workspace.session.role = 'viewer'
  await render()
  assert.ok(!card().includes('one.example'))
})

test('enabling requires review of the exact package, cancellation and stale forms cannot enable it', async t => {
  const { toggle, calls, modal, confirm, all, render, workspace } = await setup(t)
  await toggle()
  assert.equal(calls.length, 0)
  assert.ok(text(modal().children).includes('http://two.example:8080'))
  const old = all('form', modal().children)[0]
  await act(() => modal().onClose())
  await act(() => { submit(old) })
  assert.equal(calls.length, 0)
  await toggle()
  workspace.plugins = [mapPlugin(candidate)]
  await render()
  await act(() => { confirm() })
  assert.equal(calls.length, 0)
  await act(() => modal().onClose())
  await toggle()
  await act(() => { confirm(); confirm() })
  assert.equal(calls.length, 1)
  assert.equal(calls[0].url.pathname, '/api/v1/plugins/reader/enabled')
  assert.equal(calls[0].url.searchParams.get('reviewed_version'), candidate.version)
  assert.ok(calls[0].url.searchParams.get('reviewed_sha256') === candidate.sha256)
  assert.deepEqual(JSON.parse(calls[0].options.body), { enabled: true })
  await act(async () => calls[0].resolve())
  assert.equal(modal(), undefined)
})

test('disabling is immediate, but missing declarations cannot silently enable HTTP', async t => {
  const { toggle, calls, workspace, render, modal, confirm } = await setup(t, { ...installed, enabled: true })
  await toggle()
  assert.equal(modal(), undefined)
  assert.deepEqual(JSON.parse(calls[0].options.body), { enabled: false })
  await act(async () => calls[0].resolve())
  workspace.plugins = [mapPlugin({ ...installed, http_origins: undefined })]
  await render()
  await toggle()
  assert.ok(text(modal().children).includes(translations.pluginOriginsUnknown[0]))
  await act(() => { confirm() })
  assert.equal(calls.length, 1)
})

test('preview and cancel an enabled upgrade without installing, then confirm only the newly reviewed file', async t => {
  const { open, select, modal, calls, confirm, all, workspace } = await setup(t, { ...installed, enabled: true, config: { count: 3 } })
  await open()
  await select(file)
  await act(() => { confirm(); confirm() })
  assert.equal(calls.length, 1)
  assert.equal(calls[0].url.pathname, '/api/v1/plugins/install/preview')
  await act(async () => calls[0].resolve(candidate))
  for (const item of ['one.example', 'new.example', '1.0.0', '2.0.0', translations.pluginUpgradeEnabled[0]]) {
    assert.ok(text(modal().children).includes(item))
  }
  const stale = all('form', modal().children)[0]
  await act(() => all('DialogActions', modal().children)[0].onClose())
  await act(() => { submit(stale) })
  assert.equal(calls.length, 1)
  assert.deepEqual(workspace.plugins[0].config, { count: 3 })
  await open()
  await select(file)
  await act(() => { confirm() })
  await act(async () => calls[1].resolve(candidate))
  const other = new File(['v3'], file.name)
  await select(other)
  await act(() => { confirm() })
  assert.equal(calls[2].url.pathname, '/api/v1/plugins/install/preview')
  const next = { ...candidate, version: '3.0.0', sha256: await digest(await other.arrayBuffer()) }
  await act(async () => calls[2].resolve(next))
  await act(() => { confirm(); confirm() })
  assert.equal(calls.length, 4)
  assert.equal(calls[3].url.pathname, '/api/v1/plugins/install')
  assert.ok(calls[3].options.body.get('package') === other)
  assert.equal(calls[3].url.searchParams.get('reviewed_version'), next.version)
  assert.ok(calls[3].url.searchParams.get('reviewed_sha256') === next.sha256)
  assert.equal(calls[3].url.searchParams.get('reviewed_installed_sha256'), installed.sha256)
  assert.equal(calls[3].url.searchParams.get('reviewed_installed_enabled'), 'true')
  await act(async () => calls[3].resolve({ phase: 'done' }))
  assert.equal(modal(), undefined)
})

test('an enable in another console requires a new upgrade preview with the migration warning', async t => {
  const { workspace, open, select, confirm, calls, modal } = await setup(t)
  workspace.refresh = async (_, domains) => {
    assert.deepEqual(domains, ['plugins'])
    workspace.plugins = [mapPlugin({ ...installed, enabled: true })]
  }
  await open()
  await select(file)
  await act(() => { confirm() })
  await act(async () => calls[0].resolve(candidate))
  assert.match(text(modal().children), /stay disabled.*migration/i)
  assert.ok(!text(modal().children).includes(translations.pluginUpgradeEnabled[0]))
  await act(() => { confirm() })
  assert.equal(calls[1].url.searchParams.get('reviewed_installed_sha256'), installed.sha256)
  assert.equal(calls[1].url.searchParams.get('reviewed_installed_enabled'), 'false')
  await act(async () => calls[1].reject(new ApiError('', 409, 'plugin_review_changed')))
  assert.ok(text(modal().children).includes(translations.pluginReviewChanged[0]))
  await act(() => { confirm() })
  assert.equal(calls[2].url.pathname, '/api/v1/plugins/install/preview')
  await act(async () => calls[2].resolve(candidate))
  assert.ok(text(modal().children).includes(translations.pluginUpgradeEnabled[0]))
  await act(() => { confirm() })
  assert.equal(calls[3].url.searchParams.get('reviewed_installed_enabled'), 'true')
  await act(async () => calls[3].resolve({ phase: 'failed', error: 'plugin changed before migration' }))
  await act(() => { confirm() })
  assert.equal(calls[4].url.pathname, '/api/v1/plugins/install/preview')
})

test('a busy plugin reports a competing operation, not necessarily an install', async t => {
  const { open, select, confirm, calls, notices } = await setup(t)
  await open()
  await select(file)
  await act(() => { confirm() })
  await act(async () => calls[0].resolve(candidate))
  await act(() => { confirm() })
  await act(async () => calls[1].reject(new ApiError('', 409, 'plugin_install_busy')))
  assert.match(notices[0], /another operation/i)
})

test('a list refresh cannot retarget an open upgrade confirmation', async t => {
  const { workspace, open, select, confirm, calls, modal, render, all } = await setup(t)
  await open()
  await select(file)
  for (const next of [{ ...installed, enabled: true }, { ...candidate, enabled: true }, null, installed]) {
    await act(() => { confirm() })
    const preview = calls.at(-1)
    assert.equal(preview.url.pathname, '/api/v1/plugins/install/preview')
    await act(async () => preview.resolve(candidate))
    const stale = all('form', modal().children)[0]
    workspace.plugins = next ? [mapPlugin(next)] : []
    await render()
    assert.ok(text(modal().children).includes(translations.pluginReviewChanged[0]))
    await act(() => { submit(stale) })
    assert.equal(calls.at(-1), preview)
  }
})

test('preview failure or missing fields never falls back to direct installation', async t => {
  const { open, select, calls, confirm, modal, workspace } = await setup(t)
  workspace.plugins = []
  await open()
  await select(file)
  await act(() => { confirm() })
  await act(async () => calls[0].reject(new ApiError('', 404)))
  await act(() => { confirm() })
  await act(async () => calls[1].resolve({ ...candidate, http_origins: undefined }))
  assert.ok(text(modal().children).includes(translations.pluginPreviewFailed[0]))
  assert.ok(calls.every(call => call.url.pathname.endsWith('/preview')))
})

test('a late preview cannot reopen a closed review or authorize a new selection', async t => {
  const { open, select, calls, confirm, modal } = await setup(t)
  await open()
  await select(file)
  await act(() => { confirm() })
  await act(() => modal().onClose())
  await act(async () => calls[0].resolve(candidate))
  assert.equal(modal(), undefined)
  await open()
  assert.ok(!text(modal().children).includes('new.example'))
  await select(file)
  await act(() => { confirm() })
  assert.equal(calls[1].url.pathname, '/api/v1/plugins/install/preview')
})

test('losing management access discards a pending review, including when access returns', async t => {
  const { workspace, render, modal, calls, toggle, all } = await setup(t)
  await toggle()
  const form = all('form', modal().children)[0]
  workspace.session.role = 'viewer'
  await render()
  await act(() => { submit(form) })
  await toggle()
  workspace.session.role = 'admin'
  await render()
  assert.equal(modal(), undefined)
  assert.equal(calls.length, 0)
})

test('a package mismatch at install requires a new preview', async t => {
  const { open, select, calls, confirm, modal, workspace } = await setup(t)
  workspace.plugins = []
  await open()
  await select(file)
  await act(() => { confirm() })
  await act(async () => calls[0].resolve(candidate))
  assert.ok(text(modal().children).includes('new.example'))
  await act(() => { confirm() })
  assert.ok(!calls[1].url.searchParams.has('reviewed_installed_sha256'))
  assert.ok(!calls[1].url.searchParams.has('reviewed_installed_enabled'))
  await act(async () => calls[1].reject(new ApiError('', 409, 'plugin_review_changed')))
  assert.ok(text(modal().children).includes(translations.pluginReviewChanged[0]))
  await act(() => { confirm() })
  assert.equal(calls[2].url.pathname, '/api/v1/plugins/install/preview')
})
