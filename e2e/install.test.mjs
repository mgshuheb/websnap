// Installs @websnap/core from packed tarballs into a clean project, the way
// users receive it, and exercises it from CommonJS and ESM. Requires a prior
// `npm run build -w @websnap/core`.
import test from 'node:test'
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

const repo = path.resolve(import.meta.dirname, '..')
const core = path.join(repo, 'packages', 'core')
const platforms = {
  'linux-x64': 'linux-x64-gnu',
  'linux-arm64': 'linux-arm64-gnu',
  'darwin-x64': 'darwin-x64',
  'darwin-arm64': 'darwin-arm64',
  'win32-x64': 'win32-x64-msvc',
}
const platform = platforms[`${process.platform}-${process.arch}`]
const npm = process.platform === 'win32' ? 'npm.cmd' : 'npm'
// Windows runs npm and npx through .cmd shims, which need a shell; executables
// such as node must not go through one (their paths contain spaces).
const run = (cmd, args, cwd) =>
  execFileSync(cmd, args, { cwd, encoding: 'utf8', shell: cmd.endsWith('.cmd'), stdio: ['ignore', 'pipe', 'pipe'] })

function pack(dir, dest) {
  const out = run(npm, ['pack', '--pack-destination', dest, '--json'], dir)
  return path.join(dest, JSON.parse(out)[0].filename)
}

function project(name) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), `websnap-${name}-`))
  fs.writeFileSync(path.join(dir, 'package.json'), JSON.stringify({ name: 'consumer', private: true }))
  return dir
}

const work = fs.mkdtempSync(path.join(os.tmpdir(), 'websnap-pack-'))

test('packed packages install and work without Rust', { skip: !platform && 'unsupported platform' }, async () => {
  const pkgDir = path.join(core, 'npm', platform)
  fs.copyFileSync(path.join(core, `websnap.${platform}.node`), path.join(pkgDir, `websnap.${platform}.node`))
  const coreTgz = pack(core, work)
  const nativeTgz = pack(pkgDir, work)
  fs.rmSync(path.join(pkgDir, `websnap.${platform}.node`))

  const dir = project('install')
  run(npm, ['install', '--no-audit', '--no-fund', '--offline', nativeTgz, coreTgz], dir)
  const app = path.join(dir, 'app')
  fs.mkdirSync(app)
  fs.writeFileSync(path.join(app, 'index.html'), '<h1>hi</h1>')

  const cjs = `
    const ws = require('@websnap/core')
    ;(async () => {
      const p = await ws.pack(${JSON.stringify(app)}, { store: 'store' })
      await ws.verify(p.snapshot, { store: 'store' })
      await ws.restore(p.snapshot, 'out', { store: 'store' })
      try { await ws.inspect('missing', { store: 'store' }) } catch (e) { console.log(e.code) }
      console.log(require('fs').readFileSync('out/index.html', 'utf8'))
    })()`
  fs.writeFileSync(path.join(dir, 'cjs.cjs'), cjs)
  assert.equal(run(process.execPath, ['cjs.cjs'], dir).trim(), 'WEBSNAP_NOT_FOUND\n<h1>hi</h1>')

  fs.writeFileSync(
    path.join(dir, 'esm.mjs'),
    `import { pack, version } from '@websnap/core'\nconst p = await pack('app', { store: 'store' })\nconsole.log(version(), p.files)`,
  )
  assert.equal(run(process.execPath, ['esm.mjs'], dir).trim(), '0.1.0 1')
})

test('a missing native package fails with an actionable error', { skip: !platform && 'unsupported platform' }, () => {
  const coreTgz = fs.readdirSync(work).find((f) => f.startsWith('websnap-core-0'))
  assert.ok(coreTgz, 'core tarball from the previous test')
  const dir = project('missing')
  run(npm, ['install', '--no-audit', '--no-fund', '--offline', path.join(work, coreTgz)], dir)
  assert.throws(
    () => run(process.execPath, ['-e', "require('@websnap/core')"], dir),
    (e) => /Cannot find native binding/.test(e.stderr),
  )
})

test('installs with pnpm', { skip: !platform && 'unsupported platform' }, () => {
  const tgz = fs.readdirSync(work).filter((f) => f.endsWith('.tgz')).map((f) => path.join(work, f))
  assert.equal(tgz.length, 2)
  const dir = project('pnpm')
  const npx = process.platform === 'win32' ? 'npx.cmd' : 'npx'
  run(npx, ['--yes', 'pnpm@10', 'add', ...tgz], dir)
  // Pack a build directory, not the project: pnpm links node_modules with
  // absolute junctions on Windows, which snapshots refuse.
  fs.mkdirSync(path.join(dir, 'dist'))
  fs.writeFileSync(path.join(dir, 'dist', 'index.html'), '<h1>pnpm</h1>')
  const out = run(process.execPath, ['-e', "require('@websnap/core').pack('dist', { store: 'st' }).then(r => console.log(r.files))"], dir)
  assert.equal(out.trim(), '1')
})
