import assert from 'node:assert/strict'
import test from 'node:test'
import { act } from 'react'
import * as pools from './proxy-pool.ts'
import * as refresh from './proxy-refresh.ts'
import { jsxRuntime, label, loadModule, mountProbe, nodes } from './react-probe.js'

const pool = (id, entry_count = 1) => ({ id, name: 'pool-' + id, entry_count })
const entry = (id, host) => ({ id, host, scheme: 'http', port: 80, enabled: true })
const subscription = (id, url_masked) => ({ id, pool_id: 1, url_masked, enabled: true })

async function mount(t, subscriptions = []) {
  const messages = []
  const workspace = { providersRevision: 0, notify: message => messages.push(message) }
  const replies = {
    pools: [pool(1), pool(2)],
    '1/entries': [entry(11, 'first.example')],
    '1/health': { 11: { last_error: 'first health' } },
    '1/subscriptions': subscriptions,
    '2/entries': [entry(22, 'other.example')],
    '2/health': {},
  }
  const calls = []
  const api = async (path, options) => {
    const key = path.slice('/api/v1/proxy-pools/'.length) || 'pools'
    if (options?.method === 'DELETE') {
      calls.push('DELETE ' + key)
      return replies.delete
    }
    calls.push(key)
    const reply = replies[key] ?? []
    if (reply instanceof Error) throw reply
    return reply
  }
  const { ProxyPoolSection } = loadModule('./components/ProxyPoolSection.tsx', {
    'react/jsx-runtime': jsxRuntime, '../api': { api }, '../proxy-pool': pools, '../proxy-refresh': refresh,
    // A deletion confirms first; the dialog is stubbed to accept at once.
    './DeleteConfirmation': { useDeleteConfirmation: () => ({ busy: false, dialog: null, request: (_n, _w, remove) => { void remove().catch(() => {}) } }) },
    '../workspace': {
      useWorkspace: () => workspace,
      useTranslation: () => (key, args) => {
        if (key === 'proxyPoolSummary') return 'size ' + args.count
        if (key === 'deleteNamed') return 'delete ' + args.name
        return key
      },
    },
  })
  const probe = await mountProbe(t, ProxyPoolSection)
  const cards = () => nodes(probe.current()).filter(node => node.props.className === 'proxy-pool-card')
  const card = id => cards().find(node => label(node).includes('pool-' + id))
  const click = (id, predicate) => act(async () => {
    const button = nodes(card(id)).find(node => node.type === 'button' && predicate(node))
    assert.ok(button)
    button.props.onClick()
  })
  const toggle = id => click(id, node => node.props['aria-label'] === 'proxyPoolEntries')
  const reload = id => click(id, node => label(node) === 'proxyHealthRefresh')
  const retry = id => click(id, node => label(node) === 'retry')
  const remove = () => click(1, node => node.props['aria-label'] === 'delete first.example:80 #11')
  const removeSubscription = () => click(1, node => node.props['aria-label'] === 'delete feed.example')
  const revise = () => {
    workspace.providersRevision++
    return probe.render()
  }
  const defer = key => {
    const pending = Promise.withResolvers()
    replies[key] = pending.promise
    return pending
  }
  await toggle(1)
  assert.match(label(card(1)), /first.example/)
  calls.length = 0
  return { ...probe, replies, calls, messages, toggle, reload, retry, remove, removeSubscription, revise, defer, text: id => label(card(id)) }
}

test('a delayed provider revision cannot restore deleted rows, health or the previous summary', async t => {
  const g = await mount(t)
  await g.toggle(2)
  const oldList = g.defer('1/entries')
  const oldPools = g.defer('pools')
  const other = g.defer('2/entries')
  await g.revise()
  g.replies['1/entries'] = [entry(12, 'new.example')]
  g.replies['1/health'] = { 12: { last_error: 'new health' } }
  g.replies.pools = [pool(1, 3), pool(2)]
  await g.remove()
  assert.match(g.text(1), /new.example/)
  await act(async () => {
    oldList.resolve([entry(11, 'first.example')])
    oldPools.resolve([pool(1), pool(2)])
    other.resolve([entry(23, 'second.example')])
  })
  assert.doesNotMatch(g.text(1), /first.example|first health/)
  assert.match(g.text(1), /new health/)
  assert.match(g.text(1), /size 3/)
  assert.match(g.text(2), /second.example/)
  assert.equal(g.calls.filter(key => key === 'DELETE 1/entries/11').length, 1)
})

