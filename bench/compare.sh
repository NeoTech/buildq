#!/bin/bash
# Compare fixed job limits with buildq on the same set of commands.
#
#   bench/compare.sh [options] FILE
#
# FILE has one shell command on each line; empty lines and lines with # are
# skipped. All commands start together, once with a fixed job limit for each
# (CARGO_BUILD_JOBS) and once with buildq.
#
#   -j N    fixed job limit for each command (default: processors / commands)
#   -r N    rounds (default 1); every second round starts with buildq
#   -d SEC  time between the starts of two commands (default 0)
#   -p CMD  run this before each measurement, for example to delete old output
#   -b PATH the buildq program (default: buildq)
#
# Both ways must do the same work: the -p command must remove everything that
# the last measurement left, also a compile cache if the commands use one.
set -u
export LC_ALL=C

jobs= rounds=1 delay=0 prepare= buildq=buildq
while getopts j:r:d:p:b:h o; do
    case $o in
        j) jobs=$OPTARG ;; r) rounds=$OPTARG ;; d) delay=$OPTARG ;;
        p) prepare=$OPTARG ;; b) buildq=$OPTARG ;;
        *) sed -n '2,/^set/{/^#/s/^# \{0,1\}//p}' "$0"; exit 2 ;;
    esac
done
shift $((OPTIND - 1))
[ $# -eq 1 ] && [ -r "$1" ] || { echo "usage: $0 [-j N] [-r N] [-d SEC] [-p CMD] [-b PATH] FILE" >&2; exit 2; }
command -v "$buildq" >/dev/null || { echo "$0: cannot find $buildq (use -b)" >&2; exit 2; }
mapfile -t commands < <(grep -vE '^[[:space:]]*(#|$)' "$1")
[ ${#commands[@]} -gt 0 ] || { echo "$0: no commands in $1" >&2; exit 2; }
cpus=$(getconf _NPROCESSORS_ONLN)
[ -n "$jobs" ] || jobs=$(((cpus + ${#commands[@]} - 1) / ${#commands[@]}))

work=$(mktemp -d) || exit 1
trap 'rm -rf "$work"' EXIT
trap 'kill $(jobs -p) 2>/dev/null; exit 130' INT TERM

# All processor time and the idle part of it (idle + waiting for the disk).
cpu_time() { awk '/^cpu / { for (i = 2; i <= 9; i++) t += $i; print t, $5 + $6 }' /proc/stat; }
free_kb() { awk '/^MemAvailable:/ { print $2 }' /proc/meminfo; }
# Microseconds in which all work stood still for the disk; 0 if not measured.
stall() { awk '/^full/ { sub(/.*total=/, ""); v = $0 } END { print v + 0 }' /proc/pressure/io 2>/dev/null || echo 0; }
now() { date +%s.%N; }

measure() { # name
    if [ -n "$prepare" ]; then bash -c "$prepare" >"$work/prepare" 2>&1 || { cat "$work/prepare"; echo "the -p command failed"; exit 1; } fi
    rm -f "$work/stop"
    ( low=$(free_kb)
      while [ ! -e "$work/stop" ]; do
          f=$(free_kb); [ "$f" -lt "$low" ] && low=$f; echo "$low" >"$work/low"; sleep 0.2
      done ) &
    local sampler=$! pids=() failed=0 i begin end t0 i0 t1 i1 s0 s1
    read -r t0 i0 < <(cpu_time); begin=$(now); s0=$(stall)
    for i in "${!commands[@]}"; do
        [ "$i" -gt 0 ] && sleep "$delay"
        ( s=$(now)
          if [ "$1" = fixed ]; then CARGO_BUILD_JOBS=$jobs bash -c "${commands[i]}"
          else env -u CARGO_BUILD_JOBS "$buildq" bash -c "${commands[i]}"; fi
          code=$?
          echo "$(now) $s" | awk '{ printf "%.1f", $1 - $2 }' >"$work/time.$i"
          exit $code ) >"$work/$1.$i.out" 2>&1 </dev/null &
        pids+=($!)
    done
    for i in "${!pids[@]}"; do
        wait "${pids[i]}" || { failed=$((failed + 1)); echo "failed ($1): ${commands[i]}" >&2; tail -n 5 "$work/$1.$i.out" >&2; }
    done
    end=$(now); s1=$(stall); read -r t1 i1 < <(cpu_time)
    touch "$work/stop"; wait "$sampler"
    local each=; for i in "${!commands[@]}"; do each+=" $(cat "$work/time.$i")"; done
    awk -v n="$1" -v b="$begin" -v e="$end" -v t=$((t1 - t0)) -v i=$((i1 - i0)) -v m="$(cat "$work/low")" -v f="$failed" -v st=$((s1 - s0)) -v each="$each" \
        'BEGIN { printf "%-8s %9.1f %9.1f %12.1f %13.1f %7d  %s\n", n, e - b, t ? 100 * i / t : 0, st / (e - b) / 10000, m / 1048576, f, each }'
}

echo "${#commands[@]} commands, $cpus processors, fixed limit $jobs for each"
printf '%-8s %9s %9s %12s %13s %7s   %s\n' way 'time s' 'idle %' 'disk stall %' 'low mem GiB' failed 'seconds of each command'
for ((r = 1; r <= rounds; r++)); do
    if ((r % 2)); then measure fixed; measure buildq; else measure buildq; measure fixed; fi
done
