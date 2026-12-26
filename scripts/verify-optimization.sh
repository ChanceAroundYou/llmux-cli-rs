#!/usr/bin/env bash
# Local validation only; never deploy, change credentials, or replace ui/dist.
set -euo pipefail
cd "$(dirname "$0")/.."
mode=${1:-first}
case "$mode" in first|ui|full) ;; *) printf 'usage: bash scripts/verify-optimization.sh [first|ui|full]\n' >&2; exit 2;; esac
out=$(mktemp -d)
printf 'Validation artifacts: %s\n' "$out"
(
  cd ui
  node --test --test-concurrency=1 tests/*.test.mjs | tee "$out/ui.log"
  VITE_BASE_PATH=llmux npm run build -- --outDir "$out/dist" | tee "$out/build.log"
)
python3 -P scripts/check-account-page.py "$out/dist"
python3 -P scripts/check-responsive.py "$out/dist"
if [[ $mode != ui ]]; then
  cargo=${CARGO:-$HOME/.cargo/bin/cargo}
  if [[ $mode == full ]]; then
    "$cargo" test --frozen --workspace --no-fail-fast 2>&1 | tee "$out/rust.log"
    python3 -I -m unittest discover -s scripts -p 'test_cargo_gc.py'
  else
    "$cargo" test --frozen -p llmux-server --lib --test balance_cache_contract \
      --test model_refresh_retry_contract --test codex_update_contract 2>&1 | tee "$out/rust.log"
  fi
  grep '^test result:' "$out/rust.log"
fi
git diff --check
git diff --cached --check
