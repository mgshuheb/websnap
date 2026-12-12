'use strict'

// Fixtures mirror the output layouts of real builds: Astro 7 (static and
// @astrojs/node), SvelteKit 3 (adapter-node, adapter-static), Nuxt 4
// (build, generate), React Router 8 (SSR, SPA) and Angular 22.

const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const os = require('node:os')
const path = require('node:path')
const { packArtifact } = require('../../core/adapter.js')
const frameworks = require('..')

function tree(files) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'websnap-fw-'))
  for (const [name, body] of Object.entries(files)) {
    fs.mkdirSync(path.dirname(path.join(dir, name)), { recursive: true })
    fs.writeFileSync(path.join(dir, name), typeof body === 'string' ? body : JSON.stringify(body))
  }
  return dir
}

function fakeSdk() {
  const sdk = {
    calls: [],
    async pack(root, opts) {
      sdk.calls.push(['pack', root, opts])
      return { snapshot: 'b3:' + '1'.repeat(64), files: 1, bytes: 1, storedBytes: 1, suspicious: [] }
    },
    async push(snapshot, dest, opts) {
      sdk.calls.push(['push', dest, opts])
      return { payloadBytes: 1, reusedBytes: 0, activated: Boolean(opts.activate) }
    },
  }
  sdk.packArtifact = (a, dir, opts) => packArtifact(sdk, a, dir, opts)
  return sdk
}

const pkg = (dep) => ({ name: 'app', dependencies: { [dep]: '*' } })

test('astro static and node server builds', () => {
  const s = tree({ 'package.json': pkg('astro'), 'dist/index.html': '' })
  assert.equal(frameworks.detect(s), 'astro')
  assert.deepEqual(frameworks.astro().artifact(s), {
    root: path.join(s, 'dist'),
    runtime: { framework: 'astro', output: 'static' },
  })

  const n = tree({
    'astro.config.mjs': '',
    'package.json': pkg('astro'),
    'package-lock.json': '{}',
    'dist/client/favicon.svg': '',
    'dist/server/entry.mjs': '',
  })
  const a = frameworks.astro().artifact(n)
  assert.equal(a.runtime.server, 'server/entry.mjs')
  assert.equal(a.runtime.install, 'npm ci --omit=dev')
  assert.ok(fs.existsSync(path.join(n, 'dist', 'package.json')))
  assert.ok(fs.existsSync(path.join(n, 'dist', 'package-lock.json')))
})

test('sveltekit adapter-node and adapter-static', () => {
  const n = tree({
    'package.json': pkg('@sveltejs/kit'),
    'pnpm-lock.yaml': '',
    'build/index.js': '',
    'build/handler.js': '',
    'build/client/_app/version.json': '{}',
    'build/server/index.js': '',
  })
  assert.equal(frameworks.detect(n), 'sveltekit')
  const a = frameworks.sveltekit().artifact(n)
  assert.equal(a.root, path.join(n, 'build'))
  assert.equal(a.runtime.server, 'index.js')
  assert.equal(a.runtime.install, 'pnpm install --prod --frozen-lockfile')
  assert.ok(fs.existsSync(path.join(n, 'build', 'pnpm-lock.yaml')))

  const s = tree({ 'package.json': pkg('@sveltejs/kit'), 'build/index.html': '', 'build/_app/env.js': '' })
  assert.deepEqual(frameworks.sveltekit().artifact(s).runtime, { framework: 'sveltekit', output: 'static' })
  assert.ok(!fs.existsSync(path.join(s, 'build', 'package.json')))
})

test('copyManifest false leaves the build output untouched', () => {
  const n = tree({ 'package.json': pkg('@sveltejs/kit'), 'build/index.js': '', 'build/handler.js': '' })
  const a = frameworks.sveltekit({ copyManifest: false }).artifact(n)
  assert.equal(a.runtime.install, 'npm install --omit=dev')
  assert.ok(!fs.existsSync(path.join(n, 'build', 'package.json')))
})

test('nuxt build and generate', () => {
  const b = tree({
    'nuxt.config.ts': '',
    '.output/nitro.json': '{}',
    '.output/public/_nuxt/entry.js': '',
    '.output/server/index.mjs': '',
    '.output/server/node_modules/vue/index.js': '',
  })
  assert.equal(frameworks.detect(b), 'nuxt')
  const a = frameworks.nuxt().artifact(b)
  assert.equal(a.root, path.join(b, '.output'))
  assert.equal(a.runtime.server, 'server/index.mjs')
  assert.equal(a.runtime.install, undefined)

  const g = tree({ 'nuxt.config.ts': '', '.output/public/index.html': '' })
  assert.equal(frameworks.nuxt().artifact(g).root, path.join(g, '.output', 'public'))
})

test('react router server and spa builds', () => {
  const s = tree({
    'react-router.config.ts': '',
    'package.json': pkg('@react-router/dev'),
    'yarn.lock': '',
    'build/client/assets/root.js': '',
    'build/server/index.js': '',
  })
  assert.equal(frameworks.detect(s), 'react-router')
  const a = frameworks.reactRouter().artifact(s)
  assert.equal(a.root, path.join(s, 'build'))
  assert.equal(a.runtime.server, 'server/index.js')
  assert.equal(a.runtime.install, 'yarn install --production --frozen-lockfile')

  const spa = tree({
    'react-router.config.ts': '',
    'build/client/index.html': '',
    'build/server/index.js': '',
  })
  assert.deepEqual(frameworks.reactRouter().artifact(spa), {
    root: path.join(spa, 'build', 'client'),
    runtime: { framework: 'react-router', output: 'static' },
  })
})

