#!/usr/bin/env bash
# Benchmark entrypoint: one warm run of the title, measured with the project's
# own frame report (tools/frame-report/frame_report.py).
#
# Workload: the title resumes the same save on the same package, the account
# selector is driven with kernel-level input, and once 1000+ draws/frame are
# being recorded the layer reports its own frame windows for 90 s. The scene is
# static (the character stands still); launches are compared only against runs
# of the same save and settings.
#
# Requirements: cargo-xwin + DXC on this machine, key-based SSH to the game
# machine, the game machine's desktop session running (wayland-1) and ydotoold
# available (the script starts it when its socket refuses).
set -euo pipefail
cd "$(dirname "$0")"

SSH_HOST=${SSH_HOST:-geovanni@bazzite.local}
PKG=${LARP_PKG:-/run/media/geovanni/SSD/Games/Larp}
GAME_DIR=${LARP_GAME_DIR:-/run/media/geovanni/SSD/Games/GTA6 Xbox v1.0.2.1}
BENCH=${LARP_BENCH_DIR:-/home/geovanni/larp-bench}
DXC=${DXC:-/tmp/dxc/bin/dxc}
TARGET=x86_64-pc-windows-msvc
EXE="target/$TARGET/release/larp.exe"
WINDOW=${LARP_BENCH_SECONDS:-90}
SETTLE=${LARP_BENCH_SETTLE:-15}

[ -x "$DXC" ] || { echo "missing DXC at $DXC" >&2; exit 1; }

echo "building $EXE" >&2
DXC="$DXC" cargo xwin build --target "$TARGET" --release -p larp

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

cat > "$TMP/run-one.sh" <<REMOTE
#!/bin/bash
# Install the build under test and launch the title through the package.
set -euo pipefail
EXE="\$1"
LOG="\$2"
cp "\$EXE" "$PKG/bin/larp.exe"
export XDG_RUNTIME_DIR=/run/user/1000
export DISPLAY=:0
export XAUTHORITY=\$(ls /run/user/1000/xauth_* 2>/dev/null | head -1)
export LARP_FRAME_RATE=60
export LARP_UPSCALER=fsr
export LARP_UPSCALER_SCALE=balanced
cd "$PKG"
exec ./linux/run.sh --no-tail "$GAME_DIR" > "\$LOG" 2>&1
REMOTE

cat > "$TMP/driver.sh" <<REMOTE
#!/bin/bash
# Drive one run from launch to the measured window; print RESULT on success.
set -uo pipefail
EXE="\$1"
LOG="\$2"
WINDOW="\${3:-90}"
SETTLE="\${4:-15}"
export XDG_RUNTIME_DIR=/run/user/1000
export WAYLAND_DISPLAY=wayland-1
export DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus
export YDOTOOL_SOCKET=/tmp/.ydotool_socket
export DISPLAY=:0
export XAUTHORITY=\$(ls /run/user/1000/xauth_* 2>/dev/null | head -1)

systemctl --user stop larp-bench larp-bench-base larp-bench-opt 2>/dev/null || true
pkill -f game_scarlett_master.exe 2>/dev/null || true
pkill -f larp.exe 2>/dev/null || true
sleep 2
if ! ydotool key 28:1 28:0 2>/dev/null; then
  rm -f /tmp/.ydotool_socket
  systemd-run --user --unit=ydotoold --collect --quiet /usr/bin/ydotoold \
    --socket-path=/tmp/.ydotool_socket --socket-perm=0666 || true
  sleep 1
fi
# Pin the title's save data (saves, storage, settings): every run starts from
# the same bytes, so the scene, its time of day and its draw count match.
if [ -d "\$HOME/larp-bench/save-snapshot" ]; then
  rm -rf "\$HOME/.local/share/larp/data/7952987A"
  cp -a "\$HOME/larp-bench/save-snapshot" "\$HOME/.local/share/larp/data/7952987A"
fi
rm -f "\$LOG"
systemd-run --user --unit=larp-bench --collect --quiet \
  /bin/bash "$BENCH/run-one.sh" "\$EXE" "\$LOG"

