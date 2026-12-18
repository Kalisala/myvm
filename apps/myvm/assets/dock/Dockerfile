# The Docker manager's image (myvm/dock). It runs myvm-dock, a Wayland client, beside the desktop: the
# desktop's compositor socket is in the shared runtime volume, mounted at /tmp/myvm-desktop, so the Wayland
# directory is /tmp/myvm-desktop/wl (the same as the app containers, see desktop_access in
# apps/myvm/src/docker/desktop.rs). The binary comes from Dockerfile.build; scripts/build-dock.ps1 copies it in.
FROM alpine:3.25

RUN apk add --no-cache \
        mesa-egl mesa-gles mesa-gl mesa-dri-gallium mesa-gbm libxkbcommon \
        wayland-libs-client wayland-libs-egl wayland-libs-cursor libgcc \
        font-dejavu font-noto-cjk xkeyboard-config libx11 libxcursor libxi libxrandr \
        docker-cli docker-cli-compose \
 && adduser -D -u 1000 app

COPY myvm-dock /usr/local/bin/myvm-dock

ENV XDG_RUNTIME_DIR=/tmp/myvm-desktop/wl WAYLAND_DISPLAY=wayland-0 MYVM_DOCKER_PORT=2375
USER app
ENTRYPOINT ["/usr/local/bin/myvm-dock"]
