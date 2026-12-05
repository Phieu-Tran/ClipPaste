import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
import path from 'path'

export default defineConfig({
  plugins: [react()],
  resolve: {
    alias: {
      '@': path.resolve(import.meta.dirname, './frontend/src'),
    },
  },
  root: 'frontend',
  build: {
    outDir: '../dist',
    emptyOutDir: true,
    // Pinned to what Vite 5 targeted by default. Newer Vite defaults to
    // "baseline widely available" (Chrome 111 / Safari 16.4), which is newer than
    // the WebKitGTK some Linux distros still ship.
    target: ['es2020', 'chrome87', 'safari14'],
  },
  server: {
    port: 1420,
    strictPort: true,
  },
})
