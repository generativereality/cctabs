/**
 * Reading a numbered menu off a tab — the one Claude Code draws for a question
 * (AskUserQuestion), a permission prompt or a plan approval — so `cctabs key`
 * can answer it with the option a person chose. Pure.
 *
 * What a captured menu looks like (2026-12-03, Claude Code, scrollback form):
 *
 *   ☐ Colour Which colour should the key-fixture test use?❯ 1. Red   Use red …2. Green
 *   Usegreenforthekey-fixturetest.
 *   3.Blue
 *   …
 *   Entertoselect·↑/↓tonavigate·Esctocancel
 *
 * The stream drops spaces and runs lines together, so, like trustDialogState,
 * everything here works on the text with ALL whitespace removed. The question
 * is matched the same way, so `--question "Which colour"` matches
 * "Whichcolour".
 *
 * Options are found in order after the question: "1." first, then "2." after
 * it, and so on, so a "2." inside an earlier option's description can't be
 * taken for option 2 unless it comes before the real one. An option's text is
 * everything up to the next option, label and description run together, so a
 * label is matched as a prefix of it.
 */

export interface MenuOption {
  n: number
  /** Label and description, whitespace removed. */
  text: string
}

export interface Menu {
  options: MenuOption[]
  /** The option the cursor (❯) is on, if it can be seen. */
  cursor?: number
}

export const squash = (s: string) => s.replace(/\s+/g, '')

/** The footer every Claude Code selection menu draws. */
const FOOTER = /Entertoselect|Entertoconfirm|Esctocancel/i
const CURSOR = /[❯›>]$/

/**
 * The menu asking `question` at the bottom of `buffer`, or null when no menu
 * with that question is on screen. The question must sit above the options and
 * the footer below them: a question that only appears higher up (in the prompt
 * that asked for it, say) is not a menu.
 */
export function readMenu(buffer: string, question: string): Menu | null {
  const flat = squash(buffer)
  const footers = [...flat.matchAll(new RegExp(FOOTER.source, 'gi'))]
  if (!footers.length) return null
  const last = footers[footers.length - 1].index!
  const q = squash(question)
  if (!q) return null
  // Case doesn't matter; toLowerCase keeps every index here in place.
  const start = flat.toLowerCase().lastIndexOf(q.toLowerCase(), last)
  if (start < 0) return null
  // The menu ends at the first footer after the question. One footer line
  // matches twice ("Enter to select … Esc to cancel"), so a later match on the
  // same line is fine; one further down means a newer menu is on screen and
  // the question belonged to an earlier one.
  const end = footers.find((f) => f.index! > start)!.index!
  if (last - end > 80) return null

  const region = flat.slice(start + q.length, end)
  const found: Array<{ n: number; at: number; after: number }> = []
  let from = 0
  for (let n = 1; n < 100; n++) {
    const at = region.indexOf(`${n}.`, from)
    if (at < 0) break
    found.push({ n, at, after: at + `${n}.`.length })
    from = at + 1
  }
  if (found.length < 2) return null

  const menu: Menu = { options: [] }
  for (let i = 0; i < found.length; i++) {
    const { n, at, after } = found[i]
    const next = i + 1 < found.length ? found[i + 1].at : region.length
    let text = region.slice(after, next).replace(/[─━│┃╭╮╰╯┌┐└┘]+/g, '')
    // The next option's cursor mark sits at the end of this one's text.
    if (CURSOR.test(text) && i + 1 < found.length) { text = text.slice(0, -1); menu.cursor = found[i + 1].n }
    menu.options.push({ n, text })
    if (CURSOR.test(region.slice(0, at)) && menu.cursor === undefined && i === 0) menu.cursor = n
  }
  return menu
}

/**
 * Which option `choice` names: a number ("2"), or a label ("Green") matched
 * case-insensitively as the start of the option's text. A label that starts
 * more than one option is refused as ambiguous rather than guessed.
 */
export function pickOption(menu: Menu, choice: string): { ok: true; n: number } | { ok: false; why: string } {
  const list = menu.options.map((o) => `${o.n}. ${o.text.slice(0, 40)}`).join(' | ')
  if (/^\d+$/.test(choice.trim())) {
    const n = Number(choice.trim())
    return menu.options.some((o) => o.n === n) ? { ok: true, n } : { ok: false, why: `there is no option ${n} (options: ${list})` }
  }
  const want = squash(choice).toLowerCase()
  if (!want) return { ok: false, why: 'the option is empty' }
  const hits = menu.options.filter((o) => o.text.toLowerCase().startsWith(want))
  if (hits.length === 1) return { ok: true, n: hits[0].n }
  if (hits.length > 1) return { ok: false, why: `"${choice}" starts options ${hits.map((h) => h.n).join(' and ')}; give the number` }
  return { ok: false, why: `no option starts with "${choice}" (options: ${list})` }
}
