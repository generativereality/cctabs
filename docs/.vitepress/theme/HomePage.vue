<script setup>
import '@fontsource-variable/geist/wght.css'
import '@fontsource-variable/geist-mono/wght.css'
import { onBeforeUnmount, onMounted, ref } from 'vue'
import BenchCard from './BenchCard.vue'
import HomeHeadline from './HomeHeadline.vue'
import { MEASURED } from './bench.js'

// Claude Code takes one command at a time, so each has its own copy button.
const INSTALL = ['/plugin marketplace add generativereality/plugins', '/plugin install cctabs@generativereality']
const GITHUB = 'https://github.com/generativereality/cctabs'

// Named here on purpose: the one place on this site that names other apps.
const APPS = [
  ['Agent Herder', 'https://agentherder.com', 'agentherder'],
  ['Revenue Magnet', 'https://revenuemag.net', 'revenuemag'],
  ['The Revenue Assistant', 'https://therevenueassistant.com', 'therevenueassistant'],
  ['Remember This', 'https://rememberthis.ai', 'rememberthis'],
  ['My Transcriber', 'https://mytranscriber.app', 'mytranscriber'],
  ['Mind My Money', 'https://mindmy.money', 'mindmy'],
  ['Clerk.AI', 'https://clerkai.eu', 'clerkai'],
  ['At Your Service', 'https://atyourservice.ai', 'atyourservice'],
]

const COMMANDS = [
  ['cctabs new auth ~/code/app -b work', 'a named tab, on your work account'],
  ['cctabs sessions', 'every session: busy, or waiting for you'],
  ['cctabs scrollback auth 40', 'what that tab is doing, without switching'],
  ['cctabs send auth "run the tests and fix what fails"'],
  ['cctabs restore', 'after a reboot: every tab back, named, in order'],
]

const copied = ref('')
async function copy(command) {
  try {
    await navigator.clipboard.writeText(command)
    copied.value = command
    setTimeout(() => (copied.value = ''), 1400)
  } catch {}
}

// "how it was measured" links into a folded table: open it when it is asked for.
const table = ref(null)
function openTable() {
  if (location.hash === '#numbers' && table.value) table.value.open = true
}
onMounted(() => {
  openTable()
  window.addEventListener('hashchange', openTable)
})
onBeforeUnmount(() => window.removeEventListener('hashchange', openTable))
</script>

