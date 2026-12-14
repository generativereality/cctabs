#!/usr/bin/env node
// The npm install's launcher. cctabs is one native program (Rust, no Node): this file only finds the build
// for this machine inside the package and runs it. On macOS and Linux `postinstall.js` replaces this file
// with that program, so Node is not even started; this launcher is what runs on Windows, and anywhere the
// install scripts were skipped (`--ignore-scripts`, bun, pnpm).
'use strict'
const { spawnSync } = require('node:child_process')
const { binaryPath } = require('./platform.js')

const bin = binaryPath()
if (!bin) {
  process.stderr.write(` ERROR  cctabs has no build for ${process.platform}-${process.arch}. See https://cctabs.com for the platforms it runs on.\n`)
  process.exit(1)
}
const r = spawnSync(bin, process.argv.slice(2), { stdio: 'inherit', windowsHide: false })
if (r.error) {
  process.stderr.write(` ERROR  could not start ${bin}: ${r.error.message}\n`)
  process.exit(1)
}
if (r.signal) process.kill(process.pid, r.signal)
process.exit(r.status ?? 1)
