# The Docker manager's image (myvm/dock). It runs myvm-dock, a Wayland client, beside the desktop: the
# desktop's compositor socket is in the shared runtime volume, mounted at /tmp/myvm-desktop, so the Wayland
# directory is /tmp/myvm-desktop/wl (the same as the app containers, see desktop_access in
# apps/myvm/src/docker/desktop.rs). The binary comes from Dockerfile.build; scripts/build-dock.ps1 copies it in.
#
# BASE is the desktop image (myvm/desktop:<tag>). The dock builds on top of it, so the two images share their
# layers and the dock adds only what the desktop lacks. The app passes it (apps/myvm/src/docker/dock.rs), and
# so does scripts/build-dock.ps1 -Image. The desktop's ENTRYPOINT (/entry.sh) is replaced below.
ARG BASE
FROM ${BASE}

# The packages are the dock's full set. On the desktop image apk installs only the ones it lacks: the
# compositor image already has Mesa, Wayland, xkb, DejaVu and docker-cli.
RUN apk add --no-cache \
        mesa-egl mesa-gles mesa-gl mesa-dri-gallium mesa-gbm libxkbcommon \
        wayland-libs-client wayland-libs-egl wayland-libs-cursor libgcc \
        font-dejavu font-noto-cjk xkeyboard-config libx11 libxcursor libxi libxrandr \
        docker-cli docker-cli-compose \
 && (id -u app >/dev/null 2>&1 || adduser -D -u 1000 app) \
 && mkdir -p /data && chown app:app /data

COPY myvm-dock /usr/local/bin/myvm-dock

ENV XDG_RUNTIME_DIR=/tmp/myvm-desktop/wl WAYLAND_DISPLAY=wayland-0 MYVM_DOCKER_PORT=2375
USER app
ENTRYPOINT ["/usr/local/bin/myvm-dock"]