<template>
  <div class="cchome">
    <div class="wrap">
      <nav aria-label="Main">
        <a class="mark" href="/">cc<b>tabs</b></a>
        <span><a href="/guide/getting-started">Docs</a><a :href="GITHUB">GitHub</a></span>
      </nav>

      <main>
        <div class="hero">
          <div id="get-started-in-60-seconds">
            <HomeHeadline />
            <p class="lede">So it can message them and hand out work. Your terminal and your tabs stay as they are, with no tmux and no dashboard. Works in Tabby, Orca, Herdr TUI and the Herdr app.</p>
            <div v-for="command in INSTALL" :key="command" class="term install"><span class="p">❯</span><code class="typed">{{ command }}</code><button type="button" class="copy" aria-live="polite" @click="copy(command)">{{ copied === command ? 'copied' : 'copy' }}</button></div>
            <p class="say">Inside Claude Code, one at a time. Then ask Claude which tabs are open, and it sets up the rest with you. Or the program on its own: <code>curl -fsSL https://raw.githubusercontent.com/generativereality/cctabs/main/install.sh | bash</code>. <a href="/guide/getting-started">Getting started</a>, Windows included. Stuck? <a :href="`${GITHUB}/issues/new`">Ask here</a>.</p>
          </div>
          <BenchCard />
        </div>

        <div class="usedby">
          <span class="lbl">USED BY</span>
          <div class="apps">
            <a v-for="[name, href, icon] in APPS" :key="name" :href="href"><img :src="`/apps/${icon}.webp`" alt="" width="40" height="40">{{ name }}</a>
          </div>
        </div>

        <section id="how-it-works">
          <h2>How it works</h2>
          <div class="facts">
            <div><h3>Your tabs, not a dashboard</h3><p>Each session is an ordinary tab in your terminal. Keybindings, scrolling and copy-paste work as they always do.</p></div>
            <div><h3>Claude hands out the work</h3><p>It opens tabs by name, reads any tab without switching to it, and sends it a prompt. The send checks the message arrived.</p></div>
            <div><h3>Nothing runs between commands</h3><p>One native program of a few megabytes. It starts in about 10 ms, does its job and exits. Only in the Herdr app does a 6 MB helper stay beside each tab, to bring it back after a restart.</p></div>
          </div>
          <div class="term multi" tabindex="0" role="group" aria-label="Example commands">
            <div v-for="[cmd, why] in COMMANDS" :key="cmd"><span class="p">❯</span>{{ ` ${why ? cmd.padEnd(37) : cmd}` }}<span v-if="why" class="c">{{ `# ${why}` }}</span></div>
          </div>
        </section>

        <section id="everything-else-it-does">
          <h2>What else it does</h2>
          <div class="picks">
            <div class="pick"><div class="need">Run one tab on your own Claude account, the next on a client's, another on Codex CLI or a local model</div><a class="tool" href="/guide/configuration#multiple-claude-accounts">cctabs account</a></div>
            <div class="pick"><div class="need">Out of quota: move the session to another account, whole conversation included</div><a class="tool" href="/reference/commands#cctabs-profile-copy">cctabs profile-copy</a></div>
            <div class="pick"><div class="need">Branch a conversation into a new tab and try another way</div><a class="tool" href="/reference/commands#cctabs-fork">cctabs fork</a></div>
            <div class="pick"><div class="need">Suspend tabs you aren't using: they keep their place and stop taking memory</div><a class="tool" :href="`${GITHUB}/blob/main/skills/cctabs/references/suspended-tabs.md`">suspended tabs</a></div>
          </div>
          <div class="facts">
            <div><h3>Built for 20+ sessions</h3><p>Around ten sessions you can still juggle by hand. Past that you need orchestration. cctabs names every tab, shows which sessions are busy and which are waiting for you, and lets Claude open, read and message the rest.</p></div>
            <div><h3>Restore after a restart</h3><p>Restart the computer and every tab comes back, named, in its original order, resumed where it left off. cctabs can also restart Tabby itself, or the whole fleet onto a new Claude Code version, without losing a conversation.</p></div>
            <div><h3>Any account, any backend, per tab</h3><p>Tabs a session spawns stay on its account, and resume finds each session under the account it belongs to. When one account runs out of quota, move the session to another account and pick it up there.</p></div>
            <div><h3>Claude drives the tabs</h3><p>One plugin gives Claude Code the skill to use cctabs, and Claude installs the CLI the first time you ask for a tab. Claude checks what is already running, opens new tabs, starts sessions in them, reads their output and sends them work.</p></div>
            <div><h3>Claude Code and Codex CLI</h3><p>cctabs runs both, and one set of tabs can mix them. Colour the tabs, one colour per Claude account, or sort them by recent activity.</p></div>
            <div><h3>macOS, Windows and Linux</h3><p>Tested on macOS and Windows 11. On Linux it is tested in Herdr TUI and the Herdr app; Tabby and Orca haven't been tried there yet.</p></div>
          </div>
          <p class="say more"><a href="/guide/features">Everything it does, with the demo</a><a href="/guide/workflows#resuming-after-a-restart">How restore works</a><a href="/restore-claude-code-sessions-after-a-reboot">Every session back after a reboot</a><a href="/reference/commands#cctabs-color">Tab colours</a><a href="/reference/commands#cctabs-sort">Sorting tabs</a><a href="/reference/commands">All commands</a></p>
        </section>

        <section id="supported-terminals">
          <h2>cctabs and the others</h2>
          <p class="say">cctabs isn't instead of Orca or Herdr: it runs inside them, and inside <a href="https://tabby.sh">Tabby</a>. Pick the terminal you like, and cctabs makes its Claude tabs aware of each other.</p>
          <div class="picks">
            <div class="pick"><div class="need">One desktop app with its own window for many kinds of agents</div><div class="tool"><a href="https://onorca.dev">Orca</a> (cctabs runs in it)</div></div>
            <div class="pick"><div class="need">A terminal program built around agents in panes. The new Herdr app is a separate program; cctabs can move your Claude tabs from one to the other</div><div class="tool"><a href="https://herdr.dev/tui">Herdr TUI</a> or the <a href="https://herdr.dev">Herdr app</a> (cctabs runs in both)</div></div>
            <div class="pick"><div class="need">You live in tmux</div><div class="tool">Claude Squad</div></div>
          </div>
          <p class="say more"><a href="/guide/features#supported-terminals">Supported terminals and platforms</a><a href="/guide/what-is-cctabs">How it compares</a><a href="/many-claude-code-sessions">8 ways to manage many sessions</a></p>
        </section>

        <section id="why-i-built-it">
          <h2>Why I built it</h2>
          <div class="why">
            <p>I usually have more than 50 Claude Code sessions open. I started cctabs for myself in March, and it has been how I work ever since: thousands of pull requests at work have come out of sessions in its tabs. My team runs parallel sessions the same way, and it has taken our PR throughput up about four to five times.</p>
            <p class="sig">Fred Motin (<a href="https://github.com/motin">@motin</a>)</p>
          </div>
        </section>

        <section id="numbers">
          <h2>Every number</h2>
          <details ref="table">
            <summary>The full table and how it was measured</summary>
            <div class="tablewrap" tabindex="0" role="group" aria-label="Comparison table">
              <table>
                <thead><tr><td></td><th scope="col">What you install</th><th scope="col">Download (Mac, arm64)</th><th scope="col">On disk</th><th scope="col">Memory, 5 idle Claude Code sessions</th><th scope="col">Needs</th><th scope="col">Agents it runs</th><th scope="col">Tied to</th></tr></thead>
                <tbody>
                  <tr class="us"><th scope="row">cctabs<span>0.10.3</span></th><td>one native program (Rust)</td><td class="num">2.0 MB</td><td class="num">4.2 MB</td><td>0 MB of its own: nothing runs between commands (a command peaks at 18 MB). In the Herdr app, 6 MB per tab. Plus the terminal it drives: Tabby 1.0.238 443 MB, or Orca or Herdr TUI as in their rows</td><td>a terminal: Tabby, Orca, Herdr TUI or the Herdr app</td><td>Claude Code, Codex, opencode, pi, oh-my-pi, Hermes, Grok Build</td><td>nothing: works in any of the four</td></tr>
                  <tr><th scope="row">Orca<span>1.4.317</span></th><td>a desktop app (Electron)</td><td class="num">334 MB</td><td class="num">843 MB</td><td>927 MB, plus 61 MB in the login shells it starts each tab in</td><td>–</td><td>any agent that runs in a terminal</td><td>Orca</td></tr>
                  <tr><th scope="row">Herdr<span>TUI 0.9.5, app 0.1.21</span></th><td>two separate programs: a terminal program (TUI), and a desktop app with herdr-core</td><td class="num">22.5 MB (TUI)</td><td class="num">24.3 MB (TUI), 65 MB (app)</td><td>TUI 27 MB, plus the terminal you run it in. The app with herdr-core 166 MB</td><td>–</td><td>any agent it can start</td><td>Herdr</td></tr>
                  <tr><th scope="row">Claude Squad<span>1.0.20</span></th><td>one native program (Go)</td><td class="num">1.8 MB</td><td class="num">4.6 MB</td><td>33 MB with its tmux server, plus the terminal you run it in</td><td>tmux, git</td><td>Claude Code, Codex, Gemini, Aider</td><td>tmux</td></tr>
                </tbody>
              </table>
            </div>
            <p class="method">Measured on one Mac (Apple silicon), {{ MEASURED }}; cctabs and Orca again on 21 Dec, after their latest releases. Download sizes are the GitHub release assets; on disk is the installed program. Memory is the summed resident memory of every process the tool adds, read after 5 Claude Code sessions had sat idle for at least 60 s. Claude Code itself (about 190–230 MB a session) is left out of every figure. Each tool ran as its own copy with its own data folder.</p>
          </details>
        </section>
      </main>

      <footer>
        <span>By Augmented Mind. Part of the <a href="https://generativereality.dev">generativereality</a> tools. MIT.</span>
        <span class="links"><a href="/guide/what-is-cctabs">Guide</a><a href="/reference/commands">Commands</a><a href="/changelog">Changelog</a><a href="https://www.npmjs.com/package/@generativereality/cctabs">npm</a><a :href="GITHUB">GitHub</a><a href="/privacy">Privacy</a></span>
      </footer>
    </div>
  </div>
</template>

<style src="./home.css"></style>
