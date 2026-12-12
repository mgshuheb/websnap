'use strict'

const fs = require('node:fs')
const path = require('node:path')

/**
 * Returns a Next.js config with `output: 'standalone'`, the self-contained
 * server output WebSnap distributes.
 */
function withWebSnap(nextConfig = {}) {
  return { ...nextConfig, output: 'standalone' }
}

/**
 * Completes a standalone build so it runs on its own: Next.js leaves
 * `.next/static` and `public` for the deployer to copy next to `server.js`.
 * Returns the directory to snapshot.
 */
function prepareStandalone(projectDir = '.', { distDir = '.next' } = {}) {
  const dist = path.resolve(projectDir, distDir)
  const standalone = path.join(dist, 'standalone')
  // In a monorepo, Next nests the app under its path relative to the tracing root.
  const appDir = fs.existsSync(standalone) ? locateApp(standalone, distDir) : undefined
  if (!appDir) {
    const err = new Error(
      `no server.js found under ${standalone}. Set \`output: 'standalone'\` in next.config (or wrap it with withWebSnap) and run \`next build\`.`,
    )
    err.code = 'WEBSNAP_INVALID_INPUT'
    throw err
  }
  copyTree(path.join(dist, 'static'), path.join(appDir, distDir, 'static'))
  copyTree(path.resolve(projectDir, 'public'), path.join(appDir, 'public'))
  return { root: standalone, appDir, server: path.relative(standalone, path.join(appDir, 'server.js')) }
}

function locateApp(standalone, distDir) {
  const stack = [standalone]
  while (stack.length) {
    const dir = stack.shift()
    if (fs.existsSync(path.join(dir, 'server.js')) && fs.existsSync(path.join(dir, distDir))) return dir
    for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
      if (e.isDirectory() && e.name !== 'node_modules' && e.name !== distDir) stack.push(path.join(dir, e.name))
    }
  }
  return undefined
}

function copyTree(src, dest) {
  if (!fs.existsSync(src)) return
  fs.rmSync(dest, { recursive: true, force: true })
  fs.cpSync(src, dest, { recursive: true, verbatimSymlinks: true })
}

/**
 * Prepares the standalone output and snapshots it. `options` are passed to
 * `@websnap/core`'s `pack`; `push` and `activate` distribute the result.
 */
async function packNext(projectDir = '.', options = {}) {
  const ws = options.sdk ?? require('@websnap/core')
  const { root, server } = prepareStandalone(projectDir, options)
  const runtime = { node: `>=${process.versions.node.split('.')[0]}`, server, ...(options.runtime ?? {}) }
  const { push, activate, distDir, sdk, ...packOptions } = options
  const packed = await ws.pack(root, { ...packOptions, runtime })
  let pushed
  if (push) {
    pushed = await ws.push(packed.snapshot, push, { store: options.store, activate: activate ?? false })
  }
  return { ...packed, root, server, pushed }
}

/** Next.js standalone adapter for `packArtifact` from @websnap/core. */
const adapter = {
  name: 'nextjs',
  detect: (dir) => ['next.config.js', 'next.config.mjs', 'next.config.ts'].some((f) => fs.existsSync(path.join(dir, f))),
  artifact(dir) {
    const { root, server } = prepareStandalone(dir)
    return { root, runtime: { node: `>=${process.versions.node.split('.')[0]}`, server } }
  },
}

module.exports = { withWebSnap, prepareStandalone, packNext, adapter }