for i in \$(seq 1 80); do
  sleep 5
  line=\$(grep -h "fps," "\$HOME/.local/share/larp/play.log" 2>/dev/null | tail -1)
  draws=\$(printf '%s' "\$line" | sed -nE 's/.* ([0-9]+) draws\\/frame.*/\\1/p')
  draws=\${draws:-0}
  if [ "\$draws" -le 20 ] && [ \$((i % 3)) -eq 0 ]; then
    wid=\$(xdotool search --name LarpCity 2>/dev/null | head -1)
    if [ -n "\$wid" ]; then
      xdotool windowactivate --sync "\$wid" 2>/dev/null || true
      ydotool mousemove -a 900 80 2>/dev/null || true
      ydotool click 1 2>/dev/null || true
    fi
    ydotool key 28:1 28:0 2>/dev/null || true
  fi
  if [ "\$draws" -gt 1000 ]; then
    sleep "\$SETTLE"
    START=\$(date -u +%Y-%m-%dT%H:%M:%SZ)
    sleep "\$WINDOW"
    END=\$(date -u +%Y-%m-%dT%H:%M:%SZ)
    rss=\$(ps -o rss= -p \$(pgrep -f 'larp.exe run' 2>/dev/null | tr '\\n' ' ') 2>/dev/null | awk '{s+=\$1} END{printf "%d", s/1024}')
    cp "\$HOME/.local/share/larp/play.log" "$BENCH/last-run.log"
    systemctl --user stop larp-bench 2>/dev/null || true
    echo "RESULT start=\$START end=\$END rss_mb=\${rss:-0} draws_when_started=\$draws"
    exit 0
  fi
done
systemctl --user stop larp-bench 2>/dev/null || true
echo "never reached in-world" >&2
exit 1
REMOTE

ssh -o BatchMode=yes "$SSH_HOST" "mkdir -p '$BENCH'"
scp -q "$EXE" "$SSH_HOST:$BENCH/larp-bench.exe"
scp -q "$TMP/run-one.sh" "$TMP/driver.sh" "$SSH_HOST:$BENCH/"

RESULT=$(ssh -o BatchMode=yes "$SSH_HOST" "chmod +x '$BENCH/run-one.sh' '$BENCH/driver.sh' && bash '$BENCH/driver.sh' '$BENCH/larp-bench.exe' '$BENCH/run-bench.log' '$WINDOW' '$SETTLE'")
echo "$RESULT" >&2
START=$(printf '%s\n' "$RESULT" | sed -nE 's/^RESULT .*start=([^ ]+).*/\1/p')
END=$(printf '%s\n' "$RESULT" | sed -nE 's/^RESULT .*end=([^ ]+).*/\1/p')
RSS=$(printf '%s\n' "$RESULT" | sed -nE 's/^RESULT .*rss_mb=([^ ]+).*/\1/p')
[ -n "$START" ] && [ -n "$END" ] || { echo "driver gave no window" >&2; exit 1; }

scp -q "$SSH_HOST:$BENCH/last-run.log" "$TMP/last-run.log"
python3 tools/frame-report/frame_report.py "$TMP/last-run.log" "$START" "$END" "$TMP/report" > "$TMP/report.stdout"

python3 - "$TMP/report.stdout" "${RSS:-0}" <<'PY'
import json
import sys

report = json.load(open(sys.argv[1]))
rss = sys.argv[2]


def metric(name, value):
    if value is not None:
        print(f"METRIC {name}={value}")


metric("fps", report["fps"])
metric("frame_ms", report["ms"])
metric("preparing_ms", report["prep"])
metric("median_window_p95", report["median_window_p95"])
metric("worst_ms", report["worst"])
metric("draws", report["draws"])
metric("dropped", report["dropped"])
metric("gpu_ms", report.get("gpu"))
metric("vram_peak_mb", report.get("peak_vram_used_mb"))
metric("shared_peak_mb", report.get("peak_shared_used_mb"))
metric("rss_mb", rss)
metric("windows", report["windows"])
PY
