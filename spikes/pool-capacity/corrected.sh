set -euo pipefail
mkdir /bench
git -c safe.directory=/src -C /src archive 668fe26 | tar xf - -C /bench
cd /bench
mkdir -p target/release

ln -s /cargo-target/release/mock_sidecar target/release/mock_sidecar
python3 /src/target/perf-compare-123519c/prepare.py
sed '/^echo "=== COMPARE-NATIVE:/,$d' scripts/compare-this-run.sh >scripts/fixture.sh
apt-get update -qq
apt-get install -y -qq postgresql libevent-2.1-7 libpam0g libldap-2.5-0 >/tmp/apt.log
export PGBOUNCER_BIN=/poolers/pgbouncer/bin/pgbouncer PGCAT_BIN=/poolers/pgcat
export PGPROXY_BIN=/poolers/pg-proxy ODYSSEY_BIN=/poolers/odyssey
export TOKIO_WORKER_THREADS=2 RUST_LOG=warn PGSSLMODE=disable GOMAXPROCS=1 COMPARE_SECS=5
taskset -cp 3 $$ >/dev/null
sed -i 's/taskset -c 0 /taskset -c 4,5 /g' scripts/fixture.sh
python3 - <<'PY'
from pathlib import Path
p=Path("scripts/fixture.sh")
s=p.read_text()
assert 'as_pg taskset -c 4,5 "$PGBOUNCER_BIN"' in s
p.write_text(s.replace('as_pg taskset -c 4,5 "$PGBOUNCER_BIN"', """as_pg bash -c 'ulimit -n 20000 && exec "$@"' _ taskset -c 4,5 "$PGBOUNCER_BIN" """))
PY
source scripts/fixture.sh
preflight || finish
trap 'stop_all || true; pg_down' EXIT
pg_up || finish
write_configs
"$PGBOUNCER_BIN" --version | head -1
"$PGCAT_BIN" --version
"$ODYSSEY_BIN" --version
ln -s /cargo-target/pgprox-fixed136 "$REL/pgprox"
sha256sum /cargo-target/pgprox-{main144,shard146,adapt147}
unset PGPROX_IO_WORKERS
for t in 1 2 3 4; do
  "$PGB/psql" -h "$SOCK" -p "$PG_PORT" -U postgres -q -c "CREATE DATABASE tenant_$t TEMPLATE tenant_acme OWNER acme_app"
  sed -i "/^tenant_acme =/a tenant_$t = host=127.0.0.1 port=$PG_PORT dbname=tenant_$t" "$DIR/pgbouncer.ini"
