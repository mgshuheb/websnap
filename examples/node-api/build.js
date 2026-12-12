// Produces a self-contained production artifact in build/: compiled sources,
// package metadata and production dependencies only.
'use strict'

const fs = require('node:fs')
const path = require('node:path')
const { execFileSync } = require('node:child_process')

const out = path.join(__dirname, 'build')
fs.rmSync(out, { recursive: true, force: true })
fs.cpSync(path.join(__dirname, 'src'), out, { recursive: true })
const pkg = JSON.parse(fs.readFileSync(path.join(__dirname, 'package.json'), 'utf8'))
delete pkg.scripts
fs.writeFileSync(path.join(out, 'package.json'), JSON.stringify(pkg, null, 2) + '\n')
const npm = process.platform === 'win32' ? 'npm.cmd' : 'npm'
execFileSync(npm, ['install', '--omit=dev', '--no-audit', '--no-fund', '--no-package-lock', '--workspaces=false'], {
  cwd: out,
  stdio: 'inherit',
  shell: process.platform === 'win32',
})
