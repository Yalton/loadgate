#!/bin/bash
# Proves the shared memory limit ([agent_memory]) on a real systemd user
# manager, with made-up sessions and a made-up memory hog in slices of their
# own. It needs about 2 GB of free memory for about two minutes.
#
#   tests/memory-limit-proof.sh PATH_TO_LOADGATE
#
# The slices have hard limits of their own, so a broken loadgate cannot
# fill the machine. Still, run it on a test machine: a desktop may show a
# warning for each program the kernel ends. Needs systemd 254 or later.
# Exit status: 0 all proven.
set -u
loadgate=$(readlink -f "${1:?path to the loadgate program}")
export XDG_RUNTIME_DIR=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}
work=$(mktemp -d)
shared=$(mktemp -d /dev/shm/lgproof.XXXXXX)
sessions=lgproof_sessions.slice
jobs=lgproofjobs.slice
manager=/sys/fs/cgroup/user.slice/user-$(id -u).slice/user@$(id -u).service
failed=0

cleanup() {
  systemctl --user stop 'lgproof-*.service' "$sessions" "$jobs" 2>/dev/null
  systemctl --user revert "$sessions" "$jobs" 2>/dev/null
  systemctl --user reset-failed 'lgproof*' 'loadgate-build-*' 2>/dev/null
  rm -rf "$work" "$shared"
}
trap cleanup EXIT

mkdir "$work/bin" "$work/state"
cp "$loadgate" "$work/bin/loadgate"
# The hog: takes GROW MB in small steps, then holds them for HOLD seconds.
cat > "$work/bin/lgproof-job" <<'HOG'
#!/usr/bin/python3
import sys, time
grow, hold = int(sys.argv[1]), float(sys.argv[2])
kept = []
for _ in range(grow // 10):
    kept.append(bytearray(b"x") * (10 << 20))
    time.sleep(0.05)
time.sleep(hold)
print("hog finished", flush=True)
HOG
cp "$work/bin/lgproof-job" "$work/bin/lgproof-session"
chmod +x "$work/bin/"*
printf '#!/bin/sh\nlgproof-job "$@"\n' > "$work/build.sh"
chmod +x "$work/build.sh"
cat > "$work/config.toml" <<CONFIG
offload_command = "pool run --"
[agent_slices]
patterns = ["$sessions"]
[builds]
slice = "$jobs"
memory_max_gb = 2
swap_max_gb = 0
start_free_gb = 0.5
refuse_free_gb = 0.2
pressure_limit = 100
wait_seconds = 4
check_seconds = 1
signatures = ["lgproof-job"]
processes = ["lgproof-job"]
[agent_memory]
max_gb = 1.5
game_max_gb = 1.0
game_command = "test -e $work/game"
game_check_seconds = 1
job_start_gb = 0.3
[offload]
stand_ins = ["lgproof-job"]
CONFIG
settings=(--setenv=LOADGATE_CONFIG="$work/config.toml" --setenv=LOADGATE_STATE_DIR="$work/state" --setenv=PATH="$work/bin:/usr/bin:/bin" --setenv=SHELL=/bin/sh)

# A command of an agent, in a session of its own.
agent() { systemd-run --user --scope --quiet --collect --slice="$sessions" "${settings[@]}" -- "$work/bin/loadgate" metered --shell /bin/sh "$1" 2>&1; }
# A session that holds memory in the background.
session() { systemd-run --user --quiet --collect --unit="lgproof-session-$1" --slice="$sessions" "${settings[@]}" -- "$work/bin/lgproof-session" "$2" 300; }
alive() { systemctl --user is-active --quiet "lgproof-session-$1.service"; }
ended_in() { sed -n 's/^oom_kill //p' "$manager/$1/memory.events"; }
check() { if [ "$2" = "$3" ]; then echo "  ok: $1 ($2)"; else echo "  FAILED: $1: $2, not $3"; failed=1; fi; }
holds() { case $2 in *"$3"*) echo "  ok: $1" ;; *) echo "  FAILED: $1: '$3' is not in: $2"; failed=1 ;; esac; }
status() { systemd-run --user --pipe --quiet --wait --collect "${settings[@]}" -- "$work/bin/loadgate" slices status | grep 'Shared memory'; }

