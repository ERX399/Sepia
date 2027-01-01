// Keyboard-event helpers shared by every text input whose Enter "adds" the
// typed value (a model id, a route pattern, a normalization mapping).
//
// While an IME is composing, Enter confirms the candidate, not the input:
// Chromium reports that keydown with `isComposing === true` (and Safari, whose
// keydown arrives after compositionend, with `keyCode === 229`). Acting on it
// adds the unfinished pinyin to the list (#599).

/** True when Enter should be left to the IME instead of handled as a commit. */
export function enterIsComposing(event: { nativeEvent?: Event; keyCode?: number }): boolean {
  const native = event.nativeEvent as KeyboardEvent | undefined
  return native?.isComposing === true || event.keyCode === 229
}

/** Run `commit` for an Enter that is not an IME candidate confirmation. */
export function onEnterCommit(event: { key: string; nativeEvent?: Event; keyCode?: number; preventDefault: () => void }, commit: () => void): void {
  if (event.key !== 'Enter' || enterIsComposing(event)) return
  event.preventDefault()
  commit()
}
