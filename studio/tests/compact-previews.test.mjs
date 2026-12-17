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

const examples = readdirSync(presets)
  .filter(file => /^compact_.*\.rs$/.test(file))
  .map(file => [file, readFileSync(new URL(file, presets), 'utf8')]);

function renderAt(source, width, height) {
  const resized = source.replace(/size = \(\d+, \d+\)/, `size = (${width}, ${height})`);
  const frame = render(resized);
  assert.deepEqual([frame.width, frame.height], [width, height]);
  return frame;
}

test('compact examples open at display resolution and fit the round watch face', () => {
  assert.equal(examples.length, 7);
  for (const [file, source] of examples) {
    const original = render(source);
    assert.deepEqual([original.width, original.height], [128, 128], file);
    const { width, pixels } = renderAt(source, 240, 240);
    const radius = width / 2;
    pixels.forEach((pixel, i) => {
      if (pixel === pixels[0]) return;
      const x = i % width;
      const y = Math.floor(i / width);
      assert.ok(Math.hypot(x + 0.5 - radius, y + 0.5 - radius) <= radius, `${file} clipped at ${x},${y}`);
    });
  }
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

test('small displays keep complete action rows and landscape displays expand the panel', () => {
  for (const [file, source] of examples) {
    let compactWidth;
    for (const [w, h] of [[64, 64], [96, 96], [128, 128], [228, 72], [320, 240]]) {
      const size = `${file} ${w}×${h}`;
      const rows = controlRows(renderAt(source, w, h));
      const last = rows.at(-1);
      assert.ok(last && last.bottom < h - 1, size);
      assert.ok(last.left > 0 && Math.abs(last.left - last.right) <= 1, size);
      if (file === 'compact_scroll.rs') {
        // A partial next swatch is fine, but the first two must fit.
        assert.ok(rows.length >= 2 && rows[1].bottom - rows[1].top >= 14, size);
      } else {
        const controls = file === 'compact_logs.rs' ? 2 : 1;
        assert.equal(rows.slice(-controls).filter(row => row.bottom - row.top >= 12).length, controls, size);
      }
      const panelWidth = w - last.left - last.right;
      if (w === 128) compactWidth = panelWidth;
      if (w === 320) assert.ok(panelWidth > compactWidth, size);
    }
  }
});

const rangeLab = readFileSync(new URL('compact_range.rs', presets), 'utf8');

test('Range Lab aligns controls and divides the action row on compact and landscape displays', () => {
  for (const [w, h, split] of [
    [64, 64, false], [96, 112, false], [128, 128, false], [175, 240, false],
    [240, 240, false], [320, 240, false], [228, 72, true], [480, 160, true],
  ]) {
    const rows = controlRows(renderAt(rangeLab, w, h));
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
