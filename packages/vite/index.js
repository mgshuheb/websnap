import path from 'node:path'
import { createRequire } from 'node:module'

const require = createRequire(import.meta.url)

function bytes(n) {
  const units = ['B', 'KiB', 'MiB', 'GiB']
  let i = 0
  while (n >= 1024 && i < units.length - 1) {
    n /= 1024
    i++
  }
  return `${i === 0 ? n : n.toFixed(1)} ${units[i]}`
}

/**
 * Snapshots Vite's build output after a production build. Optionally writes a
 * portable bundle and descriptor, and pushes to a release root.
 *
 * @param {import('./index.d.ts').WebSnapViteOptions} [options]
 * @returns {import('vite').Plugin}
 */
export default function websnap(options = {}) {
  let outDir
  let root
  let logger
  let failed = false
  const enabled = options.enabled ?? process.env.WEBSNAP_DISABLE !== '1'

  return {
    name: 'websnap',
    apply: 'build',
    enforce: 'post',
    configResolved(config) {
      root = config.root
      outDir = path.resolve(config.root, config.build.outDir)
      logger = config.logger
    },
    buildEnd(err) {
      failed = Boolean(err)
    },
    async closeBundle() {
      if (!enabled || failed) return
      // Loaded lazily so a missing native binary only affects builds that use the plugin.
      const ws = options.sdk ?? require('@websnap/core')
      const rel = (p) => (p ? path.resolve(root, p) : undefined)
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
        logger.warn(`[websnap] ${p} appears to contain a private key`)
      }
      logger.info(
        `[websnap] snapshot ${packed.snapshot} (${packed.files} files, ${bytes(packed.bytes)}; ` +
          `${bytes(packed.storedBytes)} new in store)`,
      )
      if (options.push) {
        // ssh://host/path and host:path are remote; anything else is a local directory.
        const remote = /^ssh:\/\//.test(options.push) || /^[^/\\:]{2,}:/.test(options.push)
        const dest = remote ? options.push : path.resolve(root, options.push)
        const r = await ws.push(packed.snapshot, dest, { ...common, activate: options.activate ?? false })
        logger.info(
          `[websnap] pushed to ${options.push}: ${bytes(r.payloadBytes)} sent, ${bytes(r.reusedBytes)} reused` +
            (r.activated ? ', activated' : ''),
        )
      }
      if (typeof options.onSnapshot === 'function') {
        await options.onSnapshot(packed)
      }
    },
  }
}
