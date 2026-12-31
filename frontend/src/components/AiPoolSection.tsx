import { useLayoutEffect, useRef, useState } from 'react'
import { Bot, LoaderCircle, Pencil, Plus, RefreshCw, Trash2 } from 'lucide-react'
import { useDeleteConfirmation } from './DeleteConfirmation'
import { api, ApiError } from '../api'
import { useSettingsList } from '../use-settings-list'
import { useWorkspace, useTranslation } from '../workspace'
import { DialogActions, Field, Modal, Toggle } from './UI'
import { Dropdown } from './Dropdown'
import type { TranslationKey } from '../i18n'
import { aiServiceInput, createAiServiceDetection, emptyAiServiceDraft, mapAiPoolService, serviceDraftFrom, validateAiServiceDraft, type AiPoolService, type AiPoolServiceDraft, type ApiAiPoolService } from '../ai-pool'

function ServiceForm({ service, onClose, onSave, onRefresh }: {
  service: AiPoolService | null
  onClose: () => void
  onSave: (draft: AiPoolServiceDraft) => Promise<boolean>
  onRefresh?: () => void
}) {
  const { notify, providers } = useWorkspace()
  const t = useTranslation()
  const [draft, setDraft] = useState<AiPoolServiceDraft>(() => service ? serviceDraftFrom(service) : { ...emptyAiServiceDraft })
  const [detecting, setDetecting] = useState(false)
  const [detectError, setDetectError] = useState('')
  const [detection] = useState(() => createAiServiceDetection(setDetecting, setDetectError))
  const [busy, setBusy] = useState(false)
  const mounted = useRef(false)
  useLayoutEffect(() => {
    mounted.current = true
    return () => {
      mounted.current = false
      detection.dispose()
    }
  }, [detection])
  const update = <K extends keyof AiPoolServiceDraft>(key: K, value: AiPoolServiceDraft[K]) => {
    if (key === 'endpoint' || key === 'secret') detection.invalidate()
    setDraft((current) => ({ ...current, [key]: value }))
  }
  const providerBacked = draft.providerId !== null
  const canKeepSecret = service?.providerId === null
  const source = draft.providerId === null ? 'custom' : String(draft.providerId)
  const sourceOptions = [
    { value: 'custom', label: t('aiServiceSourceCustom') },
    ...providers.filter((provider) => provider.enabled).map((provider) => ({ value: String(provider.id), label: provider.name })),
  ]
  const selectSource = (value: string) => {
    if (value !== source) detection.invalidate()
    if (value === 'custom') { update('providerId', null); return }
    const provider = providers.find((item) => String(item.id) === value)
    if (!provider) return
    setDraft((current) => ({ ...current, providerId: provider.id, endpoint: provider.endpoint, secret: '', models: provider.modelsList, model: provider.modelsList.includes(current.model) ? current.model : provider.modelsList[0] || '' }))
  }
  const detect = () => detection.run(() => {
    const path = service ? `/api/v1/ai/pool/${service.id}/test` : '/api/v1/ai/pool/test'
    const body = providerBacked ? { provider_id: draft.providerId } : { endpoint: draft.endpoint.trim(), secret: draft.secret.trim() }
    return api<{ models: string[] }>(path, { method: 'POST', body: JSON.stringify(body) })
  }, (models) => {
    setDraft((current) => ({ ...current, models, model: models.includes(current.model) ? current.model : models[0] || '' }))
    notify(t('keyTestCatalogOk', { count: models.length }))
  })
  const save = async (event: React.FormEvent) => {
    event.preventDefault()
    event.stopPropagation()
    const invalid = validateAiServiceDraft(draft, canKeepSecret)
    if (invalid) { notify(t(invalid.key as TranslationKey)); return }
    setBusy(true)
    try {
      if (await onSave(draft)) {
        if (mounted.current) notify(t(service ? 'aiServiceUpdated' : 'aiServiceAdded'))
        if (mounted.current) onClose()
      }
    } catch (cause) {
      if (mounted.current) notify(cause instanceof Error ? cause.message : String(cause))
    } finally {
      if (mounted.current) setBusy(false)
    }
  }
  return <form className="ai-service-form" onSubmit={save}>
    <Field label={t('aiServiceName')} value={draft.name} onChange={(v) => update('name', v)} placeholder="OpenRouter" required />
    <Dropdown label={t('aiServiceSource')} value={source} options={sourceOptions} onChange={selectSource} />
    <small className="field-hint">{t('aiServiceSourceHint')}</small>
    {!providerBacked && <Field label={t('baseUrl')} value={draft.endpoint} onChange={(v) => update('endpoint', v)} placeholder="https://openrouter.ai/api/v1" required />}
    {!providerBacked && <Field label={t('apiKey')} value={draft.secret} onChange={(v) => update('secret', v)} placeholder={canKeepSecret ? t('aiServiceKeyKept') : 'sk-…'} required={!canKeepSecret} hint={canKeepSecret ? t('aiServiceKeyKept') : undefined} />}
    <div className="ai-service-model-row">
      <Dropdown label={t('aiServiceModel')} value={draft.model} options={draft.models.map((model) => ({ value: model, label: model }))} onChange={(v) => update('model', v)} placeholder={t('aiServiceModelPlaceholder')} />
      <button type="button" className="button secondary" onClick={() => void detect()} disabled={detecting || (!providerBacked && (!draft.endpoint.trim() || (!canKeepSecret && !draft.secret.trim())))}>{detecting ? <LoaderCircle className="gateway-setup-spinner" size={14} /> : <RefreshCw size={14} />}{t('detectKeyModels')}</button>
    </div>
    {detectError && <p className="route-test-error" role="alert">{detectError}</p>}
    <div className="ai-service-limits">
      <Field label={t('aiServiceTimeout')} value={draft.timeoutSeconds} onChange={(v) => update('timeoutSeconds', v)} type="number" hint={t('aiServiceTimeoutHint')} />
      <Field label={t('aiServiceConcurrency')} value={draft.concurrency} onChange={(v) => update('concurrency', v)} type="number" hint={t('aiServiceConcurrencyHint')} />
    </div>
    <div className="setting-row"><div><h4>{t('enabled')}</h4><p>{t('aiServiceEnabledHint')}</p></div><div className="setting-control"><Toggle checked={draft.enabled} onChange={() => update('enabled', !draft.enabled)} label={t('enabled')} /></div></div>
    <DialogActions
      onClose={onClose}
      label={t(service ? 'saveChanges' : 'aiServiceAdd')}
      disabled={busy || !!onRefresh}
      leading={onRefresh && <button type="button" className="button secondary" disabled={busy} onClick={onRefresh}>{t('refresh')}</button>}
    />
  </form>
}

