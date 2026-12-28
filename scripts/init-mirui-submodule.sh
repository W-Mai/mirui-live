#!/usr/bin/env bash
# Keep the Studio theme, shared presets, WASM compiler, and Rust endpoints at
# the same pinned `W-Mai/mirui` revision.
#
# Modes:
#   (default)  Sparse checkout of docs/.vitepress/theme + shared Playground presets
#   --rust     Also check out runtime crate sources for bridge & firmware builds
#   --wasm     Check out the full shallow workspace to compile the Playground WASM
#   --update   Advance the submodule to the latest remote HEAD
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SUBMODULE="$ROOT/vendor/mirui"
rust=0
wasm=0
update=0
for arg in "$@"; do
  case "$arg" in
    --rust) rust=1 ;;
    --wasm) wasm=1 ;;
    --update) update=1 ;;
    *) echo "Usage: $0 [--rust] [--wasm] [--update]" >&2; exit 2 ;;
  esac
done

theme=docs/.vitepress/theme
presets=docs/examples/mirvm-playground/src/presets

if [[ $rust == 0 && $wasm == 0 && $update == 0 && -n "${MIRUI_THEME_DIR:-}" && -f "$MIRUI_THEME_DIR/live/client.js" ]]; then
  exit 0
fi

# Use the index so a staged submodule update can be tested before committing.
pin="$(git -C "$ROOT" rev-parse :vendor/mirui)"
if [[ $update == 1 ]]; then
  git -C "$ROOT" submodule update --init --remote --depth 1 --filter=blob:none vendor/mirui
elif [[ ! -e "$SUBMODULE/.git" || "$(git -C "$SUBMODULE" rev-parse HEAD)" != "$pin" ]]; then
  git -C "$ROOT" submodule update --init --depth 1 --filter=blob:none vendor/mirui
fi

if [[ $wasm == 1 ]]; then
  if git -C "$SUBMODULE" sparse-checkout list >/dev/null 2>&1; then
    git -C "$SUBMODULE" sparse-checkout disable
  fi
elif [[ $rust == 1 ]]; then
  git -C "$SUBMODULE" sparse-checkout set --cone "$theme" "$presets" docs/en src extensions/live/src \
    extensions/sprite-stack/src miril/src mirui-macros/src mirui-schema/src mirvm/src mirx/src mirx/docs
elif [[ ! -f "$SUBMODULE/$theme/live/client.js" || ! -f "$SUBMODULE/$presets/telemetry_hud.rs" ]]; then
  git -C "$SUBMODULE" sparse-checkout set --cone "$theme" "$presets"
fi

test -f "$SUBMODULE/$theme/live/client.js"
test -f "$SUBMODULE/$presets/telemetry_hud.rs"
if [[ $rust == 1 ]]; then
  test -f "$SUBMODULE/extensions/live/src/host/capabilities.rs"
fi
if [[ $wasm == 1 ]]; then
  test -f "$SUBMODULE/docs/examples/mirvm-playground/Cargo.toml"
fi
