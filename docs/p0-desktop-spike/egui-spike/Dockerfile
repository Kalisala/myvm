FROM rust:alpine AS build
RUN apk add --no-cache musl-dev gcc
WORKDIR /src
COPY Cargo.toml .
COPY src src
ENV RUSTFLAGS="-C target-feature=-crt-static" CARGO_BUILD_JOBS=2
RUN cargo build --release

FROM alpine:3.25
RUN apk add --no-cache mesa-egl mesa-gles mesa-gl mesa-dri-gallium mesa-gbm libxkbcommon \
    wayland-libs-client wayland-libs-egl wayland-libs-cursor libgcc font-dejavu font-noto-cjk \
    xkeyboard-config libx11 libxcursor libxi libxrandr \
 && adduser -D -u 1000 app
COPY --from=build /src/target/release/egui-spike /usr/local/bin/egui-spike
ENV XDG_RUNTIME_DIR=/tmp/myvm/wl WAYLAND_DISPLAY=wayland-0
USER app