systemctl --user set-property --runtime "$sessions" MemoryMax=2G MemorySwapMax=0
session one 200
systemd-run --user --quiet --collect --unit=lgproof-watch --setenv=LOADGATE_CONFIG="$work/config.toml" --setenv=LOADGATE_STATE_DIR="$work/state" -- "$work/bin/loadgate" slices watch --interval 1
sleep 5

echo "1. A job that takes too much is ended, and the session beside it is not."
said=$(agent "lgproof-job 3000 1"); code=$?
echo "  exit status $code: $(printf '%s' "$said" | grep -m1 loadgate)"
holds "the job is told why" "$said" "reached"
alive one; check "the session still runs" $? 0
check "programs ended among the sessions" "$(ended_in "$sessions")" 0

echo "2. A game starts while a job runs: the job finishes under the limit it started with."
agent "lgproof-job 900 8" > "$work/running" & running=$!
sleep 7; touch "$work/game"; sleep 3
status
wait $running; check "exit status of the running job" $? 0
holds "it ran to its end" "$(cat "$work/running")" "hog finished"

echo "3. During the game a job started inside a script does not start."
session two 600
sleep 6
status
before=$SECONDS
said=$(agent "$work/build.sh 50 0"); code=$?
check "exit status" $code 75
echo "  after $((SECONDS - before)) s: $(printf '%s' "$said" | tail -1)"
holds "it says that a game runs" "$said" "while a game runs"
case $said in *"hog finished"*) echo "  FAILED: it ran"; failed=1 ;; esac
rm "$work/game"; sleep 4
said=$(agent "$work/build.sh 50 0"); check "the same script after the game" $? 0

echo "4. Sessions and their files alone reach the limit: nothing is ended, no job starts."
agent "head -c 700M /dev/zero > $shared/file; echo written" >/dev/null
sleep 3
status
said=$(agent "LOADGATE=local lgproof-job 50 0"); check "exit status of a new job, also with LOADGATE=local" $? 75
alive one; check "session one still runs" $? 0
alive two; check "session two still runs" $? 0
check "programs ended among the sessions" "$(ended_in "$sessions")" 0
rm "$shared/file"; sleep 3

echo "5. Who goes first when the whole machine is short (kernel score, highest first)."
# Stand-ins for the programs of the person at the desktop, with the scores
# a desktop gives them; they hold more than the sessions do.
outside() {
  cp "$work/bin/lgproof-job" "$work/bin/$1"
  systemd-run --user --quiet --collect --unit="lgproof-$1" --slice=app.slice --property=OOMScoreAdjust="$2" -- "$work/bin/$1" "$3" 60
}
outside browser-tab 200 300
outside app-window 300 300
outside agent-server 100 300
agent "lgproof-job 50 12" >/dev/null & running=$!
sleep 8
pids=$(for group in "$sessions" "$jobs" app.slice; do find "$manager/$group" -name cgroup.procs -exec cat {} +; done)
for pid in $pids; do
  printf '%s %s\n' "$(cat "/proc/$pid/oom_score" 2>/dev/null)" "$(cat "/proc/$pid/comm" 2>/dev/null)"
done | sort -rn | awk '!seen[$2]++' > "$work/order"
sed 's/^/  /' "$work/order"
if [ -n "${LGPROOF_AFTER_ORDER:-}" ]; then sh -c "$LGPROOF_AFTER_ORDER"; fi
line() { grep -n " $1\$" "$work/order" | cut -d: -f1; }
check "first" "$(awk 'NR == 1 { print $2 }' "$work/order")" lgproof-job
for program in browser-tab app-window agent-server; do
  [ "$(line lgproof-session)" -lt "$(line "$program")" ]; check "a session goes before $program" $? 0
done
wait $running

[ $failed = 0 ] && echo "All proven." || echo "Something failed."
exit $failed
