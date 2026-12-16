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
  const width = frame.getUint16(0, true);
  const height = frame.getUint16(2, true);
  const pixels = new Uint32Array(bytes.buffer, bytes.byteOffset + 4, width * height);
  return { width, height, pixels };
}

test('ESP32 examples open at the display resolution without an extra border', () => {
  for (const file of readdirSync(presets).filter(name => /^esp_.*\.rs$/.test(name))) {
    const { width, height } = render(readFileSync(new URL(file, presets), 'utf8'));
    assert.deepEqual([width, height], [128, 128], file);
  }
});

const rangeLab = readFileSync(new URL('esp_range.rs', presets), 'utf8');

function rangeAt(width, height) {
  const frame = render(`
    #[preview(size = (${width}, ${height}))]
    pub fn probe(m: model!(RangeLab)) -> Entity { ui! { panel(m) } }
    ${rangeLab}
  `);
  assert.deepEqual([frame.width, frame.height], [width, height]);

  return frame;
}

test('Range Lab keeps all controls inside the round watch face', () => {
  const { width, pixels } = rangeAt(240, 240);
  const radius = width / 2;
  pixels.forEach((pixel, i) => {
    if (pixel === pixels[0]) return;
    const x = i % width;
    const y = Math.floor(i / width);
    assert.ok(Math.hypot(x + 0.5 - radius, y + 0.5 - radius) <= radius, `clipped at ${x},${y}`);
  });
});

function controlRows({ width, height, pixels }) {
  // Find bands of controls by coverage, independent of the palette and glyph shapes.
  const rows = [];
  const painted = pixel => pixel !== pixels[0];
  for (let y = 0; y < height; y++) {
    const line = pixels.subarray(y * width, (y + 1) * width);
    if (line.reduce((count, pixel) => count + Number(painted(pixel)), 0) < width / 2) continue;
    const left = line.findIndex(painted);
    const right = width - 1 - line.findLastIndex(painted);
    if (rows.at(-1)?.bottom !== y - 1) rows.push({ left, right, top: y });
    const row = rows.at(-1);
    row.bottom = y;
    row.left = Math.min(row.left, left);
    row.right = Math.min(row.right, right);
    row.split ||= !painted(line[Math.floor(width / 2)]);
  }
  return rows;
}

test('Range Lab aligns controls and divides the action row on compact and landscape displays', () => {
  for (const [w, h, split] of [
    [64, 64, false], [96, 112, false], [128, 128, false], [175, 240, false],
    [240, 240, false], [320, 240, false], [228, 72, true], [480, 160, true],
  ]) {
    const rows = controlRows(rangeAt(w, h));
    const size = `${w}×${h}`;
    assert.equal(rows.length, split ? 2 : 3, size);
    for (const row of rows) {
      assert.ok(row.left > 0 && Math.abs(row.left - row.right) <= 1, size);
      assert.ok(Math.abs(row.left - rows[0].left) <= 1, size);
      assert.ok(row.bottom - row.top >= 8, size);
    }
    assert.equal(rows[0].split, split, size);
    assert.ok(rows.at(-1).split, size);
  }
});
