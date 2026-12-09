#!/bin/bash
# usage: start-proxy.sh <binary> [ENV=val ...]   prints pid
pkill -f 'bins/pgprox-' ; sleep 0.5
bin=$1; shift
env "$@" nohup /home/user/bins/$bin --config /tmp/bench/pgprox.yaml --sidecar /tmp/bench/sidecar.sock --listen 127.0.0.1:16441 --admin 127.0.0.1:19090 --gossip 127.0.0.1:16433 --insecure-plaintext-auth --node 1 --node-name pgprox-1 >/tmp/bench/proxy.log 2>&1 &
echo $! > /tmp/bench/proxy.pid
for i in $(seq 50); do (exec 3<>/dev/tcp/127.0.0.1/16441) 2>/dev/null && break; sleep 0.1; done
