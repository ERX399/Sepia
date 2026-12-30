import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { compileFunction, runInNewContext } from 'node:vm'
import * as React from 'react'
import { createRoot } from 'react-dom/client'
import ts from 'typescript'

const compiled = new Map()

// Run the real component and hooks. Replace presentation elements with probes
// that expose committed event handlers without needing a browser or a DOM.
export function componentTest(t, workspace, modules) {
  const nodes = new Set()
  function Probe({ tag, props }) {
    const { children, action, leading, open } = props
    React.useLayoutEffect(() => {
      const node = {
        tag, open, label: props['aria-label'] ?? props.label,
        className: props.className, disabled: props.disabled,
        text: typeof children === 'string' ? children : undefined,
        value: props.label === 'channelName' ? props.value : undefined,
      }
      for (const [name, handler] of Object.entries(props)) {
        if (name.startsWith('on') && typeof handler === 'function') node[name] = handler
      }
      nodes.add(node)
      return () => nodes.delete(node)
    })
    return tag === 'Modal' && !open ? null : React.Children.toArray([action, leading, children]).filter(React.isValidElement)
  }
  function jsx(tag, props, key) {
    if (tag === React.Fragment) return React.Children.toArray(props.children).filter(React.isValidElement)
    return typeof tag === 'string'
      ? React.createElement(Probe, { tag, props, key })
      : React.createElement(tag, { ...props, key })
  }

  const window = {
    HTMLIFrameElement: class {}, location: { hash: '' }, addEventListener() {}, removeEventListener() {},
    setTimeout, clearTimeout,
  }
  const presentation = new Proxy({}, { get: (_, name) => name })
  const imports = {
    react: React,
    'react/jsx-runtime': { jsx, jsxs: jsx, Fragment: React.Fragment },
    workspace: {
      useWorkspace: () => workspace, useLocale: () => 'en',
      useTranslation: () => (key, values) => values?.name ? key + '-' + values.name : key,
      protocolOf: provider => provider.type, openAIEndpointPolicies: { openai: 'openai' },
    },
    ...modules,
  }
  function load(file) {
    if (!compiled.has(file)) {
      const source = readFileSync(new URL(file, import.meta.url), 'utf8')
      compiled.set(file, ts.transpileModule(source, {
        fileName: file,
        compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX },
      }).outputText)
    }
    const exports = {}
    runInNewContext(compiled.get(file), {
      exports, window, Error, DOMException, AbortController, URL,
      require: id => imports[id] ?? imports[id.split('/').at(-1)] ?? presentation,
    }, { filename: file })
    return exports
  }

  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  globalThis.window = window
  const root = createRoot({ nodeType: 1, tagName: 'DIV', addEventListener() {}, ownerDocument: { addEventListener() {} } })
  t.after(async () => {
    await React.act(async () => root.unmount())
    delete globalThis.window
    delete globalThis.IS_REACT_ACT_ENVIRONMENT
  })
  const all = tag => Array.from(nodes).filter(node => node.tag === tag)
  const one = (tag, match = () => true) => {
    const matches = all(tag).filter(match)
    assert.equal(matches.length, 1, 'expected one ' + tag)
    return matches[0]
  }
  const render = (Component, props, strict = false) => React.act(async () => {
    const element = Component ? React.createElement(Component, props) : null
    root.render(strict ? React.createElement(React.StrictMode, null, element) : element)
  })
  return { load, imports, render, one, all }
}

// A second harness: keep React's hooks, commits and cleanup, but leave child
// components as elements so tests can drive the latest handlers without a browser.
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
