#!/bin/bash
# usage: measure.sh label pid port password mode clients dur
label=$1 pid=$2 port=$3 pw=$4 mode=$5 clients=$6 dur=$7
cpu() { awk '{print $14+$15}' /proc/$pid/stat; }
usr() { awk '{print $14}' /proc/$pid/stat; }
cs() { cat /proc/$pid/task/*/status | awk '/ctxt_switches/ {s+=$2} END {print s}'; }
c0=$(cpu); u0=$(usr); s0=$(cs)
out=$(PGPASSWORD="$pw" pgbench -h 127.0.0.1 -p "$port" -U acme_app -S -M "$mode" -c "$clients" -j 4 -T "$dur" -n tenant_acme 2>&1)
c1=$(cpu); u1=$(usr); s1=$(cs)
tx=$(echo "$out" | awk -F': ' '/number of transactions actually processed/ {split($2,a,"/"); print a[1]}')
tps=$(echo "$out" | awk -F'= ' '/^tps/ {split($2,a," "); printf "%.0f", a[1]}')
lat=$(echo "$out" | awk -F'= ' '/latency average/ {split($2,a," "); print a[1]}')
awk -v l="$label" -v m="$mode" -v c="$clients" -v tx="$tx" -v tps="$tps" -v lat="$lat" -v dc=$((c1-c0)) -v du=$((u1-u0)) -v ds=$((s1-s0)) \
 'BEGIN{printf "%-22s %-8s %4s %7s %6s %7.1f %6.1f %6.2f\n", l, m, c, tps, lat, dc*10000/tx, du*10000/tx, ds/tx}'
