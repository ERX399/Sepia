import { useLayoutEffect, useRef, useState } from 'react'
import { Check, CircleStop, Database, Download, FolderOpen, Globe, LoaderCircle, Pencil, Plus, RefreshCw, RotateCcw, ShieldCheck, Terminal, Trash2, TriangleAlert, Upload } from 'lucide-react'
import { ApiError, api } from '../api'
import { formatRequestDateTime } from '../analytics'
import {
  activeChecks,
  backupActionPath,
  backupConfigRequest,
  backupDownloadPath,
  backupPath,
  backupRemotePath,
  canDeleteBackup,
  checkActive,
  activeCreation,
  checkPhaseKey,
  createPhaseKey,
  errorNotice,
  finishedChecks,
  finishedUploads,
  formatBackupSize,
  parseBackupStatus,
  pendingBackups,
  recoveryPhraseIssue,
  uploadProgress,
  remoteDraft,
  remoteErrorKey,
  remoteRequest,
  remoteSaveErrorKey,
  remoteStateKeys,
  remoteSummaryKey,
  remoteTargetLabel,
  scheduleDraft,
  settledCreate,
  validateRemoteDraft,
  type BackupIssue,
  type BackupRecord,
  type BackupRemote,
  type BackupRemoteKind,
  type BackupScheduleDraft,
  type BackupStatus,
  type RemoteDraft,
  type WatchedCheck,
} from '../backup'
import { createBackupStatusReader, type BackupReader } from '../backup-status'
import { useLocale, useTranslation, useWorkspace } from '../workspace'
import { Dropdown } from './Dropdown'
import { Field, InfoTip, Modal, Toggle } from './UI'
import { BackupRestoreDialog } from './BackupRestoreDialog'

function errorText(cause: unknown): string {
  return cause instanceof Error ? cause.message : String(cause)
}

type RemoteEditor = {
  generation: number
  revision: number
  remote: BackupRemote | null
  draft: RemoteDraft
}

type SftpDraft = Extract<RemoteDraft, { kind: 'sftp' }>
type HostRead = {
  generation: number
  revision: number
  remoteId?: string
  sequence: number
  address: { host: string; port?: number }
  controller: AbortController
}

function hostAddress(draft: SftpDraft) {
  const port = draft.port.trim()
  return { host: draft.host.trim(), ...(port ? { port: Number(port) } : {}) }
}

function matchesHostRead(editor: RemoteEditor | null, request: HostRead): editor is RemoteEditor & { draft: SftpDraft } {
  if (!editor || editor.draft.kind !== 'sftp' || editor.remote?.id !== request.remoteId ||
      editor.generation !== request.generation || editor.revision !== request.revision) return false
  const address = hostAddress(editor.draft)
  return address.host === request.address.host && Object.is(address.port, request.address.port)
}

