import assert from 'node:assert/strict'
import test from 'node:test'
import { act } from 'react'
import { translations } from './i18n.ts'
import { mountView } from './test-view.js'

function model(name, id, enabled, keyCount) {
  return {
    model: name, base_model: name, metadata: null,
    channels: [{ provider_id: id, provider: String(id), group_id: 'free', enabled, key_count: keyCount, routes: [] }],
  }
}
const available = model('ready', 1, true, 1)
const disabled = model('paused', 2, false, 1)
const unconfigured = model('unused', 3, true, 0)

async function mount(t, models) {
  const workspace = {
    providers: [{ id: 2, name: 'Paused', enabled: false, modelsList: ['paused'] }],
    routes: [], channelGroups: [], settings: {},
  }
  const { all } = await mountView(t, './views/PlazaView.tsx', 'PlazaView', workspace, async () => ({ models }))
  const find = key => {
    const name = translations[key][0]
    return [...all('Toggle'), ...all('Dropdown'), ...all('input'), ...all('button')].find(props =>
      props.label === name || props['aria-label'] === name || [props.children].flat().includes(name))
  }
  return {
    find,
    click: name => act(async () => find(name).onClick()),
    change: (name, value) => act(async () => find(name).onChange(value)),
    cards: () => all('FamilyCard').map(card => card.family.base).sort(),
  }
}

test('the initial plaza view has no custom filters and clearing restores available models only', async t => {
  const { find, cards, click, change } = await mount(t, [available, disabled, unconfigured])
  assert.deepEqual(cards(), ['ready'])
  assert.equal(Boolean(find('clearFilters')), false)
  await change('plazaAvailableOnly')
  assert.deepEqual(cards(), ['paused', 'ready', 'unused'])
  await click('clearFilters')
  assert.equal(find('plazaAvailableOnly').checked, true)
  assert.deepEqual(cards(), ['ready'])
  assert.equal(Boolean(find('clearFilters')), false)
})

test('clearing a filtered plaza resets the search, selectors, switches and page', async t => {
  const models = Array.from({ length: 65 }, (_, i) => model(`ready-${i}`, 1, true, 1))
  const { find, click, change } = await mount(t, models)
  await change('plazaSearchModels', { target: { value: 'ready' } })
  await change('plazaModelKind', 'chat')
  await change('plazaAllProviders', '1')
  await change('allGroups', 'free')
  await click('nextPage')
  assert.equal(find('previousPage').disabled, false)
  await click('clearFilters')
  assert.equal(find('previousPage').disabled, true)
  assert.equal(find('plazaSearchModels').value, '')
  for (const name of ['plazaModelKind', 'plazaAllProviders', 'allGroups']) assert.equal(find(name).value, 'all')
  assert.equal(find('plazaAvailableOnly').checked, true)
  await change('plazaRoutableOnly')
  await click('clearFilters')
  assert.equal(find('plazaRoutableOnly').checked, false)
  assert.equal(Boolean(find('clearFilters')), false)
})

test('the empty plaza and provider tab still offer explicit access to unavailable models', async t => {
  const { find, cards, click } = await mount(t, [disabled, unconfigured])
  assert.deepEqual(cards(), [])
  assert.equal(Boolean(find('clearFilters')), false)
  await click('allModels')
  assert.deepEqual(cards(), ['paused', 'unused'])
  await click('clearFilters')
  assert.deepEqual(cards(), [])
  await click('plazaProvidersTab')
  await click('plazaViewModels')
  assert.equal(find('plazaAllProviders').value, '2')
  assert.equal(find('plazaAvailableOnly').checked, false)
  assert.deepEqual(cards(), ['paused'])
  await click('clearFilters')
  assert.equal(find('plazaAvailableOnly').checked, true)
  assert.deepEqual(cards(), [])
})
