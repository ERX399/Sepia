import assert from 'node:assert/strict'
import test from 'node:test'
import { serviceDraftFrom } from './ai-pool.ts'
import { ApiError } from './api.ts'
import { act, component } from './component-test.js'

const mount = component('./components/AiPoolSection.tsx', 'AiPoolSection')
const service = (id, enabled) => ({
  id, name: 'Service ' + id, enabled, provider_id: 1, endpoint: '', model: 'model',
  models: ['model'], timeout_seconds: 30, concurrency: 2,
})
const list = (a, b) => ({ services: [service(1, a), service(2, b)] })

async function setup(t) {
  const writes = []
  const reads = []
  const notices = []
  let initial = true
  const view = await mount(t, {
    workspace: { providers: [], notify: message => notices.push(message) },
    api: (path, options) => {
      if (initial) return Promise.resolve(list(false, true))
      const pending = Promise.withResolvers()
      if (options?.method === 'PUT') {
        const { enabled, concurrency } = JSON.parse(options.body)
        writes.push({ ...pending, path, enabled, concurrency })
      } else {
        reads.push(pending)
      }
      return pending.promise
    },
  })
  initial = false
  const toggle = id => view.all('Toggle').find(row => row.label === 'Service ' + id)
  const edit = id => view.all('button').find(button => button['aria-label'] === 'Service ' + id)
  const click = id => act(toggle(id).onChange)
  return { ...view, writes, reads, notices, toggle, edit, click }
}

test('same-turn clicks submit one PUT and stay disabled through the list read', async t => {
  const { toggle, writes, reads, click } = await setup(t)
  const change = toggle(1).onChange
  await act(() => { change(); change() })
  assert.equal(writes.length, 1)
  assert.equal(writes[0].path, '/api/v1/ai/pool/1')
  assert.equal(writes[0].enabled, true)
  assert.ok(toggle(1).disabled)
  assert.equal(toggle(2).disabled, false)
  await act(() => writes[0].resolve(service(1, true)))
  assert.equal(reads.length, 1)
  assert.ok(toggle(1).disabled)
  await act(change)
  assert.equal(writes.length, 1)
  await act(() => reads[0].resolve(list(true, true)))
  assert.equal(toggle(1).disabled, false)
  await click(1)
  assert.equal(writes.length, 2)
  assert.equal(writes[1].enabled, false)
})

test('a delayed toggle blocks editing only its row through failed readback', async t => {
  const { toggle, edit, first, writes, reads, click } = await setup(t)
  const change = toggle(1).onChange
  const open = edit(1).onClick
  await act(() => { change(); open() })
  assert.ok(!first('Modal'))
  assert.ok(edit(1).disabled)
  assert.equal(edit(2).disabled, false)
  await act(() => writes[0].resolve(service(1, true)))
  assert.ok(edit(1).disabled)
  await act(() => reads[0].reject(new TypeError('offline')))
  assert.equal(edit(1).disabled, false)

  await act(edit(1).onClick)
  const form = first('Modal').children.props
  await act(() => form.onSave({ ...serviceDraftFrom(form.service), concurrency: '6' }))
  assert.equal(writes[1].path, '/api/v1/ai/pool/1')
  assert.equal(writes[1].enabled, true)
  assert.equal(writes[1].concurrency, 6)
  await act(form.onClose)
  assert.ok(toggle(1).disabled)
  await click(1)
  assert.equal(writes.length, 2)
  await act(() => writes[1].resolve({ ...service(1, true), concurrency: 6 }))
  await act(() => reads[1].reject(new TypeError('offline')))
  await click(1)
  assert.equal(writes[2].concurrency, 6)
  assert.equal(writes[2].enabled, false)
})

test('different services toggle concurrently without stale list rollback', async t => {
  const { toggle, writes, reads, click } = await setup(t)
  await click(1)
  await click(2)
  assert.deepEqual(writes.map(w => w.enabled), [true, false])
  await act(() => writes[0].resolve(service(1, true)))
  await act(() => writes[1].resolve(service(2, false)))
  await act(() => reads[1].resolve(list(true, false)))
  assert.equal(toggle(2).disabled, false)
  assert.ok(toggle(1).disabled)
  await act(() => reads[0].resolve(list(true, true)))
  assert.equal(toggle(1).checked, true)
  assert.equal(toggle(2).checked, false)
  assert.equal(toggle(1).disabled, false)
})

test('successful PUT remains authoritative if the follow-up list is unavailable', async t => {
  const { toggle, writes, reads, click, notices } = await setup(t)
  await click(1)
  await act(() => writes[0].resolve(service(1, true)))
  await act(() => reads[0].reject(new TypeError('offline')))
  assert.deepEqual(notices, ['offline'])
  assert.equal(toggle(1).checked, true)
  assert.equal(toggle(1).disabled, false)
  await click(1)
  assert.equal(writes[1].enabled, false)
})

test('a rejection releases only its service and allows an intentional retry', async t => {
  const { writes, click, toggle, notices } = await setup(t)
  await click(1)
  await click(2)
  await act(() => writes[0].reject(new ApiError('rejected', 400)))
  assert.deepEqual(notices, ['rejected'])
  assert.ok(toggle(2).disabled)
  assert.equal(toggle(1).disabled, false)
  assert.equal(toggle(1).checked, false)
  await click(1)
  assert.equal(writes[2].enabled, true)
})

test('an uncertain write reads back the target before allowing another change', async t => {
  const { toggle, writes, reads, click } = await setup(t)
  await click(1)
  await act(() => writes[0].reject(new TypeError('offline')))
  assert.ok(toggle(1).disabled)
  assert.equal(reads.length, 1)
  await act(() => reads[0].resolve(list(true, true)))
  assert.equal(toggle(1).disabled, false)
  await click(1)
  assert.equal(writes[1].enabled, false)
})

test('late writes after unmount do not notify or reload', async t => {
  const { writes, reads, click, unmount, notices } = await setup(t)
  await click(1)
  await click(2)
  await unmount()
  await act(() => {
    writes[0].resolve(service(1, true))
    writes[1].reject(new TypeError('offline'))
  })
  assert.equal(reads.length, 0)
  assert.deepEqual(notices, [])
})

test('a lost write and failed read require a successful refresh before the next PUT', async t => {
  const { writes, reads, all, toggle, edit, click } = await setup(t)
  await click(1)
  await act(() => writes[0].reject(new TypeError('offline')))
  await act(() => reads[0].reject(new TypeError('offline')))
  assert.ok(toggle(1).disabled)
  assert.ok(edit(1).disabled)
  assert.equal(toggle(2).disabled, false)
  await click(1)
  assert.equal(writes.length, 1)
  await act(all('button').find(button => button['aria-label'] === 'refresh').onClick)
  await act(() => reads[1].resolve(list(true, true)))
  assert.equal(toggle(1).disabled, false)
  assert.equal(edit(1).disabled, false)
  await click(1)
  assert.equal(writes[1].enabled, false)
})

test('a late read failure cannot notify over a newer successful read', async t => {
  const { writes, reads, click, notices, toggle } = await setup(t)
  await click(1)
  await click(2)
  await act(() => writes[0].resolve(service(1, true)))
  await act(() => writes[1].resolve(service(2, false)))
  await act(() => reads[1].resolve(list(true, false)))
  await act(() => reads[0].reject(new TypeError('offline')))
  assert.deepEqual(notices, [])
  assert.equal(toggle(1).disabled, false)
  assert.equal(toggle(2).disabled, false)
})
