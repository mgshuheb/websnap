// End-to-end smoke tests: build real Vite (React, Vue) and Next.js apps,
// distribute them with WebSnap to a release root, serve the activated release
// and drive it in Chromium. Requires the native binding (`npm run build -w
// @websnap/core`) and Playwright with Chromium installed.
import test from 'node:test'
import assert from 'node:assert/strict'
import { execFileSync, spawn } from 'node:child_process'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { createRequire } from 'node:module'

const require = createRequire(import.meta.url)
const { chromium } = require('playwright')
const repo = path.resolve(import.meta.dirname, '..')
const work = fs.mkdtempSync(path.join(os.tmpdir(), 'websnap-e2e-'))
const env = { ...process.env, WEBSNAP_STORE: path.join(work, 'store'), NEXT_TELEMETRY_DISABLED: '1' }

const types = { '.html': 'text/html', '.js': 'text/javascript', '.css': 'text/css', '.svg': 'image/svg+xml' }

function serveStatic(dir) {
  const server = http.createServer((req, res) => {
    const rel = decodeURIComponent(new URL(req.url, 'http://x').pathname)
    const file = path.join(dir, rel.endsWith('/') ? rel + 'index.html' : rel)
    if (!file.startsWith(dir) || !fs.existsSync(file)) {
      res.writeHead(404).end()
      return
    }
    res.writeHead(200, { 'content-type': types[path.extname(file)] ?? 'application/octet-stream' })
    fs.createReadStream(file).pipe(res)
  })
  return new Promise((resolve) => server.listen(0, '127.0.0.1', () => resolve(server)))
}

async function clickCounter(url, heading) {
  const browser = await chromium.launch()
  try {
    const page = await browser.newPage()
    const errors = []
    page.on('pageerror', (e) => errors.push(e.message))
    await page.goto(url)
    await page.getByRole('heading', { name: heading }).waitFor()
    await page.getByRole('button').click()
    await page.getByText('Clicked 1 times').waitFor()
    if (heading === 'React release') await page.getByText('Loaded on demand').waitFor()
    assert.deepEqual(errors, [])
    return page
  } finally {
    await browser.close()
  }
}

for (const [example, heading] of [
  ['vite-react', 'React release'],
  ['vite-vue', 'Vue release'],
]) {
  test(`${example}: build, push, activate, serve`, async () => {
    const site = path.join(work, `site-${example}`)
    const dir = path.join(repo, 'examples', example)
    execFileSync('npx', ['vite', 'build'], { cwd: dir, env: { ...env, WEBSNAP_TARGET: site }, stdio: 'pipe' })
    const current = fs.realpathSync(path.join(site, 'current'))
    assert.deepEqual(execFileSync('diff', ['-r', path.join(dir, 'dist'), current]).length, 0)
    const server = await serveStatic(current)
    try {
      await clickCounter(`http://127.0.0.1:${server.address().port}/`, heading)
    } finally {
      server.close()
    }
    // A rebuild of unchanged sources is an identical release: nothing is sent.
    const out = execFileSync('npx', ['vite', 'build'], { cwd: dir, env: { ...env, WEBSNAP_TARGET: site } }).toString()
    assert.match(out, /pushed to .*: 0 B sent/)
    if (example === 'vite-react') {
      // Scenario B: change one source component, rebuild, send only what changed.
      const file = path.join(dir, 'src', 'describe.js')
      const original = fs.readFileSync(file, 'utf8')
      try {
        fs.writeFileSync(file, original.replace('Loaded on demand', 'Loaded lazily'))
        const next = execFileSync('npx', ['vite', 'build'], { cwd: dir, env: { ...env, WEBSNAP_TARGET: site } }).toString()
        const sent = /pushed to .*: ([\d.]+ \w+) sent, ([\d.]+ \w+) reused/.exec(next)
        assert.ok(sent, next)
        assert.match(sent[2], /KiB|MiB/, 'most content is reused')
        const current2 = fs.realpathSync(path.join(site, 'current'))
        assert.notEqual(current2, current)
        assert.deepEqual(execFileSync('diff', ['-r', path.join(dir, 'dist'), current2]).length, 0)
      } finally {
        fs.writeFileSync(file, original)
      }
    }
  })
}

