#!/usr/bin/env bash
set -euo pipefail

export DISPLAY="${DISPLAY:-:77}"
export QT_QPA_PLATFORM=xcb
export XDG_RUNTIME_DIR="/tmp/seam-runtime"
mkdir -p "$XDG_RUNTIME_DIR" "$HOME/xwechat_files" "$HOME/.xwechat" /tmp/seam-drops
chmod 700 "$XDG_RUNTIME_DIR"

# 1. Start isolated Xvfb on :77 with Composite + Render + GLX extensions (never collides with :0)
DNUM="${DISPLAY#:}"
rm -f "/tmp/.X${DNUM}-lock" "/tmp/.X11-unix/X${DNUM}"
Xvfb "$DISPLAY" -screen 0 1920x1080x24 -ac +extension COMPOSITE +extension DAMAGE +extension RENDER +extension GLX -noreset &
for _ in $(seq 1 40); do
  [ -S "/tmp/.X11-unix/X${DNUM}" ] && break
  sleep 0.1
done

# 2. Start isolated PulseAudio with a virtual null sink so seam-server can stream audio over WebRTC
pulseaudio --daemonize=yes --exit-idle-time=-1 --disallow-exit --log-target=stderr 2>/dev/null || true
sleep 0.4
pactl load-module module-null-sink sink_name=seam_sink sink_properties=device.description=SeamAudio >/dev/null 2>&1 || true
pactl set-default-sink seam_sink >/dev/null 2>&1 || true
export SEAM_AUDIO_SOURCE="seam_sink.monitor"

# 3. Start session D-Bus + org.freedesktop.Notifications bridge + official Linux WeChat 4.x
exec dbus-run-session -- bash -c '
  printf "export DBUS_SESSION_BUS_ADDRESS=%q\nexport DISPLAY=%q\nexport XDG_RUNTIME_DIR=%q\n" \
    "$DBUS_SESSION_BUS_ADDRESS" "$DISPLAY" "$XDG_RUNTIME_DIR" > "$XDG_RUNTIME_DIR/session.env"
  python3 /usr/local/bin/seam-notify-bridge.py &
  sleep 0.3

  (
    while true; do
      echo "[seam-wechat] Launching official /opt/wechat/wechat on $DISPLAY ..."
      /opt/wechat/wechat || true
      echo "[seam-wechat] WeChat exited, restarting in 3s..."
      sleep 3
    done
  ) &

  sleep 2.0
  exec /usr/local/bin/seam-server --mode x11 --display "$DISPLAY" "$@"
' -- "$@"
