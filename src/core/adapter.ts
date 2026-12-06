import type { AllData, Block, SessionStatus, Workspace } from '../types/index.js'
import type { DraftState } from './input-draft.js'
import {
  resolveTerminal,
  printUnsupportedTerminalError,
  printWaveWithdrawnError,
} from './terminal.js'
import { TabbyAdapter } from './tabby.js'
import { OrcaAdapter } from './orca.js'
import { HerdrAdapter } from './herdr.js'
import type { TabMatchOptions } from './tab-match.js'

/**
 * The shared shape every backend adapter presents to the commands layer. New
 * methods should be added here first, then implemented in each adapter.
 *
 * Tabby is the only adapter today; the interface stays in place because it is
 * what a new terminal backend implements (and because the Block / Workspace
 * shape it speaks is now baked into the commands layer). Each Tabby tab maps
 * to a single Block with view='term'.
 */
/** What a backend-native prompt delivery (see `submitPrompt`) observed. */
export interface PromptDelivery {
  /** The backend took the input. False means nothing usable was typed. */
  accepted: boolean
  /** The agent started (or queued) a turn for it: the prompt was submitted. */
  submitted: boolean
  /** The backend could watch for submission at all; when false, `submitted` is a guess. */
  observed: boolean
  /** One line for messages: the stages the backend reported, and any warning. */
  detail: string
}

export interface TerminalAdapter {
  // -- bulk reads / lifecycle --
  getAllData(): Promise<AllData>
  closeSocket(): void
  blocksList(): Block[]

  // -- per-block reads --
  scrollback(blockId: string, lastN?: number): string
  confirmScrollbackEmpty(blockId: string, attempts?: number, intervalMs?: number): Promise<boolean>
  detectSessionStatus(blockId: string): SessionStatus

  // -- mutations --
  deleteBlock(blockId: string): void
  newTab(focusWindowId?: string): Promise<boolean>
  waitForNewBlock(
    beforeIds: Set<string>,
    timeoutMs?: number,
  ): Promise<{ blockId: string; tabId: string } | null>
  renameTab(tabId: string, name: string): Promise<void>
  sendInput(blockId: string, text: string): Promise<unknown>

  /**
   * Optional fast path: create a tab that launches `command args` in `cwd`
   * with `title` already set, and return the new tab's ids *directly* — no
   * newTab() + waitForNewBlock() polling and no separate renameTab(). Adapters
   * whose backend hands back the new tab id synchronously (e.g. Tabby's plugin)
   * implement this; the rest leave it undefined and callers fall back to the
   * newTab()/waitForNewBlock() dance.
   *
   * CONCURRENCY: only safe to call in parallel when the backend advertises
   * `spawn-waits-for-pty` via backendCapabilities(). Otherwise the backend
   * makes each new tab the active one as it spawns, and a terminal tab only
   * starts its command once it first becomes active — fire N in parallel and
   * the ones that lose activation before their frontend attaches never spawn a
   * process at all. Without that capability, create serially with a settle gap.
   */
  openTabDirect?(opts: {
    cwd: string
    title: string
    command: string
    args: string[]
    /** Insert the new tab right after the currently-active tab, not at the end. */
    afterActive?: boolean
    /**
     * Tab colour to apply as part of the create, so the tab never renders
     * uncoloured first. Only send this when the backend advertises `tab-color`
     * — a backend without it drops the field silently.
     */
    color?: string | null
    /**
     * Keep the CALLING tab in front: once the new tab's process is running,
     * select the caller again. Needs `tab-focus`; without it the new tab stays
     * in front, with one warning. Not for batch opens (restore): a focus change
     * between two creates can starve the next tab of the focus it starts on.
     */
    background?: boolean
  }): Promise<{ blockId: string; tabId: string }>

  /** Reorder the tab bar to match `order` (tab ids); unlisted tabs keep order and sort after. */
  reorderTabs?(order: string[]): Promise<void>

  /**
   * Set an existing tab's colour, or clear it with `null`. Guard calls with the
   * `tab-color` capability: an older backend has no such route, so an
   * unguarded call fails the command over a cosmetic change.
   */
  setTabColor?(tabId: string, color: string | null): Promise<void>