test('next-standalone: build, push, activate, run server', async () => {
  const dir = path.join(repo, 'examples', 'next-standalone')
  const site = path.join(work, 'site-next')
  execFileSync('npx', ['next', 'build'], { cwd: dir, env, stdio: 'pipe' })
  const out = execFileSync('npx', ['websnap-next', '.', '--push', site, '--activate', '--json'], { cwd: dir, env })
  const result = JSON.parse(out.toString())
  assert.equal(result.pushed.activated, true)
  const serverJs = path.join(site, 'current', result.server)
  const port = 30000 + Math.floor(Math.random() * 20000)
  const child = spawn(process.execPath, [serverJs], {
    env: { ...env, PORT: String(port), HOSTNAME: '127.0.0.1' },
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  try {
    await new Promise((resolve, reject) => {
      child.stdout.on('data', (d) => /Ready|started|localhost|127\.0\.0\.1/i.test(d) && resolve())
      child.on('exit', (c) => reject(new Error(`server exited with ${c}`)))
      setTimeout(() => reject(new Error('server did not start')), 30000)
    })
    const browser = await chromium.launch()
    try {
      const page = await browser.newPage()
      await page.goto(`http://127.0.0.1:${port}/`)
      await page.getByRole('heading', { name: 'Next.js release' }).waitFor()
      const logo = await page.evaluate(() => fetch('/logo.svg').then((r) => r.status))
      assert.equal(logo, 200, 'public/ is part of the release')
      await page.getByRole('button').click()
      await page.getByText('Clicked 1 times').waitFor({ timeout: 10000 })
      await page.getByText('Loaded on demand').waitFor()
      const api = await page.evaluate(() => fetch('/api/hello').then((r) => r.json()))
      assert.equal(api.message, 'hello')
      await page.goto(`http://127.0.0.1:${port}/about`)
      await page.getByRole('heading', { name: 'About this release' }).waitFor()
    } finally {
      await browser.close()
    }
  } finally {
    child.kill()
  }
})

test('node-api: generic Node adapter, push, run, HTTP checks', async () => {
  const ws = require('@websnap/core')
  const dir = path.join(repo, 'examples', 'node-api')
  const site = path.join(work, 'site-node')
  execFileSync(process.execPath, ['build.js'], { cwd: dir, env, stdio: 'pipe' })
  const r = await ws.packArtifact(ws.nodeAdapter({ dir: 'build' }), dir, { store: env.WEBSNAP_STORE })
  assert.equal(r.artifact.runtime.entry, 'server.js')
  assert.equal(r.artifact.runtime.node, '>=18')
  const info = await ws.inspect(r.snapshot, { store: env.WEBSNAP_STORE })
  assert.equal(info.descriptor.runtime.entry, 'server.js')
  await ws.push(r.snapshot, site, { store: env.WEBSNAP_STORE, activate: true })
  const child = spawn(process.execPath, [path.join(site, 'current', info.descriptor.runtime.entry)], {
    env: { ...env, PORT: '0' },
    stdio: ['ignore', 'pipe', 'inherit'],
  })
  try {
    const port = await new Promise((resolve, reject) => {
      child.stdout.on('data', (d) => {
        const m = /listening on (\d+)/.exec(d)
        if (m) resolve(Number(m[1]))
      })
      child.on('exit', (c) => reject(new Error(`server exited with ${c}`)))
    })
    const health = await fetch(`http://127.0.0.1:${port}/health`).then((res) => res.json())
    assert.equal(health.status, 'ok')
    assert.match(health.uptime, /^\d+s$/, 'production dependency `ms` is part of the release')
    assert.equal((await fetch(`http://127.0.0.1:${port}/missing`)).status, 404)
  } finally {
    child.kill()
  }
})
