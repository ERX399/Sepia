import assert from 'node:assert/strict'
import test from 'node:test'
import { act, component } from './component-test.js'

const mount = component('./components/BackupSection.tsx', 'BackupSection')

async function pauseAndClose(t) {
  const reads = []
  let initial = true
  const view = await mount(t, {
    modules: {
      '../workspace': { useWorkspace: () => ({ notify: assert.fail }), useLocale: () => 'en', useTranslation: () => key => key },
      './BackupRestoreDialog': { BackupRestoreDialog: 'BackupRestoreDialog' },
    },
    api: (path, options) => {
      assert.equal(path, '/api/v1/backups')
      assert.equal(options.method ?? 'GET', 'GET')
      assert.equal(options.cache, 'no-store')
      if (initial) return Promise.resolve({ backups: [] })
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
    await act(() => closed.resolve({ backups: [{ id: 'imported' }] }))
    assert.deepEqual(records(), ['imported'])
    await act(() => outcome === 'resolves' ? paused.resolve({ backups: [] }) : paused.reject(new Error('offline')))
    assert.deepEqual(records(), ['imported'])
    assert.equal(hasError(), false)
  })
}

test('older lists cannot end a manual refresh or clear its error', async t => {
  const { reads, button, hasError } = await pauseAndClose(t)
  await act(button('refresh').onClick)
  await act(() => reads[0].resolve({ backups: [] }))
  assert.ok(button('refresh').disabled)
  await act(() => reads[2].reject(new Error('offline')))
  assert.equal(button('refresh').disabled, false)
  await act(() => reads[1].resolve({ backups: [] }))
  assert.ok(hasError())
})
