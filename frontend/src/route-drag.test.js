import assert from 'node:assert/strict'
import test from 'node:test'
import { act } from 'react'
import { mapRoute, routeInput } from './api.ts'
import * as management from './management-list.ts'
import * as display from './route-display.ts'
import * as rewrite from './rewrite.ts'
import * as strategy from './route-strategy.ts'
import { RouteUpdateQueue } from './route-persist.ts'
import { componentTest } from './component-test.js'

const providers = ['A', 'B', 'C', 'hidden'].map((name, i) => ({ id: i + 1, name, enabled: true }))
function route(ids = [1, 2, 3], id = 10) {
  return mapRoute({
    id, name: 'r' + id, enabled: true, strategy: 'weighted', patterns: [],
    candidates: ids.map(provider => [provider, 'same-model']), weights: ids.map(n => n * 10),
  }, providers)
}

async function mount(t, layout, routes = [route()]) {
  const writes = [], notices = []
  const queue = new RouteUpdateQueue({
    save: async next => { writes.push(next) },
    reload: async () => {},
  })
  const workspace = {
    routes, providers, requests: [], routeOverlays: new Map(), routeQueue: queue,
    session: { can_edit: true }, settings: { themeSkin: layout }, notify: message => notices.push(message),
  }
  const ui = componentTest(t, workspace, {
    rewrite, 'route-display': display, 'route-strategy': strategy, 'management-list': management,
    theme: { resolveThemeMode: () => 'light', systemPrefersLight: () => true },
  })
  ui.imports['use-route-candidate-drag'] = ui.load('use-route-candidate-drag.ts')
  ui.imports.RouteChain = ui.load('components/RouteChain.tsx')
  ui.imports.RouteCards = ui.load('components/RouteCards.tsx')
  const { RoutingView } = ui.load('views/RoutingView.tsx')
  const refresh = async next => {
    workspace.routes = next
    await ui.render(RoutingView, {}, true)
  }
  await refresh(routes)
  const cards = layout === 'octopus'
  if (cards) {
    for (const header of ui.all('div').filter(node => node.className === 'route-card-head')) {
      await act(async () => header.onClick())
    }
  }
  const data = new Map()
  const event = {
    preventDefault() {},
    dataTransfer: { setData: (key, value) => data.set(key, value), getData: key => data.get(key) ?? '' },
  }
  const grip = i => ui.all(cards ? 'span' : 'div').filter(node => node.onDragStart)[i]
  const start = (i = 0) => act(async () => grip(i).onDragStart(event))
  const drop = (i = 2) => act(async () => {
    ui.all(cards ? 'li' : 'div').filter(node => node.onDrop)[i].onDrop(event)
    await queue.whenIdle()
  })
  return { ...ui, writes, notices, refresh, start, drop, grip, event, queue }
}

