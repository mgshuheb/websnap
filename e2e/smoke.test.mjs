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
    const server = await serveStatic(current)
    try {
      await clickCounter(`http://127.0.0.1:${server.address().port}/`, heading)
    } finally {
      server.close()
    }
    // A rebuild of unchanged sources is an identical release: nothing is sent.
    const out = execFileSync('npx', ['vite', 'build'], { cwd: dir, env: { ...env, WEBSNAP_TARGET: site } }).toString()
    assert.match(out, /pushed to .*: 0 B sent/)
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
    } finally {
      await browser.close()
    }
  } finally {
    child.kill()
  }
})
