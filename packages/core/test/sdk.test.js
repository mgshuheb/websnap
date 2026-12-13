'use strict'

const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const os = require('node:os')
const path = require('node:path')
const ws = require('..')

function tmp() {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'websnap-node-'))
}

function app(dir, extra = '') {
  fs.mkdirSync(path.join(dir, 'assets'), { recursive: true })
  fs.writeFileSync(path.join(dir, 'index.html'), '<!doctype html><script src="assets/app.js"></script>')
  fs.writeFileSync(path.join(dir, 'assets', 'app.js'), 'console.log("app")' + extra)
  fs.writeFileSync(path.join(dir, 'assets', 'big.bin'), Buffer.alloc(300_000, 7))
}

test('pack, inspect, verify, restore round trip', async () => {
  const root = tmp()
  const store = path.join(root, 'store')
  const src = path.join(root, 'src')
  app(src)
  const p = await ws.pack(src, { store, name: 'v1', runtime: { node: '>=18' } })
  assert.match(p.snapshot, /^b3:[0-9a-f]{64}$/)
  assert.equal(p.files, 3)
  assert.equal(typeof p.elapsedMs, 'number')

  const again = await ws.pack(src, { store })
  assert.equal(again.snapshot, p.snapshot, 'packing is deterministic')
  assert.equal(again.newBlobs, 0)

  const info = await ws.inspect('v1', { store })
  assert.equal(info.descriptor.snapshot, p.snapshot)
  assert.deepEqual(info.descriptor.runtime, { node: '>=18' })

  const v = await ws.verify('v1', { store })
  assert.equal(v.integrity, 'passed')
  assert.equal(v.authenticity, 'unsigned')

  const out = path.join(root, 'out')
  const r = await ws.restore(p.snapshot, out, { store })
  assert.equal(r.files, 3)
  assert.equal(fs.readFileSync(path.join(out, 'assets', 'app.js'), 'utf8'), 'console.log("app")')
})

test('incremental push to a release root, then rollback', async () => {
  const root = tmp()
  const store = path.join(root, 'store')
  const src = path.join(root, 'src')
  const site = path.join(root, 'site')
  app(src)
  const a = await ws.pack(src, { store })
  assert.equal(await ws.current(site), null)
  const first = await ws.push(a.snapshot, site, { store, activate: true })
  assert.equal(first.activated, true)
  // `current` is a symlink on POSIX systems and a pointer file on Windows;
  // `current()` reads either.
  const c = await ws.current(site)
  assert.equal(c.snapshot, a.snapshot)
  assert.equal(fs.readFileSync(path.join(c.dir, 'assets', 'app.js'), 'utf8'), 'console.log("app")')
  if (process.platform !== 'win32') {
    assert.equal(fs.readlinkSync(path.join(site, 'current')).includes(a.snapshot.slice(3)), true)
  }

  app(src, '\n// v2')
  const b = await ws.pack(src, { store })
  const d = await ws.diff(a.snapshot, b.snapshot, { store })
  assert.equal(d.changes.length, 1)
  const second = await ws.push(b.snapshot, site, { store, activate: true })
  assert.ok(second.payloadBytes < 1000, `incremental push sent ${second.payloadBytes} bytes`)

  const rb = await ws.rollback(site)
  assert.equal(rb.snapshot, a.snapshot)
  assert.equal(rb.materialized, false)
  assert.deepEqual(await ws.current(site), { snapshot: a.snapshot, dir: c.dir, previous: b.snapshot })
  if (process.platform === 'win32') return

  // Server-side hooks run around the activation; a failure has its own code.
  const log = path.join(root, 'hooks.log')
  const hooks = path.join(root, 'hooks.toml')
  const cmd = ['sh', '-c', 'echo "$WEBSNAP_EVENT $WEBSNAP_SNAPSHOT" >> "$1"', 'sh', log]
  fs.writeFileSync(hooks, `[[before_activate]]\ncommand = ${JSON.stringify(cmd)}\n`, { mode: 0o600 })
  await ws.rollback(site, b.snapshot, { hooks })
  assert.equal(fs.readFileSync(log, 'utf8'), `before_activate ${b.snapshot}\n`)
  fs.writeFileSync(hooks, '[[after_activate]]\ncommand = ["false"]\n')
  await assert.rejects(ws.rollback(site, a.snapshot, { hooks }), { code: 'WEBSNAP_HOOK' })
  assert.equal((await ws.current(site)).snapshot, a.snapshot)
})

