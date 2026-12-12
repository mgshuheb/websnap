// Records the comparison shown in the site's video: the next release of a
// 1 GB build, deployed once by uploading the whole build, once with rsync and
// once with websnap, each over the same emulated link. Every command really
// runs; its output and the bytes on the wire are logged with timestamps.
// Each method runs three times and the median run is kept.
//
//   node site/video/record.mjs --work DIR --ssh root@127.0.0.1:22 --key KEY \
//     [--websnap target/release/websnap] [--bench target/release/websnap-bench] \
//     [--rtt-ms 20] [--mbps 100] [--out site/video/recording.json]
//
// DIR must contain the benchmark datasets v1, v2, old1 and old2 (see
// benchmarks/README.md: `websnap-bench gen` and `mutate`). The SSH account
// must have the same websnap on its PATH. Release roots are created under
// DIR/remote on the SSH host.
import { spawn, execFileSync } from 'node:child_process'
import { writeFileSync, rmSync, mkdirSync } from 'node:fs'
import { resolve } from 'node:path'
import { parseArgs } from 'node:util'

const { values: a } = parseArgs({
  options: {
    work: { type: 'string' },
    ssh: { type: 'string' },
    key: { type: 'string' },
    websnap: { type: 'string', default: 'target/release/websnap' },
    bench: { type: 'string', default: 'target/release/websnap-bench' },
    'rtt-ms': { type: 'string', default: '20' },
    mbps: { type: 'string', default: '100' },
    out: { type: 'string', default: 'site/video/recording.json' },
  },
})
if (!a.work || !a.ssh || !a.key) throw new Error('--work, --ssh and --key are required')
const work = resolve(a.work)
const ws = resolve(a.websnap)
const [userhost, port] = [a.ssh.slice(0, a.ssh.lastIndexOf(':')), a.ssh.slice(a.ssh.lastIndexOf(':') + 1)]
const host = userhost.split('@').pop()
const remote = `${work}/remote`
const sshOpts = `-i ${resolve(a.key)} -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR`

const sh = (cmd, env = {}) => execFileSync('bash', ['-c', cmd], { cwd: work, stdio: ['ignore', 'pipe', 'inherit'], env: { ...process.env, ...env } }).toString()

// The link emulator, reporting the bytes it has carried every 50 ms.
const netem = spawn(resolve(a.bench), ['netem', '--target', `${host}:${port}`, '--rtt-ms', a['rtt-ms'], '--mbps', a.mbps, '--report-ms', '50'])
let proxyPort
let wire = 0
const ready = new Promise((ok) => {
  let buf = ''
  netem.stdout.on('data', (d) => {
    buf += d
    let i
    while ((i = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, i)
      buf = buf.slice(i + 1)
      const m = line.match(/listening on 127\.0\.0\.1:(\d+)/)
      if (m) {
        proxyPort = m[1]
        ok()
      } else wire = Number(line.split(' ')[1])
    }
  })
})
await ready

const viaLink = `ssh ${sshOpts} -p ${proxyPort}`
const direct = `ssh ${sshOpts} -p ${port}`
const wsEnv = (ssh) => ({ WEBSNAP_SSH: ssh, WEBSNAP_REMOTE_COMMAND: ws, WEBSNAP_STORE: `${work}/video-store` })

function timed(display, cmd, env) {
  return new Promise((done) => {
    // Warm the page cache for every method alike, then flush dirty pages.
    sh('tar -cf - v2 > /dev/null')
    execFileSync('sync')
    const base = wire
    const t0 = performance.now()
    const now = () => Math.round(performance.now() - t0)
    const output = []
    const bytes = [[0, 0]]
    const tick = setInterval(() => bytes.push([now(), wire - base]), 50)
    const p = spawn('bash', ['-c', cmd], { cwd: work, env: { ...process.env, ...env } })
    p.stdout.on('data', (d) => output.push([now(), String(d)]))
    p.stderr.on('data', (d) => output.push([now(), String(d)]))
    p.on('close', (code) => {
      const ms = now()
      // Let the emulator's last report arrive before reading the total.
      setTimeout(() => {
        clearInterval(tick)
        bytes.push([ms, wire - base])
        if (code !== 0) throw new Error(`${display} exited with ${code}`)
        done({ display, ms, wire: wire - base, output, bytes })
      }, 200)
    })
  })
}

