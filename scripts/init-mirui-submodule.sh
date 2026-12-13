#!/usr/bin/env bash
# Keep the Studio theme and Rust endpoints at the same pinned revision.
# Web-only checkouts need the theme. --rust adds the runtime source directories.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SUBMODULE="$ROOT/vendor/mirui"
rust=0
update=0
for arg in "$@"; do
  case "$arg" in
    --rust) rust=1 ;;
    --update) update=1 ;;
    *) echo "Usage: $0 [--rust] [--update]" >&2; exit 2 ;;
  esac
done

if [[ $rust == 0 && $update == 0 && -n "${MIRUI_THEME_DIR:-}" && -f "$MIRUI_THEME_DIR/live/client.js" ]]; then
  exit 0
fi

# Use the index so a staged submodule update can be tested before committing.
pin="$(git -C "$ROOT" rev-parse :vendor/mirui)"
if [[ $update == 1 ]]; then
  git -C "$ROOT" submodule update --init --remote --depth 1 --filter=blob:none vendor/mirui
elif [[ ! -e "$SUBMODULE/.git" || "$(git -C "$SUBMODULE" rev-parse HEAD)" != "$pin" ]]; then
  git -C "$ROOT" submodule update --init --depth 1 --filter=blob:none vendor/mirui
fi

theme=docs/.vitepress/theme
if [[ $rust == 1 ]]; then
  git -C "$SUBMODULE" sparse-checkout set --cone "$theme" src extensions/live/src \
    miril/src mirui-macros/src mirui-schema/src mirvm/src mirx/src mirx/docs
elif [[ ! -f "$SUBMODULE/$theme/live/client.js" ]] || ! git -C "$SUBMODULE" sparse-checkout list >/dev/null 2>&1; then
  git -C "$SUBMODULE" sparse-checkout set --cone "$theme"
fi
test -f "$SUBMODULE/$theme/live/client.js"
if [[ $rust == 1 ]]; then
  test -f "$SUBMODULE/extensions/live/src/host/capabilities.rs"
fi
