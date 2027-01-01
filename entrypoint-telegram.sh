#!/usr/bin/env bash
set -euo pipefail

export DISPLAY="${DISPLAY:-:78}"
export LANG="${LANG:-zh_CN.UTF-8}"
export LC_ALL="${LC_ALL:-zh_CN.UTF-8}"
export QT_QPA_PLATFORM=xcb
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp/seam-tg-runtime}"
mkdir -p "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"

# Start isolated Xvfb on :78 with Composite + Damage + Render + GLX
Xvfb "$DISPLAY" -screen 0 2560x1920x24 -ac +extension COMPOSITE +extension DAMAGE +extension RENDER +extension GLX -noreset &
for _ in $(seq 1 50); do
  if [ -S "/tmp/.X11-unix/X${DISPLAY#:}" ]; then
    break
  fi
  sleep 0.1
done

# Start PulseAudio with virtual sink for WebRTC audio forwarding
pulseaudio --daemonize=yes --exit-idle-time=-1 --disallow-exit --log-target=stderr || true
sleep 0.3
pactl load-module module-null-sink sink_name=seam_sink sink_properties=device.description=SeamAudio >/dev/null 2>&1 || true
pactl set-default-sink seam_sink >/dev/null 2>&1 || true

exec dbus-run-session -- bash -c '
  printf "export DBUS_SESSION_BUS_ADDRESS=%q\nexport DISPLAY=%q\nexport XDG_RUNTIME_DIR=%q\n" \
    "$DBUS_SESSION_BUS_ADDRESS" "$DISPLAY" "$XDG_RUNTIME_DIR" > "$XDG_RUNTIME_DIR/session.env"
  python3 /usr/local/bin/seam-notify-bridge.py &
  sleep 0.3

  (
    while true; do
      echo "[seam-telegram] Launching official /opt/telegram/Telegram on $DISPLAY ..."
      /opt/telegram/Telegram || true
      echo "[seam-telegram] Telegram exited, restarting in 3s..."
      sleep 3
    done
  ) &

  sleep 2.0
  exec /usr/local/bin/seam-server --mode x11 --display "$DISPLAY" "$@"
' -- "$@"