export function BackupSection() {
  const t = useTranslation()
  const locale = useLocale()
  const { notify } = useWorkspace()
  const [status, setStatus] = useState<BackupStatus | null>(null)
  const [loading, setLoading] = useState(true)
  const [statusError, setStatusError] = useState('')
  const [draft, setDraft] = useState<BackupScheduleDraft | null>(null)
  const [scheduleIssue, setScheduleIssue] = useState<BackupIssue | null>(null)
  const [recoveryPhrase, setRecoveryPhrase] = useState('')
  const [recoveryConfirm, setRecoveryConfirm] = useState('')
  const [recoveryIssue, setRecoveryIssue] = useState<BackupIssue | null>(null)
  const [editor, setEditor] = useState<RemoteEditor | null>(null)
  const editorGeneration = useRef(0)
  const inputRevision = useRef(0)
  const readSequence = useRef(0)
  const activeHostRead = useRef<HostRead | null>(null)
  const [readingHost, setReadingHost] = useState(false)
  const [remoteIssue, setRemoteIssue] = useState<BackupIssue | null>(null)
  const [pendingDeleteRemote, setPendingDeleteRemote] = useState<BackupRemote | null>(null)
  const [busy, setBusy] = useState<string | null>(null)
  const [verifyPhrase, setVerifyPhrase] = useState('')
  const [results, setResults] = useState<Record<string, string>>({})
  const [pendingDelete, setPendingDelete] = useState<BackupRecord | null>(null)
  const [restoring, setRestoring] = useState<{ mode: 'import' | 'existing'; id?: string } | null>(null)
  // Backups created in this session whose remote copies were still running
  // when the create request answered; their outcome is reported once they end.
  const watchedUploads = useRef<string[]>([])
  // Archive checks started in this session; the gateway runs them in the
  // background and the status listing reports how each one ends.
  const watchedChecks = useRef<WatchedCheck[]>([])
  // The start of the backup this session created whose local stage had not
  // ended when the create request answered; the listing reports its phases
  // and how it ends.
  const watchedCreate = useRef<string | null>(null)
  // A replaced or timed-out GET releases busy before the creation settles.
  const [creationPending, setCreationPending] = useState(false)
  const setCreationWatch = (startedAt: string | null) => {
    watchedCreate.current = startedAt
    setCreationPending(startedAt !== null)
  }

  const reader = useRef<BackupReader | null>(null)
  const loadStatus = (reason: 'manual' | 'mutation' = 'manual') => reader.current?.refresh(reason)

  const run = async (key: string, action: (owner: BackupReader) => Promise<void>, report: (cause: unknown) => string = errorText) => {
    const owner = reader.current
    if (!owner) return
    setBusy(key)
    try {
      await action(owner)
    } catch (cause) {
      if (reader.current === owner) notify(report(cause))
    } finally {
      if (reader.current === owner) setBusy(null)
    }
  }

  const saveRecovery = () =>
    run('recovery', async (owner) => {
      const issue = recoveryPhraseIssue(recoveryPhrase, recoveryConfirm)
      setRecoveryIssue(issue)
      if (issue) return
      await api(`${backupPath()}/recovery`, { method: 'POST', body: JSON.stringify({ recovery_password: recoveryPhrase }) })
      if (reader.current !== owner) return
      setRecoveryPhrase('')
      setRecoveryConfirm('')
      notify(t('backupRecoverySaved'))
      await owner.refresh('mutation')
    })

  const saveSchedule = () =>
    run('schedule', async (owner) => {
      if (!draft) return
      const outcome = backupConfigRequest(draft)
      if ('issue' in outcome) {
        setScheduleIssue(outcome.issue)
        return
      }
      setScheduleIssue(null)
      await api(backupPath(), { method: 'PUT', body: JSON.stringify(outcome.request) })
      if (reader.current !== owner) return
      notify(t('backupScheduleSaved'))
      await owner.refresh('mutation')
    })

  // Destination changes report the gateway's reason in the operator's language.
  const remoteFailure = (cause: unknown) => errorNotice(cause, remoteSaveErrorKey, t)
  function invalidateHostRead(unmounting = false) {
    const previous = activeHostRead.current
    activeHostRead.current = null
    if (!previous) return
    if (!unmounting) setReadingHost(false)
    previous.controller.abort()
  }

  const openEditor = (remote: BackupRemote | null) => {
    const generation = ++editorGeneration.current
    invalidateHostRead()
    setEditor({ generation, revision: inputRevision.current, remote, draft: remoteDraft(remote, remote?.target.kind ?? 's3') })
    setRemoteIssue(null)
  }

  const closeEditor = () => {
    if (!editor || editor.generation !== editorGeneration.current) return
    editorGeneration.current++
    invalidateHostRead()
    setEditor(null)
    setRemoteIssue(null)
  }
  const dismissEditor = () => {
    if (busy === null) closeEditor()
  }

  const switchKind = (kind: BackupRemoteKind) => {
    if (!editor || editor.remote || editor.generation !== editorGeneration.current) return
    const generation = ++editorGeneration.current
    invalidateHostRead()
    setEditor(current => current?.generation === editor.generation
      ? { ...current, generation, draft: remoteDraft(null, kind) }
      : current)
    setRemoteIssue(null)
  }

  const updateDraft = (update: (draft: RemoteDraft) => RemoteDraft, affectsHost = false) => {
    if (!editor || editor.generation !== editorGeneration.current) return
    // Invalidate in the input event, even for A -> B -> A in one React batch.
    if (affectsHost) {
      inputRevision.current++
      invalidateHostRead()
    }
    const revision = inputRevision.current
    setEditor(current => current?.generation === editor.generation
      ? { ...current, revision, draft: update(current.draft) }
      : current)
    setRemoteIssue(null)
  }
  const patchDraft = (patch: Partial<RemoteDraft>) => updateDraft(
    draft => ({ ...draft, ...patch } as RemoteDraft),
    'host' in patch || 'port' in patch || 'hostKey' in patch,
  )

  const saveRemote = () =>
    run(
      'remote',
      async (owner) => {
        if (!editor || activeHostRead.current || editorGeneration.current !== editor.generation) return
        const issue = validateRemoteDraft(editor.draft, editor.remote)
        setRemoteIssue(issue)
        if (issue) return
        await api(backupRemotePath(editor.remote?.id), {
          method: editor.remote ? 'PUT' : 'POST',
          body: JSON.stringify(remoteRequest(editor.draft)),
        })
        if (reader.current !== owner) return
        closeEditor()
        notify(t('backupRemoteSaved'))
        await owner.refresh('mutation')
      },
      remoteFailure,
    )

  const removeRemote = () =>
    run(
      'remote',
      async (owner) => {
        if (!pendingDeleteRemote) return
        await api(backupRemotePath(pendingDeleteRemote.id), { method: 'DELETE' })
        if (reader.current !== owner) return
        setPendingDeleteRemote(null)
        notify(t('backupRemoteRemoved'))
        await owner.refresh('mutation')
      },
      remoteFailure,
    )

  const toggleRemote = (remote: BackupRemote) =>
    run(
      `remote:${remote.id}`,
      async (owner) => {
        await api(`${backupRemotePath(remote.id)}/enabled`, { method: 'POST', body: JSON.stringify({ enabled: !remote.enabled }) })
        if (reader.current !== owner) return
        notify(t(remote.enabled ? 'backupRemoteDisabledNotice' : 'backupRemoteEnabledNotice', { name: remote.name }))
        await owner.refresh('mutation')
      },
      remoteFailure,
    )

  const readHostKey = async () => {
    const owner = reader.current
    if (!owner || busy !== null || activeHostRead.current || !editor || editor.draft.kind !== 'sftp' ||
        editor.generation !== editorGeneration.current || editor.revision !== inputRevision.current) return
    const request: HostRead = {
      generation: editor.generation,
      revision: editor.revision,
      remoteId: editor.remote?.id,
      sequence: ++readSequence.current,
      address: hostAddress(editor.draft),
      controller: new AbortController(),
    }
    activeHostRead.current = request
    setReadingHost(true)
    const isCurrent = () => reader.current === owner && activeHostRead.current === request &&
      request.sequence === readSequence.current && request.generation === editorGeneration.current &&
      request.revision === inputRevision.current && matchesHostRead(committed.current.editor, request)
    try {
      const { fingerprint } = await api<{ fingerprint: string }>(`${backupRemotePath()}/sftp-host-key`, {
        method: 'POST',
        body: JSON.stringify(request.address),
        signal: request.controller.signal,
      })
      if (!isCurrent()) return
      setEditor(current => matchesHostRead(current, request)
        ? { ...current, draft: { ...current.draft, hostKey: fingerprint } }
        : current)
      setRemoteIssue(null)
      const { notify, t } = committed.current
      notify(t('backupRemoteHostKeyRead', { fingerprint }))
    } catch (cause) {
      if (!isCurrent() || request.controller.signal.aborted || (cause instanceof Error && cause.name === 'AbortError')) return
      const { notify, remoteFailure } = committed.current
      notify(remoteFailure(cause))
    } finally {
      if (activeHostRead.current === request) {
        activeHostRead.current = null
        setReadingHost(false)
      }
    }
  }

  // A failed copy is named by its destination and its translated reason; the
  // gateway's English sentence only shows for a reason the console does not know.
  const remoteFailures = (record: BackupRecord) =>
    record.remotes
      .filter((entry) => entry.remote === 'failed')
      .map((entry) => {
        const reason = remoteErrorKey(entry.code)
        return `${entry.name}: ${reason ? t(reason) : entry.error}`
      })
      .join('; ')

  // Reports the watched records that have finished uploading and keeps only
  // the ones still to watch; a full success only updates its row.
  const settleUploads = (watched: string[], records: BackupRecord[]) => {
    for (const record of finishedUploads(watched, records)) {
      const failure = remoteFailures(record) || record.error
      if (record.remote === 'partial') notify(t('backupCreatedRemotePartial', { error: failure }))
      else if (record.remote === 'failed') notify(t('backupCreatedRemoteFailed', { error: failure }))
    }
    const pending = new Set(pendingBackups(records).map((record) => record.id))
    return watched.filter((id) => pending.has(id))
  }

  // Reports a backup whose archive now exists: its copies may still be
  // running, in which case polling reports how they end.
  const reportCreated = (record: BackupRecord | null) => {
    if (!record) {
      notify(t('backupCreated'))
      return
    }
    const failure = remoteFailures(record) || record.error
    if (record.remote === 'pending') {
      notify(t('backupCreatedRemotePending'))
      watchedUploads.current = [...watchedUploads.current, record.id]
    } else if (record.remote === 'partial') notify(t('backupCreatedRemotePartial', { error: failure }))
    else if (record.remote === 'failed') notify(t('backupCreatedRemoteFailed', { error: failure }))
    else notify(t('backupCreated'))
  }

  // Reports how the creation this session started ended, once the listing
  // shows it ended; keeps watching while its local stage runs.
  const settleCreate = (startedAt: string | null, next: BackupStatus) => {
    if (!startedAt) return null
    const settled = settledCreate(startedAt, next)
    switch (settled.state) {
      case 'running': return startedAt
      case 'interrupted': notify(t('backupCreateInterrupted')); return null
      case 'failed': notify(t('backupCreateFailed', { error: settled.error })); return null
      case 'created': reportCreated(settled.record); return null
    }
  }

  // The request only starts the backup; the gateway writes the archive in
  // the background and the list shows the job's phase, then its record.
  const createNow = (includeBodies: boolean) => {
    if (watchedCreate.current) return
    return run('create', async (owner) => {
      const answer = await api<{ create?: { started_at?: string } }>(backupPath(), { method: 'POST', body: JSON.stringify({ include_bodies: includeBodies }) })
      if (reader.current !== owner) return
      if (answer.create?.started_at) setCreationWatch(answer.create.started_at)
      await owner.refresh('mutation')
    })
  }

  // Reports the watched checks that have ended, each with its outcome, and
  // keeps only the ones the listing has not shown ending yet; polling
  // reports how they end.
  const settleChecks = (watched: WatchedCheck[], records: BackupRecord[]) => {
    for (const { record, check } of finishedChecks(watched, records)) {
      if (check.phase === 'done') setResults((previous) => ({ ...previous, [record.id]: check.kind === 'verify' ? t('backupVerified') : t('backupRestoreChecked') }))
      else {
        // The row's "intact" note of an earlier check no longer holds.
        setResults((previous) => ({ ...previous, [record.id]: '' }))
        notify(check.phase === 'failed' ? check.error : t('backupCheckCancelled'))
      }
    }
    return watched.filter((watch) => {
      const listed = records.find((record) => record.id === watch.id)?.check
      // A record gone from the list cannot report anything any more; a check
      // is kept until the listing shows THIS check (same start) ended.
      return listed !== undefined && !(listed?.started_at === watch.started_at && !checkActive(listed))
    })
  }

  // The request only starts (or joins) the check; the row shows the job's
  // own phase and progress, and its outcome is reported by `settleChecks`.
  const checkRecord = (record: BackupRecord, action: 'verify' | 'restore-check') => {
    const owner = reader.current
    if (!owner || !verifyPhrase.trim()) return
    void (async () => {
      try {
        const answer = await api<{ check?: { started_at?: string } }>(backupActionPath(record.id, action), { method: 'POST', body: JSON.stringify({ recovery_password: verifyPhrase }) })
        if (reader.current !== owner) return
        const startedAt = answer.check?.started_at
        if (startedAt && !watchedChecks.current.some(watch => watch.id === record.id && watch.started_at === startedAt)) {
          watchedChecks.current = [...watchedChecks.current, { id: record.id, started_at: startedAt }]
        }
        // The outcome note of an earlier check no longer says anything about the one now running.
        setResults((previous) => ({ ...previous, [record.id]: '' }))
      } catch (cause) {
        if (reader.current !== owner) return
        notify(errorText(cause))
      }
      await owner.refresh('mutation')
    })()
  }

  const cancelCheck = (record: BackupRecord) =>
    run(`cancel:${record.id}`, async (owner) => {
      try {
        await api(`${backupPath()}/${encodeURIComponent(record.id)}/check`, { method: 'DELETE' })
      } catch (cause) {
        // The check ended before the cancel reached the gateway: the listing
        // reports that outcome.
        if (!(cause instanceof ApiError && cause.status === 409)) throw cause
      }
      await owner.refresh('mutation')
    })

  const deleteRecord = () =>
    run(`delete:${pendingDelete?.id ?? ''}`, async (owner) => {
      if (!pendingDelete) return
      await api(`${backupPath()}/${encodeURIComponent(pendingDelete.id)}`, { method: 'DELETE' })
      if (reader.current !== owner) return
      setPendingDelete(null)
      notify(t('backupDeleted'))
      await owner.refresh('mutation')
    })

  const acceptStatus = (next: BackupStatus) => {
    setStatus(next)
    watchedUploads.current = settleUploads(watchedUploads.current, next.backups)
    watchedChecks.current = settleChecks(watchedChecks.current, next.backups)
    if (watchedCreate.current) setCreationWatch(settleCreate(watchedCreate.current, next))
    setDraft(current => scheduleDraft(next.config, current))
  }
  // Use the latest committed translation and notification callbacks without
  // restarting the reader when the workspace or the listing changes.
  const callbacks = { acceptStatus, editor, t, notify, remoteFailure }
  const committed = useRef(callbacks)
  useLayoutEffect(() => { committed.current = callbacks })
  useLayoutEffect(() => {
    const owner = createBackupStatusReader({
      read: async signal => parseBackupStatus(await api<unknown>(backupPath(), { cache: 'no-store', signal })),
      accept: next => committed.current.acceptStatus(next),
      isActive: next => pendingBackups(next.backups).length > 0 || activeChecks(next.backups).length > 0 || !!activeCreation(next.creations),
      hasWatch: () => !!watchedCreate.current || watchedChecks.current.length > 0 || watchedUploads.current.length > 0,
      setLoading,
      setError: cause => setStatusError(cause === null ? '' : errorText(cause)),
    })
    reader.current = owner
    void owner.refresh('initial')
    return () => {
      reader.current = null
      editorGeneration.current++
      invalidateHostRead(true)
      owner.dispose()
    }
  }, [])

  const locked = busy !== null || readingHost
  // The backup this gateway process is writing right now, if any: at most
  // one runs at a time.
  const creating = activeCreation(status?.creations ?? [])
  const creationRunning = creating !== null
  const createDisabled = locked || creationPending || creationRunning || !status?.configured
  return (
    <>
      <section className="settings-card glass-panel">
        <h3>{t('backupTitle')}</h3>
        <p className="setting-note">{t('backupDescription')}</p>
        {statusError && (
          <div className="database-status-error" role="alert">
            <TriangleAlert size={16} />
            <span>{statusError}</span>
            <button type="button" className="button secondary" onClick={() => void loadStatus()} disabled={loading}>
              {t('retry')}
            </button>
          </div>
        )}
        {status && (
          <>
            <div className="setting-row">
              <div>
                <h4>{t('backupRecoveryTitle')}</h4>
                <p>{status.configured ? t('backupRecoveryConfigured') : t('backupRecoveryNotConfigured')}</p>
              </div>
              {status.configured && <ShieldCheck size={18} className="backup-configured-icon" aria-hidden="true" />}
            </div>
            <fieldset className="settings-readonly-group backup-form" disabled={locked}>
              <div className="settings-fields">
                <Field
                  label={t('backupRecoveryPhrase')}
                  value={recoveryPhrase}
                  type="password"
                  autoComplete="new-password"
                  onChange={(next) => {
                    setRecoveryPhrase(next)
                    setRecoveryIssue(null)
                  }}
                />
                <Field
                  label={t('backupRecoveryConfirm')}
                  value={recoveryConfirm}
                  type="password"
                  autoComplete="new-password"
                  onChange={(next) => {
                    setRecoveryConfirm(next)
                    setRecoveryIssue(null)
                  }}
                />
              </div>
              {status.configured && <p className="setting-note">{t('backupRecoveryReplaceWarning')}</p>}
              {recoveryIssue && <p className="setting-note database-error" role="alert">{t(recoveryIssue)}</p>}
              <div className="database-actions">
                <button type="button" className="button primary" onClick={() => void saveRecovery()} disabled={locked || !recoveryPhrase}>
                  {busy === 'recovery' && <LoaderCircle className="spin" size={14} />}
                  {status.configured ? t('backupRecoveryReplace') : t('backupRecoverySet')}
                </button>
              </div>
            </fieldset>
          </>
        )}

        {status && draft && (
          <fieldset className="settings-readonly-group backup-form" disabled={locked}>
            <div className="setting-row backup-row-title">
              <div>
                <h4>{t('backupScheduleTitle')}</h4>
                <p>{status.schedule.last_success_date ? t('backupScheduleLast', { date: status.schedule.last_success_date }) : t('backupScheduleNever')}</p>
                {status.schedule.last_error && <p className="database-error" role="alert">{t('backupScheduleFailed', { error: status.schedule.last_error })}</p>}
              </div>
              <Toggle
                label={t('backupScheduleEnabled')}
                checked={draft.enabled}
                disabled={!status.configured}
                onChange={() => setDraft({ ...draft, enabled: !draft.enabled })}
              />
            </div>
            {!status.configured && <p className="setting-note">{t('backupScheduleNeedsRecovery')}</p>}
            <div className="settings-fields">
              <Field
                label={t('backupScheduleTime')}
                value={draft.dailyTime}
                placeholder="02:00"
                hint={t('backupScheduleTimeHint')}
                autoComplete="off"
                onChange={(next) => setDraft({ ...draft, dailyTime: next })}
              />
              <Field
                label={t('backupCap')}
                value={draft.capGiB}
                hint={t('backupCapHint')}
                autoComplete="off"
                onChange={(next) => setDraft({ ...draft, capGiB: next, capEdited: true })}
              />
              <Field label={t('backupKeepDaily')} value={draft.keepDaily} autoComplete="off" onChange={(next) => setDraft({ ...draft, keepDaily: next })} />
              <Field label={t('backupKeepWeekly')} value={draft.keepWeekly} autoComplete="off" onChange={(next) => setDraft({ ...draft, keepWeekly: next })} />
              <Field label={t('backupKeepMonthly')} value={draft.keepMonthly} autoComplete="off" onChange={(next) => setDraft({ ...draft, keepMonthly: next })} />
              <div className="setting-row backup-bodies-row">
                <span>{t('backupScheduleBodies')}</span>
                <Toggle label={t('backupScheduleBodies')} checked={draft.includeBodies} onChange={() => setDraft({ ...draft, includeBodies: !draft.includeBodies })} />
              </div>
            </div>
            <p className="setting-note">{t('backupScheduleBodiesHint')}</p>
            {scheduleIssue && <p className="setting-note database-error" role="alert">{t(scheduleIssue)}</p>}
            <div className="database-actions">
              <button type="button" className="button primary" onClick={() => void saveSchedule()} disabled={locked}>
                {busy === 'schedule' && <LoaderCircle className="spin" size={14} />}
                {t('backupScheduleSave')}
              </button>
            </div>
          </fieldset>
        )}

        {status && (
          <fieldset className="settings-readonly-group backup-form" disabled={locked}>
            <div className="setting-row backup-row-title">
              <div>
                <h4>{t('backupRemoteTitle')}</h4>
                <p>{t('backupRemoteListHint')}</p>
              </div>
              <button
                type="button"
                className="button secondary"
                onClick={() => openEditor(null)}
              >
                <Plus size={14} />
                {t('backupRemoteAdd')}
              </button>
            </div>
            {status.remotes.length === 0 ? (
              <p className="setting-note">{t('backupRemoteNotConfigured')}</p>
            ) : (
              status.remotes.map((remote) => (
                <div className={`api-key-row backup-remote-row${remote.enabled ? '' : ' is-disabled'}`} key={remote.id}>
                  <span className="key-icon" aria-hidden="true">
                    {remote.target.kind === 's3' ? <Database size={16} /> : remote.target.kind === 'webdav' ? <Globe size={16} /> : remote.target.kind === 'sftp' ? <Terminal size={16} /> : <FolderOpen size={16} />}
                  </span>
                  <div>
                    <strong>{remote.name}</strong>
                    <span>{remoteTargetLabel(remote)}</span>
                  </div>
                  <Toggle
                    label={t('toggleNamed', { name: remote.name })}
                    checked={remote.enabled}
                    onChange={() => void toggleRemote(remote)}
                  />
                  <button
                    type="button"
                    className="icon-button"
                    aria-label={t('editNamed', { name: remote.name })}
                    onClick={() => openEditor(remote)}
                  >
                    <Pencil size={15} />
                  </button>
                  <button
                    type="button"
                    className="icon-button danger-icon"
                    aria-label={t('deleteNamed', { name: remote.name })}
                    onClick={() => setPendingDeleteRemote(remote)}
                  >
                    <Trash2 size={15} />
                  </button>
                </div>
              ))
            )}
          </fieldset>
        )}

        {status && (
          <>
            <div className="backup-list-head">
              <h4>{t('backupListTitle')}</h4>
              <div className="database-actions">
                <button type="button" className="button primary" onClick={() => void createNow(true)} disabled={createDisabled}>
                  {(busy === 'create' || creationRunning) && <LoaderCircle className="spin" size={14} />}
                  {t('backupNow')}
                </button>
                <button type="button" className="button secondary" onClick={() => void createNow(false)} disabled={createDisabled}>
                  {t('backupNowWithoutBodies')}
                </button>
                <button type="button" className="button secondary" onClick={() => setRestoring({ mode: 'import' })} disabled={locked}>
                  <Upload size={14} />
                  {t('backupImportButton')}
                </button>
                <button type="button" className="button secondary" onClick={() => void loadStatus()} disabled={loading || locked}>
                  {loading ? <LoaderCircle className="spin" size={14} /> : <RefreshCw size={14} />}
                  {t('refresh')}
                </button>
              </div>
            </div>
            {creating && (
              <p className="setting-note" role="status">
                {t(createPhaseKey(creating.phase))}
              </p>
            )}
            <div className="backup-verify-row">
              <Field
                label={t('backupVerifyPhrase')}
                value={verifyPhrase}
                type="password"
                autoComplete="off"
                hint={t('backupVerifyPhraseHint')}
                onChange={setVerifyPhrase}
              />
            </div>
            {status.backups.length === 0 ? (
              <p className="setting-note">{t('backupEmpty')}</p>
            ) : (
              <div className="backup-table-wrap">
                <table className="management-table backup-table">
                  <thead>
                    <tr>
                      <th>{t('backupColTime')}</th>
                      <th>{t('backupColSize')}</th>
                      <th>{t('backupColBodies')}</th>
                      <th>{t('backupColRemote')}</th>
                      <th className="management-actions">{t('backupColActions')}</th>
                    </tr>
                  </thead>
                  <tbody>
                    {status.backups.map((record) => {
                      // The archive is still being copied away by the gateway.
                      const uploading = record.remote === 'pending'
                      // A verify or restore check is running on this archive;
                      // its phase and decrypt progress come from the listing.
                      const check = checkActive(record.check) ? record.check : null
                      const percent = uploadProgress(record.check?.bytes_done ?? 0, record.check?.bytes_total ?? 0)
                      return (
                      <tr key={record.id}>
                        <td>
                          <strong>{record.created_at ? formatRequestDateTime(record.created_at, locale) : record.id}</strong>
                          <span className="backup-id">{record.id}</span>
                        </td>
                        <td>{formatBackupSize(record.bytes, locale)}</td>
                        <td>{record.include_bodies ? t('backupBodiesIncluded') : t('backupBodiesExcluded')}</td>
                        <td>
                          <strong>{t(remoteSummaryKey(record))}</strong>
                          {record.remotes.length > 0
                            ? record.remotes.map((entry) => {
                                const reason = entry.code ? remoteErrorKey(entry.code) : ''
                                const detail = entry.remote === 'failed' ? (reason ? t(reason) : entry.error) : ''
                                // A copy still running shows the gateway's live count of the
                                // bytes read for it, against the archive's size.
                                const uploading = record.remote === 'pending' && entry.remote === 'pending'
                                const percent = uploadProgress(entry.sent_bytes, record.bytes)
                                return (
                                  <span className="backup-id" key={entry.id} title={entry.error}>
                                    {entry.name}: {t(remoteStateKeys[entry.remote] ?? 'backupRemoteLocal')}
                                    {entry.attempts > 1 && ` · ${t('backupRemoteAttempts', { count: entry.attempts })}`}
                                    {detail && ` — ${detail}`}
                                    {uploading && (
                                      <span className="backup-upload">
                                        <span className="update-progress-track backup-upload-track">
                                          <span className="update-progress-fill" style={{ width: `${percent}%` }} />
                                        </span>
                                        {t('backupUploadPercent', { percent })}
                                      </span>
                                    )}
                                  </span>
                                )
                              })
                            : record.error && <span className="database-error backup-id" title={record.error}>{record.error}</span>}
                          {record.unsaved && <span className="database-error backup-id" role="alert">{t('backupRecordUnsaved', { error: record.unsaved })}</span>}
                          {results[record.id] && <span className="backup-result"><Check size={13} /> {results[record.id]}</span>}
                          {check && (
                            <span className="backup-upload" role="status">
                              {check.phase === 'decrypting' && (
                                <>
                                  <span className="update-progress-track backup-upload-track">
                                    <span className="update-progress-fill" style={{ width: `${percent}%` }} />
                                  </span>
                                  {t('backupCheckDecryptPercent', { percent })}
                                </>
                              )}
                              <span className="backup-check-phase">{t(checkPhaseKey(check.phase))}</span>
                            </span>
                          )}
                        </td>
                        <td className="management-actions">
                          <div className="row-actions">
                            <button type="button" className="icon-button" title={t('backupVerify')} disabled={locked || !!check || !verifyPhrase.trim()} onClick={() => void checkRecord(record, 'verify')}>
                              {check ? <LoaderCircle className="spin" size={15} /> : <ShieldCheck size={15} />}
                            </button>
                            <button type="button" className="icon-button" title={t('backupRestoreCheck')} disabled={locked || !!check || !verifyPhrase.trim()} onClick={() => void checkRecord(record, 'restore-check')}>
                              {check ? <LoaderCircle className="spin" size={15} /> : <Check size={15} />}
                            </button>
                            {check && (
                              <button type="button" className="icon-button" title={t('backupCheckCancel')} disabled={locked} onClick={() => void cancelCheck(record)}>
                                <CircleStop size={15} />
                              </button>
                            )}
                            <a className="icon-button" title={t('backupDownload')} href={backupDownloadPath(record.id)} download={`${record.id}.sepia`} aria-label={t('backupDownload')}>
                              <Download size={15} />
                            </a>
                          <button type="button" className="icon-button" title={t('backupRestoreStart')} disabled={locked} onClick={() => setRestoring({ mode: 'existing', id: record.id })}>
                            <RotateCcw size={15} />
                          </button>
                            <button
                              type="button"
                              className="icon-button danger-icon"
                              title={uploading ? t('backupDeleteUploading') : check ? t('backupDeleteChecking') : canDeleteBackup(record, status.backups) ? t('backupDelete') : t('backupProtected')}
                              disabled={locked || uploading || !!check || !canDeleteBackup(record, status.backups)}
                              onClick={() => setPendingDelete(record)}
                            >
                              <Trash2 size={15} />
                            </button>
                          </div>
                        </td>
                      </tr>
                      )
                    })}
                  </tbody>
                </table>
              </div>
            )}
            <p className="setting-note">{t('backupRestoreNote')}</p>
          </>
        )}
      </section>

      {restoring && (
        <BackupRestoreDialog
          open
          mode={restoring.mode}
          backupId={restoring.id}
          onImportUnknown={() => void loadStatus('mutation')}
          onClose={() => {
            setRestoring(null)
            void loadStatus('mutation')
          }}
        />
      )}
      {editor && (
        <Modal open onClose={dismissEditor} title={t(editor.remote ? 'backupRemoteEdit' : 'backupRemoteAdd')} description={t('backupRemoteDialogHint')}>
          <div className="backup-remote-form">
            <Dropdown
              label={t('backupRemoteKind')}
              value={editor.draft.kind}
              disabled={editor.remote !== null || busy !== null}
              options={[
                { value: 's3', label: t('backupRemoteKindS3') },
                { value: 'webdav', label: t('backupRemoteKindWebdav') },
                { value: 'sftp', label: t('backupRemoteKindSftp') },
                { value: 'local', label: t('backupRemoteKindLocal') },
              ]}
              onChange={(kind) => switchKind(kind as BackupRemoteKind)}
            />
            <Field
              label={t('backupRemoteName')}
              value={editor.draft.name}
              autoComplete="off"
              onChange={(next) => patchDraft({ name: next })}
            />
            <div className="setting-row">
              <span>{t('enabled')}</span>
              <Toggle label={t('enabled')} checked={editor.draft.enabled} onChange={() => updateDraft(draft => ({ ...draft, enabled: !draft.enabled }))} />
            </div>
            {editor.draft.kind === 's3' && (
              <div className="settings-fields">
                <Field label={t('backupRemoteEndpoint')} value={editor.draft.endpoint} placeholder="https://s3.example.com" autoComplete="off" onChange={(next) => patchDraft({ endpoint: next })} />
                <Field label={t('backupRemoteBucket')} value={editor.draft.bucket} placeholder="sepia-backups" autoComplete="off" onChange={(next) => patchDraft({ bucket: next })} />
                <Field label={t('backupRemoteRegion')} value={editor.draft.region} placeholder="us-east-1" autoComplete="off" onChange={(next) => patchDraft({ region: next })} />
                <Field label={t('backupRemotePrefix')} value={editor.draft.prefix} hint={t('backupRemotePrefixHint')} autoComplete="off" onChange={(next) => patchDraft({ prefix: next })} />
                <Field
                  label={t('backupRemoteAccessKey')}
                  value={editor.draft.accessKey}
                  autoComplete="off"
                  hint={editor.remote ? t('backupRemoteAccessKeyKeep') : undefined}
                  onChange={(next) => patchDraft({ accessKey: next })}
                />
                <Field
                  label={t('backupRemoteSecretKey')}
                  value={editor.draft.secretKey}
                  type="password"
                  autoComplete="new-password"
                  hint={editor.remote ? t('backupRemoteSecretKeep') : undefined}
                  onChange={(next) => patchDraft({ secretKey: next })}
                />
              </div>
            )}
            {editor.draft.kind === 'webdav' && (
              <div className="settings-fields">
                <Field
                  label={t('backupRemoteUrl')}
                  value={editor.draft.url}
                  placeholder="https://cloud.example.com/dav/sepia/"
                  hint={t('backupRemoteUrlHint')}
                  autoComplete="off"
                  onChange={(next) => patchDraft({ url: next })}
                />
                <Field
                  label={t('backupRemoteUsername')}
                  value={editor.draft.username}
                  autoComplete="off"
                  hint={editor.remote ? t('backupRemoteUsernameKeep') : undefined}
                  onChange={(next) => patchDraft({ username: next })}
                />
                <Field
                  label={t('backupRemotePassword')}
                  value={editor.draft.password}
                  type="password"
                  autoComplete="new-password"
                  hint={editor.remote ? t('backupRemotePasswordKeep') : undefined}
                  onChange={(next) => patchDraft({ password: next })}
                />
              </div>
            )}
            {editor.draft.kind === 'sftp' && (
              <>
                <div className="settings-fields">
                  <Field label={t('backupRemoteHost')} value={editor.draft.host} autoComplete="off" onChange={(next) => patchDraft({ host: next })} />
                  <Field label={t('backupRemotePort')} value={editor.draft.port} placeholder="22" autoComplete="off" onChange={(next) => patchDraft({ port: next })} />
                  <Field label={t('backupRemotePath')} value={editor.draft.path} placeholder="/srv/backups" autoComplete="off" onChange={(next) => patchDraft({ path: next })} />
                  <Dropdown
                    label={t('backupRemoteAuth')}
                    value={editor.draft.auth}
                    options={[
                      { value: 'password', label: t('backupRemoteAuthPassword') },
                      { value: 'key', label: t('backupRemoteAuthKey') },
                    ]}
                    onChange={(method) => patchDraft({ auth: method as 'password' | 'key' })}
                  />
                  <Field
                    label={t('backupRemoteUsername')}
                    value={editor.draft.username}
                    autoComplete="off"
                    hint={editor.remote ? t('backupRemoteUsernameKeep') : undefined}
                    onChange={(next) => patchDraft({ username: next })}
                  />
                  {editor.draft.auth === 'password' ? (
                    <Field
                      label={t('backupRemotePassword')}
                      value={editor.draft.password}
                      type="password"
                      autoComplete="new-password"
                      hint={editor.remote ? t('backupRemotePasswordKeep') : undefined}
                      onChange={(next) => patchDraft({ password: next })}
                    />
                  ) : (
                    <label className="form-field">
                      <span className="field-label">
                        {t('backupRemotePrivateKey')}
                        <InfoTip text={t('backupRemotePrivateKeyHint')} />
                        {editor.remote && <InfoTip text={t('backupRemotePrivateKeyKeep')} />}
                      </span>
                      <textarea
                        className="field"
                        rows={6}
                        value={editor.draft.privateKey}
                        autoComplete="off"
                        spellCheck={false}
                        onChange={(e) => patchDraft({ privateKey: e.target.value })}
                      />
                    </label>
                  )}
                </div>
                <Field
                  label={t('backupRemoteHostKey')}
                  value={editor.draft.hostKey}
                  placeholder="SHA256:…"
                  hint={t('backupRemoteHostKeyHint')}
                  autoComplete="off"
                  onChange={(next) => patchDraft({ hostKey: next })}
                />
                <div className="database-actions">
                  <button
                    type="button"
                    className="button secondary"
                    disabled={locked || !editor.draft.host.trim()}
                    onClick={() => void readHostKey()}
                  >
                    {readingHost && <LoaderCircle className="spin" size={14} />}
                    {t('backupRemoteReadHostKey')}
                  </button>
                </div>
              </>
            )}
            {editor.draft.kind === 'local' && (
              <Field
                label={t('backupRemoteDirectory')}
                value={editor.draft.directory}
                placeholder="D:\Backups\sepia"
                hint={t('backupRemoteDirectoryHint')}
                autoComplete="off"
                onChange={(next) => patchDraft({ directory: next })}
              />
            )}
            {remoteIssue && <p className="setting-note database-error" role="alert">{t(remoteIssue)}</p>}
            <div className="dialog-actions">
              <button type="button" className="button secondary" onClick={dismissEditor} disabled={busy !== null}>
                {t('cancel')}
              </button>
              <button type="button" className="button primary" onClick={() => void saveRemote()} disabled={locked}>
                {busy === 'remote' && <LoaderCircle className="spin" size={14} />}
                {t('backupRemoteSave')}
              </button>
            </div>
          </div>
        </Modal>
      )}
      {pendingDeleteRemote && (
        <Modal open onClose={() => setPendingDeleteRemote(null)} title={t('backupRemoteDeleteTitle')} description={t('backupRemoteRemoveDescription', { name: pendingDeleteRemote.name })}>
          <div className="dialog-actions">
            <button type="button" className="button secondary" onClick={() => setPendingDeleteRemote(null)} disabled={locked}>
              {t('cancel')}
            </button>
            <button type="button" className="button danger-solid" onClick={() => void removeRemote()} disabled={locked}>
              {busy === 'remote' && <LoaderCircle className="spin" size={14} />}
              {t('backupRemoteRemove')}
            </button>
          </div>
        </Modal>
      )}
      {pendingDelete && (
        <Modal open onClose={() => setPendingDelete(null)} title={t('backupDeleteTitle')} description={t('backupDeleteDescription', { id: pendingDelete.id })}>
          <div className="dialog-actions">
            <button type="button" className="button secondary" onClick={() => setPendingDelete(null)} disabled={locked}>
              {t('cancel')}
            </button>
            <button type="button" className="button danger-solid" onClick={() => void deleteRecord()} disabled={locked}>
              {busy === `delete:${pendingDelete.id}` && <LoaderCircle className="spin" size={14} />}
              {t('backupDeleteConfirm')}
            </button>
          </div>
        </Modal>
      )}
    </>
  )
}
