import assert from 'node:assert/strict'
import test from 'node:test'
import { keyEditDraft, keyInput } from './api.ts'
import { keyActions } from './key-actions.ts'
import { copyKeyValue } from './key-copy.ts'
import { setVisibleKeyModels } from './key-models.ts'
import { parseKeyPolicy } from './key-policy.ts'

const primary = { role: 'admin', can_edit: true, site_role: 'primary' }
const keys = [{ id: 1, copyable: true }, { id: 2, copyable: false }, { id: 3 }]

test('only editable administrators can copy, and only off a replica can they manage keys', () => {
  for (const [session, copy, manage] of [
    [primary, true, true],
    [{ ...primary, site_role: 'replica' }, true, false],
    [{ ...primary, site_role: undefined }, true, true],
    [{ ...primary, site_role: 'unknown' }, true, true],
    [{ ...primary, can_edit: false }, false, false],
    [{ ...primary, role: 'editor' }, false, false],
    [{ ...primary, role: 'viewer', can_edit: false }, false, false],
    [null, false, false],
  ]) {
    const actions = keyActions(session, keys)
    assert.equal(actions.canCopy, copy)
    assert.equal(actions.canManage, manage)
    assert.equal(actions.copyTarget(1), copy ? keys[0] : undefined)
    assert.equal(actions.managedKey(2), manage ? keys[1] : undefined)
    for (const id of [2, 3, 4, null]) assert.equal(actions.copyTarget(id), undefined)
    for (const id of [4, null]) assert.equal(actions.managedKey(id), undefined)
  }
})

test('changes in role, site, copyability and membership revoke stale targets', () => {
  const original = keyActions(primary, keys)
  const id = original.managedKey(1).id
  assert.equal(keyActions({ ...primary, site_role: 'replica' }, keys).managedKey(id), undefined)
  assert.equal(keyActions({ ...primary, role: 'editor' }, keys).copyTarget(id), undefined)
  assert.equal(keyActions(primary, [{ id, copyable: false }]).copyTarget(id), undefined)
  const removed = keyActions(primary, keys.slice(1))
  assert.equal(removed.managedKey(id), undefined)
  assert.equal(removed.copyTarget(id), undefined)
})

const stored = {
  name: 'policy',
  models: ['route', 'paused', 'direct', 'hidden', 'both'],
  model_groups: [7],
  excluded_providers: [9],
  model_quotas: { direct: { rpm: 2, tpm: 8 } },
  rpm: 12,
  tpm: 40,
  enabled: true,
  expires_at: null,
}
const locked = new Map([['both', 'group'], ['inherited', 'group']])
const save = (draft) => keyInput(parseKeyPolicy(draft), stored, [{ id: 9 }])

test('bulk edits round-trip hidden and locked grants while preserving policy fields', () => {
  const draft = keyEditDraft(stored, ['route'])
  const original = save(draft)
  const visible = ['direct', 'new', 'both', 'inherited']
  for (const selected of [true, false]) {
    const edit = (current) => setVisibleKeyModels(current, 'providerModels', visible, locked, selected)
    const next = edit(draft)
    assert.deepEqual(save(next), {
      ...original,
      models: selected ? [...stored.models, 'new'] : ['route', 'paused', 'hidden', 'both'],
    })
    assert.deepEqual(edit(next), next)
    assert.equal(next.routeModels, draft.routeModels)
    assert.equal(next.modelGroups, draft.modelGroups)
    assert.equal(next.excludedProviders, draft.excludedProviders)
    assert.equal(next.modelQuotas, draft.modelQuotas)
  }
  assert.deepEqual(save(draft), original)
})

test('route bulk edits respect a shrinking catalog, locked rows and overlapping tabs', () => {
  const draft = keyEditDraft(stored, ['route', 'paused', 'both'])
  const visible = ['route', 'inherited', 'both', 'direct']
  const clear = setVisibleKeyModels(draft, 'routeModels', visible, locked, false)
  assert.deepEqual(clear.routeModels, ['paused', 'both'])
  assert.equal(clear.providerModels, draft.providerModels)
  const all = setVisibleKeyModels(clear, 'routeModels', visible, locked, true)
  assert.deepEqual(save(all).models, ['paused', 'both', 'route', 'direct', 'hidden'])
  for (const field of ['routeModels', 'providerModels']) {
    for (const selected of [true, false]) {
      assert.deepEqual(setVisibleKeyModels(draft, field, [], locked, selected), draft)
    }
  }
})

const marker = '◇'

