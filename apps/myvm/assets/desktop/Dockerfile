FROM alpine:3.25
RUN apk add --no-cache labwc foot xwayland seatd mesa-dri-gallium mesa-gbm eudev kmod \
    wl-clipboard docker-cli grim wlr-randr lswt font-dejavu \
    xkeyboard-config util-linux mesa-egl \
    pulseaudio pulseaudio-alsa pulseaudio-utils alsa-utils
# The Chinese input add-on (phase 3b): fcitx5 with the chewing engine, its GTK and Qt modules, and the CJK fonts.
# It is off unless the build passes IME=1 (desktop.rs), and then the image has its own tag.
ARG IME=0
RUN if [ "$IME" = "1" ]; then apk add --no-cache fcitx5 fcitx5-chewing fcitx5-gtk fcitx5-qt font-noto-cjk; fi
COPY entry.sh poller.sh dock-rule.sh /
COPY rc.xml menu.xml /etc/xdg/labwc/
# The desktop agent (phase 4a): /usr/local/bin/myvm-agent when the build context has the binary. The folder is always
# in the context, so an image without the agent is built the same way (an empty folder copies nothing).
COPY agent/ /usr/local/bin/
RUN chmod +x /entry.sh /poller.sh /dock-rule.sh
ENTRYPOINT ["/entry.sh"]