// Each method starts from the same state, the server running v1, and runs
// three times; the run with the median total time is kept.
const methods = [
  {
    id: 'upload',
    title: 'Upload the whole build',
    setup: () =>
      sh(`tar -cf - -C v1 . | ${direct} ${userhost} 'rm -rf ${remote}/tar && mkdir -p ${remote}/tar/releases/v1 && tar -xf - -C ${remote}/tar/releases/v1 && ln -sfn releases/v1 ${remote}/tar/current'`),
    steps: [
      [
        `tar -cf - -C v2 . | zstd -3 -T0 | ssh deploy@server 'mkdir -p /srv/app/releases/v2 && zstd -d | tar -xf - -C /srv/app/releases/v2 && ln -sfn releases/v2 /srv/app/current'`,
        `tar -cf - -C v2 . | zstd -q -3 -T0 | ${viaLink} ${userhost} 'mkdir -p ${remote}/tar/releases/v2 && zstd -dcq | tar -xf - -C ${remote}/tar/releases/v2 && ln -sfn releases/v2 ${remote}/tar/current'`,
      ],
    ],
  },
  {
    id: 'rsync',
    title: 'rsync',
    setup: () => sh(`${direct} ${userhost} 'rm -rf ${remote}/rsync' && rsync -a -e "${direct}" v1/ ${userhost}:${remote}/rsync/`),
    steps: [[`rsync -az --delete v2/ deploy@server:/srv/app/`, `rsync -az --delete -e "${viaLink}" v2/ ${userhost}:${remote}/rsync/`]],
  },
  {
    id: 'websnap',
    title: 'websnap',
    // v1 active and two older releases kept, as on a server that has been
    // deploying for a while (three are kept by default).
    setup: () => {
      rmSync(`${work}/video-store`, { recursive: true, force: true })
      sh(`${direct} ${userhost} 'rm -rf ${remote}/app'`)
      for (const v of ['old1', 'old2', 'v1']) {
        sh(`${ws} -q pack ${v} --name ${v} && ${ws} -q push ${v} ssh://${userhost}:${port}${remote}/app --activate`, wsEnv(direct))
      }
    },
    steps: [
      ['websnap pack v2 --name web', `${ws} pack v2 --name web`],
      ['websnap push web ssh://deploy@server/srv/app --activate', `${ws} push web ssh://${userhost}:${proxyPort}${remote}/app --activate`],
    ],
  },
]

sh(`${direct} ${userhost} 'mkdir -p ${remote}'`)
const runs = []
for (const m of methods) {
  const reps = []
  for (let i = 0; i < 3; i++) {
    console.error(`${m.title}: setup, run ${i + 1} of 3`)
    m.setup()
    const steps = []
    for (const [display, cmd] of m.steps) steps.push(await timed(display, cmd, m.id === 'websnap' ? wsEnv(viaLink) : {}))
    reps.push(steps)
  }
  const total = (steps) => steps.reduce((t, s) => t + s.ms, 0)
  const sorted = [...reps].sort((x, y) => total(x) - total(y))
  runs.push({ id: m.id, title: m.title, steps: sorted[1], totals_ms: reps.map(total) })
}
netem.kill()

const files = Number(sh('find v2 -type f | wc -l').trim())
const size = Number(sh('du -sb v2 | cut -f1').trim())
const rec = {
  recorded: new Date().toISOString().slice(0, 10),
  link: { rtt_ms: Number(a['rtt-ms']), mbps: Number(a.mbps), emulation: 'userspace TCP proxy (benchmarks/src/netem.rs)' },
  dataset: { files, bytes: size, change: 'one bundle, as a one-line source change does' },
  machine: sh('nproc').trim() + ' cores, ' + sh('uname -s').trim() + ' ' + sh('uname -r').trim().split('.').slice(0, 2).join('.'),
  runs,
}
mkdirSync(resolve(a.out, '..'), { recursive: true })
writeFileSync(a.out, JSON.stringify(rec))
for (const r of runs) console.log(r.title, r.totals_ms.join(' / '), 'ms; kept:', r.steps.map((s) => `${s.ms} ms, ${s.wire} B`).join(' + '))