done
sed -i 's/default_pool_size = 60/default_pool_size = 15/' "$DIR/pgbouncer.ini"
grep -q 'default_pool_size = 15' "$DIR/pgbouncer.ini"
eval "$(declare -f start_arm | sed 's/PGPROX_MOCK_DATABASE=tenant_acme //;s/PGPROX_MOCK_TENANT=acme //')"
sched() {
taskset -c 6 python3 - "$PID" "$1" <<'PY'
import json,time,glob,sys
pid,p=sys.argv[1:]
tasks={}
for path in sorted(glob.glob('/proc/'+pid+'/task/*/schedstat')):
 try:tasks[path.split('/')[-2]]=list(map(int,open(path).read().split()[:2]))
 except FileNotFoundError:pass
steal=sum(int(s.split()[8]) for s in open('/proc/stat') if s.split()[0] in ('cpu4','cpu5'))
throttle=int(dict(l.split() for l in open('/sys/fs/cgroup/cpu.stat')).get('throttled_usec',0))
json.dump(dict(tasks=tasks,time=time.monotonic_ns(),steal=steal,throttle=throttle),open(p,'w'))
PY
}
sample() {
  local n=$1 db=$2 pw=$3 dest=$4
  PGPASSWORD="$pw" timeout 40 "$PGB/pgbench" -h 127.0.0.1 -p "$PORT" -U "$DB_USER" -S -M prepared -c "$n" -j 1 -T 10 "${pace[@]}" -l --sampling-rate="$sampling" --log-prefix="$dest-sample" -n "$db" >"$dest" 2>&1 || { head -5 "$dest"; return 1; }
  if grep -q 'aborted' "$dest"; then head -5 "$dest"; return 1; fi
  grep -q 'failed transactions: 0 ' "$dest" || { head -5 "$dest"; return 1; }
}
measure() {
  local pids=()
  local start=$(date +%s%6N)
  for t in 1 2 3 4; do
    db=$t
    if [[ $shape == single* ]]; then db=1; fi
    pass=$PW
    if [[ $arm == pgprox ]]; then
      header=$(printf '{"t":%s,"alg":"RS256","typ":"JWT"}' "$db" | base64 -w0 | tr '+/' '-_' | tr -d '=')
      pass="$header.${TOKEN#*.}"
    fi
    pace=()
    if [[ $shape == mixed && $t != 1 ]];then pace=(-R 3000); fi
    sample "${clients[t-1]}" "tenant_$db" "$pass" "$dest-$t" &
    pids+=($!)
  done
  taskset -c 6 python3 - "$start" "$dest.metrics" <<'PY' &
import urllib.request,time,sys,json
start=float(sys.argv[1])/1e6
samples=[]
for i in range(16):
 time.sleep(max(0,start+3.1+.307*i-time.time()))
 with urllib.request.urlopen('http://127.0.0.1:19090/metrics',timeout=2) as response:
  lines=response.read().decode().splitlines()
 def total(name,state):
  return sum(int(line.rsplit(' ',1)[-1]) for line in lines if line.startswith(name+'{') and ('state="'+state+'"') in line)
 samples.append([total('pgprox_client_conns','waiting'),total('pgprox_upstream_conns','active'),total('pgprox_upstream_conns','idle')])
json.dump(samples,open(sys.argv[2],'w'))
PY
  pids+=($!)
  sleep 2.5
  sched "$dest.before"
  for i in 1 2 3 4; do
    sleep 1.4
    "$PGB/psql" -h "$SOCK" -p "$PG_PORT" -U postgres -Atq -c "select datname,count(*) from pg_stat_activity where usename='acme_app' group by 1 order by 1" >"$dest.count$i"
  done
  sched "$dest.after"
  local failed=0
  for pid in "${pids[@]}"; do wait "$pid" || failed=1; done
  [[ $failed == 0 ]] || return 1
  if [[ $build != pg ]]; then
    actual=$(grep -l '^pgprox-io-' /proc/$PID/task/*/comm | wc -l || true)
    test "$actual" -eq "$expected" || { echo "worker count mismatch $actual vs $expected"; exit 1; }
  fi
  python3 - "$dest" "$start" "$shape" "$round" "$build" <<'PY'
import sys,glob,json,re,math
p,start,shape,r,b=sys.argv[1:]
lo=int(start)+3000000
def p99(a):return sorted(a)[math.ceil(.99*len(a))-1]
lat=[];counts=[];tx=0;login=[];totals=[];elapsed=[]
for i in range(1,5):
    f=p+'-'+str(i)
    log=open(f).read()
    totals.append(int(re.search(r'actually processed: (\d+)',log).group(1)))
    tx+=totals[-1]
    elapsed.append(float(re.search(r'tps = ([0-9.]+)',log).group(1)))
    login.append(float(re.search(r'initial connection time = ([0-9.]+)',log).group(1)))
    a=[]
    for g in glob.glob(f+'-sample*'):
        for line in open(g):
            x=line.split()
            if lo<=int(x[4])*1000000+int(x[5])<lo+5000000:a.append(int(x[2]))
    assert a and max(login)<3000,login
    lat.append(a)
    d=dict(line.strip().split('|') for line in open(p+'.count'+str(i)))
    assert sum(map(int,d.values()))<=60,d
    assert set(d)==set("tenant_"+str(k) for k in range(1,5)),d
    counts.append([int(d.get('tenant_'+str(k),0)) for k in range(1,5)])
if shape=='mixed':
    assert elapsed[0]>6000 and all(2700<v<3300 for v in elapsed[1:]),elapsed
before,after=[json.load(open(p+'.'+s)) for s in ('before','after')]
duration=after['time']-before['time']
stats=[[round((v[i]-before['tasks'][k][i])/duration,4) for i in (0,1)] for k,v in after['tasks'].items() if k in before['tasks']]
cpu,wait=map(sum,zip(*stats))
means=[round(sum(a)/len(a),2) for a in zip(*json.load(open(p+'.metrics')))]
print('RESULT', json.dumps(dict(metrics=means,cpu=round(cpu,4),wait=round(wait,4),threads=stats,steal=after['steal']-before['steal'],throttle=after['throttle']-before['throttle'],shape=shape,r=int(r),b=b,us=list(map(p99,lat)),pooled=p99(sum(lat,[])),samples=list(map(len,lat)),backends=counts,tx=tx,bytenant=elapsed,totals=totals,tps=round(sum(map(len,lat))/(5*(.6 if shape=="paced" else .15))),login=max(login)),separators=(',',':')))
PY
}
round=0
for order in "main adaptive latency shard narrow" "adaptive shard main narrow latency" "shard narrow adaptive latency main" "narrow latency shard main adaptive" "latency main narrow adaptive shard";do
  round=$((round+1))
  cases="extreme skew mixed"
  if (( round%2==0 ));then cases="mixed skew extreme";fi
  for shape in $cases;do
    clients=(125 125 125 125)
    pace=()
    sampling=0.15
    if [[ $shape == mixed ]]; then clients=(470 10 10 10); fi
    if [[ $shape == light ]]; then clients=(8 8 8 8); fi
    if [[ $shape == skew ]]; then clients=(400 70 25 5); fi
    if [[ $shape == extreme ]]; then clients=(470 10 10 10); fi
    for build in $order; do
      unset PGPROX_IO_WORKERS PGPROX_EXPERIMENT
      expected=0
      stop_all
      arm=pgprox
      case "$build" in
        main) ln -sfn /cargo-target/pgprox-main144 "$REL/pgprox" ;;
        shared) export PGPROX_IO_WORKERS=2; expected=2; ln -sfn /cargo-target/pgprox-main144 "$REL/pgprox" ;;
        shard) ln -sfn /cargo-target/pgprox-shard146 "$REL/pgprox" ;;
        adaptive|latency|narrow) export PGPROX_EXPERIMENT=$build; ln -sfn /cargo-target/pgprox-adapt147 "$REL/pgprox" ;;
      esac
      echo "$(date +%s) case $shape $round $build"
      start_arm "$arm" || finish
      dest="$OUT/$shape-$round-$build"
      measure
      echo "END $(date +%s)"
    done
  done
done
echo COMPLETE
