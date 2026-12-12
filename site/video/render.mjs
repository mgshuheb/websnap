// Renders the comparison video from recording.json, frame by frame, in light
// and dark: comparison-{light,dark}.{mp4,webm} and a poster for each.
// Usage: node site/video/render.mjs   (needs the `playwright` package and ffmpeg)
import { createServer } from 'node:http'
import { readFile } from 'node:fs/promises'
import { spawn } from 'node:child_process'
import { createRequire } from 'node:module'
import { extname, join, dirname, normalize } from 'node:path'
import { fileURLToPath } from 'node:url'

const { chromium } = createRequire(import.meta.url)('playwright')
const here = dirname(fileURLToPath(import.meta.url))
const root = join(here, '..')
const FPS = 30
const types = { '.html': 'text/html', '.css': 'text/css', '.js': 'text/javascript', '.json': 'application/json', '.woff2': 'font/woff2' }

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
const url = `http://127.0.0.1:${server.address().port}/video/player.html`

const browser = await chromium.launch()
try {
  for (const scheme of process.argv.slice(2).length ? process.argv.slice(2) : ['light', 'dark']) {
    const page = await browser.newPage({ viewport: { width: 1280, height: 720 }, deviceScaleFactor: 1.5, colorScheme: scheme })
    await page.goto(url)
    await page.evaluate(() => window.ready)
    const duration = await page.evaluate(() => window.duration)
    const out = join(here, `comparison-${scheme}`)
    const input = ['-y', '-loglevel', 'error', '-f', 'image2pipe', '-framerate', String(FPS), '-c:v', 'png', '-i', '-']
    const encoders = [
      [...input, '-c:v', 'libx264', '-preset', 'slow', '-crf', '20', '-tune', 'animation', '-pix_fmt', 'yuv420p', '-movflags', '+faststart', `${out}.mp4`],
      [...input, '-c:v', 'libvpx-vp9', '-crf', '32', '-b:v', '0', '-deadline', 'good', '-cpu-used', '4', '-row-mt', '1', '-pix_fmt', 'yuv420p', `${out}.webm`],
    ].map((args) => spawn('ffmpeg', args, { stdio: ['pipe', 'inherit', 'inherit'] }))
    const frames = Math.ceil((duration / 1000) * FPS)
    for (let f = 0; f < frames; f++) {
      await page.evaluate((t) => window.render(t), (f * 1000) / FPS)
      const png = await page.screenshot({ type: 'png' })
      for (const ff of encoders) if (!ff.stdin.write(png)) await new Promise((r) => ff.stdin.once('drain', r))
    }
    for (const ff of encoders) ff.stdin.end()
    await Promise.all(encoders.map((ff) => new Promise((r, j) => ff.on('close', (c) => (c === 0 ? r() : j(new Error(`ffmpeg exited with ${c}`)))))))
    // Poster: the results scene, once its bars have grown.
    await page.evaluate((t) => window.render(t), duration - 1000)
    await page.screenshot({ path: join(here, `poster-${scheme}.png`) })
    console.log(`${out}.{mp4,webm}: ${frames} frames, ${(duration / 1000).toFixed(1)} s`)
    await page.close()
  }
} finally {
  await browser.close()
  server.close()
}
