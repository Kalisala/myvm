#!/bin/sh
# Follow the host window: re-read the EDID preferred mode and apply it as a custom mode.
#
# Re-reading the EDID (`echo detect`) is what costs host CPU: about 5 points of one core at 4 polls
# a second, about 0.5 at one. So poll once a second while nothing changes, and at 4 a second for a few
# seconds after a change, because a window being dragged to a size produces a run of changes.
export XDG_RUNTIME_DIR=/run/myvm/wl WAYLAND_DISPLAY=wayland-0
conn=$(ls /sys/class/drm | grep -m1 '^card[0-9]*-Virtual-')
out=${conn#card*-}
last=""
fast=0
nap=1
while sleep $nap; do
  if [ $fast -gt 0 ]; then fast=$((fast - 1)); else nap=1; fi
  echo detect > /sys/class/drm/$conn/status
  m=""
  read -r m < /sys/class/drm/$conn/modes  # a shell builtin: no fork, unlike $(head ...)
  if [ -n "$m" ] && [ "$m" != "$last" ]; then
    wlr-randr --output "$out" --custom-mode "$m@60" && echo "$(date +%s%N) mode $m" >> /run/myvm/poller.log
    # The Docker manager's window rule is sized from the output, so it follows the new mode; labwc reads its
    # configuration again (SIGHUP; `labwc --reconfigure` needs LABWC_PID, which only labwc's own children have).
    sh /dock-rule.sh "$m" && kill -HUP $(pidof labwc) 2>/dev/null
    last=$m
    fast=16
    nap=0.25
  fi
done
