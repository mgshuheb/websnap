// Renders the README images from visuals.html in light and dark.
// Usage: node site/readme/render.mjs   (needs the `playwright` package)
import { createServer } from 'node:http'
import { readFile } from 'node:fs/promises'
import { createRequire } from 'node:module'
import { extname, join, dirname, normalize } from 'node:path'
import { fileURLToPath } from 'node:url'

const { chromium } = createRequire(import.meta.url)('playwright')
const here = dirname(fileURLToPath(import.meta.url))
const root = join(here, '..')
const types = { '.html': 'text/html', '.css': 'text/css', '.js': 'text/javascript', '.woff2': 'font/woff2', '.svg': 'image/svg+xml' }

const server = createServer(async (req, res) => {
  const path = normalize(join(root, decodeURIComponent(new URL(req.url, 'http://x').pathname)))
  if (!path.startsWith(root)) return res.writeHead(403).end()
  try {
    res.writeHead(200, { 'content-type': types[extname(path)] ?? 'application/octet-stream' }).end(await readFile(path))
  } catch {
    res.writeHead(404).end()
  }
})
await new Promise((r) => server.listen(0, '127.0.0.1', r))
const url = `http://127.0.0.1:${server.address().port}/readme/visuals.html`

const browser = await chromium.launch()
try {
  for (const scheme of ['light', 'dark']) {
    const page = await browser.newPage({ viewport: { width: 1040, height: 800 }, deviceScaleFactor: 2, colorScheme: scheme, reducedMotion: 'reduce' })
    await page.goto(url)
    await page.evaluate(() => document.fonts.ready)
    for (const id of ['banner', 'how', 'bench', 'terminal']) {
      const out = join(here, `${id}-${scheme}.png`)
      await page.locator(`#${id}`).screenshot({ path: out })
      console.log(out)
    }
    await page.close()
  }
} finally {
  await browser.close()
  server.close()
}
