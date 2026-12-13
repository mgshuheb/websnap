{
  const reduce = matchMedia('(prefers-reduced-motion: reduce)').matches

  // Copy buttons on code blocks
  for (const box of document.querySelectorAll('.code')) {
    const pre = box.querySelector('pre')
    const b = document.createElement('button')
    b.className = 'copy'
    b.type = 'button'
    b.textContent = 'Copy'
    b.addEventListener('click', async () => {
      const text = [...pre.querySelectorAll('.p')].reduce((t, p) => t.replace(p.textContent, ''), pre.innerText)
      try {
        await navigator.clipboard.writeText(text.replace(/\n$/, ''))
        b.textContent = 'Copied'
      } catch {
        const r = document.createRange()
        r.selectNodeContents(pre)
        const s = getSelection()
        s.removeAllRanges()
        s.addRange(r)
        b.textContent = 'Selected'
      }
      setTimeout(() => (b.textContent = 'Copy'), 1600)
    })
    box.append(b)
  }

  // Tabs
  for (const list of document.querySelectorAll('[role="tablist"]')) {
    const tabs = [...list.querySelectorAll('[role="tab"]')]
    const select = (t, focus) => {
      for (const x of tabs) {
        const on = x === t
        x.setAttribute('aria-selected', on)
        x.tabIndex = on ? 0 : -1
        document.getElementById(x.getAttribute('aria-controls')).hidden = !on
      }
      if (focus) t.focus()
    }
    tabs.forEach((t, i) => {
      t.addEventListener('click', () => select(t))
      t.addEventListener('keydown', (e) => {
        const d = e.key === 'ArrowRight' ? 1 : e.key === 'ArrowLeft' ? -1 : 0
        if (d) select(tabs[(i + d + tabs.length) % tabs.length], true)
      })
    })
  }

  // Videos rendered in light and dark: follow the page's theme.
  const dark = matchMedia('(prefers-color-scheme: dark)')
  const themeVideos = () => {
    const t = document.documentElement.dataset.theme
    const theme = t === 'dark' || t === 'light' ? t : dark.matches ? 'dark' : 'light'
    for (const v of document.querySelectorAll('video[data-theme-src]')) {
      const base = v.dataset.themeSrc.replace('{theme}', theme)
      if (v.dataset.shown === base || (!v.paused && v.currentTime > 0)) continue
      v.dataset.shown = base
      v.poster = v.dataset.themePoster.replace('{theme}', theme)
      v.innerHTML = `<source src="${base}.webm" type="video/webm"><source src="${base}.mp4" type="video/mp4">`
      v.load()
    }
  }
  themeVideos()
  dark.addEventListener('change', themeVideos)
  new MutationObserver(themeVideos).observe(document.documentElement, { attributes: true, attributeFilter: ['data-theme'] })

  // Tooltips on figure bars
  const tip = document.createElement('div')
  tip.className = 'tip'
  document.body.append(tip)
  for (const t of document.querySelectorAll('[data-tip]')) {
    t.addEventListener('pointermove', (e) => {
      tip.textContent = t.dataset.tip
      tip.style.display = 'block'
      const w = tip.offsetWidth
      tip.style.left = Math.min(e.clientX + 14, innerWidth - w - 8) + 'px'
      tip.style.top = e.clientY + 16 + 'px'
    })
    t.addEventListener('pointerleave', () => (tip.style.display = 'none'))
  }

  // Hero: the next release arriving. Objects the server already holds are
  // ink from the start; the missing ones fly in, out of order.
  const bar = document.getElementById('hero-chunks')
  if (bar) {
    const total = +bar.dataset.total
    const missing = bar.dataset.missing.split(',').map(Number)
    const order = bar.dataset.order.split(',').map(Number)
    bar.innerHTML = Array.from({ length: total }, (_, i) => `<i class="${missing.includes(i) ? '' : 'done'}"></i>`).join('')
    const cells = [...bar.children]
    const count = document.getElementById('hero-count')
    const state = document.getElementById('hero-state')
    const rows = [...document.querySelectorAll('.file[data-new]')]
    const have = total - missing.length
    const set = (n, phase) => {
      count.textContent = `${have + n} / ${total} objects · ${n} of ${missing.length} sent`
      state.className = 'badge ' + (phase === 'done' ? 'ok' : 'live')
      state.textContent = phase === 'done' ? '✓ Verified, activated' : '● Pushing'
    }
    const finish = () => {
      for (const i of missing) cells[i].className = 'done'
      for (const r of rows) r.querySelector('.st').textContent = 'sent'
      set(missing.length, 'done')
    }
    if (reduce) finish()
    else {
      const run = () => {
        for (const i of missing) cells[i].className = ''
        for (const r of rows) r.querySelector('.st').textContent = 'missing'
        set(0, 'push')
        order.forEach((k, step) => {
          const i = missing[k]
          setTimeout(() => (cells[i].className = 'fly'), 700 + step * 380)
          setTimeout(() => {
            cells[i].className = 'done'
            set(step + 1, step + 1 === missing.length ? 'done' : 'push')
            if (step + 1 === missing.length) for (const r of rows) r.querySelector('.st').textContent = 'sent'
          }, 700 + step * 380 + 520)
        })
        setTimeout(run, 700 + missing.length * 380 + 4200)
      }
      run()
    }
  }
}

