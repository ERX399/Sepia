// Central "China mode" display preference and the RMB / 万·亿 formatting helpers.
//
// China mode is a browser-local interface preference (like reducedMotion /
// compact): when on, monetary amounts are shown in RMB (USD × exchangeRate) as
// 元 / 万元 / 亿元 and count numbers use 万 / 亿 units; when off, the console
// keeps its existing `$` and K/M/B display. It only changes presentation — the
// stored `cost_micros` unit and every billing rule are untouched.
//
// The active preference lives in a module holder synced from workspace settings
// (see syncDisplayPrefs). Every formatter below takes an optional explicit
// `prefs` override so pure tests can exercise both modes without touching the
// holder; call sites omit it and read the active preference.

export const DEFAULT_EXCHANGE_RATE = 7.2

export type DisplayPrefs = {
  chinaMode: boolean
  exchangeRate: number
  locale: string
}

let active: DisplayPrefs = {
  chinaMode: false,
  exchangeRate: DEFAULT_EXCHANGE_RATE,
  locale: 'en',
}

/** A positive finite exchange rate, falling back to the default for bad input. */
export function normalizeExchangeRate(value: unknown): number {
  const rate = typeof value === 'number' ? value : Number(value)
  return Number.isFinite(rate) && rate > 0 ? rate : DEFAULT_EXCHANGE_RATE
}

/** Sync the active display preference from workspace settings (on every change). */
export function syncDisplayPrefs(prefs: {
  chinaMode?: boolean
  exchangeRate?: number
  locale?: string
}): void {
  active = {
    chinaMode: prefs.chinaMode === true,
    exchangeRate: normalizeExchangeRate(prefs.exchangeRate),
    locale: prefs.locale || 'en',
  }
}

/** The active display preference (read by formatters that take no override). */
export function displayPrefs(): DisplayPrefs {
  return active
}

/** The currency code the console labels amounts with in the active mode. */
export function currencyCode(prefs: DisplayPrefs = active): string {
  return prefs.chinaMode ? 'CNY' : 'USD'
}

/**
 * An RMB amount in Octopus `formatMoney` parity: 亿元 / 万元 above the matching
 * thresholds, otherwise 元 with two decimals. `usd` is the US-dollar amount.
 */
export function formatRmb(usd: number, prefs: DisplayPrefs = active): string {
  const raw = (Number.isFinite(usd) ? usd : 0) * prefs.exchangeRate
  if (raw >= 100_000_000) return `${(raw / 100_000_000).toFixed(2)} 亿元`
  if (raw >= 10_000) return `${(raw / 10_000).toFixed(2)} 万元`
  return `${raw.toFixed(2)} 元`
}

/**
 * A count in Octopus `formatCount` parity: 亿 / 万 above the matching
 * thresholds (千 is skipped), otherwise the locale-grouped integer.
 */
export function formatChinaCount(value: number, prefs: DisplayPrefs = active): string {
  const count = Number.isFinite(value) ? value : 0
  if (count >= 100_000_000) return `${(count / 100_000_000).toFixed(2)} 亿`
  if (count >= 10_000) return `${(count / 10_000).toFixed(2)} 万`
  return Math.round(count).toLocaleString(prefs.locale)
}

/**
 * A rate (tokens per minute and the like) in China mode: the same 亿 / 万
 * thresholds as `formatChinaCount`, otherwise at most two decimals. A rate
 * below one is a reading, not a count to round away (`0.25`, not `0`).
 */
export function formatChinaRate(value: number, prefs: DisplayPrefs = active): string {
  const rate = Number.isFinite(value) ? value : 0
  if (rate >= 100_000_000) return `${(rate / 100_000_000).toFixed(2)} 亿`
  if (rate >= 10_000) return `${(rate / 10_000).toFixed(2)} 万`
  return rate.toLocaleString(prefs.locale, { maximumFractionDigits: 2 })
}

/**
 * Convert a preformatted USD string (e.g. the request log's `$0.000123`) for
 * display: RMB in China mode, the original string otherwise. A non-numeric
 * string is returned unchanged.
 */
export function formatUsdString(cost: string, prefs: DisplayPrefs = active): string {
  const value = Number(cost.replace(/[$,\s]/g, ''))
  if (!Number.isFinite(value)) return cost
  return prefs.chinaMode ? formatRmb(value, prefs) : cost
}

/** The numeric cost in the display currency (USD dollars, or RMB yuan) for charts. */
export function costDisplayValue(micros: number, prefs: DisplayPrefs = active): number {
  const usd = micros / 1_000_000
  return prefs.chinaMode ? usd * prefs.exchangeRate : usd
}
