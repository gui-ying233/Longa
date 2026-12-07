import { defineConfig } from 'vite'

export default defineConfig({
  root: 'web',
  build: {
    target: 'esnext',
    outDir: '../dist',
    emptyOutDir: true,
    assetsInlineLimit: 0,
    modulePreload: { polyfill: false },
  },
})
