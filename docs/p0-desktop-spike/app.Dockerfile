FROM alpine:3.25
RUN apk add --no-cache firefox foot mesa-dri-gallium mesa-egl font-dejavu font-noto-cjk dbus-x11 \
 && adduser -D -u 1000 app
ENV XDG_RUNTIME_DIR=/tmp/myvm-desktop WAYLAND_DISPLAY=wayland-0 MOZ_ENABLE_WAYLAND=1 GDK_BACKEND=wayland
USER app