// Landing page: one code change through three deployment models.
// The page ships the finished state; this adds the controls and the replay.
{
  const cx = document.getElementById('change')
  if (cx) {
    const reduce = matchMedia('(prefers-reduced-motion: reduce)')
    const q = (s, r = cx) => r.querySelector(s)
    const qa = (s, r = cx) => [...r.querySelectorAll(s)]
    const SIZES = [100, 250, 500, 1000, 2000] // MB
    const CHANGES = [0.1, 0.25, 0.5, 1, 2, 5, 10, 25, 50] // MB of build output
    const CHUNK = 65536 / 1e6 // average chunk size, MB
    const APP = 0.1 // share of the image in the application layer
    // Squares for changed content: in the application part, spread out first.
    const SPOTS = [94, 97, 91, 98, 92, 95, 90, 99, 93, 96]
    for (let i = 89; i >= 0; i--) SPOTS.push(i)
    const DUR = [900, 800, 700, 2300, 800, 700] // change, build, prepare, transfer, finish, activate

    const fmt = (mb) =>
      mb >= 1000 ? `${+(mb / 1000).toFixed(mb % 1000 ? 1 : 0)} GB`
        : mb >= 10 ? `${Math.round(mb)} MB`
          : mb >= 1 ? `${mb.toFixed(1)} MB`
            : `${Math.max(1, Math.round(mb * 1000))} KB`

    const sizeIn = q('#cx-size'), chIn = q('#cx-change'), runBtn = q('#cx-run'), live = q('#cx-live')
    const lanes = Object.fromEntries(qa('.lane').map((l) => [l.dataset.lane, l]))

    const model = () => {
      const size = SIZES[sizeIn.value]
      const app = size * APP
      const wanted = CHANGES[chIn.value]
      const change = Math.min(wanted, app)
      const chunks = Math.ceil(change / CHUNK) + 1
      const ws = Math.min(chunks * CHUNK, size)
      return { size, app, wanted, change, chunks, ws, squares: Math.min(100, Math.max(1, Math.ceil((ws / size) * 100))) }
    }
    const sent = (m) => ({ full: m.size, docker: m.app, ws: m.ws })

    // The parts of each lane's build that are new in this release.
    const newParts = (lane, art, m) =>
      lane === 'full' ? qa('.seg', art)
        : lane === 'docker' ? qa('.seg', art).slice(-1)
          : SPOTS.slice(0, m.squares).map((i) => art.children[i])

    const paint = (art, lane, m, on) => {
      for (const el of art.children) el.classList.remove('new')
      if (on) for (const el of newParts(lane, art, m)) el.classList.add('new')
    }

    const label = (m) => {
      for (const el of qa('[data-f="size"]')) el.textContent = fmt(m.size)
      for (const b of qa('[data-l]')) b.textContent = fmt(m.size * b.dataset.l)
      q('#cx-size-o').textContent = fmt(m.size)
      sizeIn.setAttribute('aria-valuetext', fmt(m.size))
      const capped = m.wanted > m.change
      q('#cx-change-o').textContent = fmt(m.change) + (capped ? ' (the whole app layer)' : '')
      chIn.setAttribute('aria-valuetext', fmt(m.change))
      q('.sub', lanes.ws).textContent = `${m.chunks} missing chunks of about 64 KiB`
      q('.viz', lanes.full).setAttribute('aria-label', `The whole ${fmt(m.size)} artifact is uploaded again.`)
      q('.viz', lanes.docker).setAttribute('aria-label', `The server reuses ${fmt(m.size - m.app)} of layers; the ${fmt(m.app)} application layer is transferred in full.`)
      q('.viz', lanes.ws).setAttribute('aria-label', `The server already holds every chunk except ${m.chunks}; only those and the manifest are transferred.`)
      for (const l of qa('.lane p.small')) if (l.closest('.lane') !== lanes.full) l.textContent = l.closest('.lane') === lanes.docker ? `The same ${fmt(m.size)} as four image layers.` : `The same ${fmt(m.size)} as content-addressed chunks.`
    }

    const out = (lane, v) => (q('[data-out]', lanes[lane]).textContent = v)

    // Shows step `p` of the run; 6 is the finished state.
    const show = (p, m) => {
      q('.cx-diff .add').classList.toggle('hl', p >= 0)
      for (const [name, lane] of Object.entries(lanes)) {
        paint(q('.art.src', lane), name, m, p >= 1)
        paint(q('.art.dst', lane), name, m, p >= 4)
        for (const li of qa('.lsteps li', lane)) {
          const at = +li.dataset.at
          li.className = at < p || p >= 6 ? '' : at === p ? 'todo on' : 'todo'
        }
        q('[data-done]', lane).classList.toggle('off', p < 6)
        if (p < 3) out(name, '—')
        else if (p > 3) out(name, fmt(sent(m)[name]))
      }
      q('[data-cur]', lanes.ws).classList.toggle('off', p < 5)
    }

    let timers = [], frame = 0, packets = []
    const stop = () => {
      timers.forEach(clearTimeout)
      timers = []
      cancelAnimationFrame(frame)
      for (const p of packets) p.remove()
      packets = []
    }

    const fly = (m) => {
      for (const [name, lane] of Object.entries(lanes)) {
        const viz = q('.viz', lane), src = q('.art.src', lane), dst = q('.art.dst', lane)
        const base = viz.getBoundingClientRect()
        const drop = dst.getBoundingClientRect().top - src.getBoundingClientRect().top
        for (const el of newParts(name, src, m)) {
          const r = el.getBoundingClientRect()
          const p = document.createElement('i')
          p.className = 'pk'
          p.setAttribute('aria-hidden', 'true')
          Object.assign(p.style, { left: `${r.left - base.left}px`, top: `${r.top - base.top}px`, width: `${r.width}px`, height: `${r.height}px` })
          p.style.setProperty('--drop', `${drop}px`)
          viz.append(p)
          packets.push(p)
        }
      }
      void cx.offsetWidth
      for (const p of packets) p.classList.add('go')
      const t0 = performance.now(), total = sent(m)
      const tick = (t) => {
        const k = Math.min(1, (t - t0) / (DUR[3] - 200))
        const e = k < 0.5 ? 2 * k * k : 1 - (-2 * k + 2) ** 2 / 2
        for (const name of Object.keys(lanes)) out(name, fmt(total[name] * e))
        if (k < 1) frame = requestAnimationFrame(tick)
      }
      frame = requestAnimationFrame(tick)
    }

    const announce = (m) => {
      live.textContent = `Same ${fmt(m.size)} release. Full artifact: ${fmt(m.size)} transferred. Docker: ${fmt(m.app)}. WebSnap: about ${fmt(m.ws)} plus the manifest. Illustrative model, not a measurement.`
    }

    const finish = (m) => {
      stop()
      show(6, m)
      runBtn.textContent = 'Replay'
    }

    const run = () => {
      stop()
      const m = model()
      label(m)
      if (reduce.matches) {
        finish(m)
        announce(m)
        return
      }
      runBtn.textContent = 'Running…'
      let at = 0
      DUR.forEach((d, p) => {
        timers.push(setTimeout(() => {
          show(p, m)
          if (p === 3) fly(m)
          if (p === 4) { for (const x of packets) x.remove(); packets = [] }
        }, at))
        at += d
      })
      timers.push(setTimeout(() => { finish(m); announce(m) }, at))
    }

    const update = () => {
      const m = model()
      label(m)
      finish(m)
      announce(m)
    }

    q('.cx-ctl').hidden = false
    runBtn.addEventListener('click', run)
    sizeIn.addEventListener('input', update)
    chIn.addEventListener('input', update)
    addEventListener('resize', () => { if (timers.length) update() })
    const m = model()
    label(m)
    show(6, m)
    runBtn.textContent = 'Make a code change'
  }
}

