import type { ApiClientKey } from './api'
import type { ConsoleSession } from './gateway-workspace'

type KeySession = Pick<ConsoleSession, 'role' | 'can_edit' | 'site_role'>

export function keyActions<Key extends Pick<ApiClientKey, 'id' | 'copyable'>>(
  session: KeySession | null | undefined,
  keys: readonly Key[],
) {
  const canCopy = session?.role === 'admin' && session.can_edit === true
  const canManage = canCopy && session.site_role !== 'replica'
  return {
    canCopy,
    canManage,
    managedKey: (id: number | null) => canManage ? keys.find((key) => key.id === id) : undefined,
    copyTarget: (id: number | null) => canCopy ? keys.find((key) => key.id === id && key.copyable) : undefined,
  }
}
