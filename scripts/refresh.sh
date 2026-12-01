#!/usr/bin/env zsh
# The one script: keep every registered iOS app installed and signed.
#
#   ./scripts/refresh.sh                    refresh every enabled app that needs it
#   ./scripts/refresh.sh my-app        just that app
#   ./scripts/refresh.sh --force -v         full rebuild, streaming build output
#   ./scripts/refresh.sh add ~/Develop/app  any other refresher command passes through
#
# Builds the refresher binary on first use (and again whenever its source
# changes), then runs it. Up-to-date apps are skipped, so running this often
# is cheap.
set -euo pipefail

ROOT="${0:A:h:h}"
BIN="$ROOT/target/release/refresher"

# Prefer rustup's toolchain over an older Homebrew rustc earlier in PATH.
export PATH="$HOME/.cargo/bin:$PATH"
command -v cargo >/dev/null || { echo "error: cargo not found — install Rust from https://rustup.rs" >&2; exit 1; }

if [[ ! -x "$BIN" ]] || [[ -n "$(find "$ROOT/crates" "$ROOT/Cargo.toml" "$ROOT/Cargo.lock" -type f -newer "$BIN" -print -quit 2>/dev/null)" ]]; then
  echo "• building refresher (release)…"
  cargo build --release --quiet --manifest-path "$ROOT/Cargo.toml" -p refresher
fi

case "${1:-}" in
  add|remove|enable|disable|list|status|devices|doctor|schedule|config|refresh|login|logout|autostart|help|--help|-h|--version|-V)
    exec "$BIN" "$@" ;;
  *)
    exec "$BIN" refresh "$@" ;;
esac
