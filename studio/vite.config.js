import { defineConfig } from 'vite';
import vue from '@vitejs/plugin-vue';
import fs from 'node:fs';
import path from 'node:path';

const studioRoot = __dirname;
const studioEntry = path.resolve(studioRoot, 'src/main.js');
const miruiThemeDir = process.env.MIRUI_THEME_DIR
  ? path.resolve(process.env.MIRUI_THEME_DIR)
  : path.resolve(studioRoot, '../vendor/mirui/docs/.vitepress/theme');
const miruiDocsDir = path.resolve(miruiThemeDir, '../..');

function parseFlag(value, defaultValue) {
  if (value == null || value === '') return defaultValue;
  const normalized = String(value).trim().toLowerCase();
  return !['0', 'false', 'no', 'off'].includes(normalized);
}

const enableBridge = parseFlag(process.env.VITE_LIVE_BRIDGE, true);
const enableCompactPresets = parseFlag(process.env.VITE_LIVE_COMPACT_PRESETS, true);
const initialPreset =
  (process.env.VITE_LIVE_INITIAL_PRESET || '').trim() ||
  (enableCompactPresets ? 'compact_hud' : 'telemetry');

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
    !source.startsWith('@studio-') &&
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
  define: {
    __STUDIO_ENABLE_BRIDGE__: JSON.stringify(enableBridge),
    __STUDIO_ENABLE_COMPACT_PRESETS__: JSON.stringify(enableCompactPresets),
    __STUDIO_INITIAL_PRESET__: JSON.stringify(initialPreset),
  },
  resolve: {
    alias: {
      '@mirui-theme': miruiThemeDir,
      '@studio-bridge-transport': path.resolve(
        studioRoot,
        enableBridge
          ? 'src/live/transports/bridge.enabled.js'
          : 'src/live/transports/bridge.disabled.js',
      ),
      '@studio-compact-presets': path.resolve(
        studioRoot,
        enableCompactPresets
          ? 'src/compact-presets.js'
          : 'src/compact-presets.empty.js',
      ),
      vitepress: path.resolve(studioRoot, 'src/vitepress-shim.js'),
    },
    dedupe: ['vue'],
  },
  server: {
    fs: {
      allow: [path.resolve(studioRoot, '..'), miruiDocsDir],
    },
  },
  build: {
    outDir: path.resolve(studioRoot, '../web'),
    emptyOutDir: true,
  },
});