test('angular default, custom and ssr output paths', () => {
  const projects = {
    lib: { projectType: 'library' },
    'ng-app': { projectType: 'application', architect: { build: { options: {} } } },
  }
  const d = tree({ 'angular.json': { projects }, 'dist/ng-app/browser/index.html': '' })
  assert.equal(frameworks.detect(d), 'angular')
  assert.equal(frameworks.angular().artifact(d).root, path.join(d, 'dist', 'ng-app', 'browser'))

  const custom = {
    site: {
      projectType: 'application',
      architect: { build: { options: { outputPath: { base: 'out', browser: '' } } } },
    },
  }
  const c = tree({ 'angular.json': { projects: custom }, 'out/index.html': '' })
  assert.equal(frameworks.angular().artifact(c).root, path.join(c, 'out'))

  const ssr = tree({
    'angular.json': { projects },
    'dist/ng-app/browser/index.csr.html': '',
    'dist/ng-app/server/server.mjs': '',
  })
  const a = frameworks.angular().artifact(ssr)
  assert.equal(a.root, path.join(ssr, 'dist', 'ng-app'))
  assert.equal(a.runtime.server, 'server/server.mjs')

  assert.throws(() => frameworks.angular({ project: 'nope' }).artifact(d), /no application project named nope/)
})

test('missing build output names the command to run', () => {
  const dir = tree({ 'astro.config.mjs': '' })
  assert.throws(() => frameworks.astro().artifact(dir), (e) => e.code === 'WEBSNAP_INVALID_INPUT' && /astro build/.test(e.message))
  assert.throws(() => frameworks.nuxt().artifact(dir), /nuxi build/)
})

test('packFramework detects, packs and pushes', async () => {
  const dir = tree({ 'nuxt.config.ts': '', '.output/server/index.mjs': '', '.output/public/a.js': '' })
  const sdk = fakeSdk()
  const r = await frameworks.packFramework(dir, { sdk, name: 'web', push: 's3://bucket/site', store: '/s' })
  assert.equal(r.framework, 'nuxt')
  const [pack, push] = sdk.calls
  assert.equal(pack[1], path.join(dir, '.output'))
  assert.equal(pack[2].name, 'web')
  assert.equal(pack[2].runtime.framework, 'nuxt')
  assert.deepEqual(push, ['push', 's3://bucket/site', { store: '/s', activate: false }])
})

test('packFramework errors when it cannot tell the framework', async () => {
  const dir = tree({ 'package.json': { name: 'x' } })
  await assert.rejects(frameworks.packFramework(dir, { sdk: fakeSdk() }), /could not tell which framework/)
  await assert.rejects(frameworks.packFramework(dir, { sdk: fakeSdk(), framework: 'gatsby' }), /unknown framework gatsby/)
})

test('an explicit framework skips detection', async () => {
  const dir = tree({ 'site/index.html': '' })
  const sdk = fakeSdk()
  const r = await frameworks.packFramework(dir, { sdk, framework: 'astro', preset: { outDir: 'site' } })
  assert.equal(r.artifact.root, path.join(dir, 'site'))
})

test('real SDK packs an SSR build and pushes it to a release root', async (t) => {
  let ws
  try {
    ws = require('@websnap/core')
  } catch {
    return t.skip('native binding not built')
  }
  const dir = tree({
    'package.json': pkg('@sveltejs/kit'),
    'package-lock.json': '{"lockfileVersion":3}',
    'build/index.js': 'import "./handler.js"',
    'build/handler.js': 'export {}',
    'build/client/_app/immutable/app.js': 'console.log(1)',
  })
  const store = path.join(dir, '.store')
  const dest = path.join(dir, 'releases')
  // Atomic activation needs POSIX symlinks; Windows refuses it, so push
  // without it there and check the files by restoring the snapshot.
  const activate = process.platform !== 'win32'
  const r = await frameworks.packFramework(dir, { store, name: 'web', push: dest, activate })
  assert.match(r.snapshot, /^b3:[0-9a-f]{64}$/)
  assert.equal(r.pushed.activated, activate)
  let current = path.join(dest, 'current')
  if (!activate) {
    await assert.rejects(ws.push(r.snapshot, dest, { store, activate: true }), { code: 'WEBSNAP_UNSUPPORTED' })
    current = path.join(dir, 'restored')
    await ws.restore(r.snapshot, current, { store })
  }
  assert.equal(fs.readFileSync(path.join(current, 'handler.js'), 'utf8'), 'export {}')
  assert.ok(fs.existsSync(path.join(current, 'package-lock.json')))
  const desc = await ws.inspect(r.snapshot, { store })
  assert.equal(desc.runtime?.install ?? desc.descriptor?.runtime?.install, 'npm ci --omit=dev')
})
