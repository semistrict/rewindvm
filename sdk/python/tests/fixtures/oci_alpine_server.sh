#!/bin/sh
set -eu
cat /etc/greeting.txt > /data/msg.txt
exec nc -lk -p 8080 -e cat /data/msg.txt
