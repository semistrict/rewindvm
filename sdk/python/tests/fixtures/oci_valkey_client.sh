#!/bin/sh
set -eu
for i in 1 2 3 4 5 6 7 8 9 10 11 12; do
    resp=$(printf '*3\r\n$3\r\nSET\r\n$3\r\nfoo\r\n$3\r\nbar\r\n*2\r\n$3\r\nGET\r\n$3\r\nfoo\r\n' | nc -w 2 db 6379 2>/dev/null || true)
    case "$resp" in
        *bar*)
            echo "VALKEY_OK"
            exit 0
            ;;
    esac
    sleep 0.2
done
echo "VALKEY_TIMEOUT"
exit 1
