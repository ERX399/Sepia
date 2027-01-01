import assert from 'node:assert/strict'
import test from 'node:test'
import * as React from 'react'
import * as analytics from './analytics.ts'
import * as api from './api.ts'
import * as displayFormat from './display-format.ts'
import * as overviewDashboard from './overview-dashboard.ts'
import * as overviewHeatmap from './overview-heatmap.ts'
import * as overviewTiers from './overview-tiers.ts'
import * as readCache from './read-cache.ts'
import * as usage from './usage.ts'
import { jsxRuntime, loadModule, mountProbe, nodes } from './react-probe.js'
import { OVERVIEW_PREFS_KEY } from './overview-dashboard.ts'

const byName = new Proxy({}, { get: (_, name) => String(name) })

// The real page with its reads parked: every window read stays pending and the
// debounce timers never fire, so only the toolbar's own state moves.
async function setup(t) {
  const store = new Map()
  const localStorage = { getItem: key => store.get(key) ?? null, setItem: (key, value) => { store.set(key, value) } }
  const exports = loadModule('./views/OverviewView.tsx', {
    'react/jsx-runtime': jsxRuntime,
    'lucide-react': byName,
    '../use-live-read': { useLiveRead: () => ({ data: undefined, failed: false, loading: true, stale: false }) },
    '../workspace': {
      useWorkspace: () => ({
        analytics: {}, analyticsPeriod: '7 days', clientKeys: [], requests: [], refresh: async () => true,
        settings: { deployment: 'local', host: 'localhost', port: '3000', protocol: 'http' }, session: {},
      }),
      useTranslation: () => key => key,
    },
    '../gateway': { gatewayUrl: () => 'http://localhost:3000' },
    '../api': { ...api, api: () => new Promise(() => {}) },
    '../read-cache.ts': readCache,
    '../overview-tiers.ts': overviewTiers,
    '../display-format.ts': displayFormat,
    '../analytics': analytics,
    '../overview-dashboard': overviewDashboard,
    '../overview-heatmap': overviewHeatmap,
    '../usage': usage,
    '../components/Provider': { CopyButton: 'CopyButton' },
    '../components/UI': { SectionHeading: 'SectionHeading', StatusDot: 'StatusDot' },
    '../components/Dropdown': { Dropdown: 'Dropdown' },
    '../components/OverviewBoard': { OverviewBoard: 'OverviewBoard' },
    '../components/OverviewTiles': { OverviewTile: 'OverviewTile' },
    '../components/OverviewModels': {
      OverviewModelTrend: 'OverviewModelTrend', OverviewModelUsage: 'OverviewModelUsage', OverviewModelsProvider: 'OverviewModelsProvider',
    },
    '../components/OverviewKeyQuotas': { OverviewKeyQuotas: 'OverviewKeyQuotas' },
    '../components/OverviewProvidersList': { OverviewProvidersList: 'OverviewProvidersList' },
    '../components/OverviewRouting': { OverviewRouting: 'OverviewRouting' },
    '../components/OverviewTokenHeatmap': { OverviewTokenHeatmap: 'OverviewTokenHeatmap' },
    '../components/OverviewReceipt': { OverviewReceipt: 'OverviewReceipt' },
  }, {
    // The page's own timers and storage live on the window its module sees.
    window: { setTimeout: () => 1, clearTimeout() {}, localStorage },
    document: { visibilityState: 'visible', addEventListener() {}, removeEventListener() {} },
  })
  const probe = await mountProbe(t, () => exports.OverviewView({ providers: [], navigate() {}, onAdd() {}, onNotify() {} }))
  // The preference helpers run in this realm, where the probe owns `window`.
  globalThis.window.localStorage = localStorage
  await probe.render()
  const find = (type, match = () => true) => nodes(probe.current()).find(node => node.type === type && match(node.props))
  const rerender = async run => { await React.act(async () => { run() }); await probe.render() }
  const periodPicker = () => find('Dropdown', props => props.label === 'analyticsPeriod')
  const form = () => find('form')
  const inputs = () => nodes(form()).filter(node => node.type === 'input')
  const select = value => rerender(() => periodPicker().props.onChange(value))
  const apply = (from, to) => rerender(() => {
    inputs()[0].props.onChange({ target: { value: from } })
    inputs()[1].props.onChange({ target: { value: to } })
  })
  const submit = () => rerender(() => form().props.onSubmit({ preventDefault() {} }))
  return {
    periodPicker, form, inputs, select, apply, submit,
    saved: () => JSON.parse(store.get(OVERVIEW_PREFS_KEY) ?? 'null'),
    cancel: () => rerender(() => nodes(form()).find(node => node.type === 'button' && [node.props.children].flat().includes('cancel')).props.onClick()),
    // Saves a custom range the way an operator does, so a later reopen has one.
    saveCustomRange: async (from, to) => { await select('custom'); await apply(from, to); await submit() },
  }
}

test('reopening the custom range and cancelling keeps the period in use', async t => {
  const view = await setup(t)
  assert.equal(view.periodPicker().props.value, '30 days')
  await view.saveCustomRange('2026-12-01T00:00', '2026-12-15T00:00')
  assert.equal(view.periodPicker().props.value, 'custom')
  const savedRange = view.saved().range

  // Switch to the last 7 days, then open the custom form again and cancel.
  await view.select('7 days')
  assert.equal(view.periodPicker().props.value, '7 days')
  assert.equal(view.saved().period, '7 days')
  await view.select('custom')
  // The form is prefilled with the stored bounds; the period has not moved.
  assert.ok(view.form(), 'expected the custom range form to open')
  assert.deepEqual(view.inputs().map(node => node.props.value), ['2026-12-01T00:00', '2026-12-15T00:00'])
  assert.equal(view.periodPicker().props.value, '7 days')
  await view.cancel()
  assert.equal(view.form(), undefined)
  assert.equal(view.periodPicker().props.value, '7 days')
  assert.equal(view.saved().period, '7 days')
  assert.deepEqual(view.saved().range, savedRange)
})

test('applying the form is what switches to the custom period', async t => {
  const view = await setup(t)
  await view.select('custom')
  assert.equal(view.periodPicker().props.value, '30 days')
  await view.apply('2026-12-10T00:00', '2026-12-12T00:00')
  await view.submit()
  assert.equal(view.form(), undefined)
  assert.equal(view.periodPicker().props.value, 'custom')
  assert.equal(view.saved().period, 'custom')
  assert.deepEqual(view.saved().range, { from: '2026-12-10T00:00:00.000Z', to: '2026-12-12T00:00:00.000Z' })
})

test('an invalid range keeps the form open without changing the period', async t => {
  const view = await setup(t)
  await view.select('custom')
  await view.apply('2026-12-12T00:00', '2026-12-10T00:00')
  await view.submit()
  assert.ok(view.form())
  assert.ok(nodes(view.form()).some(node => node.props.role === 'alert'))
  assert.equal(view.periodPicker().props.value, '30 days')
  // Nothing was saved: the preferences only change once a period is applied.
  assert.notEqual(view.saved()?.period, 'custom')
})
