import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { compileFunction } from 'node:vm'
import * as React from 'react'
import { createRoot } from 'react-dom/client'
import ts from 'typescript'

const require = createRequire(import.meta.url)
const ui = new Proxy({}, { get: (_, name) => name })
const translate = (id, args) => args?.name ?? id

// Keep React's hooks, commits and cleanup, but leave child components as
// elements so tests can drive the latest handlers without a browser.
export function component(path, name) {
  const { outputText } = ts.transpileModule(readFileSync(new URL(path, import.meta.url), 'utf8'), {
    fileName: path,
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022, jsx: ts.JsxEmit.ReactJSX },
  })
  const load = compileFunction(outputText, ['exports', 'require'])
  return async (t, { api, workspace, props = {}, modules = {} }) => {
    const exports = {}
    load(exports, id => {
      if (id in modules) return modules[id]
      if (id === '../api') return { ...require('./api.ts'), api }
      if (id === '../workspace') return { useWorkspace: () => workspace, useTranslation: () => translate }
      if (id.startsWith('../components/') || id === './UI' || id === './Dropdown') return ui
      return require(id.startsWith('../') ? id.slice(1) + '.ts' : id)
    })

    let tree
    function Probe(props) {
      const current = exports[name](props)
      React.useLayoutEffect(() => { tree = current })
      return null
    }

    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    globalThis.window = { HTMLIFrameElement: class {} }
    const root = createRoot({ nodeType: 1, tagName: 'DIV', addEventListener() {}, ownerDocument: { addEventListener() {} } })
    const render = (next = props) => act(() => root.render(React.createElement(React.StrictMode, null, React.createElement(Probe, next))))
    const unmount = () => act(() => root.unmount())
    t.after(async () => {
      await unmount()
      delete globalThis.window
      delete globalThis.IS_REACT_ACT_ENVIRONMENT
    })
    await render()
    return { render, unmount, all: type => find(tree, type), first: type => find(tree, type)[0] }
  }
}

function find(node, type) {
  if (Array.isArray(node)) return node.flatMap(item => find(item, type))
  if (!node?.props || (node.type === 'Modal' && !node.props.open)) return []
  return [...(node.type === type ? [node.props] : []), ...find(node.props.children, type)]
}

export const act = fn => React.act(async () => { fn() })
export const tick = (t, ms) => act(() => t.mock.timers.tick(ms))
