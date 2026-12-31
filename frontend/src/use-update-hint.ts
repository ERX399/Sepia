import { useEffect, useState } from 'react'
import { api } from './api'
import { parseUpdateHint, type UpdateHint } from './self-update'

/** How often the topbar re-reads the gateway's cached release lookup. */
export const UPDATE_HINT_INTERVAL_MS = 5 * 60 * 1000
/** A read that found the lookup being refreshed is repeated sooner. */
const REFRESHING_RETRY_MS = 5000
/** Fired on `window` by whoever made the gateway look up releases (the System page's check). */
export const UPDATE_HINT_EVENT = 'sepia-update-hint'

/**
 * The newest release the gateway knows about, for the topbar's update icon.
 * The read answers from a cache on every role; a failed read (offline, an
 * older gateway without the endpoint) keeps the last answer.
 */
export function useUpdateHint(): UpdateHint | null {
  const [hint, setHint] = useState<UpdateHint | null>(null)
  useEffect(() => {
    const controller = new AbortController()
    const { signal } = controller
    let timer: number | undefined
    const read = async () => {
      try {
        const result = parseUpdateHint(await api<unknown>('/api/v1/update/hint', { signal }))
        if (signal.aborted) return
        setHint(result.hint)
        if (result.refreshing) timer = window.setTimeout(() => void read(), REFRESHING_RETRY_MS)
      } catch {
        // Unreachable, or a gateway without the hint endpoint.
      }
    }
    const readNow = () => {
      if (signal.aborted) return
      window.clearTimeout(timer)
      void read()
    }
    const onVisibility = () => {
      if (document.visibilityState === 'visible') readNow()
    }
    void read()
    window.addEventListener(UPDATE_HINT_EVENT, readNow)
    document.addEventListener('visibilitychange', onVisibility)
    const interval = window.setInterval(() => {
      if (document.visibilityState === 'visible') readNow()
    }, UPDATE_HINT_INTERVAL_MS)
    return () => {
      controller.abort()
      window.clearTimeout(timer)
      window.clearInterval(interval)
      window.removeEventListener(UPDATE_HINT_EVENT, readNow)
      document.removeEventListener('visibilitychange', onVisibility)
    }
  }, [])
  return hint
}
