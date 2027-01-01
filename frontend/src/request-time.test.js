import assert from 'node:assert/strict'
import test from 'node:test'
import { component } from './component-test.js'
import { formatRequestDateTime } from './analytics.ts'
import * as displayFormat from './display-format.ts'
import { groupUnsuccessfulRequests } from './request-groups.ts'

const workspace = {
  useWorkspace: () => ({}),
  useTranslation: () => (key) => key,
  useLocale: () => 'en-US',
}
// The harness resolves extensionless imports itself; this one names its file.
const modules = { '../workspace': workspace, '../display-format.ts': displayFormat }

const request = {
  id: 'req-1', createdAt: '2025-12-31T12:00:00Z', time: '', model: 'm', requestedModel: 'm', provider: 'p',
  tokens: '1', inputTokens: 1, outputTokens: 0, latency: '1 ms', latencyMs: 1, status: 'success', key: 'k',
  cost: '$0.000000', route: 'r', clientIp: null, userAgent: null, reasoningEffort: null, originSite: '',
  privacy: null, firstByteMs: 1, cachedTokens: 0, cacheWriteTokens: 0, reasoningTokens: 0, protocol: 'openai',
  servedProtocol: null, hasBody: false, errors: [],
}

test('the full request date prints the year and the compact date leaves it out', () => {
  // Retention allows years of records: without the year, these two read the same.
  const old = '2025-12-31T12:00:00Z'
  const recent = '2026-12-31T12:00:00Z'
  for (const [locale, zone, full, compact] of [
    ['zh-CN', 'Asia/Shanghai', '2025/12/31 20:00:00', '12/31 20:00:00'],
    ['en-US', 'UTC', '12/31/2025 12:00:00', '12/31 12:00:00'],
  ]) {
    assert.equal(formatRequestDateTime(old, locale, zone, { year: true }), full)
    assert.equal(formatRequestDateTime(old, locale, zone), compact)
    assert.equal(formatRequestDateTime(recent, locale, zone), compact)
    assert.notEqual(formatRequestDateTime(recent, locale, zone, { year: true }), full)
  }
  assert.equal(formatRequestDateTime('not a date', 'en-US', undefined, { year: true }), 'not a date')
})

test('the request detail prints the time with its year', async (t) => {
  const mount = component('./components/RequestDetails.tsx', 'RequestDetails')
  const { all } = await mount(t, { workspace, props: { request }, modules })
  const time = all('dd').find((cell) => typeof cell.children === 'string' && cell.children.includes(':'))
  const full = formatRequestDateTime(request.createdAt, 'en-US', undefined, { year: true })
  assert.ok(full.includes('2025'), 'expected the full date to carry the year')
  assert.equal(time?.children, full)
})

test('the request list keeps the compact time and carries the full date as a tooltip', async (t) => {
  const mount = component('./views/RequestsView.tsx', 'RequestsTable')
  const { all } = await mount(t, {
    workspace,
    props: { groups: groupUnsuccessfulRequests([request]), expandedGroups: new Set(), onSelect() {} },
    modules,
  })
  const cell = all('td').find((node) => node.className?.includes('request-time'))
  const compact = formatRequestDateTime(request.createdAt, 'en-US')
  assert.equal(cell?.children, compact)
  assert.equal(compact.includes('2025'), false)
  assert.equal(cell?.title, formatRequestDateTime(request.createdAt, 'en-US', undefined, { year: true }))
})
