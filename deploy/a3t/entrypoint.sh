#!/bin/sh
# The A3T image (ghcr.io/a3t-ai/a3t): FlowR with the console and A3T's flows.
# Started as root only to hand the data volume to the flowr user, then FlowR runs
# as flowr. Run with --user 1000 and a writable /data to skip this step.
set -e
mkdir -p /data/flowr /data/a3t
if [ "$(id -u)" = 0 ]; then
    [ "$(stat -c %u /data/flowr)" = 1000 ] && [ "$(stat -c %u /data/a3t)" = 1000 ] || chown -R 1000:1000 /data
    exec setpriv --reuid=1000 --regid=1000 --init-groups /usr/local/bin/flowr "$@"
fi
exec /usr/local/bin/flowr "$@"
