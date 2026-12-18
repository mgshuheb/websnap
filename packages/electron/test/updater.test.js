'use strict'

const test = require('node:test')
const assert = require('node:assert')
const fs = require('node:fs')
const os = require('node:os')
const path = require('node:path')
const { pathToFileURL, fileURLToPath } = require('node:url')
const ws = require('@websnap/core')
const { createUpdater, createAssetHandler, resolveAsset } = require('..')

const tmp = () => fs.mkdtempSync(path.join(os.tmpdir(), 'websnap-electron-'))

function web(dir, title) {
  fs.mkdirSync(path.join(dir, 'assets'), { recursive: true })
  fs.writeFileSync(path.join(dir, 'index.html'), `<h1>${title}</h1>`)
  fs.writeFileSync(path.join(dir, 'assets', 'app.js'), 'console.log("app")\n'.repeat(2000))
}

/** A publisher: a store, a signing key and a file:// bucket. */
async function publisher(root) {
  const store = path.join(root, 'publisher')
  const key = await ws.generateKey(path.join(root, 'release.key'))
  const bucket = pathToFileURL(path.join(root, 'bucket')).href
  const publish = async (title, { signed = true } = {}) => {
    const src = path.join(root, 'src')
    web(src, title)
    // The snapshot signature and the channel's release statement.
    const signingKey = signed ? path.join(root, 'release.key') : undefined
    const p = await ws.pack(src, { store, signingKey })
    await ws.push(p.snapshot, bucket, { store, name: 'stable', signingKey })
    return p.snapshot
  }
  return { bucket, publicKey: key.publicKey, publish }
}

test('the app follows signed releases, one activation per process', async () => {
  const root = tmp()
  const pub = await publisher(root)
  const bundled = path.join(root, 'bundled')
  web(bundled, 'bundled')
  const updates = path.join(root, 'userData', 'updates')
  const updater = createUpdater({ source: pub.bucket, reference: 'stable', root: updates, trustedKeys: [pub.publicKey] })

  // First start: nothing installed, the bundled content is used.
  assert.equal(await updater.current(), null)
  assert.equal(await updater.contentDir(bundled), bundled)

  const v1 = await pub.publish('v1')
  assert.deepEqual(await updater.check(), { available: true, snapshot: v1 })
  const seen = []
  const u1 = await updater.update({ onProgress: (e) => seen.push(e.phase) })
  assert.equal(u1.changed, true)
  assert.equal(u1.snapshot, v1)
  assert.equal(u1.restartRequired, true)
  assert.ok(u1.fetchedBytes > 0)
  assert.equal((await updater.current()).snapshot, v1)

  // A second release in the same process is left for the next start.
  await pub.publish('v2')
  const again = await updater.update()
  assert.deepEqual(again, { changed: false, snapshot: v1, restartRequired: true })

  // Next start: v1 is loaded, v2 arrives incrementally.
  const next = createUpdater({ source: pub.bucket, reference: 'stable', root: updates, trustedKeys: [pub.publicKey] })
  const dir = await next.contentDir(bundled)
  assert.equal(fs.readFileSync(path.join(dir, 'index.html'), 'utf8'), '<h1>v1</h1>')
  const u2 = await next.update()
  assert.equal(u2.changed, true)
  assert.ok(u2.fetchedBytes < 2000, `fetched ${u2.fetchedBytes} bytes for a one-line change`)
  assert.ok(fs.existsSync(path.join(dir, 'index.html')), 'the loaded release is still there')
  const c = await next.current()
  assert.equal(fs.readFileSync(path.join(c.dir, 'index.html'), 'utf8'), '<h1>v2</h1>')
  assert.equal(c.previous, v1)

  // Rolling back needs no network.
  assert.equal((await next.rollback()).snapshot, v1)
  assert.equal((await next.current()).snapshot, v1)
})