for (const layout of ['chain', 'octopus']) {
  test(layout + ' rejects positional IDs reused by a refresh during drag', async t => {
    const ui = await mount(t, layout)
    await ui.start()
    await ui.refresh([route([2, 1, 3])])
    await ui.drop()
    assert.deepEqual(ui.writes.map(r => r.candidates.map(c => c.provider)), [])
    assert.deepEqual(ui.notices, ['routeDragInvalid'])
  })

  test(layout + ' keeps hidden candidates and weights on a content-identical refresh', async t => {
    const withHidden = () => {
      const next = route([1, 4, 2, 3])
      next.candidates[1].enabled = false
      return next
    }
    const ui = await mount(t, layout, [withHidden()])
    await ui.start()
    const latest = withHidden()
    await ui.refresh([latest])
    await ui.drop()
    assert.equal(ui.writes.length, 1)
    const [saved] = ui.writes
    assert.deepEqual(saved.candidates.map(c => c.provider), ['hidden', 'B', 'C', 'A'])
    assert.equal(saved.candidates[0], latest.candidates[1])
    const input = routeInput(saved, providers)
    assert.deepEqual(input.candidates.map(([id]) => id), [2, 3, 1])
    assert.deepEqual(input.weights, [20, 30, 10])
    assert.deepEqual(ui.notices, [])
  })

  test(layout + ' checks the optimistic queue even before a rerender', async t => {
    const base = route()
    const ui = await mount(t, layout, [base])
    await ui.start()
    const [a, b, c] = base.candidates
    ui.queue.enqueue(base, { candidates: [b, a, c] })
    await ui.drop()
    assert.equal(ui.writes.length, 1)
    assert.deepEqual(ui.notices, ['routeDragInvalid'])
  })

  test(layout + ' rejects changed weights, disabled rows and missing candidates', async t => {
    const ui = await mount(t, layout)
    for (const mutate of [
      list => { list[1].weight++ },
      list => { list[1].enabled = false },
      list => { list.splice(1, 1) },
      list => { list[2].model = 'different' },
    ]) {
      await ui.refresh([route()])
      await ui.start()
      const next = route()
      mutate(next.candidates)
      await ui.refresh([next])
      await ui.drop(display.routeDisplayCandidates(next).length - 1)
    }
    assert.equal(ui.writes.length, 0)
    assert.equal(ui.notices.length, 4)
  })

  test(layout + ' moves the selected occurrence even if a refresh regenerates local IDs', async t => {
    const base = route([1, 1, 3])
    base.candidates.forEach((c, i) => { c.id = 'local-' + i })
    const ui = await mount(t, layout, [base])
    await ui.start(1)
    const next = route([1, 1, 3])
    await ui.refresh([next])
    await ui.drop()
    assert.equal(ui.writes.length, 1)
    assert.equal(ui.writes[0].candidates[2], next.candidates[1])
    assert.equal(ui.writes[0].candidates[0], next.candidates[0])
  })

  test(layout + ' ignores external text, ended drags and replayed drops', async t => {
    const ui = await mount(t, layout)
    ui.event.dataTransfer.setData('text/plain', '10-0')
    await ui.drop()
    await ui.start()
    await act(async () => ui.grip(0).onDragEnd(ui.event))
    await ui.drop()
    assert.equal(ui.writes.length, 0)
    await ui.start()
    await ui.drop(0)
    assert.equal(ui.writes.length, 0)
    await ui.start()
    await ui.drop()
    await ui.drop()
    assert.equal(ui.writes.length, 1)
  })
}

test('a cross-card drop consumes the drag without persisting either route', async t => {
  const ui = await mount(t, 'octopus', [route(), route([1, 2, 3], 11)])
  await ui.start()
  await ui.drop(5)
  assert.equal(ui.notices.length, 1)
  await ui.drop(2)
  assert.equal(ui.writes.length, 0)
})

test('switching away and back cannot revive the original chain drag', async t => {
  const ui = await mount(t, 'chain')
  await ui.start()
  await ui.refresh([route([1, 2, 3], 11)])
  await ui.refresh([route()])
  await ui.drop()
  assert.equal(ui.writes.length, 0)
  await ui.start()
  await ui.render(null)
  await ui.refresh([route()])
  await ui.drop()
  assert.equal(ui.writes.length, 0)
})

test('the route form still reorders only its draft until explicit submission', async t => {
  const ui = await mount(t, 'chain')
  await act(async () => ui.one('button', node => node.label === 'editNamed-r10').onClick())
  await act(async () => ui.all('span').filter(node => node.className === 'candidate-drag-handle')[0].onDragStart(ui.event))
  await ui.refresh([route([2, 1, 3])])
  await act(async () => ui.all('div').filter(node => node.className === 'route-candidate-row')[2].onDrop(ui.event))
  assert.equal(ui.writes.length, 0)
  await act(async () => {
    await ui.one('form').onSubmit({ preventDefault() {}, currentTarget: { isConnected: true } })
    await ui.queue.whenIdle()
  })
  assert.equal(ui.writes.length, 1)
  assert.deepEqual(Array.from(ui.writes[0].candidates, c => c.provider), ['B', 'C', 'A'])
})

test('ambiguous candidate IDs in the queue cannot redirect a drop', async t => {
  const base = route()
  const ui = await mount(t, 'chain', [base])
  await ui.start()
  const [a, b, c] = base.candidates
  ui.queue.enqueue(base, { candidates: [a, { ...b, id: c.id }, c] })
  await ui.drop()
  assert.equal(ui.writes.length, 1)
  assert.deepEqual(ui.notices, ['routeDragInvalid'])
})
