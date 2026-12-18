FROM alpine:3.25
RUN apk add --no-cache labwc foot xwayland seatd mesa-dri-gallium mesa-gbm eudev kmod \
    wl-clipboard docker-cli grim wlr-randr lswt libinput libinput-tools evtest font-dejavu \
    xkeyboard-config util-linux mesa-egl
COPY entry.sh poller.sh /
RUN chmod +x /entry.sh /poller.sh
ENTRYPOINT ["/entry.sh"]
