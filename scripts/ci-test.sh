#!/usr/bin/env bash
# `cargo test` for CI. When it fails, what failed is repeated as an annotation, which anyone can read; the full
# log needs a sign-in.
set -uo pipefail
log=$(mktemp)
cargo test --no-fail-fast "$@" 2>&1 | tee "$log"
status=$?
if [[ "$status" -ne 0 ]]; then
    # each failed test's output (a dozen lines of it), and anything cargo itself complained about
    summary=$(awk '
        /^---- / { keep = 12 }
        /^error/ && !keep { keep = 4 }
        keep > 0 { print; keep-- }
    ' "$log" | head -n 150)
    summary=${summary//'%'/'%25'}
    summary=${summary//$'\r'/}
    summary=${summary//$'\n'/'%0A'}
    echo "::error title=cargo test $*::${summary}"
fi
exit "$status"
