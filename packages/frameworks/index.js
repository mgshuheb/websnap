'use strict'

const fs = require('node:fs')
const path = require('node:path')

// Presets describe where each framework writes its production build, as
// adapters for `packArtifact` from @websnap/core. They read the build
// output; they never run a build, install dependencies or execute project
// code.

const LOCKFILES = ['package-lock.json', 'npm-shrinkwrap.json', 'pnpm-lock.yaml', 'yarn.lock', 'bun.lock']
const INSTALL = {
  'package-lock.json': 'npm ci --omit=dev',
  'npm-shrinkwrap.json': 'npm ci --omit=dev',
  'pnpm-lock.yaml': 'pnpm install --prod --frozen-lockfile',
  'yarn.lock': 'yarn install --production --frozen-lockfile',
  'bun.lock': 'bun install --production --frozen-lockfile',
}

const exists = (...p) => fs.existsSync(path.join(...p))
const anyOf = (dir, names) => names.some((n) => exists(dir, n))

function invalid(message) {
  const err = new Error(message)
  err.code = 'WEBSNAP_INVALID_INPUT'
  return err
}

function readJson(file) {
  return JSON.parse(fs.readFileSync(file, 'utf8'))
}

/** Whether package.json names `dep` as a dependency of any kind. */
function dependsOn(dir, dep) {
  try {
    const pkg = readJson(path.join(dir, 'package.json'))
    return [pkg.dependencies, pkg.devDependencies, pkg.peerDependencies].some((d) => d && dep in d)
  } catch {
    return false
  }
}

function nodeMajor() {
  return `>=${process.versions.node.split('.')[0]}`
}

/**
 * Server builds that import packages from node_modules need the project's
 * package.json and lockfile next to them, so the server can install the
 * production dependencies (as each framework's deployment guide describes).
 * Returns the install command recorded in the descriptor.
 */
function withManifest(project, root, copy) {
  const lock = LOCKFILES.find((f) => exists(project, f))
  if (copy) {
    fs.copyFileSync(path.join(project, 'package.json'), path.join(root, 'package.json'))
    if (lock) fs.copyFileSync(path.join(project, lock), path.join(root, lock))
  }
  return lock ? INSTALL[lock] : 'npm install --omit=dev'
}

function missingBuild(framework, where, hint) {
  return invalid(`no ${framework} build output found in ${where}. ${hint}`)
}

/** Astro: `dist/` (static), or `dist/client` + `dist/server/entry.mjs` with @astrojs/node. */
function astro({ outDir = 'dist', copyManifest = true } = {}) {
  return {
    name: 'astro',
    detect: (dir) =>
      anyOf(dir, ['astro.config.mjs', 'astro.config.js', 'astro.config.ts', 'astro.config.mts']) ||
      dependsOn(dir, 'astro'),
    artifact(dir) {
      const root = path.resolve(dir, outDir)
      if (exists(root, 'server', 'entry.mjs')) {
        const install = withManifest(dir, root, copyManifest)
        return { root, runtime: { framework: 'astro', node: nodeMajor(), server: 'server/entry.mjs', install } }
      }
      if (exists(root, 'index.html') || exists(root, 'client')) {
        return { root, runtime: { framework: 'astro', output: 'static' } }
      }
      throw missingBuild('Astro', root, 'Run `astro build` first.')
    },
  }
}

/** SvelteKit: `build/` from adapter-static, or `build/index.js` from adapter-node. */
function sveltekit({ outDir = 'build', copyManifest = true } = {}) {
  return {
    name: 'sveltekit',
    detect: (dir) => dependsOn(dir, '@sveltejs/kit'),
    artifact(dir) {
      const root = path.resolve(dir, outDir)
      if (exists(root, 'index.js') && exists(root, 'handler.js')) {
        const install = withManifest(dir, root, copyManifest)
        return { root, runtime: { framework: 'sveltekit', node: nodeMajor(), server: 'index.js', install } }
      }
      if (exists(root, 'index.html') || exists(root, '_app')) {
        return { root, runtime: { framework: 'sveltekit', output: 'static' } }
      }
      throw missingBuild(
        'SvelteKit',
        root,
        'Use @sveltejs/adapter-node or @sveltejs/adapter-static and run `vite build` first.',
      )
    },
  }
}

