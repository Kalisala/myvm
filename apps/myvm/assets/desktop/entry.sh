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
export XKB_DEFAULT_LAYOUT=${XKB_DEFAULT_LAYOUT:-us}
rm -rf $XDG_RUNTIME_DIR; mkdir -p $XDG_RUNTIME_DIR; chmod 0777 $XDG_RUNTIME_DIR
mkdir -p /root/.config/labwc; echo foot > /root/.config/labwc/autostart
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
sh /poller.sh &
wait $LAB
