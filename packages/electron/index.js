'use strict'

// Content updates for Electron apps. The installed app (Electron, its main
// process and a bundled copy of its web content) is updated as usual; this
// module keeps the web content (or any directory the app loads) following a
// signed WebSnap channel in the app's data directory. Updates are fetched
// incrementally, verified, built beside the running release and activated
// atomically; the app uses them from its next start.

const path = require('node:path')
const fs = require('node:fs')
const { pathToFileURL } = require('node:url')
const ws = require('@websnap/core')

function createUpdater(options) {
  const o = options || {}
  if (typeof o.source !== 'string' || o.source === '') throw new TypeError('`source` is required')
  if (typeof o.root !== 'string' || o.root === '') throw new TypeError('`root` is required')
  const keys = Array.isArray(o.trustedKeys) && o.trustedKeys.length > 0
  const pinned = typeof o.trustRoot === 'string' && o.trustRoot !== ''
  if (keys === pinned) {
    // Whoever can write the bucket could otherwise replace the application.
    throw new TypeError('give either `trustedKeys` (at least one public key) or `trustRoot`; updates must be signed')
  }
  const syncOptions = {
    ...(keys ? { trustedKeys: o.trustedKeys } : { trustRoot: o.trustRoot }),
    requireSignature: true,
    requireRelease: o.requireRelease === true,
    threshold: o.threshold,
    maxAge: o.maxAge,
    stateDir: o.stateDir,
    keepReleases: o.keepReleases ?? 2,
    allowHttp: o.allowHttp === true,
  }
  for (const k of Object.keys(syncOptions)) if (syncOptions[k] === undefined) delete syncOptions[k]
  const reference = o.reference ?? null
  // The release this process loaded (or would load) its content from, and
  // the one an update installed since. One activation per process keeps
  // the release in use from being pruned while it is still served.
  let loaded
  let installed = null

  async function current() {
    return ws.current(o.root)
  }

  async function contentDir(fallback) {
    const c = await current()
    if (loaded === undefined) loaded = c ? c.snapshot : null
    return c ? c.dir : fallback
  }

  async function check() {
    const r = await ws.sync(o.source, reference, o.root, { ...syncOptions, dryRun: true })
    return { available: r.changed, snapshot: r.snapshot }
  }

  async function update(opts) {
    const u = opts || {}
    if (installed) {
      return { changed: false, snapshot: installed, restartRequired: true }
    }
    if (loaded === undefined) loaded = (await current())?.snapshot ?? null
    const r = await ws.sync(o.source, reference, o.root, {
      ...syncOptions,
      onProgress: u.onProgress,
      signal: u.signal,
    })
    if (r.changed) installed = r.snapshot
    return {
      changed: r.changed,
      snapshot: r.snapshot,
      restartRequired: r.changed && r.snapshot !== loaded,
      fetchedBytes: r.fetched ? r.fetched.payloadBytes : 0,
    }
  }

  async function rollback() {
    const r = await ws.rollback(o.root)
    installed = r.snapshot === loaded ? null : r.snapshot
    return r
  }

  return { current, contentDir, check, update, rollback }
}

// Maps a request path to a file inside `dir`; null when it names no
// regular file or would leave `dir`.
function resolveAsset(dir, urlPath) {
  let p = String(urlPath).split(/[?#]/)[0]
  let decoded
  try {
    decoded = decodeURIComponent(p)
  } catch {
    return null
  }
  const parts = decoded.split('/')
  const out = [dir]
  for (const part of parts) {
    if (part === '') continue
    if (part === '.' || part === '..' || /[\\:\0]/.test(part)) return null
    out.push(part)
  }
  if (parts[parts.length - 1] === '') out.push('index.html')
  const file = path.join(...out)
  try {
    return fs.statSync(file).isFile() ? file : null
  } catch {
    return null
  }
}

// A handler for Electron's protocol.handle(scheme, handler) serving the
// directory `dir()` names. Pass Electron's `net`, which reads file: URLs
// with the right content types.
function createAssetHandler(options) {
  const o = options || {}
  if (typeof o.dir !== 'function') throw new TypeError('`dir` must be a function returning a directory')
  if (!o.net || typeof o.net.fetch !== 'function') throw new TypeError("pass Electron's `net` module as `net`")
  return async (request) => {
    if (request.method !== 'GET' && request.method !== 'HEAD') {
      return new Response('method not allowed', { status: 405 })
    }
    const file = resolveAsset(o.dir(), new URL(request.url).pathname)
    if (!file) return new Response('not found', { status: 404 })
    return o.net.fetch(pathToFileURL(file).toString())
  }
}

module.exports = { createUpdater, createAssetHandler, resolveAsset }
