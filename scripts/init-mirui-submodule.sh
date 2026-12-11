#!/usr/bin/env bash
# Initialize (or refresh) the shallow sparse-checkout submodule for shared
# mirui Playground / Live-Link theme modules (`docs/.vitepress/theme` only).
#
# Usage:
#   ./scripts/init-mirui-submodule.sh           # idempotent init if missing
#   ./scripts/init-mirui-submodule.sh --update  # advance submodule to latest remote HEAD
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SUBMODULE="$ROOT/vendor/mirui"
MARKER="$SUBMODULE/docs/.vitepress/theme/live/client.js"

if [[ "${1:-}" != "--update" ]]; then
  if [[ -n "${MIRUI_THEME_DIR:-}" && -f "${MIRUI_THEME_DIR}/live/client.js" ]]; then
    exit 0
  fi
  if [[ -f "$MARKER" ]]; then
    exit 0
  fi
fi

echo "Initializing sparse submodule vendor/mirui (docs/.vitepress/theme only)..."
git -C "$ROOT" submodule init vendor/mirui

if [[ "${1:-}" == "--update" ]]; then
  git -C "$ROOT" submodule update --remote --depth 1 --filter=blob:none vendor/mirui
else
  git -C "$ROOT" submodule update --depth 1 --filter=blob:none vendor/mirui
fi

git -C "$SUBMODULE" sparse-checkout init --cone
git -C "$SUBMODULE" sparse-checkout set docs/.vitepress/theme

if [[ ! -f "$MARKER" ]]; then
  echo "error: expected $MARKER after sparse-checkout" >&2
  exit 1
fi

echo "Ready: $SUBMODULE/docs/.vitepress/theme"
