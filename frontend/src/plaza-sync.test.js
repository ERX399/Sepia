import assert from 'node:assert/strict'
import test from 'node:test'
import { act } from 'react'
import * as api from './api.ts'
import * as modelPlaza from './model-plaza.ts'
import * as normalize from './model-normalize.ts'
import * as report from './plazaSyncReportPhase.ts'
import * as poll from './sync-poll.ts'
import { createGateway } from './gateway-probe.js'
import { jsxRuntime, label, loadModule, mountProbe, nodes } from './react-probe.js'

const result = { count: 2, prices_filled: 1, warnings: ['source unavailable'] }
const running = { phase: 'fetching', started_at: 'first' }
const summary = 'plazaSyncDone 2 plazaSyncPricesFilled 1 · plazaSyncDegraded 1'

async function mount(t, answer = result, useGateway = () => ({})) {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  const replies = { POST: answer, GET: { phase: 'done', result }, DELETE: { phase: 'cancelled' }, catalog: { models: [] } }
  const requests = []
  const messages = []
  const reads = []
  const workspace = {
    settings: {}, session: { can_edit: true }, providers: [], routes: [], channelGroups: [],
    notify: message => messages.push(message),
    refresh: (period, domains, options) => {
      const pending = Promise.withResolvers()
      reads.push({ ...pending, period, domains: [...domains], background: options?.background })
      return pending.promise
    },
  }
  const request = async (path, options) => {
    const key = path.endsWith('/catalog') ? 'catalog' : options?.method ?? 'GET'
    requests.push(key)
    if (replies[key] instanceof Error) throw replies[key]
    return replies[key]
  }
  const { PlazaView } = loadModule('./views/PlazaView.tsx', {
    'react/jsx-runtime': jsxRuntime, '../api': { ...api, api: request },
    '../workspace': {
      useWorkspace: () => ({ ...workspace, ...useGateway() }), useLocale: () => 'en',
      useTranslation: () => (key, args) => args?.count ? key + ' ' + args.count : key,
    },
    '../components/UI': { useIsDarkSurface: () => false },
    '../model-plaza': modelPlaza, '../model-normalize': normalize,
    '../plazaSyncReportPhase': report, '../sync-poll': poll,
  })
  const probe = await mountProbe(t, PlazaView)
  requests.length = 0
  const button = (key, tree = probe.current()) => {
    const node = nodes(tree).find(node => node.type === 'button' && label(node) === key)
    assert.ok(node, key)
    return node.props
  }
  return {
    ...probe, messages, requests, replies, reads, button, workspace,
    click: (key, tree) => act(async () => { button(key, tree).onClick() }),
    alerts: () => nodes(probe.current()).filter(node => node.props.role === 'alert'),
    tick: () => act(async () => t.mock.timers.tick(1500)),
  }
}

test('legacy completion waits for the background read before reporting prices and warnings', async t => {
  const g = await mount(t)
  await g.click('plazaSyncMetadata')
  assert.deepEqual(g.messages, [])
  assert.equal(g.reads.length, 1)
  const [read] = g.reads
  assert.equal(read.period, undefined)
  assert.deepEqual(read.domains, ['providers', 'routes'])
  assert.equal(read.background, true)
  assert.ok(g.button('plazaSyncMetadata').disabled)
  await act(async () => read.resolve(true))
  assert.deepEqual(g.messages, [summary])
  assert.match(label(g.current()), /source unavailable/)
  assert.equal(g.button('plazaSyncMetadata').disabled, false)
})

test('poll completion handles refresh rejection locally and retries only the read once', async t => {
  const g = await mount(t, running)
  await g.click('plazaSyncMetadata')
  await g.tick()
  await act(async () => g.reads[0].reject(new api.ApiError('routes unavailable', 503)))
  assert.deepEqual(g.messages, [])
  assert.equal(g.alerts().length, 1)
  assert.match(label(g.alerts()[0]), /plazaSyncRefreshFailed/)
  assert.match(label(g.current()), /source unavailable/)
  const retry = g.button('plazaRetry', g.alerts()[0]).onClick
  await act(async () => { retry(); retry() })
  assert.equal(g.reads.length, 2)
  await act(async () => g.reads[1].resolve(true))
  await g.tick()
  assert.deepEqual(g.messages, [summary])
  assert.equal(g.alerts().length, 0)
  assert.deepEqual(g.requests, ['POST', 'GET'])
})

