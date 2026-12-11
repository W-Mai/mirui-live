import { defineConfig } from 'vite';
import vue from '@vitejs/plugin-vue';
import fs from 'node:fs';
import path from 'node:path';

const studioRoot = __dirname;
const studioEntry = path.resolve(studioRoot, 'src/main.js');
const miruiThemeDir = process.env.MIRUI_THEME_DIR
  ? path.resolve(process.env.MIRUI_THEME_DIR)
  : path.resolve(studioRoot, '../vendor/mirui/docs/.vitepress/theme');

/**
 * Shared modules imported via `@mirui-theme` live outside `studio/` (inside
 * `vendor/mirui/docs/.vitepress/theme`). Delegate their bare package imports
 * (`vue`, `@codemirror/*`, `@lezer/highlight`, `vitepress`, ...) to `studio/`
 * so Vite resolves them against `studio/node_modules` and `studio`'s aliases.
 */
function resolveExternalBareImportsFromStudio() {
  const realThemeDir = fs.existsSync(miruiThemeDir)
    ? fs.realpathSync(miruiThemeDir)
    : miruiThemeDir;

  const isExternalThemeFile = (importer) => {
    if (!importer) return false;
    const clean = importer.split('?', 1)[0];
    return clean.startsWith(miruiThemeDir) || clean.startsWith(realThemeDir);
  };

  const isBareSpecifier = (source) =>
    Boolean(source) &&
    !source.startsWith('.') &&
    !source.startsWith('/') &&
    !source.startsWith('\0') &&
    !source.startsWith('@mirui-theme') &&
    !/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(source);

  return {
    name: 'mirui-live-resolve-studio-deps',
    async resolveId(source, importer, options) {
      if (isBareSpecifier(source) && isExternalThemeFile(importer)) {
        return this.resolve(source, studioEntry, { ...options, skipSelf: true });
      }
      return null;
    },
  };
}

export default defineConfig({
  plugins: [resolveExternalBareImportsFromStudio(), vue()],
  resolve: {
    alias: {
      '@mirui-theme': miruiThemeDir,
      vitepress: path.resolve(studioRoot, 'src/vitepress-shim.js'),
    },
    dedupe: ['vue'],
  },
  server: {
    fs: {
      allow: [path.resolve(studioRoot, '..'), miruiThemeDir],
    },
  },
  build: {
    outDir: path.resolve(studioRoot, '../web'),
    emptyOutDir: true,
  },
});
