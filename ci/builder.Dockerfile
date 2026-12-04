# devkitPro's image with the devkitA64 that build.py pins in SDK_PACKAGES, so CI
# jobs never sync from devkitPro. They install the [ounce] packages themselves.
#   docker build -f ci/builder.Dockerfile -t moonlight-nx2-builder .
FROM docker.io/devkitpro/devkita64:20260219@sha256:1fc388c3a0d34bd2045a6dadcb1020e069d5f876a187fd705de14b4440c00282

COPY src/rust/build.py src/rust/build-devkit.py /builder/src/rust/
RUN python3 -B /builder/src/rust/build-devkit.py --toolchain-only --cache /tmp/dkp-pacman && \
    rm -rf /tmp/dkp-pacman /builder && \
    /opt/devkitpro/devkitA64/bin/aarch64-none-elf-gcc --version | head -n 1