type ServiceRow = AiPoolService & { needsRefresh?: boolean }
type ServiceChange = AiPoolServiceDraft | { enabledOnly: boolean } | 'delete'

export function AiPoolSection() {
  const { notify, providers } = useWorkspace()
  const t = useTranslation()
  const { items: services, load, isMounted, replace: publish } = useSettingsList<ServiceRow>(
    async signal => (await api<{ services: ApiAiPoolService[] }>('/api/v1/ai/pool', { signal, cache: 'no-store' })).services.map(mapAiPoolService),
    notify,
  )
  const currentServices = useRef(services)
  currentServices.current = services
  const [form, setForm] = useState<number | 'new' | null>(null)
  const editing = services.find(row => row.id === form) ?? null
  const pending = useRef(new Set<number>())
  const [saving, setSaving] = useState(new Set<number>())
  const [toggleUnsupported, setToggleUnsupported] = useState(false)
  const deletion = useDeleteConfirmation()
  // SQLite can reuse a deleted ID. Reject callbacks from older snapshots
  // even before React commits the new rows.
  const canWrite = (service: ServiceRow) =>
    !service.needsRefresh && !pending.current.has(service.id) && currentServices.current.includes(service)
  const disabled = (service: ServiceRow) => saving.has(service.id) || !!service.needsRefresh
  const edit = (service: ServiceRow) => {
    if (canWrite(service)) setForm(service.id)
  }
  const write = async (service: ServiceRow, change: ServiceChange) => {
    const { id } = service
    if (!isMounted() || !canWrite(service)) return false
    const enabledOnly = change !== 'delete' && 'enabledOnly' in change
    const path = enabledOnly ? `/api/v1/ai/pool/${id}/enabled` : `/api/v1/ai/pool/${id}`
    const replaceRow = (saved?: ServiceRow) => {
      // A refresh can replace the row object while this write is in flight.
      // Never let the late response overwrite that newer snapshot by ID alone.
      publish(currentServices.current.map(row => {
        if (row.id !== id) return row
        // Without a saved row, even a concurrent snapshot can predate the write.
        if (!saved) return { ...row, needsRefresh: true }
        if (row === service) return saved
        if (!saved.updatedAt || !row.updatedAt || saved.updatedAt === row.updatedAt) return { ...row, needsRefresh: true }
        return saved.updatedAt > row.updatedAt ? saved : row
      }))
    }
    // Hold the same lock for PUT and DELETE through readback, even if the form closes.
    pending.current.add(id)
    setSaving(new Set(pending.current))
    try {
      let saved: ServiceRow | undefined
      if (change === 'delete') {
        await api(path, { method: 'DELETE' })
      } else if ('enabledOnly' in change) {
        const updated = await api<ApiAiPoolService>(path, {
          method: 'POST',
          body: JSON.stringify({ enabled: change.enabledOnly }),
        })
        if (updated?.id === id) saved = mapAiPoolService(updated)
      } else {
        const updated = await api<ApiAiPoolService>(path, {
          method: 'PUT',
          body: JSON.stringify(aiServiceInput(change)),
        })
        if (updated?.id === id) saved = mapAiPoolService(updated)
      }
      if (!isMounted()) return false
      if (enabledOnly) setToggleUnsupported(false)
      // A concurrent list read may already show a replacement with the same ID.
      if (change === 'delete' && currentServices.current.includes(service)) {
        publish(currentServices.current.filter(row => row !== service))
      } else {
        replaceRow(saved)
      }
      await load(change === 'delete' ? () => notify(t('aiServiceRemoved')) : undefined)
      return true
    } catch (cause) {
      if (!isMounted()) return false
      if (enabledOnly && cause instanceof ApiError && cause.status === 405) {
        setToggleUnsupported(true)
      }
      if (enabledOnly && cause instanceof ApiError && cause.status === 404) {
        // A coded missing-row response must not disable a replacement row.
        // Generic 404s may come from an older gateway without this route.
        await load(cause.code === 'ai_pool_service_not_found' ? undefined : () => setToggleUnsupported(true))
      }
      if (!(cause instanceof ApiError && cause.status >= 400 && cause.status < 500 && cause.status !== 408)) {
        // A lost reply can hide a committed change. Require a fresh snapshot.
        replaceRow()
        await load()
      }
      // A deletion reports through its confirmation dialog; other writes only have the notice.
      if (change === 'delete') throw cause
      notify(cause instanceof Error ? cause.message : String(cause))
      return false
    } finally {
      pending.current.delete(id)
      if (isMounted()) setSaving(new Set(pending.current))
    }
  }
  const save = async (draft: AiPoolServiceDraft) => {
    if (editing) return write(editing, draft)
    if (form !== 'new') return false
    await api('/api/v1/ai/pool', {
      method: 'POST',
      body: JSON.stringify(aiServiceInput(draft, { keepEnabled: true })),
    })
    await load()
    return true
  }
  const close = () => setForm(null)
  const remove = (service: ServiceRow) => deletion.request(service.name, 'aiServiceDeleteWarning', async () => {
    await write(service, 'delete')
  })
  return <section className="settings-card glass-panel">
    <div className="settings-card-title"><div><h3>{t('aiPoolServices')}</h3><p>{t('aiPoolServicesDescription')}</p></div><button type="button" className="button secondary" onClick={() => setForm('new')}><Plus size={14} />{t('aiServiceAdd')}</button></div>
    {services.map((service) => <div className="api-key-row" key={service.id}>
      <span className="key-icon"><Bot size={17} /></span>
      <div><strong>{service.name}</strong><span>{service.model} · {service.providerId !== null ? t('aiServiceFromProvider', { name: providers.find((provider) => provider.id === service.providerId)?.name || String(service.providerId) }) : service.endpoint} · {t('aiServiceLimits', { timeout: service.timeoutSeconds, concurrency: service.concurrency })}</span></div>
      <Toggle
        checked={service.enabled}
        disabled={disabled(service) || toggleUnsupported}
        onChange={() => void write(service, { enabledOnly: !service.enabled })}
        label={t('toggleNamed', { name: service.name })}
      />
      {service.needsRefresh && !saving.has(service.id) && (
        <button type="button" className="button secondary" onClick={() => void load()} aria-label={t('refresh')}><RefreshCw size={14} />{t('aiServiceRefreshState')}</button>
      )}
      <button type="button" className="icon-button" disabled={disabled(service)} onClick={() => edit(service)} aria-label={t('editNamed', { name: service.name })}><Pencil size={15} /></button>
      <button type="button" className="icon-button danger-icon" disabled={disabled(service) || deletion.busy} onClick={() => remove(service)} aria-label={t('deleteNamed', { name: service.name })}><Trash2 size={15} /></button>
    </div>)}
    {services.length === 0 && <div className="empty-state">{t('aiPoolEmpty')}</div>}
    {deletion.dialog}
    <Modal open={form === 'new' || !!editing} onClose={close} title={t(editing ? 'aiServiceEdit' : 'aiServiceAdd')} description={t('aiServiceDialogSubtitle')}>
      <ServiceForm key={editing?.id ?? 'new'} service={editing} onClose={close} onSave={save} onRefresh={editing?.needsRefresh ? load : undefined} />
    </Modal>
  </section>
}
