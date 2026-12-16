import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';
import test from 'node:test';
import init, { MirvmPlayground } from '../public/play-vm/mirui-mirvm-playground.js';

const presets = new URL('../src/presets/', import.meta.url);
const wasm = new URL('../public/play-vm/mirui-mirvm-playground_bg.wasm', import.meta.url);
await init({ module_or_path: readFileSync(wasm) });

function render(source) {
  const bytes = MirvmPlayground.render_source_thumbnail(source, 'minimal');
  const frame = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  return { width: frame.getUint16(0, true), height: frame.getUint16(2, true), pixels: bytes.subarray(4) };
}

test('ESP32 examples open at the display resolution without an extra border', () => {
  for (const file of readdirSync(presets).filter(name => /^esp_.*\.rs$/.test(name))) {
    const { width, height } = render(readFileSync(new URL(file, presets), 'utf8'));
    assert.deepEqual([width, height], [128, 128], file);
  }
});
