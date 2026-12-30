import { readFileSync } from 'node:fs'
import { Script } from 'node:vm'
import * as React from 'react'
import { createRoot } from 'react-dom/client'
import ts from 'typescript'

const scripts = new Map()

export function loadModule(file, modules, globals = {}) {
  if (!scripts.has(file)) {
    const { outputText } = ts.transpileModule(readFileSync(new URL(file, import.meta.url), 'utf8'), {
      compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX },
    })
    scripts.set(file, new Script(outputText, { filename: file }))
  }
  const exports = {}
  scripts.get(file).runInNewContext({
    exports, require: id => id === 'react' ? React : modules[id] ?? {},
    AbortController, Error, setTimeout, clearTimeout, ...globals,
  })
  return exports
}

// Run real hooks and effects, but inspect only the last committed return
// value of the probe. No DOM widgets or network services are required.
export async function mountProbe(t, read) {
  let current
  function Probe() {
    const value = read()
    React.useLayoutEffect(() => { current = value })
    return null
  }
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  globalThis.window = { HTMLIFrameElement: class {} }
  const root = createRoot({ nodeType: 1, tagName: 'DIV', addEventListener() {}, ownerDocument: { addEventListener() {} } })
  const render = () => React.act(async () => root.render(React.createElement(React.StrictMode, null, React.createElement(Probe))))
  const unmount = () => React.act(async () => root.unmount())
  t.after(async () => {
    await unmount()
    delete globalThis.window
    delete globalThis.IS_REACT_ACT_ENVIRONMENT
  })
  await render()
  return { current: () => current, render, unmount }
}
