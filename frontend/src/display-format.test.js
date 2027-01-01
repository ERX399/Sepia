import assert from 'node:assert/strict'
import test from 'node:test'

import {
  DEFAULT_EXCHANGE_RATE,
  costDisplayValue,
  currencyCode,
  displayPrefs,
  formatChinaCount,
  formatChinaRate,
  formatRmb,
  formatUsdString,
  normalizeExchangeRate,
  syncDisplayPrefs,
} from './display-format.ts'
import { formatCostMicros, formatCount } from './usage.ts'
import { formatFull, formatPerRequest, formatRateCompact, formatTokensCompact } from './overview-dashboard.ts'
import {
  channelPriceDraft, channelPriceInput, channelPriceRange, formatContext, formatPrice, formatReferencePrice, formatUsdPrice,
} from './model-plaza.ts'
import { buildReceiptSheet } from './overview-receipt.ts'

const zh = { chinaMode: true, exchangeRate: 7.2, locale: 'zh-CN' }
const usd = { chinaMode: false, exchangeRate: 7.2, locale: 'en' }

test('normalizeExchangeRate keeps a positive finite rate and falls back otherwise', () => {
  assert.equal(normalizeExchangeRate(6.5), 6.5)
  assert.equal(normalizeExchangeRate('7.2'), 7.2)
  assert.equal(normalizeExchangeRate(0), DEFAULT_EXCHANGE_RATE)
  assert.equal(normalizeExchangeRate(-3), DEFAULT_EXCHANGE_RATE)
  assert.equal(normalizeExchangeRate(NaN), DEFAULT_EXCHANGE_RATE)
  assert.equal(normalizeExchangeRate('abc'), DEFAULT_EXCHANGE_RATE)
})

test('formatRmb converts USD to 元 / 万元 / 亿元 at the exchange rate', () => {
  assert.equal(formatRmb(10, zh), '72.00 元')
  assert.equal(formatRmb(2000, zh), '1.44 万元')
  assert.equal(formatRmb(20_000_000, zh), '1.44 亿元')
  assert.equal(formatRmb(10, { ...zh, exchangeRate: 6 }), '60.00 元')
})

test('formatChinaCount uses 万 / 亿 and skips 千', () => {
  assert.equal(formatChinaCount(1234, zh), (1234).toLocaleString('zh-CN'))
  assert.equal(formatChinaCount(12_345, zh), '1.23 万')
  assert.equal(formatChinaCount(123_456_789, zh), '1.23 亿')
})

test('formatChinaRate keeps two decimals below 万 and the 万 / 亿 units above', () => {
  // 360 tokens over a day is 0.25 per minute; rounding it to a count prints 0.
  assert.equal(formatChinaRate(0.25, zh), '0.25')
  assert.equal(formatChinaRate(0.75, zh), '0.75')
  assert.equal(formatChinaRate(1, zh), '1')
  assert.equal(formatChinaRate(3958.504, zh), '3,958.5')
  assert.equal(formatChinaRate(12_345, zh), '1.23 万')
  assert.equal(formatChinaRate(123_456_789, zh), '1.23 亿')
  assert.equal(formatChinaRate(1234.5, { ...zh, locale: 'en' }), '1,234.5')
  assert.equal(formatChinaRate(Number.NaN, zh), '0')
})

test('formatRateCompact switches on China mode without rounding a sub-unit rate away', () => {
  assert.equal(formatRateCompact(0.25, zh), '0.25')
  assert.equal(formatRateCompact(0.75, zh), '0.75')
  assert.equal(formatRateCompact(3958, zh), '3,958')
  assert.equal(formatRateCompact(12_345, zh), '1.23 万')
  assert.equal(formatRateCompact(0.25, usd), '0.25')
  assert.equal(formatRateCompact(3958, usd), '3.96K')
  assert.equal(formatRateCompact(null, zh), '—')
  assert.equal(formatRateCompact(Number.POSITIVE_INFINITY, zh), '—')
})

test('formatCostMicros and formatCount switch on China mode', () => {
  assert.equal(formatCostMicros(10_000_000, zh), '72.00 元')
  assert.equal(formatCostMicros(10_000_000, usd), '$10.00')
  assert.equal(formatCount(12_345, 'zh-CN', zh), '1.23 万')
  assert.equal(formatCount(12_345, 'en', usd), (12345).toLocaleString('en'))
})

test('dashboard compact and per-request formatters switch on China mode', () => {
  assert.equal(formatTokensCompact(1_234_567, zh), '123.46 万')
  assert.equal(formatTokensCompact(1_234_567, usd), '1.2M')
  assert.equal(formatPerRequest(10_000_000, zh), '72.00 元')
  assert.equal(formatPerRequest(10_000_000, usd), '$10.00')
  assert.equal(formatFull(12_345, zh), (12345).toLocaleString('zh-CN'))
})

