import type { Config } from '@react-router/dev/config'

// WEBSNAP_EXAMPLE_MODE=spa builds a single-page app (build/client only), with
// the home page prerendered at build time; e2e/frameworks.sh builds and
// serves both.
const spa = process.env.WEBSNAP_EXAMPLE_MODE === 'spa'

export default (spa ? { ssr: false, prerender: ['/'] } : { ssr: true }) satisfies Config
