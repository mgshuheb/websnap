#!/usr/bin/env node
'use strict'

const { parseArgs } = require('node:util')
const path = require('node:path')
const { packNext } = require('..')

const usage = `Usage: websnap-next [project-dir] [options]

Snapshots a Next.js standalone build (run \`next build\` first).

Options:
  --name <name>        Reference name for the snapshot
  --store <dir>        Content store directory
  --push <target>      Release root: a directory or ssh://host/path
  --activate           Activate the pushed release
  --output <file>      Also write a portable .snap bundle
  --descriptor <file>  Also write the .snap.json descriptor
  --sign <keyfile>     Sign with an Ed25519 secret key file
  --json               Print the result as JSON
  -h, --help           Show this help`

function main() {
  const { values, positionals } = parseArgs({
    allowPositionals: true,
    options: {
      name: { type: 'string' },
      store: { type: 'string' },
      push: { type: 'string' },
      activate: { type: 'boolean' },
      output: { type: 'string' },
      descriptor: { type: 'string' },
      sign: { type: 'string' },
      json: { type: 'boolean' },
      help: { type: 'boolean', short: 'h' },
    },
  })
  if (values.help) {
    console.log(usage)
    return
  }
  const dir = path.resolve(positionals[0] ?? '.')
  const abs = (p) => (p ? path.resolve(p) : undefined)
  return packNext(dir, {
    name: values.name,
    store: abs(values.store),
    push: values.push,
    activate: values.activate,
    output: abs(values.output),
    descriptor: abs(values.descriptor),
    signingKey: abs(values.sign),
  }).then((r) => {
    if (values.json) {
      console.log(JSON.stringify(r, null, 2))
      return
    }
    console.log(`Snapshot   ${r.snapshot}`)
    console.log(`Files      ${r.files}`)
    console.log(`Server     node ${r.server}`)
    if (r.pushed) console.log(`Pushed     ${r.pushed.payloadBytes} bytes sent${r.pushed.activated ? ', activated' : ''}`)
  })
}

Promise.resolve()
  .then(main)
  .catch((err) => {
    console.error(`websnap-next: ${err.message}`)
    process.exitCode = 1
  })
