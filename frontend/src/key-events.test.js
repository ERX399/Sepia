import assert from 'node:assert/strict'
import test from 'node:test'
import { enterIsComposing, onEnterCommit } from './key-events.ts'

// A stand-in for React's synthetic keyboard event: `nativeEvent` carries the
// browser's KeyboardEvent flags (Node has no KeyboardEvent, so plain objects).
const key = (overrides = {}) => {
  const event = {
    key: 'Enter',
    keyCode: 13,
    prevented: 0,
    preventDefault() { event.prevented++ },
    nativeEvent: { isComposing: false },
    ...overrides,
  }
  return event
}

test('an Enter that confirms an IME candidate is left to the input', () => {
  // Chromium: composition is still open when the keydown arrives (#599).
  let commits = 0
  const composing = key({ nativeEvent: { isComposing: true } })
  onEnterCommit(composing, () => commits++)
  assert.equal(commits, 0, 'composing Enter must not commit')
  assert.equal(composing.prevented, 0, 'composing Enter must reach the IME')
  // Safari: the keydown lands after compositionend with keyCode 229.
  const safari = key({ keyCode: 229 })
  onEnterCommit(safari, () => commits++)
  assert.equal(commits, 0)
  assert.equal(safari.prevented, 0)
  assert.equal(enterIsComposing(composing), true)
  assert.equal(enterIsComposing(safari), true)
})

test('an Enter outside composition commits once and is swallowed', () => {
  let commits = 0
  const plain = key()
  onEnterCommit(plain, () => commits++)
  assert.equal(commits, 1)
  assert.equal(plain.prevented, 1)
  assert.equal(enterIsComposing(plain), false)
})

test('other keys never commit', () => {
  let commits = 0
  for (const name of ['Escape', 'a', 'Tab', 'ArrowDown']) {
    const event = key({ key: name })
    onEnterCommit(event, () => commits++)
    assert.equal(event.prevented, 0, name)
  }
  assert.equal(commits, 0)
})