test('plaza prices and context switch on China mode', () => {
  assert.equal(formatPrice(3_000_000, zh), '¥21.6')
  assert.equal(formatPrice(3_000_000, usd), '$3.00')
  assert.equal(formatContext(128_000, zh), '12.80 万')
  assert.equal(formatContext(128_000, usd), '128K')
})

test('a plaza price below the printed RMB precision never prints as ¥0', (t) => {
  // $0.000001 per million is ¥0.0000072 at 7.2: above the free-channel price,
  // below the fourth decimal.
  assert.equal(formatPrice(1, zh), '<¥0.0001')
  assert.equal(formatPrice(6, zh), '<¥0.0001')
  assert.equal(formatPrice(7, zh), '¥0.0001')
  assert.equal(formatPrice(0, zh), '¥0')
  assert.equal(formatPrice(null, zh), '—')
  // The USD side prints every digit, so it needs no bound.
  assert.equal(formatPrice(1, usd), '$0.000001')
  // The channel range reads the active preference.
  const previous = displayPrefs()
  t.after(() => syncDisplayPrefs(previous))
  syncDisplayPrefs(zh)
  const channels = [{ inputPriceMicros: 1 }, { inputPriceMicros: 1 }]
  assert.equal(channelPriceRange(channels, 'inputPriceMicros'), '<¥0.0001')
  syncDisplayPrefs(usd)
  assert.equal(channelPriceRange(channels, 'inputPriceMicros'), '$0.000001')
})

test('plaza reference prices follow the display currency while editing stays in USD', (t) => {
  const previous = displayPrefs()
  t.after(() => syncDisplayPrefs(previous))
  const channel = { inputPriceMicros: 3_000_000, outputPriceMicros: 6_000_000 }
  for (const [prefs, currency, reference] of [[zh, 'CNY', '¥21.6'], [usd, 'USD', '$3.00']]) {
    syncDisplayPrefs(prefs)
    assert.equal(currencyCode(), currency)
    assert.equal(formatReferencePrice(3000), reference)
    assert.equal(formatUsdPrice(channel.inputPriceMicros), '$3.00')
    assert.equal(formatUsdPrice(null), '—')
    const draft = channelPriceDraft(channel)
    assert.equal(draft.input, '3')
    assert.equal(channelPriceInput(1, 'demo', draft).input_price_micros, channel.inputPriceMicros)
  }
})

test('formatUsdString and costDisplayValue convert only in China mode', () => {
  assert.equal(formatUsdString('$10.000000', zh), '72.00 元')
  assert.equal(formatUsdString('$10.000000', usd), '$10.000000')
  assert.equal(formatUsdString('n/a', zh), 'n/a')
  assert.equal(costDisplayValue(10_000_000, zh), 72)
  assert.equal(costDisplayValue(10_000_000, usd), 10)
  assert.equal(currencyCode(zh), 'CNY')
  assert.equal(currencyCode(usd), 'USD')
})

test('the active holder drives formatters that take no override', () => {
  syncDisplayPrefs({ chinaMode: true, exchangeRate: 7.2, locale: 'zh-CN' })
  try {
    assert.equal(displayPrefs().chinaMode, true)
    assert.equal(formatCostMicros(10_000_000), '72.00 元')
    assert.equal(formatCount(12_345, 'zh-CN'), '1.23 万')
  } finally {
    syncDisplayPrefs({ chinaMode: false, exchangeRate: 7.2, locale: 'en' })
  }
  assert.equal(formatCostMicros(10_000_000), '$10.00')
})

test('the receipt names CNY and prints RMB in China mode', () => {
  const t = (key, values) => {
    let text = key
    for (const [name, value] of Object.entries(values ?? {})) text += `:${name}=${value}`
    return text
  }
  const input = {
    periodLabel: '24 hours', from: 0, to: 1, requests: 1, successful: 1, failed: 0,
    costMicros: 10_000_000, costPerRequestMicros: 10_000_000, latencyMs: 1, firstByteMs: 1,
    costChange: 0, tokens: { total: 12_345, input: 1, output: 1, reasoning: 0, cacheRead: 0 },
    cacheRate: 0, keys: [], models: [],
  }
  syncDisplayPrefs({ chinaMode: true, exchangeRate: 7.2, locale: 'zh-CN' })
  try {
    const sheet = buildReceiptSheet(input, t, 0)
    assert.equal(sheet.total, '72.00 元')
    assert.match(sheet.totalNote, /currency=CNY/)
  } finally {
    syncDisplayPrefs({ chinaMode: false, exchangeRate: 7.2, locale: 'en' })
  }
  assert.match(buildReceiptSheet(input, t, 0).totalNote, /currency=USD/)
})
