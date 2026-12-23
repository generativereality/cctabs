// Every number on the home page, measured on one Mac (Apple silicon). Change a row only with a new measurement, and
// say when in MEASURED. Sizes are MB (10^6 bytes).
export const MEASURED = '18–21 Dec 2026'

export const TOOLS = {
  cctabs: { name: 'cctabs', version: '0.10.3', us: true },
  orca: { name: 'Orca', version: '1.4.317' },
  herdr: { name: 'Herdr TUI', version: '0.9.5' },
  herdrApp: { name: 'Herdr app', version: '0.1.21' },
  squad: { name: 'Claude Squad', version: '1.0.20' },
}

export const CHARTS = [
  {
    key: 'mem',
    tab: 'Memory',
    title: 'Memory beside 5 idle Claude Code sessions',
    say: 'What each tool adds, Claude Code itself left out. cctabs adds nothing between commands and runs in the terminal you already have (Tabby, Orca, Herdr TUI or the Herdr app; in that last one, a 6 MB helper per tab brings the tab back after a restart).',
    values: { cctabs: 0, herdr: 27, squad: 33, herdrApp: 166, orca: 927 },
    notes: { cctabs: 'peaks at 18 MB', orca: '+ 61 MB shells' },
  },
  {
    key: 'dl',
    tab: 'Download',
    title: 'Download',
    say: 'The Mac (arm64) release asset.',
    values: { cctabs: 2.0, orca: 334, herdr: 22.5, squad: 1.8 },
    notes: {},
  },
  {
    key: 'disk',
    tab: 'On disk',
    title: 'Size on disk',
    say: 'The installed program.',
    values: { cctabs: 4.2, orca: 843, herdr: 24.3, squad: 4.6 },
    notes: { herdr: '+ 65 MB app' },
  },
]
