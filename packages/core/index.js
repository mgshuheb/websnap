'use strict'

const native = require('./binding.js')

const CODE = /^\[websnap:([a-z_]+)\] /

/**
 * Adapts a native operation taking `arity` positional arguments followed by
 * options. `onProgress` and `signal` are split off the options and passed
 * natively; errors are rewritten to carry a stable `code`.
 */
function wrap(fn, arity) {
  return async function websnapCall(...args) {
    const positional = args.slice(0, arity)
    while (positional.length < arity) positional.push(undefined)
    const { onProgress, signal, ...options } = args[arity] ?? {}
    if (onProgress !== undefined && typeof onProgress !== 'function') {
      throw new WebSnapError('option `onProgress` must be a function', 'WEBSNAP_INVALID_INPUT')
    }
    let token = null
    let detach = () => {}
    if (signal) {
      if (signal.aborted) throw new WebSnapError('operation cancelled', 'WEBSNAP_CANCELLED')
      token = new native.CancelToken()
      const abort = () => token.cancel()
      signal.addEventListener('abort', abort, { once: true })
      detach = () => signal.removeEventListener('abort', abort)
    }
    try {
      return await fn(...positional, options, onProgress ?? null, token)
    } catch (err) {
      const m = err && typeof err.message === 'string' && CODE.exec(err.message)
      if (m) throw new WebSnapError(err.message.slice(m[0].length), 'WEBSNAP_' + m[1].toUpperCase())
      throw err
    } finally {
      detach()
    }
  }
}

class WebSnapError extends Error {
  constructor(message, code) {
    super(message)
    this.name = 'WebSnapError'
    this.code = code
  }
}

const ops = {
  pack: 1,
  inspect: 1,
  verify: 1,
  restore: 2,
  diff: 2,
  exportBundle: 2,
  importBundle: 1,
  push: 2,
  deploy: 2,
  pull: 2,
  sync: 3,
  distribute: 2,
  rollback: 2,
  current: 1,
  tag: 2,
  history: 0,
  gc: 0,
  generateKey: 1,
  publicKey: 1,
}

for (const [name, arity] of Object.entries(ops)) {
  module.exports[name] = wrap(native[name], arity)
}
module.exports.version = native.version
const adapter = require('./adapter.js')
module.exports.packArtifact = (a, dir, options) => adapter.packArtifact(module.exports, a, dir, options)
module.exports.nodeAdapter = adapter.nodeAdapter
module.exports.WebSnapError = WebSnapError