/** Nuxt: `.output/` (self-contained Nitro server) or `.output/public` from `nuxi generate`. */
function nuxt({ outDir = '.output' } = {}) {
  return {
    name: 'nuxt',
    detect: (dir) => anyOf(dir, ['nuxt.config.ts', 'nuxt.config.js', 'nuxt.config.mjs']) || dependsOn(dir, 'nuxt'),
    artifact(dir) {
      const root = path.resolve(dir, outDir)
      if (exists(root, 'server', 'index.mjs')) {
        // Nitro bundles its dependencies into .output/server/node_modules.
        return { root, runtime: { framework: 'nuxt', node: nodeMajor(), server: 'server/index.mjs' } }
      }
      if (exists(root, 'public')) {
        return { root: path.join(root, 'public'), runtime: { framework: 'nuxt', output: 'static' } }
      }
      throw missingBuild('Nuxt', root, 'Run `nuxi build` or `nuxi generate` first.')
    },
  }
}

/** React Router (framework mode, formerly Remix): `build/client` for SPA mode, `build/` with a server. */
function reactRouter({ buildDir = 'build', copyManifest = true } = {}) {
  return {
    name: 'react-router',
    detect: (dir) =>
      anyOf(dir, ['react-router.config.ts', 'react-router.config.js']) || dependsOn(dir, '@react-router/dev'),
    artifact(dir) {
      const root = path.resolve(dir, buildDir)
      if (exists(root, 'client', 'index.html')) {
        // SPA mode (ssr: false): the client directory is the whole site.
        return { root: path.join(root, 'client'), runtime: { framework: 'react-router', output: 'static' } }
      }
      if (exists(root, 'server', 'index.js') && exists(root, 'client')) {
        const install = withManifest(dir, root, copyManifest)
        return {
          root,
          // server/index.js exports the request handler; @react-router/serve runs it.
          runtime: {
            framework: 'react-router',
            node: nodeMajor(),
            server: 'server/index.js',
            install,
            start: 'npx react-router-serve server/index.js',
          },
        }
      }
      throw missingBuild('React Router', root, 'Run `react-router build` first.')
    },
  }
}

/** Angular (application builder): `dist/<project>/browser`, or the whole project output with SSR. */
function angular({ project } = {}) {
  return {
    name: 'angular',
    detect: (dir) => exists(dir, 'angular.json'),
    artifact(dir) {
      const config = readJson(path.join(dir, 'angular.json'))
      const names = Object.keys(config.projects ?? {})
      const name = project ?? config.defaultProject ?? names.find((n) => config.projects[n].projectType === 'application')
      const p = name && config.projects[name]
      if (!p) throw invalid(`angular.json has no application project${project ? ` named ${project}` : ''}`)
      const opts = p.architect?.build?.options ?? p.targets?.build?.options ?? {}
      const out = opts.outputPath ?? `dist/${name}`
      const base = path.resolve(dir, typeof out === 'string' ? out : out.base)
      const browser = typeof out === 'object' && out.browser !== undefined ? out.browser : 'browser'
      const server = typeof out === 'object' && out.server !== undefined ? out.server : 'server'
      if (exists(base, server, 'server.mjs')) {
        return { root: base, runtime: { framework: 'angular', node: nodeMajor(), server: `${server}/server.mjs` } }
      }
      const root = browser ? path.join(base, browser) : base
      if (exists(root, 'index.html') || exists(root, 'index.csr.html')) {
        return { root, runtime: { framework: 'angular', output: 'static' } }
      }
      throw missingBuild('Angular', root, 'Run `ng build` first.')
    },
  }
}

const presets = { astro, sveltekit, nuxt, 'react-router': reactRouter, angular }

/** Picks the preset whose project files are present in `dir`. */
function detect(dir = '.') {
  const project = path.resolve(dir)
  for (const [name, make] of Object.entries(presets)) {
    if (make().detect(project)) return name
  }
  return undefined
}

/**
 * Snapshots a framework's build output and optionally pushes it.
 * `framework` is a preset name or 'auto'; other options go to `pack`.
 */
async function packFramework(projectDir = '.', options = {}) {
  const ws = options.sdk ?? require('@websnap/core')
  const dir = path.resolve(projectDir)
  const { framework = 'auto', preset, push, activate, sdk, ...packOptions } = options
  const name = framework === 'auto' ? detect(dir) : framework
  if (!name || !presets[name]) {
    throw invalid(
      framework === 'auto'
        ? `could not tell which framework ${dir} uses; pass one of: ${Object.keys(presets).join(', ')}`
        : `unknown framework ${framework}; use one of: ${Object.keys(presets).join(', ')}`,
    )
  }
  const adapter = presets[name](preset ?? {})
  // A framework named explicitly is trusted; detection only guards 'auto'.
  if (framework !== 'auto') delete adapter.detect
  const packed = await ws.packArtifact(adapter, dir, packOptions)
  let pushed
  if (push) {
    pushed = await ws.push(packed.snapshot, push, { store: options.store, activate: activate ?? false })
  }
  return { ...packed, framework: name, pushed }
}

module.exports = { astro, sveltekit, nuxt, reactRouter, angular, presets, detect, packFramework }
