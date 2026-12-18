#!/bin/sh
# Follow the host window: re-read the EDID preferred mode and apply it as a custom mode.
export XDG_RUNTIME_DIR=/run/myvm/wl WAYLAND_DISPLAY=wayland-0
conn=$(ls /sys/class/drm | grep -m1 '^card[0-9]*-Virtual-')
out=${conn#card*-}
last=""
while sleep 0.25; do
  echo detect > /sys/class/drm/$conn/status
  m=$(head -n1 /sys/class/drm/$conn/modes)
  if [ -n "$m" ] && [ "$m" != "$last" ]; then
    wlr-randr --output "$out" --custom-mode "$m@60" && echo "$(date +%s%N) mode $m" >> /run/myvm/poller.log
    last=$m
  fi
done
