#!/usr/bin/env node
// Build the Rust core's Node binding for this machine and put it where the comparison test looks for it:
// crates/cctabs-core-node/cctabs-core.node (git-ignored). Not part of `npm run build`: cctabs does not ship it yet.
import { execFileSync } from 'child_process'
import { copyFileSync } from 'fs'
import { join, dirname } from 'path'
import { fileURLToPath } from 'url'

const root = join(dirname(fileURLToPath(import.meta.url)), '..')
execFileSync('cargo', ['build', '--release', '-p', 'cctabs-core-node'], { cwd: root, stdio: 'inherit' })
const lib = { darwin: 'libcctabs_core_node.dylib', linux: 'libcctabs_core_node.so', win32: 'cctabs_core_node.dll' }[process.platform]
if (!lib) throw new Error(`no binding build for ${process.platform}`)
const out = join(root, 'crates', 'cctabs-core-node', 'cctabs-core.node')
copyFileSync(join(root, 'target', 'release', lib), out)
console.log(`built ${out}`)
