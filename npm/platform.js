'use strict'
// Which of the package's builds runs on this machine. Shared by the launcher and postinstall.
const { existsSync } = require('node:fs')
const { join } = require('node:path')

const TARGETS = ['darwin-arm64', 'darwin-x64', 'linux-x64', 'linux-arm64', 'win32-x64', 'win32-arm64']

function target() {
  const t = `${process.platform}-${process.arch}`
  return TARGETS.includes(t) ? t : null
}

function binaryPath() {
  const t = target()
  if (!t) return null
  const p = join(__dirname, '..', 'dist', t, process.platform === 'win32' ? 'cctabs.exe' : 'cctabs')
  return existsSync(p) ? p : null
}

module.exports = { TARGETS, target, binaryPath }