test('bundles: export, delta export, import', async () => {
  const root = tmp()
  const store = path.join(root, 'store')
  const src = path.join(root, 'src')
  app(src)
  const a = await ws.pack(src, { store })
  app(src, '\n// v2')
  const b = await ws.pack(src, { store })
  const full = path.join(root, 'a.snap')
  const delta = path.join(root, 'b.snap.delta')
  assert.equal((await ws.exportBundle(a.snapshot, full, { store })).complete, true)
  const dx = await ws.exportBundle(b.snapshot, delta, { store, bases: [a.snapshot] })
  assert.equal(dx.complete, false)

  const other = path.join(root, 'other')
  await ws.importBundle(full, { store: other })
  const imp = await ws.importBundle(delta, { store: other })
  assert.equal(imp.snapshot, b.snapshot)
  assert.equal((await ws.verify(b.snapshot, { store: other })).integrity, 'passed')
})

test('errors carry stable codes', async () => {
  const root = tmp()
  await assert.rejects(ws.inspect('nope', { store: path.join(root, 'store') }), (e) => {
    assert.ok(e instanceof ws.WebSnapError)
    assert.equal(e.code, 'WEBSNAP_NOT_FOUND')
    return true
  })
  await assert.rejects(ws.pack(path.join(root, 'missing'), { store: path.join(root, 'store') }), { code: 'WEBSNAP_NOT_FOUND' })
  await assert.rejects(ws.pack(root, { store: 7 }), { code: 'WEBSNAP_INVALID_INPUT' })
})

test('a required signature is enforced', async () => {
  const root = tmp()
  const store = path.join(root, 'store')
  const src = path.join(root, 'src')
  app(src)
  const p = await ws.pack(src, { store })
  await assert.rejects(ws.verify(p.snapshot, { store, requireSignature: true }), { code: 'WEBSNAP_AUTHENTICATION' })
})

test('gc reclaims removed content', async () => {
  const root = tmp()
  const store = path.join(root, 'store')
  const src = path.join(root, 'src')
  app(src)
  await ws.pack(src, { store })
  app(src, '\n// v2')
  await ws.pack(src, { store })
  const r = await ws.gc({ store, keepLast: 1 })
  assert.equal(r.snapshotsRemoved, 1)
  assert.ok(r.objectsRemoved >= 1)
})

test('progress is reported and AbortSignal cancels', async () => {
  const root = tmp()
  const store = path.join(root, 'store')
  const src = path.join(root, 'src')
  app(src)
  const events = []
  const p = await ws.pack(src, { store, onProgress: (e) => events.push(e) })
  await new Promise((r) => setImmediate(r))
  assert.ok(events.length >= 1)
  assert.deepEqual(events.at(-1), { phase: 'pack', done: p.bytes, total: p.bytes })

  const ac = new AbortController()
  ac.abort()
  await assert.rejects(ws.restore(p.snapshot, path.join(root, 'out'), { store, signal: ac.signal }), {
    code: 'WEBSNAP_CANCELLED',
  })
  const ac2 = new AbortController()
  const pending = ws.restore(p.snapshot, path.join(root, 'out2'), {
    store,
    signal: ac2.signal,
    onProgress: () => ac2.abort(),
  })
  // Restoring a three-file artifact may finish before the abort lands; both outcomes are valid.
  try {
    await pending
  } catch (e) {
    assert.equal(e.code, 'WEBSNAP_CANCELLED')
    assert.equal(fs.existsSync(path.join(root, 'out2')), false)
  }
})

test('signing keys: generate, sign at pack time, require the signature', async () => {
  const root = tmp()
  const store = path.join(root, 'store')
  const src = path.join(root, 'src')
  app(src)
  const keyFile = path.join(root, 'release.key')
  const k = await ws.generateKey(keyFile)
  assert.match(k.publicKey, /^ed25519:[0-9a-f]{64}$/)
  assert.equal((await ws.publicKey(keyFile)).publicKey, k.publicKey)
  await assert.rejects(ws.generateKey(keyFile), { code: 'WEBSNAP_IO' }, 'an existing key is never overwritten')

  const p = await ws.pack(src, { store, signingKey: keyFile })
  const v = await ws.verify(p.snapshot, { store, trustedKeys: [k.publicKey], requireSignature: true })
  assert.deepEqual(v.authenticity, { trusted: { key: k.publicKey } })
  const other = await ws.generateKey(path.join(root, 'other.key'))
  await assert.rejects(ws.verify(p.snapshot, { store, trustedKeys: [other.publicKey], requireSignature: true }), {
    code: 'WEBSNAP_AUTHENTICATION',
  })
})

test('sync follows buckets and descriptor URLs only', async () => {
  const root = tmp()
  await assert.rejects(ws.sync(path.join(root, 'elsewhere'), 'production', path.join(root, 'site')), {
    code: 'WEBSNAP_INVALID_INPUT',
  })
  await assert.rejects(ws.sync('s3://releases/shop', null, path.join(root, 'site')), { code: 'WEBSNAP_INVALID_INPUT' })
})
