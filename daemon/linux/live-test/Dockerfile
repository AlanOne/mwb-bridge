# A headless Wayland desktop to run the Linux daemon in, see run.sh.
FROM rust:1-slim-bookworm
RUN apt-get update && apt-get install -y --no-install-recommends \
    sway wl-clipboard wev procps pkg-config libxkbcommon-dev xkb-data dbus && rm -rf /var/lib/apt/lists/*
# Sway won't run as root.
RUN useradd -m tester && install -d -o tester /build && install -d -m 700 -o tester /run/desktop
USER tester
ENV XDG_RUNTIME_DIR=/run/desktop WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman \
    CARGO_TARGET_DIR=/build/target CARGO_HOME=/build/cargo
