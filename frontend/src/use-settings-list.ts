import { useEffect, useLayoutEffect, useRef, useState } from 'react'

export type ReloadSettingsList = (onLoaded?: () => void) => Promise<'loaded' | 'failed' | 'stale'>

export function useSettingsList<Item>(
  read: (signal: AbortSignal) => Promise<Item[]>,
  notify: (message: string) => void,
) {
  const [items, setItems] = useState<Item[]>([])
  const mounted = useRef(false)
  const active = useRef<AbortController | null>(null)
  const isMounted = () => mounted.current

  const load: ReloadSettingsList = async (onLoaded) => {
    if (!isMounted()) return 'stale'
    active.current?.abort()
    const request = new AbortController()
    active.current = request
    try {
      const next = await read(request.signal)
      // A StrictMode remount can be live again when an old read settles.
      if (active.current !== request) return 'stale'
      setItems(next)
      onLoaded?.()
      return 'loaded'
    } catch (cause) {
      if (active.current !== request) return 'stale'
      notify(cause instanceof Error ? cause.message : String(cause))
      return 'failed'
    } finally {
      if (active.current === request) active.current = null
    }
  }

  useLayoutEffect(() => {
    mounted.current = true
    return () => {
      mounted.current = false
      active.current?.abort()
      active.current = null
    }
  }, [])
  useEffect(() => { void load() }, [])

  // Rows this console already holds, such as a write's reply, ahead of its readback.
  const replace = (next: Item[]) => setItems(next)
  return { items, load, isMounted, replace }
}
