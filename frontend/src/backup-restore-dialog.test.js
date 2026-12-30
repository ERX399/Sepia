import assert from 'node:assert/strict'
import test from 'node:test'
import { ApiError } from './api.ts'
import { act, component, tick } from './component-test.js'

const mount = component('./components/BackupRestoreDialog.tsx', 'BackupRestoreDialog')
const job = { import_id: 'i'.repeat(32), phase: 'importing' }
const done = { ...job, phase: 'done', backup: { id: 'archive' } }
const restore = { restore_id: 'r'.repeat(32) }
const unavailable = new ApiError('unavailable', 502)

async function start(t, reads, mode = 'import', finish = job) {
  t.mock.timers.enable({ apis: ['setTimeout', 'Date'] })
  const calls = { begin: 0, finish: 0, reads: 0, restores: 0, lists: 0, followed: [] }
  const props = { open: true, mode, onImportUnknown: () => calls.lists++, onClose() {} }
  const view = await mount(t, {
    props,
    api: async (path, options) => {
      if (path.endsWith('/begin')) {
        calls.begin++
        return { upload_id: job.import_id }
      }
      if (path.includes('/chunk?')) return { bytes: 1 }
      if (path.endsWith('/finish')) { calls.finish++; return finish }
      if (path.endsWith('/archive/restore')) { calls.restores++; return restore }
      if (path.includes('/restore/')) { calls.followed.push(path); return null }
      assert.equal(path, '/api/v1/backups/import/' + job.import_id)
      assert.equal(options.cache, 'no-store')
      const next = reads[calls.reads++]
      if (next instanceof Error) throw next
      return typeof next === 'function' ? next(options.signal) : next
    },
  })
  await act(() => {
    view.first('input').onChange({ target: { files: [new Blob(['.'])] } })
    view.all('Field').at(-1).onChange(crypto.randomUUID())
    view.all('input').at(-1).onChange({ target: { checked: true } })
  })
  const button = label => view.all('button').find(b => [b.children].flat().includes(label))
  await act(button('backupImportStart').onClick)
  return { ...view, calls, props, button, line: () => view.first('p')?.children }
}

test('transient import reads reset after progress and start one restore', async t => {
  const { calls, line } = await start(t, [unavailable, unavailable, job, unavailable, unavailable, done])
  for (let i = 0; i < 6; ++i) await tick(t, 1000)
  assert.equal(calls.restores, 1)
  assert.equal(calls.finish, 1)
  assert.equal(calls.begin, 1)
  assert.equal(calls.lists, 0)
  assert.notEqual(line(), 'backupRestoreFailed')
})

for (const [reason, reply] of [
  ['missing', new ApiError('gone', 404)], ['empty', null],
  ['replaced', { ...done, import_id: 'x'.repeat(32) }], ['incomplete', { ...job, phase: 'done' }],
]) {
  test('import snapshot is ' + reason + ' — pause and resume the original job once', async t => {
    const { calls, button, line } = await start(t, [reply, done])
    await tick(t, 1000)
    assert.equal(line(), 'backupImportStatusUnknown')
    assert.equal(calls.lists, 1)
    assert.equal(calls.restores, 0)
    const resume = button('backupImportResume').onClick
    await act(() => { resume(); resume() })
    assert.equal(calls.reads, 2)
    assert.equal(calls.restores, 1)
    assert.equal(calls.begin, 1)
    assert.equal(calls.finish, 1)
  })
}

test('persistent network errors pause recovery without admin reads or a client restore', async t => {
  const { calls, button, line } = await start(t, [...Array(4).fill(new TypeError('offline')), { ...done, ...restore }], 'recovery')
  for (let i = 0; i < 5; ++i) await tick(t, 1000)
  assert.equal(calls.reads, 4)
  assert.equal(line(), 'backupImportStatusUnknown')
  assert.equal(calls.lists, 0)
  await act(button('backupImportResume').onClick)
  await tick(t, 1000)
  assert.deepEqual(calls.followed, ['/api/v1/backups/restore/' + restore.restore_id])
  assert.equal(calls.restores, 0)
  assert.equal(calls.finish, 1)
})

test('a confirmed failure remains a failure and cannot resume', async t => {
  const { calls, button, line } = await start(t, [{ ...job, phase: 'failed' }])
  await tick(t, 1000)
  assert.equal(line(), 'backupRestoreFailed')
  assert.equal(button('backupImportResume'), undefined)
  assert.equal(calls.restores, 0)
})

test('a synchronous finish skips polling', async t => {
  const { calls } = await start(t, [], 'import', { backup: done.backup })
  assert.equal(calls.restores, 1)
  assert.equal(calls.reads, 0)
})

test('a late status after close and reopen cannot start a restore', async t => {
  const read = Promise.withResolvers()
  let signal
  const { calls, props, render, button } = await start(t, [s => { signal = s; return read.promise }])
  await tick(t, 1000)
  await render({ ...props, open: false })
  await render()
  assert.ok(signal.aborted)
  await act(() => read.resolve(done))
  assert.equal(calls.restores, 0)
  assert.ok(button('backupImportStart'))
})

test('a hung GET is aborted and cannot overwrite its successful retry', async t => {
  const read = Promise.withResolvers()
  let signal
  const { calls, line } = await start(t, [s => { signal = s; return read.promise }, done])
  await tick(t, 1000)
  await tick(t, 15_000)
  assert.ok(signal.aborted)
  await tick(t, 1000)
  assert.equal(calls.restores, 1)
  await act(() => read.resolve({ ...job, phase: 'failed' }))
  assert.notEqual(line(), 'backupRestoreFailed')
  assert.equal(calls.lists, 0)
})

test('the tracking deadline pauses a running import without issuing another GET', async t => {
  const { calls, line } = await start(t, [job, done])
  await tick(t, 1000)
  await tick(t, 179_000)
  assert.equal(line(), 'backupImportStatusUnknown')
  assert.equal(calls.reads, 1)
  assert.equal(calls.restores, 0)
})

test('an existing server restore takes over without a duplicate POST', async t => {
  const { calls } = await start(t, [], 'recovery', { ...job, phase: 'restoring', ...restore })
  await tick(t, 1000)
  assert.equal(calls.reads, 0)
  assert.equal(calls.restores, 0)
  assert.deepEqual(calls.followed, ['/api/v1/backups/restore/' + restore.restore_id])
})
