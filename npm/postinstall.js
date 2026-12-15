'use strict'
// After `npm install -g @generativereality/cctabs`: put the native cctabs where npm's `cctabs` link points,
// so running cctabs starts the program directly instead of Node first (esbuild does the same).
// Windows keeps the launcher: npm's .cmd shim runs it through Node. Anything that goes wrong here leaves
// the launcher in place, which still works, so this never fails the install.
const fs = require('node:fs')
const path = require('node:path')
const { binaryPath } = require('./platform.js')

try {
  if (process.platform === 'win32') process.exit(0)
  const bin = binaryPath()
  if (!bin) process.exit(0)
  const launcher = path.join(__dirname, 'cctabs.js')
  const tmp = launcher + '.tmp'
  fs.copyFileSync(bin, tmp)
  fs.chmodSync(tmp, 0o755)
  fs.renameSync(tmp, launcher)
} catch {
  // The launcher stays; cctabs still runs.
}
