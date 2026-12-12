import { defineConfig } from 'vite'
import vue from '@vitejs/plugin-vue'
import websnap from '@websnap/vite'

// WEBSNAP_TARGET names a release root (a directory or ssh://host/path).
export default defineConfig({
  plugins: [vue(), websnap({ name: 'vite-vue', push: process.env.WEBSNAP_TARGET, activate: true })],
})
