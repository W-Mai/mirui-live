#!/usr/bin/env node
/**
 * Generate the ESP32-C3 `::mirvm::native_profile!` files for `mirui-live-esp32c3`
 * by querying the exact `mircc` API catalog, excluding desktop-only heavy widgets
 * so the firmware fits cleanly inside the 4 MiB ESP32-C3 `factory` partition,
 * and verifying that every Studio preset import is a strict subset of the result.
 *
 * Usage:
 *   MIRCC=/path/to/mircc node scripts/generate-esp32c3-profile.mjs [--check]
 *
 * Environment:
 *   MIRCC  Path to the matching `mircc` binary (defaults to `mircc` on PATH).
 */

import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, '..');
const MIRCC = process.env.MIRCC || 'mircc';
const CHECK_ONLY = process.argv.includes('--check');

const PROFILE_OUT = path.join(ROOT, 'firmware/esp32c3/src/esp32c3_profile.rs');
const AUDIO_PROFILE_OUT = path.join(ROOT, 'firmware/esp32c3/src/esp32c3_audio_profile.rs');

// Desktop-only heavy widgets & APIs omitted from the 4 MiB ESP32-C3 profile (Stage 2A).
// Keeps `TextInput` + ALL standard MCU widgets, layout, style, Canvas, icons/images,
// animations, scroll, tabs, sliders, switches, checkboxes, buttons, progress, spinner,
// navigation/page transitions, and 100% of all 18 Studio/Playground presets.
const EXCLUDED_GROUPS = [
  {
    name: 'CodeEditor',
    pattern:
      /(CodeEditor|SyntaxLanguage|LineNumberMode|EditorInputMode|TabSize|LineEnding|code_editor)/,
  },
  {
    name: 'Table',
    pattern: /(\bTable\b|TableSort|CreateCell|CreateRow|table)/,
  },
  {
    name: 'TreeView',
    pattern:
      /(TreeGuides|TreeNavigation|TreeNodeId|TreeExpandRequested|TreeCollapseRequested|tree_view)/,
  },
  {
    name: 'SplitPane',
    pattern: /(SplitPane|SplitDirection|split_pane)/,
  },
  {
    name: 'Popover',
    pattern:
      /(Popover|AnchorTarget|Placement|DismissPolicy|DismissReason|OverlayKind|FollowBounds|popover)/,
  },
  {
    name: 'Scrollbar',
    pattern: /(Scrollbar|scrollbar)/,
  },
  {
    name: 'HelpBar',
    pattern: /(HelpBar|KeymapTriggered|help_bar)/,
  },
  {
    name: 'ListSelection',
    pattern: /(ListSelection|ListActiveChanged|ListActivated|SelectionMode|list_selection)/,
  },
  {
    name: 'Clipboard',
    pattern: /(Clipboard|clipboard|CopySelection|CutSelection|PasteSelection|SelectAll)/,
  },
  {
    name: 'DragDrop',
    pattern:
      /(Draggable|DropTarget|DropGlow|DragStart|DragMove|DragEnd|DragEnter|DragLeave|DragOver|DragCancel|Dropped|CursorShape)/,
  },
  {
    name: 'TextDocument/Editing',
    pattern:
      /(TextDocument|TextEditing|TextInputCaret|TextInputState|TextInputSession|TextInputMode|TextSelection|text_input)/,
  },
  {
    name: 'Keyboard/Focus',
    pattern:
      /(KeyboardState|KeyModifiers|PhysicalKey|FocusScope|FocusState|FocusChanged|Focusable|PointerFocus)/,
  },
  {
    name: 'TextPath',
    pattern:
      /(TextPath|PathCaretGeometry|PathCaretHit|PathSelectionRibbon|PathTextGeometryError|text_path)/,
  },
];

function runMircc(args) {
  return execFileSync(MIRCC, args, { encoding: 'utf8', maxBuffer: 32 * 1024 * 1024 });
}

function formatIdArray(ids, indent = '        ') {
  const lines = [];
  for (let i = 0; i < ids.length; i += 12) {
    lines.push(`${indent}${ids.slice(i, i + 12).join(', ')},`);
  }
  return lines.join('\n');
}

