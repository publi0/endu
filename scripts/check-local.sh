#!/usr/bin/env bash
# Required local validation before every commit. Never run this in GitHub Actions.
set -euo pipefail

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"

if [[ "${GITHUB_ACTIONS:-}" == "true" ]]; then
  echo "Checks belong on the developer's machine, not in GitHub Actions." >&2
  exit 1
fi
if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "The required pre-commit checks must run on macOS to cover the app." >&2
  exit 1
fi

release_tests=false
for argument in "$@"; do
  case "$argument" in
    --release) release_tests=true ;;
    *) echo "Usage: $0 [--release]" >&2; exit 2 ;;
  esac
done

run_step() {
  local label="$1"
  shift
  local step_started
  step_started=$(date +%s)
  echo "$label"
  "$@"
  echo "$label completed in $(( $(date +%s) - step_started ))s."
}

test_support=$(mktemp -d "${TMPDIR:-/tmp}/hex-local-check.XXXXXX")
trap 'rm -rf -- "$test_support"' EXIT
export HEX_APPLICATION_SUPPORT_DIR="$test_support"
unset OPENROUTER_API_KEY OPENAI_API_KEY DEEPGRAM_API_KEY ELEVENLABS_API_KEY
unset XAI_API_KEY GEMINI_API_KEY GOOGLE_API_KEY
unset MODEL_API_KEY
unset HEX_SKIP_SHADER_BUILD

run_step "Formatting" cargo fmt --all --check
run_step "Shell syntax" sh -n scripts/build-app.sh scripts/write-cask.sh scripts/package-linux.sh scripts/install-linux.sh scripts/setup-gnome-shortcuts.sh scripts/uninstall-linux.sh
run_step "Bash syntax" bash -n scripts/check-local.sh
run_step "Release and signing automation tests" python3 -m unittest discover -s scripts -p 'test_*.py' -v
run_step "Whitespace" git diff --check
run_step "Metal compiler" xcrun metal --version
run_step "Clippy" cargo clippy --locked --all-targets -- -D warnings
run_step "Unit and integration tests" cargo test --locked --timings
# The Windows port and its tests must pass Clippy and link; nothing here
# runs them. Needs `cargo install cargo-zigbuild`, `brew install zig mingw-w64`
# and `rustup target add x86_64-pc-windows-gnu`; skipped, and said so,
# without them.
if command -v cargo-zigbuild >/dev/null && command -v x86_64-w64-mingw32-windres >/dev/null \
  && rustup target list --installed | grep -qx x86_64-pc-windows-gnu; then
  run_step "Windows Clippy" cargo-zigbuild clippy --locked --quiet --target x86_64-pc-windows-gnu --all-targets -- -D warnings
  run_step "Windows cross-compile" cargo zigbuild --locked --quiet --target x86_64-pc-windows-gnu --bin voice-control --tests
else
  echo "Windows cross-compile skipped: cargo-zigbuild, mingw-w64 or the x86_64-pc-windows-gnu target is missing."
fi
if [[ "$release_tests" == "true" ]]; then
  run_step "Optimized tests" cargo test --locked --release --timings
fi
echo "Local checks passed."
