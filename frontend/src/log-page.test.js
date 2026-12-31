import assert from 'node:assert/strict'
import test from 'node:test'
import { act, component } from './component-test.js'
import { logPageAfterRead } from './log-page.ts'
import { jsxRuntime, loadModule } from './react-probe.js'

const empty = { page: 2, total: null, has_more: false, items: [] }
const success = { data: empty, failed: false, loading: false, stale: false }

test('a fresh empty page steps back, but its cached copy lets a retry show new rows', () => {
  assert.equal(logPageAfterRead(2, null, success), 1)
  assert.equal(logPageAfterRead(2, null, { ...success, loading: true, stale: true }), 2)
  const fresh = { ...empty, items: [{ id: 'new' }] }
  assert.equal(logPageAfterRead(2, null, { ...success, data: fresh }), 2)
})

test('only a completed, successful read of the current page can move it back', () => {
  for (const state of [{ loading: true }, { failed: true }, { stale: true }, { data: undefined }]) {
    assert.equal(logPageAfterRead(2, null, { ...success, ...state }), 2)
  }
  assert.equal(logPageAfterRead(3, null, success), 3)
  assert.equal(logPageAfterRead(1, null, { ...success, data: { ...empty, page: 1 } }), 1)
})

test('an exact page count only clamps the page after a fresh read', () => {
  const read = { ...success, data: { ...empty, page: 4, total: 12 } }
  assert.equal(logPageAfterRead(4, 2, { ...read, stale: true }), 4)
  assert.equal(logPageAfterRead(4, 2, read), 2)
})

test('request key selection distinguishes duplicate names and scopes every page until cleared', async t => {
  let params
  const logPage = loadModule('./components/LogPage.tsx', {
    'react/jsx-runtime': jsxRuntime,
    '../workspace': { useTranslation: () => key => key },
    '../log-page.ts': { logPageAfterRead },
    '../use-live-read': { useLiveRead(url) {
      params = new URL(url, 'http://localhost').searchParams
      const row = { id: 'row', status: 'success', input_tokens: 1, output_tokens: 1, cost_micros: 0 }
      return { data: { page: Number(params.get('page')), total: null, has_more: true, items: [row] } }
    } },
  }, { URLSearchParams })
  const mount = component('./views/RequestsView.tsx', 'RequestsView')
  const { all } = await mount(t, {
    workspace: {
      requests: [], settings: {}, providers: [{ name: 'alpha' }],
      clientKeys: [{ id: 11, name: 'demo', enabled: true }, { id: 22, name: 'demo', enabled: false }],
    },
    modules: { '../components/LogPage': logPage },
  })
  const dropdown = label => all('Dropdown').find(item => item.label === label)
  const keys = () => dropdown('dashFilterByKeys')
  const next = () => act(() => all('button').find(item => item['aria-label'] === 'nextPage').onClick())
  assert.ok(keys(), 'missing client key filter')
  assert.deepEqual(keys().options, [
    { value: '', label: 'dashAllKeys' },
    { value: '11', label: '#11 demo' },
    { value: '22', label: '#22 demo' },
  ])
  assert.equal(params.has('key_id'), false)
  await act(() => {
    all('input').find(item => item['aria-label'] === 'searchRequests').onChange({ target: { value: ' demo_% ' } })
    dropdown('allStatuses').onChange('success')
    dropdown('allProviders').onChange('alpha')
  })
  await act(() => all('input').find(item => item.type === 'checkbox').onChange())
  await next()
  assert.equal(params.get('page'), '2')
  await act(() => keys().onChange('22'))
  assert.equal(params.get('page'), '1')
  assert.equal(params.get('key_id'), '22')
  await next()
  assert.deepEqual(Object.fromEntries(params), {
    page: '2', page_size: '8', search: 'demo_%', status: 'success', provider: 'alpha', provider_attempted: '1', key_id: '22',
  })
  await act(() => keys().onChange(''))
  assert.equal(params.has('key_id'), false)
  assert.equal(params.get('search'), 'demo_%')
  await act(() => keys().onChange('11'))
  await next()
  await act(() => all('button').find(item => item.children === 'clearFilters').onClick())
  assert.equal(keys().value, '')
  assert.deepEqual(Object.fromEntries(params), { page: '1', page_size: '8' })
})
