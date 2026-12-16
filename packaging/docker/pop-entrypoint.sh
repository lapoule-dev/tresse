#!/bin/sh
# Start the PoP; when it runs, set up NAT beside it once its tunnel
# interface exists. `keygen` and `pubkey` pass straight through.
set -eu
if [ "${1:-}" = "run" ]; then
    /usr/share/tresse/pop-post-start.sh &
fi
exec /usr/bin/tresse-pop "$@"