test('successful DELETE removes the row immediately even if the replacement read fails', async t => {
  const g = await mount(t)
  g.replies['1/entries'].push(entry(12, 'kept.example'))
  g.replies['1/health'][12] = { last_error: 'kept health' }
  await g.reload(1)
  const old = g.defer('1/entries')
  await g.reload(1)
  const replacement = g.defer('1/entries')
  await g.remove()
  assert.doesNotMatch(g.text(1), /first.example|first health/)
  await act(async () => replacement.reject(new Error('reload failed')))
  await act(async () => old.resolve([entry(11, 'first.example')]))
  assert.doesNotMatch(g.text(1), /first.example|first health/)
  assert.match(g.text(1), /kept.example/)
  assert.match(g.text(1), /kept health/)
  assert.ok(g.messages.includes('reload failed'))
})

test('DELETE completing while collapsed evicts the cached row without reopening the pool', async t => {
  const g = await mount(t)
  const deletion = g.defer('delete')
  await g.remove()
  await g.toggle(1)
  await act(async () => deletion.resolve())
  assert.deepEqual(g.calls, ['DELETE 1/entries/11', 'pools'])
  const pending = g.defer('1/entries')
  await g.toggle(1)
  assert.doesNotMatch(g.text(1), /first.example|first health/)
  await act(async () => pending.resolve([]))
  assert.match(g.text(1), /proxyPoolEntriesEmpty/)
})

test('collapse during a remote deletion cannot expose cached entries or health if reopening fails', async t => {
  const g = await mount(t)
  await g.toggle(2)
  g.replies.pools = [pool(1, 0), pool(2)]
  const afterDelete = g.defer('1/entries')
  await g.revise()
  assert.match(g.text(1), /size 0/)
  await g.toggle(1)
  await act(async () => afterDelete.resolve([]))
  const reopened = g.defer('1/entries')
  await g.toggle(1)
  assert.doesNotMatch(g.text(1), /first.example|first health/)
  await act(async () => reopened.reject(new Error('entries unavailable')))
  assert.doesNotMatch(g.text(1), /first.example|first health/)
  assert.match(g.text(2), /other.example/)
  assert.deepEqual(g.messages, ['entries unavailable'])
})

test('reopening distinguishes loading and a failed health read from confirmed empty lists', async t => {
  const g = await mount(t)
  await g.toggle(1)
  const health = g.defer('1/health')
  const feeds = g.defer('1/subscriptions')
  await g.toggle(1)
  assert.match(g.text(1), /loading/)
  assert.doesNotMatch(g.text(1), /proxyPoolEntriesEmpty|proxySubscriptionEmpty/)
  await act(async () => feeds.resolve([subscription(31, 'feed.example')]))
  await act(async () => health.reject(new Error('health unavailable')))
  assert.match(g.text(1), /size 1/)
  assert.match(g.text(1), /feed.example/)
  assert.match(g.text(1), /statusFailed/)
  assert.doesNotMatch(g.text(1), /loading|proxyPoolEntriesEmpty|proxySubscriptionEmpty/)
  assert.deepEqual(g.messages, ['health unavailable'])

  const entries = g.defer('1/entries')
  g.replies['1/health'] = {}
  g.replies['1/subscriptions'] = []
  await g.retry(1)
  assert.match(g.text(1), /loading/)
  assert.doesNotMatch(g.text(1), /statusFailed|proxyPoolEntriesEmpty/)
  await act(async () => entries.resolve([]))
  assert.match(g.text(1), /proxyPoolEntriesEmpty/)
  assert.match(g.text(1), /proxySubscriptionEmpty/)
  assert.doesNotMatch(g.text(1), /loading|statusFailed/)
})

test('a subscription removed while collapsed stays hidden through a failed reopen', async t => {
  const g = await mount(t, [subscription(31, 'feed.example')])
  const deletion = g.defer('delete')
  await g.removeSubscription()
  await g.toggle(1)
  await act(async () => deletion.resolve())
  assert.deepEqual(g.calls.slice(-2), ['DELETE 1/subscriptions/31', 'pools'])
  const reopened = g.defer('1/subscriptions')
  await g.toggle(1)
  assert.doesNotMatch(g.text(1), /feed.example|proxySubscriptionEmpty/)
  await act(async () => reopened.reject(new Error('subscriptions unavailable')))
  assert.doesNotMatch(g.text(1), /feed.example|proxySubscriptionEmpty|proxyPoolEntriesEmpty|loading/)
  assert.match(g.text(1), /statusFailed/)
  assert.deepEqual(g.messages, ['proxySubscriptionRemoved', 'subscriptions unavailable'])
})

