import assert from 'node:assert/strict'
import test from 'node:test'
import { act, component } from './component-test.js'

const mount = component('./views/RoutingView.tsx', 'RoutingView')
const routes = ['A', 'B'].map((name, id) => ({
  id: id + 1, name, slug: name, active: true, patterns: [name], candidates: [],
}))
const result = model => ({ candidates: [{ provider_id: 1, model, result: { ok: true, latency_ms: 1 } }] })

async function setup(t, themeSkin = 'octopus') {
  const requests = []
  const workspace = {
    routes, settings: { themeSkin }, session: { can_edit: true }, requests: [],
    routeOverlays: new Map(), routeQueue: { sync() {} },
  }
  const view = await mount(t, {
    workspace,
    modules: { '../theme': { resolveThemeMode: () => 'dark', systemPrefersLight: () => false } },
    api: (path, { signal }) => {
      // Deliberately allow a response after abort.
      const request = Promise.withResolvers()
      requests.push({ ...request, signal, path })
      return request.promise
    },
  })
  const button = label => view.all('button').find(b => [b.children].flat().includes(label))
  const dialog = () => view.all('Modal').find(modal => modal.title === 'routeTestTitle')
  return {
    ...view, workspace, requests, dialog,
    run: index => act(() => view.first('RouteCards').onTest(routes[index])),
    close: () => act(dialog().onClose),
    startSelected: () => act(button('testRoute').onClick),
    retry: () => button('routeTestRerun'),
    error: () => view.all('p').find(p => p.className === 'route-test-error')?.children,
    running: () => view.all('p').some(p => p.className === 'route-test-running'),
    model: () => view.all('strong').find(s => s.className === 'mono')?.children.at(-1),
  }
}

for (const late of ['success', 'error']) {
  test('A ' + late + ' after B finishes cannot replace B or show an old error', async t => {
    const view = await setup(t)
    await view.run(0)
    await view.close()
    await view.run(1)
    const [a, b] = view.requests
    assert.equal(b.path, '/api/v1/routes/2/test')
    await act(() => b.resolve(result('current')))
    await act(() => late === 'success' ? a.resolve(result('old')) : a.reject(new Error('old')))
    assert.equal(view.model(), 'current')
    assert.equal(view.error(), undefined)
    assert.equal(view.retry().disabled, false)
    assert.ok(a.signal.aborted)
  })
}

test('a stale completion cannot end the spinner or enable rerun during another probe', async t => {
  const view = await setup(t)
  await view.run(0)
  await view.close()
  await view.run(1)
  const [a, b] = view.requests
  await act(() => a.resolve(result('old')))
  assert.ok(view.running())
  assert.ok(view.retry().disabled)
  assert.equal(view.model(), undefined)
  await act(() => b.reject(new Error('current')))
  assert.equal(view.error(), 'current')
  assert.equal(view.retry().disabled, false)
  await act(view.retry().onClick)
  assert.equal(view.error(), undefined)
  assert.ok(view.running())
  assert.equal(view.requests[2].path, b.path)
  await act(() => view.requests[2].resolve(result('retry')))
  assert.equal(view.model(), 'retry')
})

test('reopening the same route from the detail layout isolates both attempts', async t => {
  const view = await setup(t, 'sepia')
  await view.startSelected()
  await view.close()
  assert.equal(view.dialog(), undefined)
  await view.startSelected()
  const [first, second] = view.requests
  assert.equal(first.path, second.path)
  await act(() => first.reject(new Error('old')))
  assert.equal(view.error(), undefined)
  assert.ok(view.retry().disabled)
  await act(() => second.resolve(result('current')))
  assert.equal(view.model(), 'current')
})

test('a new probe directly supersedes the last one and unmount aborts the current one', async t => {
  const view = await setup(t)
  await view.run(0)
  await view.run(1)
  const [a, b] = view.requests
  assert.ok(a.signal?.aborted)
  assert.equal(b.signal.aborted, false)
  await view.unmount()
  assert.ok(b.signal.aborted)
  await act(() => b.resolve(result('late')))
})

test('losing edit access retires a test and restoring access leaves the dialog closed', async t => {
  const view = await setup(t)
  await view.run(0)
  view.workspace.session.can_edit = false
  await view.render()
  await act(() => view.requests[0].resolve(result('old')))
  view.workspace.session.can_edit = true
  await view.render()
  assert.equal(Boolean(view.dialog()), false)
  assert.ok(view.requests[0].signal.aborted)
})
