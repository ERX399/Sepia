import { useEffect, useRef, useState } from 'react'
import { ArrowDown, ArrowRight, ArrowUp, GitBranch, KeyRound, X } from 'lucide-react'
import {
  useTranslation,
  useWorkspace,
  useLocale,
  type AttemptRecord,
  type RequestRecord,
  type RouteCandidate,
  type RouteRule,
} from '../workspace'
import { formatRequestDateTime } from '../analytics'
import {
  moveRouteCandidate,
  removeRouteCandidate,
  routeDisplayCandidates,
} from '../route-display'
import { api, mapAttempt, type ApiAttempt } from '../api'
import { ProviderCell, StatusBadge, StatusText } from './UI'
import { strategyLabelKey } from '../route-strategy'
import { useRouteCandidateDrag } from '../use-route-candidate-drag'
import type { RouteEdit } from '../route-persist'

export function RouteChain({
  route,
  latestRequest,
  compact = false,
  canEdit = false,
  onPersist,
}: {
  route: RouteRule
  latestRequest?: RequestRecord
  compact?: boolean
  canEdit?: boolean
  onPersist?: (route: RouteRule, edit: RouteEdit) => void
}) {
  const t = useTranslation()
  const locale = useLocale()
  const { providers } = useWorkspace()
  const candidates = routeDisplayCandidates(route)
  // Inline editing (delete + drag reorder) is opt-in: the Routing detail passes
  // canEdit + onPersist; any other caller keeps the read-only preview.
  const editable = canEdit && !!onPersist
  const drag = useRouteCandidateDrag([route], canEdit ? onPersist : undefined)
  const [dragOverId, setDragOverId] = useState<string | null>(null)
  const [attempts, setAttempts] = useState<{ requestId: string; records: AttemptRecord[] } | null>(
    null,
  )
  // With many candidates the horizontal chain gets cramped; switch to the
  // vertical layout once the nodes would be narrower than ~170px.
  const chainRef = useRef<HTMLDivElement>(null)
  const [dense, setDense] = useState(false)
  // Long chains stay scannable: show the first two candidates and collapse
  // the rest behind an explicit toggle (saved order is preserved).
  const [expanded, setExpanded] = useState(false)
  const collapsible = candidates.length > 3
  const visibleCandidates = collapsible && !expanded ? candidates.slice(0, 2) : candidates
  // The instance is reused across route selections (no key in RoutingView /
  // Overview); a new route must always start collapsed.
  useEffect(() => {
    setExpanded(false)
    setDragOverId(null)
  }, [route.id])
  useEffect(() => {
    const el = chainRef.current
    if (!el) return
    const update = () => setDense(el.clientWidth / (visibleCandidates.length + 1) < 214)
    update()
    const observer = new ResizeObserver(update)
    observer.observe(el)
    return () => observer.disconnect()
  }, [visibleCandidates.length])

  useEffect(() => {
    if (!latestRequest) {
      setAttempts(null)
      return
    }
    const requestId = latestRequest.id
    let cancelled = false
    setAttempts(null)
    api<ApiAttempt[]>(`/api/v1/requests/${requestId}/attempts`)
      .then((records) => {
        if (!cancelled) setAttempts({ requestId, records: records.map(mapAttempt) })
      })
      .catch(() => {
        if (!cancelled) setAttempts({ requestId, records: [] })
      })
    return () => {
      cancelled = true
    }
  }, [latestRequest?.id])

  const editCandidates = (compute: (list: RouteCandidate[]) => RouteCandidate[] | null) => {
    if (!onPersist) return
    onPersist(route, (latest) => {
      const next = compute(latest.candidates ?? [])
      return next ? { candidates: next } : {}
    })
  }

  const hopAttempts =
    latestRequest && attempts?.requestId === latestRequest.id ? attempts.records : []

  const hopSummary = (providerName: string, model: string) => {
    const providerId = providers.find((provider) => provider.name === providerName)?.id
    const hops = hopAttempts.filter(
      (attempt) => attempt.providerId === providerId && attempt.model === model,
    )
    if (!hops.length) return null
    const succeeded = hops.some(
      (attempt) => attempt.status === 'success' || attempt.status === 'streaming',
    )
    const retried = hops.some((attempt) => attempt.status === 'retry')
    const last = hops[hops.length - 1]
    return { succeeded, retried, latencyMs: last.latencyMs, count: hops.length }
  }

  return (
    <div ref={chainRef} className={`route-chain ${compact ? 'compact' : ''} ${dense ? 'dense' : ''}`}>
      <div className="route-chain-node route-chain-entry">
        <small>
          <KeyRound size={13} />
          {t('routeEntry')}
        </small>
        <code className="mono" title={route.slug || route.name}>
          {route.slug || route.name}
        </code>
        <span>{t('clientRouteId')}</span>
      </div>

      {visibleCandidates.map((candidate, index) => {
        const provider = providers.find((item) => item.name === candidate.provider)
        const hop = hopSummary(candidate.provider, candidate.model)
        const displayIndex = candidates.findIndex((item) => item.id === candidate.id)
        return (
          <div className="route-chain-segment" key={candidate.id}>
            <div className="route-chain-connector">
              <ArrowRight size={15} />
            </div>
            <div
              className={`route-chain-node ${provider?.enabled === false ? 'is-unavailable' : ''} ${
                editable ? 'is-editable' : ''
              } ${dragOverId === candidate.id ? 'is-drag-over' : ''}`}
              draggable={editable}
              onDragStart={
                editable
                  ? (event) => drag.start(event, route, candidate)
                  : undefined
              }
              onDragEnd={editable ? () => {
                drag.end()
                setDragOverId(null)
              } : undefined}
              onDragOver={
                editable
                  ? (event) => {
                      event.preventDefault()
                      setDragOverId(candidate.id)
                    }
                  : undefined
              }
              onDragLeave={
                editable
                  ? () => setDragOverId((current) => (current === candidate.id ? null : current))
                  : undefined
              }
              onDrop={
                editable
                  ? (event) => {
                      setDragOverId(null)
                      drag.drop(event, route, candidate)
                    }
                  : undefined
              }
            >
              <small className="tabular">
                <GitBranch size={13} />
                {String(index + 1).padStart(2, '0')} ·{' '}
                {index === 0 ? t('primary') : t('candidateNumber', { number: index + 1 })}
              </small>
              <ProviderCell name={candidate.provider} />
              <code className="mono" title={candidate.model}>
                {candidate.model}
              </code>
              <span className="tabular">
                {index === 0 ? t(strategyLabelKey(route.strategy)) : t('nextCandidate')}
                {hop && (
                  <>
                    {' · '}
                    <span
                      className={`route-hop ${
                        hop.succeeded ? 'positive' : hop.retried ? 'warning-text' : 'danger-text'
                      }`}
                      title={t('hopAttempts', { count: hop.count })}
                    >
                      {hop.succeeded ? t('hopSuccess') : hop.retried ? t('hopRetry') : t('hopFailed')}{' '}
                      · {hop.latencyMs} ms
                    </span>
                  </>
                )}
              </span>
              {provider?.enabled === false && (
                <span className="route-candidate-unavailable">{t('providerUnavailable')}</span>
              )}
              {editable && (
                <span className="route-chain-actions">
                  <button
                    type="button"
                    className="icon-button"
                    disabled={displayIndex <= 0}
                    title={t('moveCandidateUp', { name: candidate.model })}
                    aria-label={t('moveCandidateUp', { name: candidate.model })}
                    onClick={() => editCandidates((list) => moveRouteCandidate(list, candidate.id, -1))}
                  >
                    <ArrowUp size={13} />
                  </button>
                  <button
                    type="button"
                    className="icon-button"
                    disabled={displayIndex >= candidates.length - 1}
                    title={t('moveCandidateDown', { name: candidate.model })}
                    aria-label={t('moveCandidateDown', { name: candidate.model })}
                    onClick={() => editCandidates((list) => moveRouteCandidate(list, candidate.id, 1))}
                  >
                    <ArrowDown size={13} />
                  </button>
                  <button
                    type="button"
                    className="icon-button danger-icon"
                    title={t('removeCandidate', { name: candidate.model })}
                    aria-label={t('removeCandidate', { name: candidate.model })}
                    onClick={() => editCandidates((list) => removeRouteCandidate(list, candidate.id))}
                  >
                    <X size={13} />
                  </button>
                </span>
              )}
            </div>
          </div>
        )
      })}
      {editable && candidates.length === 0 && (
        <p className="route-chain-empty">{t('routeNeedsModel')}</p>
      )}
      {collapsible && (
        <button
          type="button"
          className="route-chain-more"
          onClick={() => setExpanded((value) => !value)}
        >
          {expanded
            ? t('collapseCandidates')
            : t('showAllCandidates', { count: candidates.length })}
        </button>
      )}

      {latestRequest && (
        <div className="route-chain-segment route-chain-result">
          <div className="route-chain-connector">
            <ArrowRight size={15} />
          </div>
          <div className="route-chain-node">
            <small>
              <StatusText tone="positive">{t('actualModel')}</StatusText>
            </small>
            <code className="mono" title={latestRequest.model}>
              {latestRequest.model}
            </code>
            <span className="tabular">
              <StatusBadge status={latestRequest.status} /> ·{' '}
              {formatRequestDateTime(latestRequest.createdAt, locale)}
            </span>
          </div>
        </div>
      )}
    </div>
  )
}
