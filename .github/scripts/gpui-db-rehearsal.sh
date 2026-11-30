#!/usr/bin/env bash
# Run only via deploy-backend.yml's explicit rehearsal-only path.
# All writes happen on disposable copies. Never restore anything to the live host.
set -euo pipefail
umask 077

if [[ "${1:-}" != --isolated ]]; then
  [[ $EUID == 0 && $# == 4 ]]
  backup=$1
  stage=$2
  old_version=$3
  new_version=$4
  [[ "$backup" =~ ^/opt/fabushi/gpui-rehearsal-backup\.[a-zA-Z0-9]{8}$ || "$backup" =~ ^/var/lib/gpui-backend-deploy/releases/[a-f0-9]{40}-[0-9]+$ ]]
  [[ "$stage" =~ ^/tmp/gpui-release\.[a-zA-Z0-9]{8}$ ]]
  [[ "$old_version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ && "$new_version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
  [[ "$(stat -c '%a:%u:%g' "$backup")" == 700:0:0 && ! -L "$backup" ]]
  # Start a separate network, mount and PID namespace; a setup error is fatal.
  echo "Starting isolated namespace"
  exec timeout --signal=TERM --kill-after=8s 150s unshare \
    --mount --net --pid --fork --kill-child --mount-proc \
    /bin/bash "$0" --isolated "$backup" "$stage" "$old_version" "$new_version"
fi

[[ $EUID == 0 && $# == 5 ]]
backup=$2
stage=$3
old_version=$4
new_version=$5
echo "Entered isolated namespace"
mount --make-rprivate /
ip link set lo up
[[ "$(ip -o link show | wc -l)" -eq 1 ]]
mount -t tmpfs -o nosuid,nodev,size=512M,mode=0711 tmpfs /dev/shm
work=/dev/shm/gpui-rollback-check
mkdir -m 0711 "$work"
echo "Preparing disposable rehearsal state"
[[ -z "$(find "$backup/sqlite" -type l -print -quit)" ]]
baseline_pk="$(sqlite3 -readonly "$backup/sqlite/gpui_telegram.db" "select group_concat(name, ',') from (select name from pragma_table_info('mcp_servers_db') where pk > 0 order by pk);")"
[[ "$baseline_pk" == server_id || "$baseline_pk" == owner_user_id,server_id ]]
if [[ "$old_version" == 1.6.4 ]]; then [[ "$baseline_pk" == server_id ]]; fi
for side in candidate restored; do
  dst="$work/$side"
  mkdir -m 0700 "$dst"
  cp -a -- "$backup/sqlite" "$dst/data"
  mkdir -m 0700 "$dst/home" "$dst/bin"
  src="$stage"
  if [[ "$side" == restored ]]; then src="$backup/binaries"; fi
  for bin in gpui_telegram_server fabushi_miniapp_server; do
    [[ -f "$src/$bin" && ! -L "$src/$bin" ]]
    install -m 0700 -- "$src/$bin" "$dst/bin/$bin"
  done
  [[ -s "$dst/data/gpui_telegram.db" && -s "$dst/data/fabushi_miniapp.db" ]]
  chown -R nobody:nogroup "$dst"
done
# The application probes absolute .env fallbacks. Hide those paths and shared
# sockets/temp dirs before either binary may run.
for target in /var/lib/gpui-backend-deploy /opt/fabushi /opt/dacheng-ai /home /root /run /tmp /var/tmp; do
  if [[ -d "$target" ]]; then
    [[ ! -L "$target" ]]
    mount -t tmpfs -o nosuid,nodev,noexec,size=16M,mode=1777 tmpfs "$target"
  fi
done

echo "Private filesystems and loopback ready"

reap_with_deadline() {
  local pid=$1 label=$2 rc=0 state
  local deadline=$((SECONDS + 10))
  while kill -0 "$pid" 2>/dev/null; do
    state="$(ps -p "$pid" -o stat= 2>/dev/null || true)"
    [[ "$state" != Z* && -n "$state" ]] || break
    if (( SECONDS >= deadline )); then
      echo "$label did not exit on TERM" >&2
      awk '/^(Name|State|SigBlk|SigIgn|SigCgt|SigPnd|ShdPnd):/ { print }' "/proc/$pid/status" >&2 || true
      kill -KILL "$pid" 2>/dev/null || true
      return 1
    fi
    sleep 0.2
  done
  wait "$pid" || rc=$?
  if [[ "$rc" != 0 && "$rc" != 143 ]]; then
    echo "$label exited unexpectedly ($rc)" >&2
    return 1
  fi
  echo "$label stopped"
}

run_pair() {
  local side=$1 version=$2 want_pk=$3
  local dir="$work/$side" backend miniapp status got_pk
  echo "Starting isolated $side services"
  cd "$dir"
  local -a identity=(setpriv --no-new-privs --reuid=nobody --regid=nogroup --clear-groups --inh-caps=-all --ambient-caps=-all --bounding-set=-all)
  local -a clean=(env -i PATH=/usr/bin:/bin HOME="$dir/home" TMPDIR=/tmp GPUI_OFFLINE_TEST=1 HERMES_ENABLE_PUBLIC_CLOUD_FALLBACK=0)
  # Normalize signals at the final exec boundary, independently of sudo,
  # timeout, unshare and the background shell.
  local -a exec_clean=(/usr/bin/python3 -c 'import os, signal, sys; signal.pthread_sigmask(signal.SIG_SETMASK, []); signal.signal(signal.SIGINT, signal.SIG_DFL); signal.signal(signal.SIGTERM, signal.SIG_DFL); os.execv(sys.argv[1], sys.argv[1:])')
  "${identity[@]}" "${clean[@]}" PORT=18080 "DATABASE_URL=sqlite://$dir/data/gpui_telegram.db" \
    "MEDIA_STORAGE_PATH=$dir/media" "${exec_clean[@]}" "$dir/bin/gpui_telegram_server" >"$dir/backend.log" 2>&1 &
  backend=$!
  "${identity[@]}" "${clean[@]}" IM_SERVER_URL=http://127.0.0.1:18080 FABUSHI_BOT_TOKEN=offline-rehearsal-only "${exec_clean[@]}" "$dir/bin/fabushi_miniapp_server" \
    --listen 127.0.0.1:18090 --db-path "$dir/data/fabushi_miniapp.db" >"$dir/miniapp.log" 2>&1 &
  miniapp=$!
  local ready=false
  for _ in $(seq 1 35); do
    if ! kill -0 "$backend" 2>/dev/null || ! kill -0 "$miniapp" 2>/dev/null; then
      echo "$side process did not start"
      return 1
    fi
    if curl -fsS --noproxy "*" --max-time 2 http://127.0.0.1:18080/health >/dev/null 2>&1 &&
       curl -fsS --noproxy "*" --max-time 2 http://127.0.0.1:18090/health >/dev/null 2>&1; then
      ready=true
      break
    fi
    sleep 1
  done
  [[ "$ready" == true ]] || { echo "$side health readiness timed out" >&2; return 1; }
  echo "Isolated $side services ready"
  status="$(curl -fsS --noproxy "*" --max-time 3 http://127.0.0.1:18080/api/v1/status)"
  jq -e --arg v "$version" '.status=="healthy" and .version==$v' <<<"$status" >/dev/null
  echo "Stopping isolated $side services"
  kill -TERM "$miniapp"
  kill -TERM "$backend"
  reap_with_deadline "$miniapp" "$side miniapp"
  reap_with_deadline "$backend" "$side backend"
  echo "Checking $side SQLite copies"
  while IFS= read -r -d '' db; do
    [[ "$(sqlite3 -readonly "$db" 'PRAGMA quick_check;')" == ok ]]
  done < <(find "$dir/data" -type f \( -name '*.db' -o -name '*.sqlite' -o -name '*.sqlite3' \) -print0)
  got_pk="$(sqlite3 -readonly "$dir/data/gpui_telegram.db" "select group_concat(name, ',') from (select name from pragma_table_info('mcp_servers_db') where pk > 0 order by pk);")"
  [[ "$got_pk" == "$want_pk" ]]
  echo "Isolated $side version $version passed health and SQLite checks"
}

# The restored binaries must use a separate baseline copy, never the migrated DB.
run_pair candidate "$new_version" owner_user_id,server_id
run_pair restored "$old_version" "$baseline_pk"
echo 'Isolated forward migration and old-version restore rehearsal passed; live services were not touched'
