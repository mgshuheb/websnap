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