function renderProfile(entries, headerComment) {
  const body = entries
    .map(
      ({ manifest, namespace, version, fingerprint, ids }) =>
        `    ${manifest} => (${JSON.stringify(namespace)}, ${version}, ${fingerprint}, [\n${formatIdArray(ids)}\n    ]),`,
    )
    .join('\n');
  return `${headerComment}::mirvm::native_profile! {\n${body}\n}\n`;
}

function main() {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'mirui-live-profile-'));
  try {
    const versionOut = runMircc(['--version']).trim();
    console.log(`Using ${versionOut} (${MIRCC})`);

    // 1. Compile all 7 compact presets + all standard shared Playground presets
    //    so we dynamically extract exact fingerprints and verify 100% preset coverage.
    const compactDir = path.join(ROOT, 'studio/src/presets');
    const sharedDir = path.join(ROOT, 'vendor/mirui/docs/examples/mirvm-playground/src/presets');

    const presetSources = [];
    for (const file of fs.readdirSync(compactDir).sort()) {
      if (/^compact_.*\.rs$/.test(file)) {
        presetSources.push({ name: file.replace(/\.rs$/, ''), src: path.join(compactDir, file), required: true });
      }
    }
    if (fs.existsSync(sharedDir)) {
      for (const file of fs.readdirSync(sharedDir).sort()) {
        const full = path.join(sharedDir, file);
        if (file.endsWith('.rs')) {
          presetSources.push({ name: file.replace(/\.rs$/, ''), src: full, required: true });
        } else if (file === 'pace' && fs.existsSync(path.join(full, 'lib.rs'))) {
          presetSources.push({ name: 'pace', src: path.join(full, 'lib.rs'), required: true });
        }
      }
    }

    const mirxFiles = [];
    const compactMirxFiles = [];
    for (const preset of presetSources) {
      const out = path.join(tmpDir, `${preset.name}.mirx`);
      runMircc([preset.src, '-o', out, '--no-bind']);
      mirxFiles.push(out);
      if (preset.name.startsWith('compact_')) {
        compactMirxFiles.push(out);
      }
    }

    const linkedAllPath = path.join(tmpDir, 'linked_all.rs');
    runMircc(['link', ...mirxFiles, '-o', linkedAllPath]);
    const linkedAll = JSON.parse(runMircc(['inspect', '--json', linkedAllPath]));

    const linkedCompactPath = path.join(tmpDir, 'linked_compact.rs');
    runMircc(['link', ...compactMirxFiles, '-o', linkedCompactPath]);
    const linkedCompact = JSON.parse(runMircc(['inspect', '--json', linkedCompactPath]));

    const miruiNs = linkedAll.namespaces.find((ns) => ns.namespace === 'mirui');
    const audioNs = linkedAll.namespaces.find((ns) => ns.namespace === 'mirui_audio');
    if (!miruiNs) {
      throw new Error('Failed to discover mirui namespace from mircc link');
    }
    if (!audioNs) {
      throw new Error('Failed to discover mirui_audio namespace (ensure chimes.rs preset is present)');
    }

    // 2. Inspect the full Mirui catalog [0..total_calls) via mircc inspect --json.
    const allIds = Array.from({ length: miruiNs.total_calls }, (_, i) => i);
    const fullProbePath = path.join(tmpDir, 'full_mirui.rs');
    fs.writeFileSync(
      fullProbePath,
      renderProfile(
        [
          {
            manifest: miruiNs.manifest,
            namespace: miruiNs.namespace,
            version: miruiNs.version,
            fingerprint: miruiNs.fingerprint,
            ids: allIds,
          },
        ],
        '',
      ),
    );
    const fullCatalog = JSON.parse(runMircc(['inspect', '--json', fullProbePath])).namespaces[0];

    // 3. Filter out excluded desktop-only categories.
    const excludedByGroup = new Map(EXCLUDED_GROUPS.map((g) => [g.name, 0]));
    const selectedMiruiIds = [];
    for (const call of fullCatalog.calls) {
      const matched = EXCLUDED_GROUPS.find((g) => g.pattern.test(call.label));
      if (matched) {
        excludedByGroup.set(matched.name, excludedByGroup.get(matched.name) + 1);
      } else {
        selectedMiruiIds.push(call.id);
      }
    }

    console.log(
      `Mirui profile: selected ${selectedMiruiIds.length}/${fullCatalog.total_calls} calls (excluded ${fullCatalog.total_calls - selectedMiruiIds.length}):`,
    );
    for (const [group, count] of excludedByGroup) {
      console.log(`  - ${group}: ${count} calls`);
    }

    // 4. Verify every import from all 7 compact presets AND all shared presets is included.
    const selectedSet = new Set(selectedMiruiIds);
    for (const [label, linked] of [
      ['7 compact presets', linkedCompact],
      [`all ${presetSources.length} Studio presets`, linkedAll],
    ]) {
      const ns = linked.namespaces.find((n) => n.namespace === 'mirui');
      const missing = ns.calls.filter((c) => !selectedSet.has(c.id));
      if (missing.length > 0) {
        throw new Error(
          `Profile is missing ${missing.length} call(s) required by ${label}:\n` +
            missing.map((c) => `  mirui#${c.id} ${c.label}`).join('\n'),
        );
      }
      console.log(`Verified: ${label} (${ns.calls.length} Mirui calls) is a strict subset.`);
    }

    const allAudioIds = Array.from({ length: audioNs.total_calls }, (_, i) => i);
    const excludedList = EXCLUDED_GROUPS.map((g) => g.name).join(', ');
    const header =
      `// Generated by \`scripts/generate-esp32c3-profile.mjs\` (${versionOut}).\n` +
      `// Trimmed ESP32-C3 4 MiB profile: omits desktop-heavy widgets (${excludedList})\n` +
      `// while retaining ${selectedMiruiIds.length}/${fullCatalog.total_calls} Mirui calls.\n`;

    const baseProfileContent = renderProfile(
      [
        {
          manifest: miruiNs.manifest,
          namespace: miruiNs.namespace,
          version: miruiNs.version,
          fingerprint: miruiNs.fingerprint,
          ids: selectedMiruiIds,
        },
      ],
      header,
    );

    const audioProfileContent = renderProfile(
      [
        {
          manifest: miruiNs.manifest,
          namespace: miruiNs.namespace,
          version: miruiNs.version,
          fingerprint: miruiNs.fingerprint,
          ids: selectedMiruiIds,
        },
        {
          manifest: audioNs.manifest,
          namespace: audioNs.namespace,
          version: audioNs.version,
          fingerprint: audioNs.fingerprint,
          ids: allAudioIds,
        },
      ],
      header,
    );

    if (CHECK_ONLY) {
      const checkFile = (filePath, expected) => {
        const actual = fs.existsSync(filePath) ? fs.readFileSync(filePath, 'utf8') : '';
        if (actual !== expected) {
          throw new Error(`${path.relative(ROOT, filePath)} is out of date; re-run generate-esp32c3-profile.mjs`);
        }
      };
      checkFile(PROFILE_OUT, baseProfileContent);
      checkFile(AUDIO_PROFILE_OUT, audioProfileContent);
      console.log('Check OK: generated profile files are up to date.');
    } else {
      fs.writeFileSync(PROFILE_OUT, baseProfileContent);
      fs.writeFileSync(AUDIO_PROFILE_OUT, audioProfileContent);
      console.log(`Wrote ${path.relative(ROOT, PROFILE_OUT)} and ${path.relative(ROOT, AUDIO_PROFILE_OUT)}.`);
    }

    // 5. Validate both generated files directly with `mircc inspect`.
    for (const filePath of [PROFILE_OUT, AUDIO_PROFILE_OUT]) {
      const inspected = JSON.parse(runMircc(['inspect', '--json', filePath]));
      console.log(
        `mircc inspect OK: ${path.relative(ROOT, filePath)} -> ${inspected.call_count} calls across [${inspected.namespaces.map((n) => `${n.namespace}:${n.calls.length}/${n.total_calls}`).join(', ')}]`,
      );
    }
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

main();
