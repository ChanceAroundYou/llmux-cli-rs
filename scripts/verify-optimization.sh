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
python3 -P scripts/check-route-editor.py "${ROUTE_EDITOR_DIST:-$out/dist}"
if [[ $mode != ui ]]; then
  cargo=${CARGO:-$HOME/.cargo/bin/cargo}
  if [[ $mode == full ]]; then
    "$cargo" metadata --frozen --no-deps --format-version 1 > "$out/metadata.json"
    "$cargo" test --color never --frozen --workspace --no-fail-fast 2>&1 | tee "$out/rust.log"
    python3 -I - "$out/metadata.json" "$out/rust.log" <<'PY'
import json, re, sys
from collections import Counter
from pathlib import Path

metadata = json.loads(Path(sys.argv[1]).read_text())
expected = Counter()
for package in metadata['packages']:
    if package['id'] not in metadata['workspace_members']:
        continue
    for target in package['targets']:
        if target['test']:
            expected['test', target['name']] += 1
        if target['doctest']:
            expected['doc', target['name']] += 1

seen, pending = Counter(), None
for line in Path(sys.argv[2]).read_text().splitlines():
    run = re.match(r'\s*Running .*\((?:.*/)?([^/]+)-[a-f0-9]+\)$', line)
    doc = re.match(r'\s*Doc-tests (\S+)$', line)
    if run or doc:
        if pending:
            sys.exit(f'Missing result for {pending}')
        pending = ('test', run[1]) if run else ('doc', doc[1])
    elif line.startswith('test result:'):
        if not pending or not re.match(r'test result: ok\. \d+ passed; 0 failed;', line):
            sys.exit(f'Unexpected test result: {line}')
        seen[pending] += 1
        pending = None
if pending or seen != expected or not seen:
    sys.exit(f'Incomplete Rust run: missing={expected - seen}, extra={seen - expected}, pending={pending}')
print(f'Rust suites: {seen.total()}/{expected.total()}')
PY
    python3 -I -m unittest discover -s scripts -p 'test_cargo_gc.py'
  else
    "$cargo" test --frozen -p llmux-server --lib --test balance_cache_contract \
      --test model_refresh_retry_contract --test codex_update_contract 2>&1 | tee "$out/rust.log"
  fi
  grep '^test result:' "$out/rust.log"
fi
git diff --check
git diff --cached --check
