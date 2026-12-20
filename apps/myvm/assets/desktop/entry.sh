#!/bin/sh
# MyVM desktop container entrypoint (spike P0 result): drivers, udev, seatd, labwc on the Bochs
# display, a world-connectable Wayland socket, and the window-follow poller.
exec >>/run/myvm/entry.log 2>&1
mkdir -p /run/myvm /run/udev
for m in bochs evdev usbhid hid-generic; do modprobe $m || echo "modprobe $m failed"; done
udevd --daemon; udevadm trigger --action=add; udevadm settle --timeout=10
seatd -g root &
sleep 1
export LIBSEAT_BACKEND=seatd XDG_RUNTIME_DIR=/run/myvm/wl
export WLR_BACKENDS=drm,libinput WLR_RENDERER=pixman WLR_NO_HARDWARE_CURSORS=1
# The keyboard comes from the container's environment (XKB_DEFAULT_LAYOUT, XKB_DEFAULT_VARIANT), set from the
# host's keyboard when the desktop starts (phase 3b). labwc reads these two names itself.
export XKB_DEFAULT_LAYOUT=${XKB_DEFAULT_LAYOUT:-us}
rm -rf $XDG_RUNTIME_DIR; mkdir -p $XDG_RUNTIME_DIR; chmod 0777 $XDG_RUNTIME_DIR
mkdir -p /root/.config/labwc
autostart=/root/.config/labwc/autostart
: > $autostart
# Chinese input (phase 3b), only when the image has the add-on (MYVM_IME=1). fcitx5 starts with the session,
# the GTK and Qt toolkits use it, and the profile lists US and chewing, with Ctrl+Space to switch. The profile is
# written only when it is missing, so the user's own changes stay.
if [ "${MYVM_IME:-0}" = 1 ] && command -v fcitx5 >/dev/null 2>&1; then
  export GTK_IM_MODULE=fcitx QT_IM_MODULE=fcitx XMODIFIERS=@im=fcitx
  mkdir -p /root/.config/fcitx5
  if [ ! -f /root/.config/fcitx5/profile ]; then
    cat > /root/.config/fcitx5/profile <<'FCITX_PROFILE'
[Groups/0]
Name=Default
Default Layout=us
DefaultIM=keyboard-us

[Groups/0/Items/0]
Name=keyboard-us
Layout=

[Groups/0/Items/1]
Name=chewing
Layout=

[GroupOrder]
0=Default
FCITX_PROFILE
  fi
  if [ ! -f /root/.config/fcitx5/config ]; then
    cat > /root/.config/fcitx5/config <<'FCITX_CONFIG'
[Hotkey/TriggerKeys]
0=Control+space
FCITX_CONFIG
  fi
  echo 'fcitx5 -d' >> $autostart
fi
echo foot >> $autostart
# The window rule of the Docker manager follows the output size: written now, and rewritten by the poller.
sh /dock-rule.sh
# Xwayland restarts reset X access control, so run it with -ac (single-user VM; X11 is opt-in).
printf '#!/bin/sh\nexec /usr/bin/Xwayland "$@" -ac\n' > /usr/local/bin/xwayland-ac
chmod +x /usr/local/bin/xwayland-ac
export WLR_XWAYLAND=/usr/local/bin/xwayland-ac
labwc &
LAB=$!
# PID 1 ignores SIGTERM unless it traps it, which would add Docker's 10 s grace to every engine stop.
trap 'kill $LAB 2>/dev/null; exit 0' TERM INT
for i in $(seq 1 100); do [ -S $XDG_RUNTIME_DIR/wayland-0 ] && break; sleep 0.1; done
chmod 666 $XDG_RUNTIME_DIR/wayland-0
chmod 1777 /tmp/.X11-unix 2>/dev/null; chmod 666 /tmp/.X11-unix/X0 2>/dev/null
# The marker the host waits for: clients may connect only once the socket is world-writable, and a client
# that starts between the bind and the chmod fails with "Could not find wayland compositor".
touch $XDG_RUNTIME_DIR/ready
# Sound (phase 5a): PulseAudio in system mode, started only when this container has /dev/snd (the host passes it when
# the engine VM has its HDA audio device and the desktop's sound is on). The one socket is in the runtime volume, so an
# app reaches it at /tmp/myvm-desktop/pulse/native. Anonymous access is allowed because only the containers on this PC
# can reach the socket, as with the Wayland socket. A failure is logged, and the desktop is ready either way.
if [ -e /dev/snd ]; then
  mkdir -p /run/myvm/pulse && chown pulse:pulse /run/myvm/pulse && chmod 0755 /run/myvm/pulse
  rm -f /run/myvm/pulse/native
  # A restarted container keeps its filesystem, so the last run's pid file is still there. Another process now has that
  # pid, and PulseAudio refuses to start ("Daemon already running") and the sound state stays unreadable.
  rm -f /run/pulse/pid /var/run/pulse/pid
  # The virtual HDA codec starts with its output amp muted, and nothing in the image restores a mixer state. Without this the
  # sink runs and PulseAudio says it plays, but the host gets silence (Windows' own meter for the VM read 1e-9 until the
  # Master control was switched on, and 1.0 after).
  amixer -q -c 0 sset Master 100% unmute >>/run/myvm/pulse.log 2>&1 || echo "could not unmute the HDA Master control" >>/run/myvm/pulse.log
  cat > /etc/pulse/myvm.pa <<'PULSE_PA'
load-module module-alsa-sink device=plughw:0,0
load-module module-native-protocol-unix socket=/run/myvm/pulse/native auth-anonymous=1
load-module module-always-sink
load-module module-suspend-on-idle
PULSE_PA
  pulseaudio --system --daemonize=no --disallow-exit --exit-idle-time=-1 -n -F /etc/pulse/myvm.pa >>/run/myvm/pulse.log 2>&1 &
  # The socket is made world-writable once it exists. This waits in the background, so the agent and the poller do not wait for it.
  (
    for i in $(seq 1 50); do [ -S /run/myvm/pulse/native ] && break; sleep 0.1; done
    if [ -S /run/myvm/pulse/native ]; then chmod 0666 /run/myvm/pulse/native; else echo "pulseaudio did not start; see /run/myvm/pulse.log"; fi
  ) &
fi
# The desktop agent (phase 4a): the host's control channel, started once labwc is up and only when the image has its
# binary. The token is written first, mode 600, and the host reads it with an exec. The agent restarts a few times if
# it exits, so a failed start (a port clash, say) does not leave the desktop without one. Its output goes to agent.log.
if [ -x /usr/local/bin/myvm-agent ]; then
  head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n' > /run/myvm/agent.token
  chmod 600 /run/myvm/agent.token
  (
    for i in 1 2 3 4 5; do
      /usr/local/bin/myvm-agent >>/run/myvm/agent.log 2>&1
      sleep 2
    done
  ) &
fi
sh /poller.sh &
wait $LAB
