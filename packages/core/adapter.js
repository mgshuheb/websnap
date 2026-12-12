'use strict'

const fs = require('node:fs')
const path = require('node:path')

/**
 * Packs the artifact an adapter describes. Adapters are plain objects passed
 * in by the caller; nothing is discovered or loaded automatically.
 */
async function packArtifact(ws, adapter, projectDir = '.', options = {}) {
  if (!adapter || typeof adapter.artifact !== 'function') {
    throw new TypeError('adapter must provide artifact(projectDir)')
  }
  const dir = path.resolve(projectDir)
  if (typeof adapter.detect === 'function' && !(await adapter.detect(dir))) {
    const err = new Error(`${adapter.name ?? 'adapter'} does not recognize ${dir}`)
    err.code = 'WEBSNAP_INVALID_INPUT'
    throw err
  }
  const a = await adapter.artifact(dir)
  const { onArtifact, ...packOptions } = options
  const result = await ws.pack(a.root, {
    ...packOptions,
    exclude: [...(a.exclude ?? []), ...(options.exclude ?? [])],
    include: [...(a.include ?? []), ...(options.include ?? [])],
    runtime: { ...(a.runtime ?? {}), ...(options.runtime ?? {}) },
  })
  if (typeof adapter.packed === 'function') await adapter.packed(result)
  if (typeof onArtifact === 'function') await onArtifact(a, result)
  return { ...result, artifact: a }
}

/**
 * Generic Node.js adapter: snapshots an explicitly named build directory that
 * already contains its production dependencies. It never runs package scripts
 * or prunes dependencies; it records runtime metadata from package.json.
 */
function nodeAdapter({ dir = '.', entry } = {}) {
  return {
    name: 'node',
    detect: (project) => fs.existsSync(path.join(path.resolve(project, dir), 'package.json')),
    artifact(project) {
      const root = path.resolve(project, dir)
      const pkg = JSON.parse(fs.readFileSync(path.join(root, 'package.json'), 'utf8'))
      const runtime = { platform: `${process.platform}-${process.arch}` }
      if (pkg.engines?.node) runtime.node = pkg.engines.node
      const main = entry ?? pkg.main
      if (main) runtime.entry = main
      if (pkg.type) runtime.module = pkg.type
      return { root, runtime }
    },
  }
}

module.exports = { packArtifact, nodeAdapter }
