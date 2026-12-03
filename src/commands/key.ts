import { define } from 'gunshi'
import { consola } from 'consola'
import { requireAdapter } from '../core/adapter.js'
import { readTab } from '../core/open-session.js'
import { resolveTabTarget } from '../core/tab-target.js'
import { pickOption, readMenu } from '../core/menu.js'

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms))

/**
 * `cctabs key <tab> <option> --question <text>` — answer the menu a tab is
 * showing (a question, a permission prompt, a plan approval) with one option.
 *
 * `send` is the wrong tool for a menu: typed text goes nowhere useful while a
 * menu has the keyboard, and a bare Enter picks whatever the cursor happens to
 * be on. This presses one named option, and only when the menu on screen asks
 * the question the caller expects — so an answer chosen for one question can
 * never land on a different one that appeared in the meantime.
 *
 * Like the trust dialog (open-session.ts), Enter is pressed only once the
 * cursor has been SEEN on the chosen option: move by the difference, re-read,
 * then confirm. An unreadable cursor means nothing is pressed.
 */
export const keyCommand = define({
  name: 'key',
  description: 'Answer the menu a tab is showing (a question, a permission prompt) with one option, by number or label. Presses it only when the menu asks the --question you expect, and only once the cursor is seen on that option.',
  args: {
    target: { type: 'positional', description: 'Tab name, tab ID prefix, or block ID prefix' },
    question: { type: 'string', short: 'q', description: 'Text the menu\'s question must contain (spaces and case in it don\'t matter). Required: it is what stops an answer meant for one question landing on another.' },
    dry: { type: 'boolean', description: 'Show the menu as read and the option that would be pressed, and press nothing' },
  },
  async run(ctx) {
    const query = ctx.positionals[1]
    const choice = ctx.positionals[2]
    const question = ctx.values.question as string | undefined
    if (!query || !choice) { consola.error('Usage: cctabs key <tab> <option> --question "<text of the question>"'); process.exit(1) }
    if (!question?.trim()) { consola.error('--question is required: the text the menu\'s question must contain.'); process.exit(1) }

    const adapter = requireAdapter()
    const { tabsById, tabNames } = await adapter.getAllData()
    const resolved = resolveTabTarget(adapter, query, tabsById, tabNames)
    if (!resolved.ok) {
      consola.error(resolved.message)
      for (const line of resolved.lines ?? []) consola.log(line)
      process.exit(1)
    }
    const { blockId } = resolved.target
    const tab = resolved.target.name ?? blockId.slice(0, 8)
    const read = async () => readMenu(await readTab(adapter, blockId, 80), question)

    const menu = await read()
    if (!menu) {
      consola.error(`"${tab}" shows no menu asking "${question}". Nothing pressed. Check with: cctabs scrollback ${tab}`)
      process.exit(2)
    }
    const pick = pickOption(menu, choice)
    if (!pick.ok) { consola.error(`Not pressed: ${pick.why}.`); process.exit(3) }
    const label = menu.options.find((o) => o.n === pick.n)!.text.slice(0, 60)

    if (ctx.values.dry) {
      for (const o of menu.options) consola.log(`${o.n === menu.cursor ? '❯' : ' '} ${o.n}. ${o.text.slice(0, 70)}`)
      consola.info(`Would press option ${pick.n} (${label}). Nothing pressed (--dry).`)
      return
    }

    for (let attempt = 0; attempt < 4; attempt++) {
      const now = attempt === 0 ? menu : await read()
      if (!now) break
      if (now.cursor === undefined) { await sleep(500); continue }
      const delta = pick.n - now.cursor
      for (let i = 0; i < Math.abs(delta); i++) {
        await adapter.sendInput(blockId, delta > 0 ? '\x1b[B' : '\x1b[A')
        await sleep(150)
      }
      if (delta !== 0) await sleep(400)
      const after = await read()
      if (!after || after.cursor !== pick.n) continue

      await adapter.sendInput(blockId, '\r')
      for (let i = 0; i < 12; i++) {
        await sleep(500)
        if (!(await read())) {
          consola.success(`Answered "${tab}": ${pick.n}. ${label}`)
          return
        }
      }
      consola.warn(`Pressed Enter on option ${pick.n} in "${tab}", but the menu is still on screen. Check with: cctabs scrollback ${tab}`)
      process.exit(4)
    }
    consola.error(`Could not see the cursor reach option ${pick.n} in "${tab}", so Enter was not pressed. Check with: cctabs scrollback ${tab}`)
    process.exit(4)
  },
})
