#!/bin/bash
# Keeps the leanfast server running: starts it, and starts it again when it asks for a restart or
# crashes.
#
#   nohup bash mac/leanfastd-run.sh [CONFIG] >/dev/null 2>&1 &
#
#   LF_ROOT          install root (default ~/lefttosolve/leanfast): bin/leanfastd, log/, run/
#   CONFIG           server configuration (default: $LEANFAST_CONFIG, else $LF_ROOT/bin/leanfast.json,
#                    else leanfast.mac.json next to this script)
#
# The server's exit status decides what happens next:
#   0                it was told to stop (leanfastd shutdown, SIGTERM): this script ends too
#   75               its watchdog or memory limit asked for a fresh process: restart
#   101, above 128   it crashed (panic, signal): restart
#   anything else    it could not start (configuration, socket taken, toolchain): this script ends
# Before a restart the script leaves the restart sign (leanfastd mark-restart). Clients send their
# requests again until the next server answers (client_wait_s). A restart waits 1 s, and the wait
# doubles each time, up to 5 minutes, so that a server that cannot stay up does not spin. It is 1 s
# again after a server that had run for a minute, or for 5 s when it asked for the restart itself: a
# server that sheds memory every few dozen checks is working, and its clients wait only that long.
# SIGTERM, SIGINT or SIGHUP to this script stops the server and the script.
#
# One instance: the script refuses to start while a server answers on the socket or another copy of
# itself is alive. Server and script write to $LF_ROOT/log/leanfastd.log (kept below 50 MB: the
# previous part is leanfastd.log.1). The server runs at niceness 10 and gets this script's
# environment; clients must have the same LEAN_* variables or their checks are declined.
#   LF_PURGE=0       macOS: run without bin/liblfpurge.dylib (see below)
set -u
R=${LF_ROOT:-$HOME/lefttosolve/leanfast}
BIN=${LF_SERVER:-$R/bin/leanfastd}
HERE="$(cd "$(dirname "$0")" && pwd)"
CFG=${1:-${LEANFAST_CONFIG:-}}
if [ -z "$CFG" ]; then
  if [ -f "$R/bin/leanfast.json" ]; then CFG=$R/bin/leanfast.json; else CFG=$HERE/leanfast.mac.json; fi
fi
LOG=$R/log/leanfastd.log
LOCK=$R/run/leanfastd-run.lock
WAIT_MIN=${LF_RESTART_MIN_S:-1}
WAIT_MAX=${LF_RESTART_MAX_S:-300}
WAIT_RESET=${LF_RESTART_RESET_S:-60}
WAIT_RESET_ASKED=${LF_RESTART_ASKED_RESET_S:-5}
LOG_MAX=${LF_LOG_MAX_BYTES:-50000000}

mkdir -p "$R/log" || exit 1
# run/ also holds the server's socket, which only the owner may reach
(umask 077 && mkdir -p "$R/run") || exit 1

say() {
  local line
  line="$(date -u +%Y-%m-%dT%H:%M:%SZ) leanfastd-run[$$]: $*"
  echo "$line" >>"$LOG"
  echo "$line" >&2
}

[ -x "$BIN" ] || { say "no server binary at $BIN"; exit 1; }
[ -f "$CFG" ] || { say "no configuration at $CFG"; exit 1; }

# mkdir either creates the lock or fails: two copies started together cannot both get it.
take_lock() {
  local other
  if mkdir "$LOCK" 2>/dev/null; then echo $$ >"$LOCK/pid"; return 0; fi
  other=$(cat "$LOCK/pid" 2>/dev/null || true)
  if [ -n "$other" ] && kill -0 "$other" 2>/dev/null; then
    say "another leanfastd-run is alive (pid $other); not starting"
    return 1
  fi
  # left by a copy that was killed
  rm -rf "$LOCK"
  if mkdir "$LOCK" 2>/dev/null; then echo $$ >"$LOCK/pid"; return 0; fi
  say "cannot take $LOCK"
  return 1
}
take_lock || exit 1
trap 'rm -rf "$LOCK"' EXIT

