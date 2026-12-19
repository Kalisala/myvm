#!/bin/sh
# Write the labwc configuration with the Docker manager's window rule (doc section 3.9, phase 3b).
# The manager opens centered, at 80 % of the output, so it never starts beyond the edge of the screen.
# The output size is the first argument ("WIDTHxHEIGHT"), or else the mode the virtual output reports now.
# The template is /etc/xdg/labwc/rc.xml; its DOCK_RULE comment is replaced by the rule.
mode=$1
if [ -z "$mode" ]; then
  conn=$(ls /sys/class/drm | grep -m1 '^card[0-9]*-Virtual-')
  read -r mode < /sys/class/drm/$conn/modes 2>/dev/null
fi
w=${mode%x*}
h=${mode#*x}
case $w in ''|*[!0-9]*) w=1024 ;; esac
case $h in ''|*[!0-9]*) h=768 ;; esac
dw=$((w * 8 / 10))
dh=$((h * 8 / 10))
x=$(((w - dw) / 2))
y=$(((h - dh) / 2))
rule="<windowRule identifier=\"myvm-dock\"><action name=\"ResizeTo\" width=\"$dw\" height=\"$dh\" /><action name=\"MoveTo\" x=\"$x\" y=\"$y\" /></windowRule>"
mkdir -p /root/.config/labwc
sed "s|<!-- DOCK_RULE -->|$rule|" /etc/xdg/labwc/rc.xml > /root/.config/labwc/rc.xml.new \
  && mv /root/.config/labwc/rc.xml.new /root/.config/labwc/rc.xml
