import { defineConfig } from 'vite';
import vue from '@vitejs/plugin-vue';
import path from 'node:path';

export default defineConfig({
  plugins: [vue()],
  resolve: {
    alias: {
      vitepress: path.resolve(__dirname, 'src/vitepress-shim.js'),
    },
  },
  build: {
    outDir: path.resolve(__dirname, '../web'),
    emptyOutDir: true,
  },
});
