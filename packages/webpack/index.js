'use strict'

const path = require('node:path')

function bytes(n) {
  const units = ['B', 'KiB', 'MiB', 'GiB']
  let i = 0
  while (n >= 1024 && i < units.length - 1) {
    n /= 1024
    i++
  }
  return `${i === 0 ? n : n.toFixed(1)} ${units[i]}`
}

/** URLs (ssh://, s3://, gs://, azure://) and scp-like host:path are remote. */
function isRemote(target) {
  return /^[a-z][a-z0-9+.-]*:\/\//i.test(target) || /^[^/\\:]{2,}:/.test(target)
}

/**
 * Snapshots the compiler's output directory after a successful production
 * build, and optionally writes a bundle and descriptor or pushes the
 * snapshot to a release root or bucket. Works with webpack 5 and Rspack.
 */
class WebSnapPlugin {
  /** @param {import('./index.d.ts').WebSnapWebpackOptions} [options] */
  constructor(options = {}) {
    this.options = options
  }

  apply(compiler) {
    const options = this.options
    if (options.enabled === false || (options.enabled === undefined && process.env.WEBSNAP_DISABLE === '1')) return
    compiler.hooks.done.tapPromise('WebSnapPlugin', async (stats) => {
      const logger = compiler.getInfrastructureLogger('websnap')
      // Development builds and watch rebuilds are skipped unless asked for.
      if (options.enabled === undefined && compiler.options.mode !== 'production') return
      if (compiler.watchMode && !options.watch) return
      if (stats.hasErrors()) {
        logger.warn('the build has errors; no snapshot taken')
        return
      }
      const root = compiler.context
      const outDir = compiler.options.output.path
      // Loaded lazily so a missing native binary only affects builds that use the plugin.
      const ws = options.sdk ?? require('@websnap/core')
      const rel = (p) => (p ? path.resolve(root, p) : undefined)
      for (const [key, p] of [['output', options.output], ['descriptor', options.descriptor]]) {
        const abs = rel(p)
        if (abs && !path.relative(outDir, abs).startsWith('..') && !path.isAbsolute(path.relative(outDir, abs))) {
          throw new Error(`[websnap] ${key} ${p} is inside the output directory; write it elsewhere`)
        }
      }
      const common = { store: rel(options.store) }
      const packed = await ws.pack(outDir, {
        ...common,
        name: options.name,
        exclude: options.exclude,
        include: options.include,
        signingKey: rel(options.signingKey),
        output: rel(options.output),
        descriptor: rel(options.descriptor),
        runtime: options.runtime,
      })
      for (const p of packed.suspicious) {
        logger.warn(`${p} appears to contain a private key`)
      }
      logger.info(
        `snapshot ${packed.snapshot} (${packed.files} files, ${bytes(packed.bytes)}; ` +
          `${bytes(packed.storedBytes)} new in store)`,
      )
      if (options.push) {
        const dest = isRemote(options.push) ? options.push : path.resolve(root, options.push)
        const r = await ws.push(packed.snapshot, dest, { ...common, activate: options.activate ?? false })
        logger.info(
          `pushed to ${options.push}: ${bytes(r.payloadBytes)} sent, ${bytes(r.reusedBytes)} reused` +
            (r.activated ? ', activated' : ''),
        )
      }
      if (typeof options.onSnapshot === 'function') {
        await options.onSnapshot(packed)
      }
    })
  }
}

module.exports = WebSnapPlugin
module.exports.WebSnapPlugin = WebSnapPlugin
module.exports.default = WebSnapPlugin