if "$BIN" ping --config "$CFG" >/dev/null 2>&1; then
  say "a server already answers on the socket of $CFG; not starting"
  exit 1
fi

# nice adds to the present niceness; the result should be 10.
now_nice=$(ps -o nice= -p $$ 2>/dev/null | tr -d ' ')
case "$now_nice" in ''|*[!0-9-]*) now_nice=0;; esac
add_nice=$((10 - now_nice))
[ "$add_nice" -lt 0 ] && add_nice=0

# macOS: the allocator inside Lean gives memory back in a way that leaves it in the process's
# footprint. bin/liblfpurge.dylib (embed/shim/lf_purge_macos.c, built by mac/build-server.sh) makes
# it leave. LF_PURGE=0 runs without it.
PURGE=
if [ "$(uname -s)" = Darwin ] && [ "${LF_PURGE:-1}" != 0 ] && [ -f "$R/bin/liblfpurge.dylib" ]; then
  PURGE=$R/bin/liblfpurge.dylib
fi
if [ -n "$PURGE" ]; then say "with $PURGE"; else say "without the footprint library"; fi

child=
sleeper=
stopping=0
on_signal() {
  stopping=1
  [ -n "$child" ] && kill -TERM "$child" 2>/dev/null
  [ -n "$sleeper" ] && kill "$sleeper" 2>/dev/null
}
trap on_signal TERM INT HUP

# Sleeps in the background so that a signal ends the wait at once.
pause() {
  sleep "$1" &
  sleeper=$!
  wait "$sleeper" 2>/dev/null
  sleeper=
}

wait_s=$WAIT_MIN
while [ $stopping = 0 ]; do
  size=$(wc -c <"$LOG" 2>/dev/null | tr -d ' ')
  if [ "${size:-0}" -gt "$LOG_MAX" ]; then mv -f "$LOG" "$LOG.1"; fi
  say "starting $BIN serve --config $CFG"
  started=$(date +%s)
  # No `nice` in front: on macOS a system program such as /usr/bin/nice drops DYLD_* variables, and
  # the server would start without the library below. The niceness is set on the process instead.
  if [ -n "$PURGE" ]; then
    DYLD_INSERT_LIBRARIES="$PURGE" LF_PURGE_REPORT=1 "$BIN" serve --config "$CFG" </dev/null >>"$LOG" 2>&1 &
  else
    "$BIN" serve --config "$CFG" </dev/null >>"$LOG" 2>&1 &
  fi
  child=$!
  [ "$add_nice" -gt 0 ] && renice 10 -p "$child" >/dev/null 2>&1
  wait "$child"; code=$?
  # A signal to this script ends `wait` early; the server has been told to stop, wait for it.
  while [ $stopping = 1 ] && kill -0 "$child" 2>/dev/null; do wait "$child"; code=$?; done
  child=
  ran=$(( $(date +%s) - started ))
  if [ $stopping = 1 ]; then say "stopped by a signal, the server with it"; exit 0; fi
  reset=$WAIT_RESET
  case $code in
    0) say "the server ended with status 0 after $ran s; done"; exit 0;;
    75) why="the server asked for a restart (status 75)"; reset=$WAIT_RESET_ASKED;;
    101) why="the server panicked (status 101)";;
    *) if [ "$code" -gt 128 ]; then why="the server was killed by signal $((code - 128))"
       else say "the server could not run (status $code after $ran s); see $LOG; not restarting"; exit "$code"; fi;;
  esac
  "$BIN" mark-restart --config "$CFG" >/dev/null 2>&1
  [ "$ran" -ge "$reset" ] && wait_s=$WAIT_MIN
  say "$why after $ran s; restarting in $wait_s s"
  pause "$wait_s"
  wait_s=$((wait_s * 2))
  [ "$wait_s" -gt "$WAIT_MAX" ] && wait_s=$WAIT_MAX
done
say "stopped by a signal"
exit 0
