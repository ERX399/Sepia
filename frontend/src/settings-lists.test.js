import assert from 'node:assert/strict'
import test from 'node:test'
import { act } from 'react'
import { ApiError } from './api.ts'
import * as pool from './ai-pool.ts'
import { componentTest } from './component-test.js'

async function mount(t, section, strict = false) {
  const reads = [], writes = [], notices = []
  const api = (_path, options = {}) => {
    const pending = Promise.withResolvers()
    const requests = options.method ? writes : reads
    requests.push({ ...pending, signal: options.signal })
    return pending.promise // Deliberately ignore abort to exercise late results.
  }
  const ui = componentTest(t, { providers: [], notify: message => notices.push(message) }, {
    api: { api, ApiError }, passkey: { passkeySupported: () => false }, 'ai-pool': pool,
  })
  ui.imports['use-settings-list'] = ui.load('use-settings-list.ts')
  // Removals go through the shared confirmation dialog before they are sent.
  ui.imports.DeleteConfirmation = ui.load('components/DeleteConfirmation.tsx')
  const passkeys = section === 'passkeys'
  const Component = passkeys
    ? ui.load('components/UserSecurity.tsx').PasskeySection
    : ui.load('components/AiPoolSection.tsx').AiPoolSection
  const answer = (index, name) => act(async () => {
    const item = { id: 1, name, provider_id: 1, endpoint: '', enabled: true, model: 'm', models: ['m'], timeout_seconds: 10, concurrency: 1 }
    reads[index].resolve({ [section]: name ? [item] : [] })
  })
  const remove = async () => {
    await act(async () => ui.one('button', node => node.label === 'deleteNamed-first').onClick())
    await act(async () => { void ui.one('form', node => !node.className).onSubmit({ preventDefault() {} }) })
  }
  await ui.render(Component, {}, strict)
  return { ...ui, reads, writes, notices, remove, answer, unmount: () => ui.render(null) }
}

for (const section of ['passkeys', 'services']) {
  test(section + ' ignores an initial list error after leaving the tab', async t => {
    const ui = await mount(t, section)
    await ui.unmount()
    await act(async () => ui.reads[0].reject(new Error('late')))
    assert.deepEqual(ui.notices, [])
    assert.equal(ui.reads[0].signal.aborted, true)
  })

  test(section + ' only reports the current StrictMode error once', async t => {
    const ui = await mount(t, section, true)
    assert.equal(ui.reads.length, 2)
    await act(async () => ui.reads[1].reject(new Error('current')))
    await act(async () => ui.reads[0].reject(new Error('stale')))
    assert.deepEqual(ui.notices, ['current'])
  })

  test(section + ' ignores the old initial response after a successful readback', async t => {
    const ui = await mount(t, section, true)
    await ui.answer(1, 'first')
    await ui.remove()
    await act(async () => ui.writes[0].resolve())
    await ui.answer(2, 'latest')
    await ui.answer(0, 'stale')
    assert.deepEqual(ui.all('strong').map(node => node.text), ['latest'])
    assert.deepEqual(ui.notices, [section === 'passkeys' ? 'passkeyRemoved' : 'aiServiceRemoved'])
  })

  test(section + ' reports a current readback error once without a competing success notice', async t => {
    const ui = await mount(t, section)
    await ui.answer(0, 'first')
    await ui.remove()
    await act(async () => ui.writes[0].resolve())
    await act(async () => ui.reads[1].reject(new Error('readback failed')))
    assert.deepEqual(ui.notices, ['readback failed'])
  })

  test(section + ' skips readback if the tab closes during deletion', async t => {
    const ui = await mount(t, section)
    await ui.answer(0, 'first')
    await ui.remove()
    await ui.unmount()
    await act(async () => ui.writes[0].resolve())
    assert.equal(ui.reads.length, 1)
    assert.deepEqual(ui.notices, [])
  })

  for (const fails of [false, true]) {
    test(section + ' stays silent after unmount during readback ' + (fails ? 'failure' : 'success'), async t => {
      const ui = await mount(t, section)
      await ui.answer(0, 'first')
      await ui.remove()
      await act(async () => ui.writes[0].resolve())
      await ui.unmount()
      if (fails) await act(async () => ui.reads[1].reject(new Error('late')))
      else await ui.answer(1)
      assert.deepEqual(ui.notices, [])
    })
  }
}

// The confirmation dialog holds a deletion until its readback settles, so an
// overlapping readback in one mount comes from a toggle followed by a delete.
test('services retires overlapping readbacks in the same mount', async t => {
  const ui = await mount(t, 'services')
  const row = (id, name) => ({ id, name, provider_id: 1, endpoint: '', enabled: true, model: 'm', models: ['m'], timeout_seconds: 10, concurrency: 1 })
  await act(async () => ui.reads[0].resolve({ services: [row(1, 'first'), row(2, 'second')] }))
  const drop = () => act(async () => ui.one('button', node => node.label === 'deleteNamed-second').onClick())
  await act(async () => ui.all('Toggle')[0].onChange())
  await act(async () => ui.writes[0].resolve())
  await drop()
  await act(async () => { void ui.one('form', node => !node.className).onSubmit({ preventDefault() {} }) })
  await act(async () => ui.writes[1].resolve())
  await ui.answer(2, 'latest')
  await act(async () => ui.reads[1].reject(new Error('stale')))
  assert.deepEqual(ui.all('strong').map(node => node.text), ['latest'])
  assert.deepEqual(ui.notices, ['aiServiceRemoved'])
  assert.equal(ui.reads[1].signal.aborted, true)
})

test('passkeys holds a second deletion until the first readback settles', async t => {
  const ui = await mount(t, 'passkeys')
  await ui.answer(0, 'first')
  await ui.remove()
  await act(async () => ui.writes[0].resolve())
  await act(async () => ui.one('button', node => node.label === 'deleteNamed-first').onClick())
  assert.equal(ui.writes.length, 1)
  assert.equal(ui.one('DialogActions', node => node.disabled).label, 'loading')
  await ui.answer(1, 'latest')
  assert.deepEqual(ui.notices, ['passkeyRemoved'])
})

for (const leave of [false, true]) {
  test('AI editor readback ' + (leave ? 'stays silent after unmount' : 'closes the current form'), async t => {
    const ui = await mount(t, 'services')
    await ui.answer(0, 'first')
    await act(async () => ui.one('button', node => node.label === 'editNamed-first').onClick())
    await act(async () => { void ui.one('form').onSubmit({ preventDefault() {}, stopPropagation() {} }) })
    assert.equal(ui.writes.length, 1)
    await act(async () => ui.writes[0].resolve())
    if (leave) await ui.unmount()
    await ui.answer(1, 'latest')
    assert.deepEqual(ui.notices, leave ? [] : ['aiServiceUpdated'])
    assert.equal(ui.all('form').length, 0)
  })
}

test('AI toggle readback cannot notify after unmount', async t => {
  const ui = await mount(t, 'services')
  await ui.answer(0, 'first')
  await act(async () => ui.one('Toggle').onChange())
  await act(async () => ui.writes[0].resolve())
  await ui.unmount()
  await act(async () => ui.reads[1].reject(new Error('late')))
  assert.deepEqual(ui.notices, [])
})
