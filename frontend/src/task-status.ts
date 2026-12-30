const READ_TIMEOUT_MS = 15_000
const TRACKING_TIMEOUT_MS = 180_000
const MAX_FAILURES = 4

export function waitForTask(signal: AbortSignal, delay: number) {
  return new Promise<void>(resolve => {
    if (signal.aborted) return resolve()
    const timer = setTimeout(finish, delay)
    function finish() {
      clearTimeout(timer)
      signal.removeEventListener('abort', finish)
      resolve()
    }
    signal.addEventListener('abort', finish, { once: true })
  })
}

async function readWithin<T>(signal: AbortSignal, limit: number, read: (signal: AbortSignal) => Promise<T>) {
  const request = new AbortController()
  const abort = () => request.abort()
  const timer = setTimeout(abort, limit)
  signal.addEventListener('abort', abort, { once: true })
  // A transport may ignore abort, including while reading the response body.
  const interrupted = new Promise<never>((_, reject) => {
    request.signal.addEventListener('abort', () => reject(new TypeError('Status read interrupted')), { once: true })
  })
  try {
    return await Promise.race([read(request.signal), interrupted])
  } finally {
    clearTimeout(timer)
    signal.removeEventListener('abort', abort)
  }
}

function transient(cause: unknown) {
  if (cause instanceof Error && 'status' in cause) {
    return [502, 503, 504].includes(Number(cause.status))
  }
  return cause instanceof TypeError || (cause instanceof Error && cause.name === 'NetworkError')
}

/** Only status GETs are retried. A missing snapshot is a successful read
 * whose meaning belongs to the job protocol. Null means tracking stopped. */
export function createTaskStatusReader<T>(
  signal: AbortSignal,
  interval: number,
  read: (signal: AbortSignal) => Promise<T>,
) {
  const deadline = Date.now() + TRACKING_TIMEOUT_MS
  return async (immediate = false): Promise<{ value: T } | null> => {
    for (let attempt = 0; attempt < MAX_FAILURES; attempt++) {
      if (!immediate || attempt > 0) await waitForTask(signal, Math.min(interval, deadline - Date.now()))
      const remaining = deadline - Date.now()
      if (signal.aborted || remaining <= 0) return null
      try {
        const value = await readWithin(signal, Math.min(READ_TIMEOUT_MS, remaining), read)
        return signal.aborted || Date.now() >= deadline ? null : { value }
      } catch (cause) {
        if (signal.aborted || !transient(cause) || Date.now() >= deadline) return null
      }
    }
    return null
  }
}
