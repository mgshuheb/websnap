'use strict'

const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const os = require('node:os')
const path = require('node:path')
const WebSnapPlugin = require('..')

function project(source = 'console.log("app")') {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'websnap-webpack-'))
  fs.mkdirSync(path.join(dir, 'src'))
  fs.writeFileSync(path.join(dir, 'src', 'index.js'), source)
  return dir
}

/** Records SDK calls instead of packing. */
function fakeSdk() {
  const calls = []
  return {
    calls,
    async pack(dir, opts) {
      calls.push(['pack', dir, opts])
      return { snapshot: 'b3:' + '0'.repeat(64), files: fs.readdirSync(dir).length, bytes: 1, storedBytes: 1, suspicious: [] }
    },
    async push(snapshot, dest, opts) {
      calls.push(['push', dest, opts])
      return { payloadBytes: 1, reusedBytes: 0, activated: Boolean(opts.activate) }
    },
  }
}

function build(bundler, dir, mode, plugin, extra = {}) {
  const config = {
    mode,
    context: dir,
    entry: './src/index.js',
    output: { path: path.join(dir, 'dist'), filename: 'main.js' },
    plugins: [plugin],
    infrastructureLogging: { level: 'none' },
    ...extra,
  }
  return new Promise((resolve, reject) => {
    bundler(config, (err, stats) => {
      if (err) reject(err)
      else resolve(stats)
    })
  })
}

const bundlers = [['webpack', require('webpack')], ['rspack', require('@rspack/core').rspack]]

for (const [name, bundler] of bundlers) {
  test(`${name}: snapshots and pushes a production build`, async () => {
    const dir = project()
    const sdk = fakeSdk()
    let seen
    const plugin = new WebSnapPlugin({
      sdk,
      name: 'web',
      store: '.store',
      push: 'releases',
      activate: true,
      onSnapshot: (r) => {
        seen = r
      },
    })
    await build(bundler, dir, 'production', plugin)
    const [pack, push] = sdk.calls
    assert.equal(pack[0], 'pack')
    assert.equal(pack[1], path.join(dir, 'dist'))
    assert.equal(pack[2].name, 'web')
    assert.equal(pack[2].store, path.join(dir, '.store'))
    assert.ok(fs.existsSync(path.join(dir, 'dist', 'main.js')), 'the build finished before packing')
    assert.deepEqual(push, ['push', path.join(dir, 'releases'), { store: path.join(dir, '.store'), activate: true }])
    assert.equal(seen.snapshot, 'b3:' + '0'.repeat(64))
  })

  test(`${name}: leaves development builds alone`, async () => {
    const dir = project()
    const sdk = fakeSdk()
    await build(bundler, dir, 'development', new WebSnapPlugin({ sdk }))
    assert.deepEqual(sdk.calls, [])
    await build(bundler, dir, 'development', new WebSnapPlugin({ sdk, enabled: true }))
    assert.equal(sdk.calls.length, 1, 'enabled: true snapshots any mode')
  })

  test(`${name}: takes no snapshot of a failed build`, async () => {
    const dir = project('import "./missing.js"')
    const sdk = fakeSdk()
    const stats = await build(bundler, dir, 'production', new WebSnapPlugin({ sdk }))
    assert.ok(stats.hasErrors())
    assert.deepEqual(sdk.calls, [])
  })
}

test('remote destinations are passed through unchanged', async () => {
  for (const dest of ['ssh://deploy@web1/srv/app', 'deploy@web1:/srv/app', 's3://releases/app', 'gs://b/p', 'azure://a/c/p']) {
    const dir = project()
    const sdk = fakeSdk()
    await build(bundlers[0][1], dir, 'production', new WebSnapPlugin({ sdk, push: dest }))
    assert.equal(sdk.calls[1][1], dest)
  }
})

test('a bundle written into the output directory is refused', async () => {
  const dir = project()
  await assert.rejects(
    build(bundlers[0][1], dir, 'production', new WebSnapPlugin({ sdk: fakeSdk(), output: 'dist/app.snap' })),
    /inside the output directory/,
  )
})

test('WEBSNAP_DISABLE=1 turns the plugin off', async () => {
  const dir = project()
  const sdk = fakeSdk()
  process.env.WEBSNAP_DISABLE = '1'
  try {
    await build(bundlers[0][1], dir, 'production', new WebSnapPlugin({ sdk }))
  } finally {
    delete process.env.WEBSNAP_DISABLE
  }
  assert.deepEqual(sdk.calls, [])
})

let core
try {
  core = require('@websnap/core')
} catch {
  core = undefined
}

// Atomic activation needs POSIX symlinks; on Windows it is refused and the
// release is pushed without it, then checked by restoring the snapshot.
const activate = process.platform !== 'win32'

test('with the real SDK, pushes and activates a release', { skip: !core && 'native binding not built' }, async () => {
  for (const [name, bundler] of bundlers) {
    const dir = project(`console.log(${JSON.stringify(name)})`)
    const store = path.join(dir, '.store')
    const plugin = new WebSnapPlugin({ store, push: 'site', activate, name: 'web' })
    await build(bundler, dir, 'production', plugin)
    let current = path.join(dir, 'site', 'current', 'main.js')
    if (!activate) {
      const id = (await core.inspect('web', { store })).descriptor.snapshot
      await assert.rejects(core.push(id, path.join(dir, 'site'), { store, activate: true }), {
        code: 'WEBSNAP_UNSUPPORTED',
      })
      await core.restore(id, path.join(dir, 'restored'), { store })
      current = path.join(dir, 'restored', 'main.js')
    }
    assert.match(fs.readFileSync(current, 'utf8'), new RegExp(name))
    const info = await core.inspect('web', { store })
    assert.match(info.descriptor.snapshot, /^b3:/)
  }
})
