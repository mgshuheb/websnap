'use strict'

const native = require('./binding.js')

const CODE = /^\[websnap:([a-z_]+)\] /

/** Rewrites native errors so they carry a stable `code`, e.g. `WEBSNAP_INTEGRITY`. */
function wrap(fn) {
  return async function websnapCall(...args) {
    try {
      return await fn(...args)
    } catch (err) {
      const m = err && typeof err.message === 'string' && CODE.exec(err.message)
      if (m) {
        const e = new WebSnapError(err.message.slice(m[0].length), 'WEBSNAP_' + m[1].toUpperCase())
        throw e
      }
      throw err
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

const ops = ['pack', 'inspect', 'verify', 'restore', 'diff', 'exportBundle', 'importBundle', 'push', 'pull', 'rollback', 'tag', 'history', 'gc']

for (const name of ops) {
  module.exports[name] = wrap(native[name])
}
module.exports.version = native.version
module.exports.WebSnapError = WebSnapError