// How it works: distribution at scale. An idealized model of origin and peer
// traffic for full-artifact, incremental and Mesh distribution. The page ships
// the default figures; this adds the controls, the topology and the replay.
{
  const root = document.getElementById('mesh')
  if (root) {
    const reduce = matchMedia('(prefers-reduced-motion: reduce)')
    const q = (s, r = root) => r.querySelector(s)
    const qa = (s, r = root) => [...r.querySelectorAll(s)]
    const COHORTS = 4 // mixed caches: groups of destinations on different old versions
    const DOTS = 120 // most destination dots drawn
    const PLAY = 4000 // ms per animated run
    const SVGNS = 'http://www.w3.org/2000/svg'

    // Formatting: SI bytes, bits per second, durations, percentages.
    const num = (v) => (v >= 100 ? v.toFixed(0) : v >= 10 ? v.toFixed(1) : v.toFixed(2)).replace(/(\.\d*?)0+$/, '$1').replace(/\.$/, '')
    const int = (n) => Math.round(n).toLocaleString('en-US')
    const UNITS = ['B', 'KB', 'MB', 'GB', 'TB', 'PB']
    const bytes = (b) => {
      if (b <= 0) return '0 B'
      let u = Math.max(0, Math.min(UNITS.length - 1, Math.floor(Math.log10(b) / 3 + 1e-9)))
      let s = num(b / 10 ** (u * 3))
      if (+s >= 1000 && u < UNITS.length - 1) s = num(b / 10 ** (++u * 3))
      return `${s} ${UNITS[u]}`
    }
    const bits = (r) => (r >= 1e9 ? `${num(r / 1e9)} Gbit/s` : `${num(r / 1e6)} Mbit/s`)
    const dur = (t) => {
      if (t <= 0) return '0 s'
      if (t < 1e-3) return `${num(t * 1e6)} µs`
      if (t < 0.1) return `${num(t * 1e3)} ms`
      if (t < 60) return `${num(t)} s`
      const s = Math.round(t)
      if (s < 3600) return `${Math.floor(s / 60)} min${s % 60 ? ` ${s % 60} s` : ''}`
      const m = Math.round(t / 60)
      if (m < 1440) return `${Math.floor(m / 60)} h${m % 60 ? ` ${m % 60} min` : ''}`
      const h = Math.round(t / 3600)
      return `${Math.floor(h / 24)} d${h % 24 ? ` ${h % 24} h` : ''}`
    }
    // Origin traffic of `part` compared with `base`.
    const versus = (part, base) => {
      if (part === base) return 'same'
      if (part > base) {
        const x = part / base
        return x >= 2 ? `${x >= 1000 ? int(x) : num(x)}× more` : `${num((x - 1) * 100)}% more`
      }
      const r = (1 - part / base) * 100
      let d = 0
      while (d < 4 && (+r.toFixed(d) >= 100 || +r.toFixed(d) === 0)) d++
      return `${r.toFixed(d)}% less`
    }

    // The model. Bytes are SI; rates are converted from bits to bytes per second.
    const model = (p) => {
      const { N, S, m, seeds, Bo, B, mixed } = p
      const M = S * m
      const s = Math.min(seeds, N)
      const cohorts = Math.min(COHORTS, N)
      const U = mixed ? Math.min(S, cohorts * M) : M
      const full = { origin: N * S, peer: 0, time: Math.max((N * S) / Bo, S / B) }
      const inc = { origin: N * M, peer: 0, time: Math.max((N * M) / Bo, M / B) }
      const seedT = Math.max((s * U) / Bo, U / B)
      const rounds = N > s ? Math.ceil(Math.log2(N / s) - 1e-9) : 0
      const roundT = M / B
      const mesh = { origin: s * U, peer: (N - s) * M, time: seedT + rounds * roundT, seedT, rounds, roundT }
      for (const x of [full, inc, mesh]) x.total = x.origin + x.peer
      return { ...p, M, s, U, cohorts, full, inc, mesh }
    }

    // When machine i (0-based) completes, in modelled seconds. For full and
    // incremental the origin serves machines in batches of max(1, floor(Bo / B)),
    // spread over the modelled time; Mesh seeds finish first, then each round
    // doubles the number of complete machines.
    const plan = (r, method) => {
      if (method === 'mesh') {
        const { s, N } = r, { seedT, roundT } = r.mesh
        return {
          T: r.mesh.time,
          at: (i) => (i < s ? seedT : seedT + Math.ceil(Math.log2((i + 1) / s) - 1e-9) * roundT),
          done: (t) => (t < seedT - 1e-12 ? 0 : Math.min(N, s * 2 ** Math.floor((t - seedT) / roundT + 1e-9))),
          start: (i) => (i < s ? 0 : seedT + (Math.ceil(Math.log2((i + 1) / s) - 1e-9) - 1) * roundT),
        }
      }
      const T = r[method].time, kb = Math.max(1, Math.floor(r.Bo / r.B)), nb = Math.ceil(r.N / kb)
      return {
        T,
        at: (i) => (T * (Math.floor(i / kb) + 1)) / nb,
        done: (t) => Math.min(r.N, Math.floor((t / T) * nb + 1e-9) * kb),
        start: (i) => (T * Math.floor(i / kb)) / nb,
      }
    }

    // Inputs
    const f = {
      n: q('#mx-n'), size: q('#mx-size'), miss: q('#mx-miss'), seeds: q('#mx-seeds'),
      bw: q('#mx-bw'), obw: q('#mx-obw'),
    }
    const LIM = { n: [1, 1000, 1], miss: [0.1, 100, 0.1], seeds: [1, 16, 1] }
    const val = (k) => {
      const v = parseFloat(f[k].value)
      if (!Number.isFinite(v)) return null
      const [lo, hi, st] = LIM[k]
      return Math.min(hi, Math.max(lo, st === 1 ? Math.round(v) : v))
    }
    const read = () => {
      const N = val('n'), miss = val('miss'), seeds = val('seeds')
      if (N === null || miss === null || seeds === null) return null
      return {
        N, S: +f.size.value, m: miss / 100, seeds,
        B: +f.bw.value / 8, Bo: +f.obw.value / 8,
        mixed: q('input[name="mx-cache"]:checked').value === 'mixed',
      }
    }

    // Results
    const lanes = Object.fromEntries(qa('.mx-lanes .lane').map((l) => [l.dataset.m, l]))
    const put = (lane, k, text) => (q(`[data-${k}]`, lanes[lane]).textContent = text)
    const NAMES = { full: 'Full artifact', inc: 'Incremental', mesh: 'Mesh' }
    const paintResults = (r) => {
      const missing = bytes(r.M)
      for (const name of ['full', 'inc', 'mesh']) {
        const x = r[name]
        put(name, 'o', bytes(x.origin))
        put(name, 'p', x.peer ? bytes(x.peer) : '0 B')
        put(name, 't', bytes(x.total))
        put(name, 'time', dur(x.time))
        put(name, 'vf', name === 'full' ? 'baseline' : versus(x.origin, r.full.origin))
        put(name, 'vi', name === 'inc' ? 'baseline' : versus(x.origin, r.inc.origin))
      }
      put('full', 'fx', `${int(r.N)} × ${bytes(r.S)}`)
      put('inc', 'fx', `${int(r.N)} × ${missing} missing`)
      put('mesh', 'fx', r.mixed
        ? `${r.s} seed${r.s > 1 ? 's' : ''} × ${bytes(r.U)} union`
        : `${r.s} seed${r.s > 1 ? 's' : ''} × ${missing}`)
      const limited = (pay, each) => ((pay / r.Bo) >= (each / r.B)
        ? `${bytes(pay)} at ${bits(r.Bo * 8)} origin upload`
        : `limited by one machine: ${bytes(each)} at ${bits(r.B * 8)}`)
      put('full', 'tfx', limited(r.full.origin, r.S))
      put('inc', 'tfx', limited(r.inc.origin, r.M))
      const k = r.mesh
      put('mesh', 'tfx', k.rounds
        ? `${dur(k.seedT)} seed phase + ${k.rounds} round${k.rounds > 1 ? 's' : ''} × ${dur(k.roundT)}`
        : `${dur(k.seedT)} seed phase; every destination is a seed`)
      const peer = q('[data-peer]', lanes.mesh)
      peer.hidden = r.N <= r.s
      peer.textContent = `Peer traffic still crosses your network: ${int(r.N - r.s)} × ${missing} between destinations. ` +
        (k.total > r.inc.total + 0.5 ? `Total bytes exceed incremental by ${bytes(k.total - r.inc.total)}.` : 'Total bytes equal incremental.')
      const mixed = q('[data-mixed]', lanes.mesh)
      mixed.hidden = !r.mixed
      mixed.textContent = `Mixed caches: destinations miss different content, so seeds × missing no longer holds. Seeds fetch the union, approximated as min(S, ${r.cohorts} × M) = ${bytes(r.U)} for ${r.cohorts} cohort${r.cohorts > 1 ? 's' : ''}. An approximation.`
      const note = q('[data-note]', lanes.mesh)
      note.hidden = r.seeds <= r.N
      note.textContent = `Seeds are capped at the number of destinations: ${r.s}.`
    }

    let liveTimer = 0
    const announce = (r) => {
      clearTimeout(liveTimer)
      liveTimer = setTimeout(() => {
        q('#mx-live').textContent = `${int(r.N)} destinations, ${bytes(r.S)} application, ${num(r.m * 100)}% missing, ${r.s} seed${r.s > 1 ? 's' : ''}. ` +
          `Origin bytes: full artifact ${bytes(r.full.origin)}, incremental ${bytes(r.inc.origin)}, Mesh ${bytes(r.mesh.origin)} plus ${bytes(r.mesh.peer)} between peers. ` +
          `Estimated completion: ${dur(r.full.time)}, ${dur(r.inc.time)} and ${dur(r.mesh.time)}. Idealized model, not a measurement.`
      }, 500)
    }

    // Topology
    const svg = q('#mx-svg'), doneEl = q('#mx-done'), clockEl = q('#mx-clock'), scaleEl = q('#mx-scale')
    let method = 'mesh', r = null, scene = null, frame = 0, wide = null

    const el = (tag, attrs, parent) => {
      const e = document.createElementNS(SVGNS, tag)
      for (const [a, v] of Object.entries(attrs)) e.setAttribute(a, v)
      if (parent) parent.append(e)
      return e
    }
    const text = (x, y, s, parent, anchor = 'middle') => {
      const t = el('text', { x, y, 'text-anchor': anchor }, parent)
      t.textContent = s
      return t
    }

    const build = () => {
      cancelAnimationFrame(frame)
      wide = svg.parentElement.clientWidth >= 600
      const mesh = method === 'mesh'
      const nSeeds = mesh ? r.s : 0
      const rest = r.N - nSeeds
      const k = Math.max(1, Math.ceil(rest / DOTS))
      const D = Math.ceil(rest / k)
      const fs = wide ? 12 : 13
      let W, H, origin, seedAt, dotAt, gridBox
      if (wide) {
        const cols = 15, rows = Math.max(1, Math.ceil(D / cols)), gx = 30, gy = 30
        W = 760; H = 310
        const y0 = 160 - ((rows - 1) * gy) / 2
        origin = [56, 160]
        const sp = nSeeds > 1 ? Math.min(18, 230 / (nSeeds - 1)) : 0
        seedAt = (i) => [196, 160 + (i - (nSeeds - 1) / 2) * sp]
        dotAt = (j) => [312 + (j % cols) * gx, y0 + Math.floor(j / cols) * gy]
        gridBox = [300, y0 - 12, 324 + (cols - 1) * gx, y0 + (rows - 1) * gy + 12]
      } else {
        const cols = 10, rows = Math.max(1, Math.ceil(D / cols)), gx = 32, gy = 28
        W = 360
        origin = [180, 34]
        const sp = nSeeds > 1 ? Math.min(20, 300 / (nSeeds - 1)) : 0
        seedAt = (i) => [180 + (i - (nSeeds - 1) / 2) * sp, 118]
        const y0 = 226
        dotAt = (j) => [36 + (j % cols) * gx, y0 + Math.floor(j / cols) * gy]
        gridBox = [24, y0 - 12, 48 + (cols - 1) * gx, y0 + (rows - 1) * gy + 12]
        H = gridBox[3] + 12
      }
      svg.setAttribute('viewBox', `0 0 ${W} ${H}`)
      svg.style.fontSize = fs + 'px'
      svg.replaceChildren()
      const links = el('g', {}, svg), nodes = el('g', {}, svg), labels = el('g', {}, svg), packets = el('g', { 'aria-hidden': 'true' }, svg)

      // Links and labels
      const [ox, oy] = origin
      const end = wide ? [gridBox[0] - 4, (gridBox[1] + gridBox[3]) / 2] : [180, gridBox[1] - 34]
      if (mesh) {
        for (let i = 0; i < nSeeds; i++) {
          const [sx, sy] = seedAt(i)
          el('line', { class: 'mx-link', x1: ox, y1: oy, x2: sx, y2: sy }, links)
        }
        const from = wide ? [206, 160] : [180, 128]
        el('line', { class: 'mx-link peer', x1: from[0], y1: from[1], x2: end[0], y2: end[1] }, links)
        if (wide) {
          text(196, seedAt(0)[1] - 14, `Seeds (${nSeeds})`, labels)
          text(252, 152, 'peers', labels)
        } else {
          const sx0 = seedAt(0)[0]
          if (sx0 > 120) text(sx0 - 12, 122, `Seeds (${nSeeds})`, labels, 'end')
          else text(24, 150, `Seeds (${nSeeds})`, labels, 'start')
          text(188, 164, 'peers', labels, 'start')
        }
      } else {
        el('line', { class: 'mx-link', x1: wide ? ox + 12 : ox, y1: wide ? oy : oy + 12, x2: end[0], y2: end[1] }, links)
        if (wide) text(178, 152, 'origin → every destination', labels)
        else text(188, 120, 'to every destination', labels, 'start')
      }
      if (wide) text(ox, oy + 30, 'Origin', labels)
      else text(ox + 18, oy + 4, 'Origin', labels, 'start')
      text(gridBox[0], gridBox[1] - 10, `${mesh ? 'Other destinations' : 'Destinations'} (${int(rest)})`, labels, 'start')
      el('rect', { class: 'mx-origin', x: ox - 10, y: oy - 10, width: 20, height: 20 }, nodes)

      // Nodes: seeds are machines 0..s-1; dot j covers the next k machines.
      const P = plan(r, method)
      const items = []
      for (let i = 0; i < nSeeds; i++) {
        const [x, y] = seedAt(i)
        items.push({ e: el('rect', { class: 'mx-node', x: x - 5, y: y - 5, width: 10, height: 10 }, nodes), x, y, first: i, last: i })
      }
      for (let j = 0; j < D; j++) {
        const [x, y] = dotAt(j)
        const first = nSeeds + j * k, last = Math.min(r.N, nSeeds + (j + 1) * k) - 1
        items.push({ e: el('circle', { class: 'mx-node', cx: x, cy: y, r: 6 }, nodes), x, y, first, last })
      }
      for (const it of items) it.at = P.at(it.last)

      // Flights: from the origin, or for Mesh destinations one per round in
      // which any of a dot's machines completes, from a node already complete.
      const minFly = 0.09 * P.T
      const flights = []
      const fly = (from, it, a, b, peer) => {
        const e = peer ? el('circle', { class: 'mx-pk peer', r: 3.5 }, packets) : el('rect', { class: 'mx-pk', width: 7, height: 7 }, packets)
        e.style.display = 'none'
        flights.push({ e, peer, from, to: [it.x, it.y], a: Math.max(0, Math.min(a, b - minFly)), b })
      }
      items.forEach((it, n) => {
        if (!mesh || it.first < nSeeds) return fly(origin, it, P.start(it.first), it.at, false)
        const ends = new Set()
        for (let i = it.first; i <= it.last; i++) ends.add(P.at(i))
        let m = 0
        for (const b of ends) {
          const a = b - r.mesh.roundT
          const ready = items.filter((o) => o.at <= a + 1e-12)
          const src = ready[(n * 7919 + m++ * 104729) % ready.length] || items[0]
          fly([src.x, src.y], it, a, b, true)
        }
      })

      scaleEl.textContent = k === 1 ? 'Each dot is one machine' : `Each dot represents up to ${int(k)} machines`
      svg.setAttribute('aria-label', (mesh
        ? `${NAMES.mesh}: the origin sends ${bytes(r.U)} to each of ${r.s} seed${r.s > 1 ? 's' : ''}; peers pass ${bytes(r.M)} on to each of the other ${int(rest)} destinations.`
        : `${NAMES[method]}: the origin sends ${bytes(method === 'full' ? r.S : r.M)} to each of ${int(r.N)} destinations.`) +
        ` Estimated completion ${dur(P.T)}. ${scaleEl.textContent}.`)
      scene = { P, items, flights }
    }

    const draw = (t) => {
      const { P, items, flights } = scene
      for (const it of items) it.e.classList.toggle('on', it.at <= t + 1e-12)
      for (const fl of flights) {
        const on = t >= fl.a && t < fl.b && fl.b > fl.a
        fl.e.style.display = on ? '' : 'none'
        if (!on) continue
        const k = (t - fl.a) / (fl.b - fl.a)
        const x = fl.from[0] + (fl.to[0] - fl.from[0]) * k, y = fl.from[1] + (fl.to[1] - fl.from[1]) * k
        if (fl.peer) { fl.e.setAttribute('cx', x); fl.e.setAttribute('cy', y) }
        else { fl.e.setAttribute('x', x - 3.5); fl.e.setAttribute('y', y - 3.5) }
      }
      doneEl.textContent = `${int(P.done(t))} / ${int(r.N)}`
      clockEl.textContent = `${dur(t)} of ${dur(P.T)}`
    }

    const play = (animate) => {
      build()
      if (!animate || reduce.matches || !(scene.P.T > 0)) return draw(scene.P.T)
      const t0 = performance.now()
      const tick = (now) => {
        const k = Math.min(1, (now - t0) / PLAY)
        draw(k * scene.P.T)
        if (k < 1) frame = requestAnimationFrame(tick)
      }
      draw(0)
      frame = requestAnimationFrame(tick)
    }

    const update = (animate) => {
      const p = read()
      if (!p) return
      r = model(p)
      paintResults(r)
      announce(r)
      play(animate)
    }

    // Wire up
    q('#mx-form').hidden = false
    q('#mx-viz').hidden = false
    q('#mx-form').addEventListener('submit', (e) => e.preventDefault())
    for (const k of Object.keys(f)) {
      f[k].addEventListener('input', () => update(false))
      f[k].addEventListener('change', () => {
        if (LIM[k]) {
          const v = val(k)
          f[k].value = v === null ? f[k].defaultValue : String(v)
        }
        update(false)
      })
    }
    for (const radio of qa('input[name="mx-cache"]')) radio.addEventListener('change', () => update(false))
    const sw = qa('.mx-sw button')
    for (const b of sw) {
      b.addEventListener('click', () => {
        method = b.dataset.method
        for (const x of sw) x.setAttribute('aria-pressed', x === b)
        play(true)
      })
    }
    q('#mx-replay').addEventListener('click', () => play(true))
    let resizeTimer = 0
    addEventListener('resize', () => {
      clearTimeout(resizeTimer)
      resizeTimer = setTimeout(() => {
        if (r && (svg.parentElement.clientWidth >= 600) !== wide) play(false)
      }, 150)
    })

    r = model(read())
    paintResults(r)
    play(false)
    // Play once when the section first comes into view.
    if ('IntersectionObserver' in window && !reduce.matches) {
      const io = new IntersectionObserver((entries) => {
        if (entries.some((e) => e.isIntersecting)) { io.disconnect(); play(true) }
      }, { threshold: 0.4 })
      io.observe(q('#mx-viz'))
    }
  }
}