  /**
   * Capability tokens advertised by the backend, for feature detection.
   *
   * Users routinely run a CLI that is newer than the terminal-side plugin it
   * talks to, so behaviour that depends on a backend fix has to be probed, not
   * assumed. Adapters with no notion of capabilities leave this undefined;
   * callers must treat that as "none".
   *
   * Known tokens:
   *   `spawn-waits-for-pty` — openTabDirect serialises concurrent creates and
   *     only resolves once the new tab's process is actually running, making
   *     parallel spawning safe.
   *   `tab-color` — tabs carry a colour: openTabDirect accepts one, setTabColor
   *     changes it, and blocksList reports it.
   *   `stable-pid` — blocksList reports each tab's `shellPid`, and
   *     currentTabId() matches on it. Without it the only pid on offer is a
   *     spawn-time snapshot that is usually dead (see Block.shellPid).
   */
  backendCapabilities?(): Promise<string[]>

  /**
   * What is in a Claude input box in this block right now, read from the
   * screen (see core/input-draft.ts). `unknown` when the backend can't see the
   * screen — an older plugin without the `screen` capability, or a tab whose
   * frontend never attached — which callers must treat as "no evidence", not
   * as "empty".
   */
  inputDraft?(blockId: string): Promise<DraftState>

  /**
   * A second look at a `draft` that inputDraft read, for a backend whose
   * screen can't show dimming and so can't tell Claude's dim prompt
   * suggestion from typed text (Orca). Only called by the draft guard, just
   * before cctabs types into the box anyway, so it may touch the box as long
   * as it leaves it as it found it. Returns the corrected state.
   */
  confirmDraft?(blockId: string, draft: Extract<DraftState, { state: 'draft' }>): Promise<DraftState>

  /**
   * The block's visible screen as text, one line per row — the CURRENT render
   * only. `null` when the backend can't show it (no `screen` capability, or a
   * tab whose frontend never attached); callers then fall back to scrollback.
   */
  screenText?(blockId: string): Promise<string | null>

  /**
   * Deliver `text` as a submitted prompt through the backend's own agent-aware
   * path, which knows the agent in the tab and reports whether the turn started
   * (Orca's `terminal send --enter`). Replaces cctabs' paste-fingerprint and
   * Enter-retry loop when present.
   *
   * Returns `null` when the backend cannot do this for this tab — it does not
   * recognise an agent there (a shell, an agent it has no provider for) —
   * BEFORE anything is typed, so the caller can fall back to keystrokes.
   */
  submitPrompt?(blockId: string, text: string, opts?: { waitSec?: number }): Promise<PromptDelivery | null>

  // -- query helpers (pure data manipulation) --
  resolveTab(
    query: string,
    tabsById: Map<string, Block[]>,
    tabNames: Map<string, string>,
    opts?: TabMatchOptions,
  ): string[]
  resolveBlock(query: string, blocks: Block[]): Block[]
  resolveWorkspace(
    workspaces: Workspace[],
    query: string,
  ): Array<{ data: Workspace['workspacedata']; windowId: string }>

  // -- current-context helpers ("which tab am I running in?") --
  /** Tab the cctabs process is currently running in, or '' if unknown. */
  currentTabId(): string
  /** Block the cctabs process is currently running in, or '' if unknown.
   * On Tabby this is the same as currentTabId (1:1 tab↔block mapping). */
  currentBlockId(): string
  /** Workspace the cctabs process is currently running in, or '' if unknown. */
  currentWorkspaceId(): string
}

/**
 * The adapter for the running terminal, or `null` when there isn't one.
 *
 * For commands that must still answer when cctabs has no terminal to talk to —
 * `whoami` is the case: a plain terminal, an SSH hop or CI has no tab, and
 * "unknown" is a real answer there rather than an error. Everything else wants
 * `requireAdapter()` and its self-documenting exit.
 */
export function optionalAdapter(): TerminalAdapter | null {
  const terminal = resolveTerminal()
  if (terminal === 'tabby') return new TabbyAdapter()
  if (terminal === 'orca') return new OrcaAdapter()
  if (terminal === 'herdr') return new HerdrAdapter()
  return null
}

/** Returns the adapter that matches the running terminal. Exits with a clear
 * error message if none is supported. */
export function requireAdapter(): TerminalAdapter {
  // resolveTerminal() (not detectTerminal()) so an SSH session whose
  // TERM_PROGRAM is empty still resolves to Tabby when the plugin answers on
  // this host — the probe only runs in the otherwise-unknown case.
  const terminal = resolveTerminal()
  if (terminal === 'tabby') {
    return new TabbyAdapter()
  }
  if (terminal === 'orca') {
    return new OrcaAdapter()
  }
  if (terminal === 'herdr') {
    return new HerdrAdapter()
  }
  if (terminal === 'wave') {
    printWaveWithdrawnError()
    process.exit(1)
  }
  printUnsupportedTerminalError(terminal)
  process.exit(1)
}
