import assert from 'node:assert/strict'
import test from 'node:test'
import { mapAiPoolService, serviceDraftFrom } from './ai-pool.ts'
import { ApiError } from './api.ts'
import { act, component } from './component-test.js'

const mount = component('./components/AiPoolSection.tsx', 'AiPoolSection')
const service = (id, enabled) => ({
  id, name: 'Service ' + id, enabled, provider_id: 1, endpoint: '', model: 'model',
  models: ['model'], timeout_seconds: 30, concurrency: 2,
})
const list = (a, b) => ({ services: [service(1, a), service(2, b)] })
const replacement = { ...service(2, false), name: 'Replacement', concurrency: 9 }

async function setup(t) {
  const writes = []
  const deletes = []
  const creates = []
  const reads = []
  const notices = []
  let initial = true
  const view = await mount(t, {
    workspace: { providers: [], notify: message => notices.push(message) },
    // A deletion confirms first; the dialog is stubbed to accept at once.
    modules: {
      './DeleteConfirmation': {
        useDeleteConfirmation: () => ({
          busy: false, dialog: null,
          request: (_name, _warning, remove) => { void remove().catch(() => {}) },
        }),
      },
    },
    api: (path, options) => {
      if (initial) return Promise.resolve(list(false, true))
      const pending = Promise.withResolvers()
      if (options?.method === 'PUT') {
        const { name, enabled, concurrency } = JSON.parse(options.body)
        writes.push({ ...pending, path, name, enabled, concurrency })
      } else if (options?.method === 'DELETE') {
        deletes.push({ ...pending, path })
      } else if (options?.method === 'POST') {
        creates.push(pending)
      } else {
        reads.push(pending)
      }
      return pending.promise
    },
  })
  initial = false
  const toggle = id => view.all('Toggle').find(row => row.label === 'Service ' + id)
  const edit = id => view.all('button').find(button => button['aria-label'] === 'Service ' + id)
  const remove = id => view.all('button').find(button => button['aria-label'] === 'Service ' + id && button.className.includes('danger-icon'))
  const click = id => act(toggle(id).onChange)
  return { ...view, writes, deletes, creates, reads, notices, toggle, edit, remove, click }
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

test('closing a saving form cannot delete its row until the PUT and readback finish', async t => {
  const { edit, remove, first, writes, deletes, reads } = await setup(t)
  const drop = remove(2).onClick
  await act(edit(2).onClick)
  const form = first('Modal').children.props
  await act(() => {
    form.onSave({ ...serviceDraftFrom(form.service), concurrency: '6' })
    form.onClose()
    drop()
  })
  assert.equal(writes.length, 1)
  assert.equal(deletes.length, 0)
  assert.ok(remove(2).disabled)
  assert.equal(remove(1).disabled, false)
  await act(() => writes[0].resolve({ ...service(2, true), concurrency: 6 }))
  assert.ok(remove(2).disabled)
  await act(remove(2).onClick)
  assert.equal(deletes.length, 0)
  await act(() => reads[0].reject(new TypeError('offline')))
  await act(remove(2).onClick)
  assert.equal(deletes[0].path, '/api/v1/ai/pool/2')
})

test('DELETE blocks same-row actions and stale handlers cannot write to a reused ID', async t => {
  const { edit, remove, toggle, all, first, writes, deletes, creates, reads } = await setup(t)
  const drop = remove(2).onClick
  const change = toggle(2).onChange
  const open = edit(2).onClick
  await act(open)
  const form = first('Modal').children.props
  await act(form.onClose)
  await act(() => { drop(); drop(); change(); open() })
  assert.equal(deletes.length, 1)
  assert.equal(writes.length, 0)
  assert.ok(!first('Modal'))
  assert.ok(toggle(2).disabled && edit(2).disabled && remove(2).disabled)
  assert.equal(toggle(1).disabled, false)
  await act(() => deletes[0].resolve({ deleted: true }))
  assert.equal(toggle(2), undefined)

  await act(all('button').find(button => button.children.includes('aiServiceAdd')).onClick)
  const add = first('Modal').children.props
  await act(() => add.onSave(serviceDraftFrom(mapAiPoolService(replacement))))
  await act(() => creates[0].resolve(replacement))
  await act(() => reads[1].resolve({ services: [service(1, false), replacement] }))
  await act(add.onClose)
  const current = () => all('Toggle').find(row => row.label === replacement.name)
  assert.ok(current().disabled)
  await act(current().onChange)
  assert.equal(writes.length, 0)
  await act(() => reads[0].reject(new TypeError('offline')))
  assert.equal(current().disabled, false)
  await act(() => { form.onSave(serviceDraftFrom(form.service)); change(); drop() })
  assert.equal(writes.length, 0)
  assert.equal(deletes.length, 1)
  await act(current().onChange)
  assert.equal(writes[0].path, '/api/v1/ai/pool/2')
  assert.equal(writes[0].name, replacement.name)
  assert.equal(writes[0].concurrency, 9)
  assert.equal(writes[0].enabled, true)
})

test('a late DELETE reply cannot remove a replacement already read by another row', async t => {
  const { remove, click, writes, deletes, reads, all } = await setup(t)
  await act(remove(2).onClick)
  await click(1)
  await act(() => writes[0].resolve(service(1, true)))
  const latest = { services: [service(1, true), replacement] }
  await act(() => reads[0].resolve(latest))
  await act(() => deletes[0].resolve({ deleted: true }))
  await act(() => reads[1].reject(new TypeError('offline')))
  const current = () => all('Toggle').find(row => row.label === replacement.name)
  assert.ok(current().disabled)
  await act(all('button').find(button => button['aria-label'] === 'refresh').onClick)
  await act(() => reads[2].resolve(latest))
  assert.equal(current().disabled, false)
})

test('an open edit form cannot retry a lost PUT until a refresh succeeds', async t => {
  const { edit, first, writes, reads } = await setup(t)
  await act(edit(1).onClick)
  const form = () => first('Modal').children.props
  const { service, onSave } = form()
  const draft = { ...serviceDraftFrom(service), concurrency: '6' }
  await act(() => onSave(draft))
  await act(() => writes[0].reject(new TypeError('lost reply')))
  await act(() => reads[0].reject(new TypeError('offline')))
  await act(() => { form().onSave(draft); onSave(draft) })
  assert.equal(writes.length, 1)
  await act(form().onRefresh)
  await act(() => reads[1].reject(new TypeError('offline')))
  await act(() => form().onSave(draft))
  assert.equal(writes.length, 1)
  await act(form().onRefresh)
  await act(() => reads[2].resolve(list(false, true)))
  await act(() => form().onSave(draft))
  assert.equal(writes.length, 2)
  assert.equal(writes[1].concurrency, 6)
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
