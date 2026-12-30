import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import { compileFunction } from 'node:vm'
import ts from 'typescript'
import * as plaza from './model-plaza.ts'
import { compileNormalizeRules } from './model-normalize.ts'

// Keep the view mounted across catalog refreshes. Testing only paginateFamilies
// would miss a stale page that reappears when the catalog grows again.
const source = readFileSync(new URL('./views/PlazaView.tsx', import.meta.url), 'utf8')
const { outputText } = ts.transpileModule(source, {
  fileName: 'PlazaView.tsx',
  compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022, jsx: ts.JsxEmit.ReactJSX },
})
const mount = compileFunction(outputText, ['exports', 'require'])

function mountPlaza() {
  const state = []
  let index, models, page
  const jsx = (type, props) => {
    if (props.family) page.cards.push(props.family.base)
    if (type === 'button' && props['aria-label']) page[props['aria-label']] = props
    if (type === 'strong') page.message = props.children
  }
  const modules = {
    'react/jsx-runtime': { jsx, jsxs: jsx },
    react: {
      useState(initial) {
        const slot = index++
        if (!(slot in state)) state[slot] = initial
        return [state[slot], (next) => { state[slot] = typeof next === 'function' ? next(state[slot]) : next }]
      },
      useEffect: (effect) => effect(),
      useLayoutEffect: (effect) => effect(),
      useMemo: (compute) => compute(),
      useCallback: (callback) => callback,
      useRef: (current) => ({ current }),
    },
    '../workspace': {
      useWorkspace: () => ({ providers: [], routes: [], settings: {}, channelGroups: [] }),
      useTranslation: () => (id) => id,
      useLocale: () => 'en',
    },
    '../components/UI': { useIsDarkSurface: () => false },
    '../model-plaza': plaza,
    '../model-normalize': { compileNormalizeRules },
    '../api': { api: async () => ({ models }) },
  }
  const exports = {}
  mount(exports, (id) => modules[id] ?? {})
  const render = () => {
    index = 0
    page = { cards: [] }
    exports.PlazaView()
    return page
  }
  const load = async (count, available = count) => {
    models = Array.from({ length: count }, (_, i) => ({
      model: `model-${String(i).padStart(3, '0')}`, metadata: null,
      channels: [{ provider_id: 1, provider: 'alpha', enabled: i < available, key_count: 1, routes: [] }],
    }))
    render()
    await Promise.resolve()
    return render()
  }
  return { render, load }
}

for (const [scenario, count, available, cards, message] of [
  ['the last page disappears', 50, 50, ['model-048', 'model-049']],
  ['only one page remains', 1, 1, ['model-000']],
  ['the catalog empties', 0, 0, [], 'noProvidersYet'],
  ['the availability filter hides every model', 100, 0, [], 'plazaEmpty'],
]) {
  test(`Plaza remembers the corrected page after ${scenario}`, async () => {
    const { render, load } = mountPlaza()
    const first = await load(100)
    assert.equal(first.previousPage.disabled, true)
    first.nextPage.onClick()
    const second = render()
    assert.equal(second.cards[0], 'model-048')
    second.nextPage.onClick()
    const last = render()
    assert.equal(last.cards[0], 'model-096')
    assert.equal(last.nextPage.disabled, true)

    const shrunk = await load(count, available)
    assert.deepEqual(shrunk.cards, cards)
    if (available > 48) assert.equal(shrunk.nextPage.disabled, true)
    else assert.equal(shrunk.nextPage, undefined)
    if (message) assert.equal(shrunk.message, message)

    const restored = await load(100)
    assert.equal(restored.cards[0], available > 48 ? 'model-048' : 'model-000')
    assert.equal(restored.previousPage.disabled, available <= 48)
    if (available > 48) restored.previousPage.onClick()
    assert.equal(render().cards[0], 'model-000')
  })
}
