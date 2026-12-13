#!/usr/bin/env node
'use strict'

const { parseArgs } = require('node:util')
const path = require('node:path')
const { packFramework, presets } = require('..')

const usage = `Usage: websnap-framework [project-dir] [options]

Snapshots the production build of an Astro, SvelteKit, Nuxt, React Router or
Angular project (build it first) and optionally pushes it.

Options:
  --framework <name>   ${Object.keys(presets).join(', ')} or auto (default)
  --name <name>        Reference name for the snapshot
  --store <dir>        Content store directory
  --push <target>      Directory, ssh://host/path, s3://, gs:// or azure:// location
  --activate           Activate the pushed release (release roots)
  --output <file>      Also write a portable .snap bundle
  --descriptor <file>  Also write the .snap.json descriptor
  --sign <keyfile>     Sign with an Ed25519 secret key file
  --json               Print the result as JSON
  -h, --help           Show this help`

function main() {
  const { values, positionals } = parseArgs({
    allowPositionals: true,
    options: {
      framework: { type: 'string' },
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
  const abs = (p) => (p ? path.resolve(p) : undefined)
  const remote = (p) => p && (/^[a-z][a-z0-9+.-]*:\/\//i.test(p) || /^[^/\\:]{2,}:/.test(p))
  return packFramework(positionals[0] ?? '.', {
    framework: values.framework,
    name: values.name,
    store: abs(values.store),
    push: remote(values.push) ? values.push : abs(values.push),
    activate: values.activate,
    output: abs(values.output),
    descriptor: abs(values.descriptor),
    signingKey: abs(values.sign),
  }).then((r) => {
    if (values.json) {
      const { artifact, ...rest } = r
      console.log(JSON.stringify({ ...rest, root: artifact.root, runtime: artifact.runtime }, null, 2))
      return
    }
    console.log(`Framework  ${r.framework}`)
    console.log(`Snapshot   ${r.snapshot}`)
    console.log(`Directory  ${r.artifact.root}`)
    console.log(`Files      ${r.files}`)
    const { server, start } = r.artifact.runtime
    if (start) console.log(`Start      ${start}`)
    else if (server) console.log(`Server     node ${server}`)
    if (r.artifact.runtime.install) console.log(`Install    ${r.artifact.runtime.install} (on the server, in the release)`)
    if (r.pushed) console.log(`Pushed     ${r.pushed.payloadBytes} bytes sent${r.pushed.activated ? ', activated' : ''}`)
  })
}

Promise.resolve()
  .then(main)
  .catch((err) => {
    console.error(`websnap-framework: ${err.message}`)
    process.exitCode = 1
  })
