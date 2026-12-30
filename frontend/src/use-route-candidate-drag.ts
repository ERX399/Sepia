import { useLayoutEffect, useRef, type DragEvent } from 'react'
import { reorderRouteCandidates } from './route-display'
import type { RouteEdit } from './route-persist'
import { useTranslation, useWorkspace, type RouteCandidate, type RouteRule } from './workspace'

const dragType = 'application/x-sepia-route-candidate'
let sequence = 0
type Drag = { marker: string; routeId: number; source: number; candidates: RouteCandidate[] }

function uniqueIds(list: RouteCandidate[]): boolean {
  const ids = new Set(list.map(item => item.id))
  return ids.size === list.length && !ids.has('')
}

// mapRoute assigns position IDs, while optimistic edits carry old IDs along
// with the objects. An occurrence is stable only within the same ordered list.
function matches(drag: Drag, route: RouteRule): boolean {
  const list = route.candidates ?? []
  if (route.id !== drag.routeId || list.length !== drag.candidates.length || !uniqueIds(list)) return false
  return list.every((item, index) => {
    const before = drag.candidates[index]
    return item.providerId === before.providerId && item.provider === before.provider &&
      item.model === before.model && item.enabled === before.enabled && item.weight === before.weight
  })
}

export function useRouteCandidateDrag(
  routes: readonly RouteRule[],
  onPersist?: (route: RouteRule, edit: RouteEdit) => void,
) {
  const { notify } = useWorkspace()
  const t = useTranslation()
  const active = useRef<Drag | null>(null)
  const end = () => { active.current = null }
  useLayoutEffect(() => end, [])
  useLayoutEffect(() => {
    const drag = active.current
    if (drag && (!onPersist || !routes.some(route => matches(drag, route)))) end()
  })

  const start = (event: DragEvent, route: RouteRule, candidate: RouteCandidate) => {
    end()
    if (!onPersist) return
    const list = route.candidates ?? []
    const source = list.indexOf(candidate)
    if (source < 0 || !candidate.enabled || !uniqueIds(list)) return
    const marker = String(++sequence)
    event.dataTransfer.setData(dragType, marker)
    active.current = { marker, routeId: route.id, source, candidates: list.map(item => ({ ...item })) }
  }

  const drop = (event: DragEvent, route: RouteRule, candidate: RouteCandidate) => {
    event.preventDefault()
    const drag = active.current
    end()
    if (!onPersist) return
    const target = (route.candidates ?? []).indexOf(candidate)
    if (
      !drag || event.dataTransfer.getData(dragType) !== drag.marker ||
      target < 0 || !candidate.enabled || !matches(drag, route)
    ) {
      notify(t('routeDragInvalid'))
      return
    }
    onPersist(route, latest => {
      // A pending edit can already be in the queue before the next render.
      if (!matches(drag, latest)) {
        notify(t('routeDragInvalid'))
        return {}
      }
      const list = latest.candidates ?? []
      const next = reorderRouteCandidates(list, list[drag.source].id, list[target].id)
      return next ? { candidates: next } : {}
    })
  }

  return { start, drop, end }
}
