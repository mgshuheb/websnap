import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
import websnap from '@websnap/vite'

// WEBSNAP_TARGET names a release root (a directory or ssh://host/path).
export default defineConfig({
  build: { sourcemap: true },
  plugins: [
    react(),
    websnap({
      name: 'vite-react',
      push: process.env.WEBSNAP_TARGET,
      activate: true,
      descriptor: 'release.snap.json',
    }),
  ],
})
