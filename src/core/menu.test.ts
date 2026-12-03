import { describe, it, expect } from 'bun:test'
import { readMenu, pickOption } from './menu.js'

// Captured from a real tab on 2026-12-03 (`cctabs scrollback`, an AskUserQuestion
// menu): the stream drops spaces and runs lines together, and the prompt that
// asked for the menu, higher up, holds the same question text.
const PROMPT = `> call the AskUserQuestion tool once, with the single question 'Which colour should the key-fixture test use?' (header 'Colour') and three options: Red, Green, Blue.`
const MENU = `──────────────────── ☐ Colour Which colour should the key-fixture test use?❯ 1. Red   Use red for the key-fxture test.2. Green
Usegreenforthekey-fixturetest.
3.Blue
Useblueforthekey-fixturetest.
4.Typesomething.
────────────────────
5.Chataboutthis

Entertoselect·↑/↓tonavigate·Esctocancel
──────────────────key-fixture─`
const SCREEN = `${PROMPT}\n\n✻ (4s · ↓54 tokens)\n\n${MENU}`
const Q = 'Which colour should the key-fixture test use?'

describe('readMenu', () => {
  it('reads the options and the cursor off a real captured menu', () => {
    const m = readMenu(SCREEN, Q)!
    expect(m.options.map((o) => o.n)).toEqual([1, 2, 3, 4, 5])
    expect(m.options[1].text.startsWith('Green')).toBe(true)
    expect(m.cursor).toBe(1)
    expect(m.options[3].text).toBe('Typesomething.')
  })

  it('matches the question with or without spaces, but not a different one', () => {
    expect(readMenu(SCREEN, 'Which colour should')).not.toBeNull()
    expect(readMenu(SCREEN, 'Whichcolourshould')).not.toBeNull()
    expect(readMenu(SCREEN, 'which COLOUR should')).not.toBeNull()
    expect(readMenu(SCREEN, 'Which flavour should')).toBeNull()
  })

  it('finds no menu when the question is only in the prompt above, with no menu drawn', () => {
    expect(readMenu(`${PROMPT}\n\n✻ Thinking…`, Q)).toBeNull()
  })

  it('finds no menu once it has been answered (the footer is gone)', () => {
    expect(readMenu(`${SCREEN.replace(/Entertoselect.*$/m, '')}\n⏺ Green`, Q)).toBeNull()
  })

  it('sees the cursor after it moved down', () => {
    const moved = SCREEN.replace('❯ 1. Red', '1. Red').replace('test.2. Green', 'test.❯2. Green')
    const m = readMenu(moved, Q)!
    expect(m.cursor).toBe(2)
    expect(m.options[0].text.endsWith('❯')).toBe(false)
  })

  it('refuses a question from an earlier, answered menu', () => {
    const earlier = MENU.replace(Q, 'An older question?')
    expect(readMenu(`${MENU}\n⏺ Red\n${earlier}`, Q)).toBeNull()
  })

  it('reads a permission prompt too', () => {
    const p = `Bash command\n  rm -rf build\nDo you want to proceed?\n❯ 1. Yes\n  2. Yes, and don't ask again for rm commands\n  3. No, and tell Claude what to do differently (esc)\n\nEsc to cancel`
    const m = readMenu(p, 'Do you want to proceed?')!
    expect(m.options.length).toBe(3)
    expect(pickOption(m, 'No')).toEqual({ ok: true, n: 3 })
  })
})

describe('pickOption', () => {
  const m = readMenu(SCREEN, Q)!
  it('takes a number', () => expect(pickOption(m, '3')).toEqual({ ok: true, n: 3 }))
  it('takes a label, case-insensitively', () => expect(pickOption(m, 'green')).toEqual({ ok: true, n: 2 }))
  it('refuses a number that is not there', () => expect(pickOption(m, '9').ok).toBe(false))
  it('refuses a label nothing starts with', () => expect(pickOption(m, 'Purple').ok).toBe(false))
  it('refuses an ambiguous label instead of guessing', () => {
    const p = readMenu(`Do you want to proceed?\n❯ 1. Yes\n2. Yes, and don't ask again\n3. No\nEsc to cancel`, 'Do you want to proceed?')!
    expect(pickOption(p, 'Yes').ok).toBe(false)
    expect(pickOption(p, '1')).toEqual({ ok: true, n: 1 })
  })
})