test('unsigned or foreign-signed releases are refused', async () => {
  const root = tmp()
  const pub = await publisher(root)
  const updates = path.join(root, 'updates')
  await pub.publish('unsigned', { signed: false })
  const updater = createUpdater({ source: pub.bucket, reference: 'stable', root: updates, trustedKeys: [pub.publicKey] })
  await assert.rejects(updater.update(), { code: 'WEBSNAP_AUTHENTICATION' })
  assert.equal(await updater.current(), null)

  const other = await ws.generateKey(path.join(root, 'other.key'))
  await pub.publish('signed')
  const wrong = createUpdater({ source: pub.bucket, reference: 'stable', root: updates, trustedKeys: [other.publicKey] })
  await assert.rejects(wrong.check(), { code: 'WEBSNAP_AUTHENTICATION' })

  assert.throws(() => createUpdater({ source: pub.bucket, reference: 'stable', root: updates }), /trustedKeys/)
  assert.throws(() => createUpdater({ source: pub.bucket, root: updates, trustedKeys: [] }), /trustedKeys/)
})

test('assets resolve inside the release only', async () => {
  const dir = tmp()
  web(dir, 'x')
  fs.mkdirSync(path.join(dir, 'a b'))
  fs.writeFileSync(path.join(dir, 'a b', 'c.txt'), 'c')
  assert.equal(resolveAsset(dir, '/'), path.join(dir, 'index.html'))
  assert.equal(resolveAsset(dir, '/assets/app.js?v=2#x'), path.join(dir, 'assets', 'app.js'))
  assert.equal(resolveAsset(dir, '/a%20b/c.txt'), path.join(dir, 'a b', 'c.txt'))
  for (const bad of ['/../x', '/assets/%2e%2e/%2e%2e/x', '/assets/..%2Findex.html', '/a\\b', '/C:/x', '/%00', '/%zz', '/assets', '/nope']) {
    assert.equal(resolveAsset(dir, bad), null, bad)
  }

  const fetched = []
  const net = { fetch: async (url) => (fetched.push(url), new Response(fs.readFileSync(fileURLToPath(url)))) }
  const handler = createAssetHandler({ dir: () => dir, net })
  const ok = await handler(new Request('app://bundle/assets/app.js'))
  assert.equal(ok.status, 200)
  assert.equal(fetched[0], pathToFileURL(path.join(dir, 'assets', 'app.js')).toString())
  assert.equal((await handler(new Request('app://bundle/%2e%2e/secret'))).status, 404)
  assert.equal((await handler(new Request('app://bundle/', { method: 'POST', body: 'x' }))).status, 405)
  assert.equal(await (await handler(new Request('app://bundle/'))).text(), '<h1>x</h1>')
  assert.throws(() => createAssetHandler({ dir: () => dir }), /net/)
})

test('requireRelease refuses a channel without a signed release statement', async () => {
  const root = tmp()
  const key = await ws.generateKey(path.join(root, 'release.key'))
  const store = path.join(root, 'publisher')
  const bucket = pathToFileURL(path.join(root, 'bucket')).href
  const src = path.join(root, 'src')
  web(src, 'v1')
  // A signed snapshot, published without a release statement.
  const p = await ws.pack(src, { store, signingKey: path.join(root, 'release.key') })
  await ws.push(p.snapshot, bucket, { store, name: 'stable' })
  const options = { source: bucket, reference: 'stable', trustedKeys: [key.publicKey], requireRelease: true }
  const strict = createUpdater({ ...options, root: path.join(root, 'strict') })
  await assert.rejects(strict.update(), /release statement/)
  assert.equal(await strict.current(), null)
  // With one, the update goes ahead.
  await ws.push(p.snapshot, bucket, { store, name: 'stable', signingKey: path.join(root, 'release.key') })
  assert.equal((await strict.update()).changed, true)
  // Neither or both of trustedKeys and trustRoot is refused.
  assert.throws(() => createUpdater({ source: bucket, root }), /trustedKeys/)
  assert.throws(() => createUpdater({ ...options, root, trustRoot: 'root.json' }), /trustedKeys/)
})
