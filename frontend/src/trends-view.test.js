import assert from 'node:assert/strict'
import test from 'node:test'
import { act, component } from './component-test.js'
import * as displayFormat from './display-format.ts'

const mount = component('./views/TrendsView.tsx', 'TrendsView')
const snapshot = (requests, costMicros) => ({ requests, successful: requests, failed: 0, cancelled: 0, in_flight: 0, input_tokens: 0, output_tokens: 0, cost_micros: costMicros })

async function setup(t, analyticsPeriod = '30 days') {
  const reads = []
  const notices = []
  const workspace = {
    analytics: snapshot(30, 30_000_000), analyticsPeriod, providers: [], routes: [], channelGroups: [],
    // Every analytics read stays pending until the test settles it, the way a
    // slow gateway would.
    refresh: () => { const read = Promise.withResolvers(); reads.push(read); return read.promise },
    notify: message => notices.push(message),
  }
  const modules = {
    '../workspace': {
      useWorkspace: () => workspace, useTranslation: () => key => key, useLocale: () => 'en-US',
    },
    '../use-live-read': { useLiveRead: () => ({ data: undefined, failed: false, loading: true, stale: false }) },
    '../display-format.ts': displayFormat,
  }
  const view = await mount(t, { workspace, modules })
  // The mount effect issues the first read (twice under StrictMode).
  const mountReads = [...reads]
  const text = node => [node.children].flat(Infinity).map(child =>
    typeof child === 'string' || typeof child === 'number' ? String(child) : child?.props ? text(child.props) : '',
  ).join('')
  const trendSubtitle = () => view.all('p').find(p => text(p).includes('acrossProviders'))
  const pieSubtitle = () => view.all('p').find(p => text(p).includes('providersShort'))
  // The period picker rides in the heading's `action` slot, which the harness
  // does not descend into on its own.
  const periodButton = label => view.first('SectionHeading').action.props.children.map(button => button.props).find(b => b.children === label)
  // Let the read's catch/finally chain run out before the tree is read again.
  const flush = async action => {
    await act(async () => { action(); await new Promise(resolve => setTimeout(resolve, 0)) })
    await view.render()
  }
  return {
    ...view, workspace, notices, mountReads,
    periodButton,
    trendSubtitle,
    pieSubtitle,
    cards: () => view.first('dl').children.map(group => text(group.props.children[1].props)),
    busy: () => view.first('dl')['aria-busy'],
    // Both subtitles say so; one live region (the main chart's) announces it.
    loading: () => view.all('span').filter(span => span.role === 'status').length === 1
      && [trendSubtitle(), pieSubtitle()].every(p => text(p).endsWith('loading')),
    // Selects a period and returns the read the click issued.
    select: async label => {
      const before = reads.length
      await act(() => periodButton(label).onClick())
      return reads.slice(before)
    },
    // The shared snapshot is published for a period, as the gateway read does
    // right before it settles.
    land: async (period, analytics) => {
      Object.assign(workspace, { analyticsPeriod: period, analytics })
      await view.render()
    },
    settle: (...pending) => flush(() => pending.forEach(read => read.resolve(true))),
    fail: (read, error) => flush(() => read.reject(error)),
  }
}

test('the trends page labels the analytics it shows with the period it was read for', async t => {
  const view = await setup(t)
  await view.settle(...view.mountReads)
  assert.match(view.trendSubtitle().children[0], /^30d$/)
  assert.equal(view.pieSubtitle().children[0], '30d')
  assert.deepEqual(view.cards(), ['30', '30', '$30.00'])
  assert.equal(view.busy(), false)
  assert.equal(view.loading(), false)

  // Select 24 hours; the analytics read is still on its way.
  const [read] = await view.select('24h')
  assert.equal(view.periodButton('24h')['aria-pressed'], true)
  assert.equal(view.periodButton('30d')['aria-pressed'], false)
  // The previous numbers stay, labelled as the previous period and marked busy.
  assert.match(view.trendSubtitle().children[0], /^30d$/)
  assert.equal(view.pieSubtitle().children[0], '30d')
  assert.deepEqual(view.cards(), ['30', '30', '$30.00'])
  assert.equal(view.busy(), true)
  assert.equal(view.loading(), true)

  // A snapshot that lands for the old period changes nothing.
  await view.land('30 days', snapshot(31, 31_000_000))
  assert.match(view.trendSubtitle().children[0], /^30d$/)
  assert.equal(view.busy(), true)

  // The 24-hour read lands: label and numbers switch together.
  await view.land('24 hours', snapshot(2, 2_000_000))
  await view.settle(read)
  assert.match(view.trendSubtitle().children[0], /^24h$/)
  assert.equal(view.pieSubtitle().children[0], '24h')
  assert.deepEqual(view.cards(), ['2', '2', '$2.00'])
  assert.equal(view.busy(), false)
  assert.equal(view.loading(), false)
})

test('a failed read leaves the previous snapshot labelled as its own period, without a loading hint', async t => {
  const view = await setup(t)
  await view.settle(...view.mountReads)
  const [read] = await view.select('7d')
  assert.equal(view.busy(), true)
  assert.equal(view.loading(), true)
  await view.fail(read, new Error('gateway down'))
  assert.deepEqual(view.notices, ['gateway down'])
  assert.equal(view.periodButton('7d')['aria-pressed'], true)
  assert.match(view.trendSubtitle().children[0], /^30d$/)
  assert.equal(view.pieSubtitle().children[0], '30d')
  assert.deepEqual(view.cards(), ['30', '30', '$30.00'])
  assert.equal(view.busy(), false)
  assert.equal(view.loading(), false)
})

test('a snapshot left by another page is named, not relabelled as the selected period', async t => {
  // Arriving from an Overview set to "all time" that just refreshed: its manual
  // refresh reads the shared analytics for `all`, and that snapshot is what the
  // page shows until the trends read for 30 days lands. (A calendar period never
  // reaches the shared snapshot: the Overview maps it to 30 days there.)
  const view = await setup(t, 'all')
  assert.match(view.trendSubtitle().children[0], /^allTime$/)
  assert.equal(view.busy(), true)
  assert.equal(view.loading(), true)
  await view.land('30 days', snapshot(30, 30_000_000))
  await view.settle(...view.mountReads)
  assert.match(view.trendSubtitle().children[0], /^30d$/)
  assert.equal(view.busy(), false)
  assert.equal(view.loading(), false)
})

test('the first read has no snapshot yet and reads as busy', async t => {
  const view = await setup(t, '')
  assert.equal(view.periodButton('30d')['aria-pressed'], true)
  assert.match(view.trendSubtitle().children[0], /^30d$/)
  assert.equal(view.busy(), true)
  assert.equal(view.loading(), true)
  await view.land('30 days', snapshot(30, 30_000_000))
  await view.settle(...view.mountReads)
  assert.equal(view.busy(), false)
  assert.equal(view.loading(), false)
})