function copyAttempt() {
  const controller = new AbortController()
  const events = []
  let reads = 0
  const attempt = {
    signal: controller.signal,
    revealed: null,
    request: async () => { reads++; return marker },
    onCopied: () => events.push('copied'),
    onManual: (value) => events.push(value === marker ? 'manual' : 'unexpected'),
    onReadError: () => events.push('read error'),
  }
  return { attempt, events, controller, reads: () => reads }
}

test('the first item write starts synchronously and never reveals a successful read', async () => {
  const { attempt, events } = copyAttempt()
  const read = Promise.withResolvers()
  let item
  const copying = copyKeyValue({
    ...attempt,
    request: () => read.promise,
    writeItem: async (data) => { item = data; await data },
  })
  assert.ok(item instanceof Promise)
  assert.deepEqual(events, [])
  read.resolve(marker)
  await copying
  assert.equal(await (await item).text(), marker)
  assert.deepEqual(events, ['copied'])
})

test('ordinary writes reveal nothing while pending or after success', async () => {
  const { attempt, events, reads } = copyAttempt()
  const write = Promise.withResolvers()
  let received
  const copying = copyKeyValue({
    ...attempt,
    writeText: (value) => { received = value; return write.promise },
  })
  await Promise.resolve()
  assert.equal(received, marker)
  assert.deepEqual(events, [])
  write.resolve()
  await copying
  assert.equal(reads(), 1)
  assert.deepEqual(events, ['copied'])
})

test('early write refusal waits for the read and classifies failures without leaking a rejection', async () => {
  for (const writeItem of [
    () => { throw new Error() },
    () => Promise.reject(new Error()),
  ]) {
    for (const failed of [false, true]) {
      const { attempt, events } = copyAttempt()
      const read = Promise.withResolvers()
      const copying = copyKeyValue({ ...attempt, request: () => read.promise, writeItem })
      await Promise.resolve()
      assert.deepEqual(events, [])
      if (failed) read.reject(new Error())
      else read.resolve(marker)
      await copying
      assert.deepEqual(events, [failed ? 'read error' : 'manual'])
    }
  }
})

test('unavailable or denied clipboard permits manual retry without a second POST', async () => {
  for (const writeText of [undefined, () => Promise.reject(new Error())]) {
    const { attempt, events, reads } = copyAttempt()
    await copyKeyValue({ ...attempt, writeText })
    assert.deepEqual(events, ['manual'])
    let retried
    await copyKeyValue({
      ...attempt,
      revealed: marker,
      writeItem: async (data) => { retried = data },
    })
    assert.ok(retried instanceof Blob)
    assert.equal(await retried.text(), marker)
    assert.equal(reads(), 1)
    assert.deepEqual(events, ['manual', 'copied'])
  }
})

test('a rejected read never reaches the ordinary clipboard or the manual fallback', async () => {
  const { attempt, events } = copyAttempt()
  await copyKeyValue({
    ...attempt,
    request: async () => { throw new Error() },
    writeText: async () => events.push('write'),
  })
  assert.deepEqual(events, ['read error'])
})

test('closing before the read settles prevents stale writes, manual results and errors', async () => {
  for (const failed of [false, true]) {
    const first = copyAttempt()
    const read = Promise.withResolvers()
    const copying = copyKeyValue({
      ...first.attempt,
      request: () => read.promise,
      writeText: async () => first.events.push('write'),
    })
    first.controller.abort()
    if (failed) read.reject(new Error())
    else read.resolve(marker)
    await copying
    assert.deepEqual(first.events, [])
    await copyKeyValue(first.attempt)
    assert.equal(first.reads(), 0)
  }
})

test('a pending clipboard item cannot resolve with data after its dialog closes', async () => {
  const { attempt, events, controller } = copyAttempt()
  const read = Promise.withResolvers()
  let item
  const copying = copyKeyValue({
    ...attempt,
    request: () => read.promise,
    writeItem: async (data) => { item = data; await data },
  })
  controller.abort()
  read.resolve(marker)
  await assert.rejects(item, { name: 'AbortError' })
  await copying
  assert.deepEqual(events, [])
})

test('late clipboard success or failure cannot close another dialog or show a fallback', async () => {
  for (const failed of [false, true]) {
    const { attempt, events, controller } = copyAttempt()
    const write = Promise.withResolvers()
    const copying = copyKeyValue({ ...attempt, writeText: () => write.promise })
    await Promise.resolve()
    controller.abort()
    if (failed) write.reject(new Error())
    else write.resolve()
    await copying
    assert.deepEqual(events, [])
  }
})
