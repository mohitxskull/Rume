#!/bin/sh
# Bootstraps a 3-master Redis Cluster inside one container for the container
# test suite. Host port mappings (7000-7002) make the nodes' 127.0.0.1
# announcements reachable from the test process.
#
# Why a file instead of an inline `command:`: keeping the script out of YAML
# means the shell sees exactly these lines, with no Compose quoting in between.
set -eu

rm -f /tmp/nodes-*.conf

for port in 7000 7001 7002; do
    redis-server \
        --port "$port" \
        --cluster-enabled yes \
        --cluster-config-file "/tmp/nodes-$port.conf" \
        --cluster-node-timeout 5000 \
        --appendonly no \
        --protected-mode no \
        --bind 0.0.0.0 &
done

for port in 7000 7001 7002; do
    until redis-cli -p "$port" ping >/dev/null 2>&1; do
        sleep 0.2
    done
done

redis-cli --cluster create 127.0.0.1:7000 127.0.0.1:7001 127.0.0.1:7002 --cluster-yes

# Keep the container alive; also reaps the node processes if one exits.
wait
