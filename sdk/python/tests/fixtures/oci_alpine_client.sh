#!/bin/sh
set -eu
for i in 1 2 3 4 5 6 7 8 9 10; do
    out=$(nc server 8080 </dev/null 2>/dev/null || true)
    if [ -n "$out" ]; then
        echo "GOT:$out"
        test -f /usr/lib/libvoidstar.so
        exit 0
    fi
    sleep 0.2
done
echo "TIMEOUT"
exit 1
