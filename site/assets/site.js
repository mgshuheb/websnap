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
