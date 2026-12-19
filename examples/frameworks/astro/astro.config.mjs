import { defineConfig } from 'astro/config'
import node from '@astrojs/node'

// WEBSNAP_EXAMPLE_MODE=server builds a server with @astrojs/node instead of
// a static site; e2e/frameworks.sh builds and serves both.
const server = process.env.WEBSNAP_EXAMPLE_MODE === 'server'

export default defineConfig(server ? { output: 'server', adapter: node({ mode: 'standalone' }) } : {})