for (const scenario of ['queued', 'late 200', 'late 503']) {
  test(`a session recheck superseding a ${scenario} sync readback suppresses success until retry commits`, async t => {
    const { useGatewayWorkspace, gateway, reads } = createGateway()
    let current
    const g = await mount(t, result, () => {
      current = useGatewayWorkspace()
      return current
    })
    const revision = current.providersRevision
    reads.length = 0
    const pending = Promise.withResolvers()
    // Hold either the queue ahead of the sync read or its own routes GET.
    const queued = scenario === 'queued'
    gateway.responses[queued ? 'requests' : 'routes'] = pending.promise
    if (queued) void current.refresh(undefined, ['requests'])
    await g.click('plazaSyncMetadata')
    assert.deepEqual(reads, queued ? ['requests'] : ['providers', 'routes'])

    const status = Promise.withResolvers()
    gateway.status = status.promise
    let checking
    await act(async () => {
      checking = current.checkGateway()
      pending.resolve(Response.json([], { status: scenario === 'late 503' ? 503 : 200 }))
    })
    assert.equal(current.status, 'ready')
    assert.equal(current.providersRevision, revision)
    assert.deepEqual(g.messages, [])
    assert.match(label(g.alerts()[0]), /plazaSyncRefreshFailed/)
    if (queued) assert.deepEqual(reads, ['requests'])

    gateway.responses = {}
    await act(async () => {
      status.resolve({ initialized: true })
      await checking
    })
    assert.deepEqual(g.messages, [])
    reads.length = 0
    await g.click('plazaRetry', g.alerts()[0])
    assert.deepEqual(reads, ['providers', 'routes'])
    assert.deepEqual(g.messages, [summary])
    assert.equal(g.requests.filter(method => method === 'POST').length, 1)
  })
}

test('cancel with a result owns settlement even if an earlier status GET finishes late', async t => {
  const g = await mount(t, running)
  const old = Promise.withResolvers()
  g.replies.GET = old.promise
  g.replies.DELETE = { phase: 'cancelled', result }
  await g.click('plazaSyncMetadata')
  await g.tick()
  await g.click('plazaSyncCancel')
  await act(async () => old.resolve({ phase: 'done', result }))
  assert.equal(g.reads.length, 1)
  assert.deepEqual(g.messages, [])
  await act(async () => g.reads[0].resolve(true))
  assert.deepEqual(g.messages, [summary])
})

test('cancel without a result and failed jobs do not refresh or report applied data', async t => {
  const g = await mount(t, running)
  await g.click('plazaSyncMetadata')
  await g.click('plazaSyncCancel')
  g.replies.POST = { phase: 'failed', error: 'sync failed' }
  await g.click('plazaSyncMetadata')
  assert.deepEqual(g.messages, ['plazaSyncCancelled', 'sync failed'])
  assert.equal(g.reads.length, 0)
})

test('401 defers to the login gate without offering a read retry', async t => {
  const g = await mount(t)
  await g.click('plazaSyncMetadata')
  await act(async () => g.reads[0].reject(new api.ApiError('expired', 401)))
  assert.deepEqual(g.messages, [])
  assert.equal(g.alerts().length, 0)
})

test('unmount silences a late completion', async t => {
  const g = await mount(t)
  await g.click('plazaSyncMetadata')
  await g.unmount()
  await act(async () => g.reads[0].resolve(true))
  assert.deepEqual(g.messages, [])
})

test('a cancel conflict resumes polling and ignores the superseded response', async t => {
  const g = await mount(t, running)
  const old = Promise.withResolvers()
  g.replies.GET = old.promise
  g.replies.DELETE = new api.ApiError('conflict', 409)
  await g.click('plazaSyncMetadata')
  await g.tick()
  await g.click('plazaSyncCancel')
  await act(async () => old.resolve({ phase: 'cancelled' }))
  g.replies.GET = { phase: 'done', result }
  await g.tick()
  assert.deepEqual(g.requests, ['POST', 'GET', 'DELETE', 'GET'])
  assert.deepEqual(g.messages, ['syncCancelConflict'])
  await act(async () => g.reads[0].resolve(true))
  assert.deepEqual(g.messages, ['syncCancelConflict', summary])
})

test('catalog failure and retry stay separate from the completed sync readback', async t => {
  const g = await mount(t)
  await g.click('plazaSyncMetadata')
  g.replies.catalog = new Error('catalog unavailable')
  g.workspace.providersRevision = 1
  await g.render()
  await act(async () => g.reads[0].resolve(true))
  assert.deepEqual(g.messages, [summary])
  assert.match(label(g.alerts()[0]), /plazaLoadFailed/)
  g.replies.catalog = { models: [] }
  await g.click('plazaRetry', g.alerts()[0])
  assert.deepEqual(g.requests, ['POST', 'catalog', 'catalog'])
  assert.equal(g.reads.length, 1)
  assert.equal(g.alerts().length, 0)
})

test('a stale retry callback cannot claim a later sync', async t => {
  const g = await mount(t)
  await g.click('plazaSyncMetadata')
  await act(async () => g.reads[0].reject(new Error('offline')))
  const retry = g.button('plazaRetry').onClick
  g.replies.POST = { count: 7, prices_filled: 0 }
  await g.click('plazaSyncMetadata')
  await act(async () => retry())
  assert.equal(g.reads.length, 2)
  await act(async () => g.reads[1].resolve(true))
  assert.deepEqual(g.messages, ['plazaSyncDone 7'])
})
