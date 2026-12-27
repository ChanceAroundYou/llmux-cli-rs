"""Read-only llmux samples. Run with --count 288 --interval 300 for a day of JSONL."""
import argparse
import json
import subprocess
import sys
import time

# No credentials, command lines, logs or DB contents. Re-resolve PID after restarts.
PROBE = r'''
set -eu
set -- $(docker inspect --format '{{.State.Pid}} {{.RestartCount}}' llmux)
[ "$1" -gt 0 ]
p=/proc/$1
db=/root/docker/llmux/data/llmux_db.db
wal=0
if [ -f "$db-wal" ]; then wal=$(stat -c %s "$db-wal"); fi
printf '%s %s %s ' "$(date +%s)" "$1" "$2"
awk '/^VmRSS:/ {r=$2} /^VmHWM:/ {h=$2} /^Threads:/ {t=$2} END {print r,h,t}' "$p/status"
stat -c %s "$db"
printf '%s ' "$wal"
awk '{print $14+$15,$22}' "$p/stat"
'''


def parse_sample(text):
    fields = 'time_s pid restarts rss_bytes peak_rss_bytes threads db_bytes wal_bytes cpu_ticks start_ticks'
    row = dict(zip(fields.split(), map(int, text.split()), strict=True))
    if min(row.values()) < 0 or not row['pid'] or not row['threads']:
        raise ValueError('invalid process sample')
    for field in ('rss_bytes', 'peak_rss_bytes'):
        row[field] *= 1024
    return row


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--count', type=int, default=1)
    parser.add_argument('--interval', type=int, default=300)
    args = parser.parse_args()
    if args.count < 1 or args.interval < 5:
        parser.error('count must be positive and interval >= 5 seconds')
    failures = 0
    for i in range(args.count):
        if i:
            time.sleep(args.interval)
        try:
            result = subprocess.run(['ssh', '-o', 'BatchMode=yes', 'router', 'sh', '-s'],
                                    input=PROBE, text=True, capture_output=True, timeout=15, check=True)
            print(json.dumps(parse_sample(result.stdout)), flush=True)
        except (ValueError, OSError, subprocess.SubprocessError) as exc:
            failures += 1
            print(f'sample {i+1} failed: {type(exc).__name__}', file=sys.stderr)
    return int(bool(failures))


if __name__ == '__main__':
    sys.exit(main())
