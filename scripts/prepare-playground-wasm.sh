#!/usr/bin/env bash
# Populate `studio/public/play-vm/` with the matching `mirui-mirvm-playground`
# WASM compiler/runtime bundle without committing 12 MB binaries to git.
#
# Resolution order:
#   1. MIRUI_WASM_DIR (explicit prebuilt directory override)
#   2. Sibling docs/public/play-vm when MIRUI_THEME_DIR points to a local mirui checkout
#   3. Already-built studio/public/play-vm matching the pinned vendor/mirui revision
#   4. Prebuilt vendor/mirui/docs/public/play-vm if present
#   5. Build fresh via `trunk build --release` from vendor/mirui/docs/examples/mirvm-playground
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="$ROOT/studio/public/play-vm"
JS="mirui-mirvm-playground.js"
WASM="mirui-mirvm-playground_bg.wasm"
STAMP="$OUT/.mirui-rev"

copy_bundle() {
  local src="$1"
  local rev="$2"
  mkdir -p "$OUT"
  cp "$src/$JS" "$OUT/$JS"
  cp "$src/$WASM" "$OUT/$WASM"
  printf '%s\n' "$rev" > "$STAMP"
}

if [[ -n "${MIRUI_WASM_DIR:-}" ]]; then
  if [[ ! -f "$MIRUI_WASM_DIR/$JS" || ! -f "$MIRUI_WASM_DIR/$WASM" ]]; then
    echo "error: MIRUI_WASM_DIR ($MIRUI_WASM_DIR) is missing $JS or $WASM" >&2
    exit 1
  fi
  copy_bundle "$MIRUI_WASM_DIR" "override:$MIRUI_WASM_DIR"
  exit 0
fi

if [[ -n "${MIRUI_THEME_DIR:-}" ]]; then
  local_wasm="$(cd "$MIRUI_THEME_DIR/../.." && pwd)/public/play-vm"
  if [[ -f "$local_wasm/$JS" && -f "$local_wasm/$WASM" ]]; then
    copy_bundle "$local_wasm" "local:$local_wasm"
    exit 0
  fi
fi

pin="$(git -C "$ROOT" rev-parse :vendor/mirui)"

if [[ -f "$OUT/$JS" && -f "$OUT/$WASM" && -f "$STAMP" && "$(cat "$STAMP")" == "$pin" ]]; then
  exit 0
fi

sub_prebuilt="$ROOT/vendor/mirui/docs/public/play-vm"
if [[ -f "$sub_prebuilt/$JS" && -f "$sub_prebuilt/$WASM" ]]; then
  copy_bundle "$sub_prebuilt" "$pin"
  exit 0
fi

if ! command -v trunk >/dev/null 2>&1; then
  echo "error: missing $OUT/$WASM and 'trunk' is not installed." >&2
  echo "Install trunk (https://trunkrs.dev/) with wasm32-unknown-unknown target, or set MIRUI_WASM_DIR=/path/to/play-vm." >&2
  exit 1
fi

bash "$ROOT/scripts/init-mirui-submodule.sh" --wasm
mkdir -p "$OUT"
echo "Building mirui-mirvm-playground WASM from vendor/mirui ($pin)..."
(
  cd "$ROOT/vendor/mirui/docs/examples/mirvm-playground"
  env -u NO_COLOR trunk --no-color build --release --dist "$OUT" --public-url ./
)
rm -f "$OUT/index.html"
test -s "$OUT/$JS"
test -s "$OUT/$WASM"
printf '%s\n' "$pin" > "$STAMP"
