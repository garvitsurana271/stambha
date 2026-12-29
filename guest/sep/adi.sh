#!/bin/bash
# Read local unified logs only. No account, secret or network access required.
set -euo pipefail

if [[ $# != 2 ]]; then
    echo "Usage: $0 'YYYY-MM-DD HH:MM:SS' 'YYYY-MM-DD HH:MM:SS'" >&2
    exit 2
fi
format='^[0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2}$'
if ! [[ $1 =~ $format && $2 =~ $format && $1 < $2 ]]; then
    echo "Expected increasing local timestamps in YYYY-MM-DD HH:MM:SS format" >&2
    exit 2
fi
cd -- "$(dirname -- "$0")"
# Keep only the aggregate. Never report a failed log query as zero events.
report=$(/usr/bin/log show --start "$1" --end "$2" --info --style compact \
    --predicate 'process=="akd" or process=="adid"' | /usr/bin/awk -v lo="$1" -v hi="$2" -f adi.awk)
printf '%s\n' "$report"
