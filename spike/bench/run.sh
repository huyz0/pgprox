#!/bin/bash
# alternating rounds over all arms
cd /tmp/bench
DUR=${DUR:-10}; ROUNDS=${ROUNDS:-3}
ARMS=(
 "stock|pgprox-stock|"
 "stock-w2|pgprox-stock|TOKIO_WORKER_THREADS=2"
 "stock-w1|pgprox-stock|TOKIO_WORKER_THREADS=1"
 "patched-0|pgprox-patched|TOKIO_SPIKE=0"
 "p1-thresh4|pgprox-patched|TOKIO_SPIKE=1"
 "p2-lifo|pgprox-patched|TOKIO_SPIKE=2"
 "p4-search|pgprox-patched|TOKIO_SPIKE=4"
 "p7-all3|pgprox-patched|TOKIO_SPIKE=7"
 "p8-nolocal|pgprox-patched|TOKIO_SPIKE=8"
 "p16-nolifo|pgprox-patched|TOKIO_SPIKE=16"
)
${ARMS_OVERRIDE:+eval "$ARMS_OVERRIDE"}
for r in $(seq $ROUNDS); do
 for arm in "${ARMS[@]}"; do
  IFS='|' read -r label bin envs <<<"$arm"
  ./start-proxy.sh $bin $envs; sleep 1
  for mode in simple extended; do for c in 10 100; do
   ./measure.sh "$label" $(cat proxy.pid) 16441 $(cat token) $mode $c $DUR
  done; done
 done
 for mode in simple extended; do for c in 10 100; do
  ./measure.sh pgbouncer $(cat pgbouncer.pid) 16442 acme-password $mode $c $DUR
 done; done
done
pkill -f 'bins/pgprox-'
echo RUN-END
