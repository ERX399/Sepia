import assert from 'node:assert/strict'
import test from 'node:test'
import * as displayFormat from './display-format.ts'
import { component } from './component-test.js'
import { jsxRuntime, loadModule } from './react-probe.js'
import { translate } from './translation.ts'
import { translations } from './i18n.ts'

// RequestDetails is a .tsx module the harness cannot require directly; load it
// through the same transpiler the react probe uses. The probe's loader answers
// unresolved ids with a stub, so its .tsx imports (model-brand) are provided.
const requestDetails = loadModule('./components/RequestDetails.tsx', {
  'react/jsx-runtime': jsxRuntime,
  './model-brand': loadModule('./model-brand.tsx', { 'react/jsx-runtime': jsxRuntime }),
  '../workspace': { useTranslation: () => (key) => key },
  '../analytics': { formatRequestDateTime: () => '' },
})

// A finished request with reasoning usage: the card's reasoning metric and the
// detail dialog read the same `reasoningTokens` count.
const request = {
  id: 'req-1', createdAt: '2026-12-31T12:00:00Z', time: '', model: 'm', requestedModel: 'm', provider: 'p',
  tokens: '500', inputTokens: 100, outputTokens: 400, latency: '1 ms', latencyMs: 1, status: 'success', key: 'k',
  cost: '$0.000000', route: 'r', clientIp: null, userAgent: null, reasoningEffort: 'high', originSite: '',
  privacy: null, firstByteMs: 1, cachedTokens: 0, cacheWriteTokens: 0, reasoningTokens: 256, protocol: 'openai',
  servedProtocol: null, hasBody: false, errors: [],
}

const language = (translateLanguage => ({
  useWorkspace: () => ({}),
  useTranslation: () => (key) => translate(translations, translateLanguage, key),
  useLocale: () => (translateLanguage === '简体中文' ? 'zh-CN' : 'en'),
}))

test('the Chinese card counts reasoning tokens as Token, not characters', async (t) => {
  const mount = component('./components/RequestLogCards.tsx', 'RequestLogCards')
  for (const [lang, expected] of [['简体中文', '思考 256 Token'], ['English', 'Reasoning 256 tokens']]) {
    const workspace = language(lang)
    // The harness's cleanup deletes globalThis.window while react-dom still
    // reads it during unmount; re-point window after each cleanup instead.
    const restoreWindow = () => Object.defineProperty(globalThis, 'window', {
      value: { getSelection: () => null, document: { activeElement: null }, HTMLIFrameElement: class {} },
      configurable: true, writable: true,
    })
    restoreWindow()
    const { all } = await mount(t, {
      workspace,
      props: {
        groups: [{ kind: 'row', row: request }], expandedGroups: new Set(), onToggleGroup() {}, onSelect() {},
        isDark: false,
      },
      modules: {
        '../workspace': workspace,
        '../display-format.ts': displayFormat,
        './RequestDetails': requestDetails,
        '../model-brand': loadModule('./model-brand.tsx', { 'react/jsx-runtime': jsxRuntime, 'lucide-react': new Proxy({}, { get: (_, name) => String(name) }) }),
      },
    })
    // The reasoning metric renders its count and unit as one text node.
    const metrics = all('span').map((node) => [node.children].flat(2).join(''))
    assert.ok(
      metrics.some((text) => text.includes(expected)),
      `expected a card metric containing "${expected}" in ${lang}, saw ${JSON.stringify(metrics)}`,
    )
    // The live char counter is a different metric and keeps its character unit.
    if (lang === '简体中文') {
      assert.ok(metrics.every((text) => !text.includes('思考 256字')), 'reasoning must not read as a character count')
    }
    // The next iteration's mount runs after this test's cleanup deleted window.
    t.after(restoreWindow)
  }
})

test('the reasoning unit differs from the live output character unit in every language', () => {
  for (const [lang, index] of [['English', 0], ['简体中文', 1], ['日本語', 2]]) {
    assert.notEqual(
      translations.logReasoningUnit[index], translations.logOutputCharsUnit[index],
      `${lang} must not label reasoning tokens with the character unit`,
    )
  }
})