test('subscription DELETE evicts the reopened snapshot before a failed readback', async t => {
  const g = await mount(t, [subscription(31, 'feed.example')])
  const deletion = g.defer('delete')
  await g.removeSubscription()
  await g.toggle(1)
  // The reopened pool sees both the old feed and a newly added peer.
  g.replies['1/subscriptions'].push(subscription(32, 'peer.example'))
  g.replies['1/entries'].push(
    { ...entry(12, 'imported.example'), subscription_id: 31 },
    { ...entry(13, 'kept.example'), subscription_id: 32 },
  )
  g.replies['1/health'][12] = { last_error: 'imported health' }
  g.replies['1/health'][13] = { last_error: 'kept health' }
  await g.toggle(1)
  assert.match(g.text(1), /feed.example/)
  assert.match(g.text(1), /imported health/)

  const replacement = g.defer('1/subscriptions')
  await act(async () => deletion.resolve())
  assert.doesNotMatch(g.text(1), /feed.example|imported.example|imported health/)
  await act(async () => replacement.reject(new Error('subscriptions unavailable')))
  assert.doesNotMatch(g.text(1), /feed.example|imported.example|imported health/)
  assert.match(g.text(1), /peer.example/)
  assert.match(g.text(1), /kept.example/)
  assert.match(g.text(1), /kept health/)
  assert.match(g.text(1), /first.example/)
  assert.deepEqual(g.messages, ['proxySubscriptionRemoved', 'subscriptions unavailable'])
})

test('a late reopen response cannot restore a subscription after DELETE and failed readback', async t => {
  const feed = subscription(31, 'feed.example')
  const g = await mount(t, [feed])
  const deletion = g.defer('delete')
  await g.removeSubscription()
  await g.toggle(1)
  const reopened = g.defer('1/subscriptions')
  await g.toggle(1)
  const replacement = g.defer('1/subscriptions')
  await act(async () => deletion.resolve())
  await act(async () => replacement.reject(new Error('subscriptions unavailable')))
  await act(async () => reopened.resolve([feed]))
  assert.doesNotMatch(g.text(1), /feed.example|proxySubscriptionEmpty|proxyPoolEntriesEmpty/)
  assert.match(g.text(1), /statusFailed/)
  assert.deepEqual(g.messages, ['proxySubscriptionRemoved', 'subscriptions unavailable'])
})

test('failed subscription DELETE keeps the feed and its imported entries', async t => {
  const g = await mount(t, [subscription(31, 'feed.example')])
  g.replies['1/entries'][0].subscription_id = 31
  await g.reload(1)
  const deletion = g.defer('delete')
  await g.removeSubscription()
  await act(async () => deletion.reject(new Error('delete failed')))
  assert.match(g.text(1), /feed.example/)
  assert.match(g.text(1), /first.example/)
  assert.match(g.text(1), /first health/)
  // The confirmation dialog reports a failed deletion; no notice is raised.
  assert.deepEqual(g.messages, [])
})

test('old entry and summary failures stay silent after a successful delete', async t => {
  const g = await mount(t)
  const health = g.defer('1/health')
  const list = g.defer('pools')
  await g.revise()
  g.replies['1/entries'] = []
  g.replies['1/health'] = {}
  g.replies.pools = [pool(1, 0), pool(2)]
  await g.remove()
  await act(async () => {
    health.reject(new Error('stale health'))
    list.reject(new Error('stale pools'))
  })
  assert.deepEqual(g.messages, ['proxyEntryRemoved'])
})

test('collapse invalidates the previous read and reopening gives the pool a fresh identity', async t => {
  const g = await mount(t)
  const old = g.defer('1/entries')
  await g.reload(1)
  await g.toggle(1)
  g.replies['1/entries'] = [entry(11, 'reopened.example')]
  g.replies['1/health'] = { 11: { last_error: 'reopened health' } }
  await g.toggle(1)
  await act(async () => old.resolve([entry(11, 'first.example')]))
  assert.match(g.text(1), /reopened.example/)
  assert.match(g.text(1), /reopened health/)
  assert.doesNotMatch(g.text(1), /first health/)
  const pending = g.defer('1/entries')
  await g.reload(1)
  await g.toggle(1)
  await act(async () => pending.reject(new Error('closed')))
  assert.deepEqual(g.messages, [])
})

test('unmount retires pending reads without a late alert', async t => {
  const g = await mount(t)
  const old = g.defer('1/health')
  const list = g.defer('pools')
  await g.revise()
  await g.unmount()
  await act(async () => {
    old.reject(new Error('old health'))
    list.reject(new Error('old pools'))
  })
  assert.deepEqual(g.messages, [])
})

test('failed DELETE preserves the row and its health', async t => {
  const g = await mount(t)
  const deletion = g.defer('delete')
  await g.remove()
  await act(async () => deletion.reject(new Error('delete failed')))
  assert.match(g.text(1), /first.example/)
  assert.match(g.text(1), /first health/)
  // The confirmation dialog reports a failed deletion; no notice is raised.
  assert.deepEqual(g.messages, [])
})
