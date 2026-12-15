# Coder workspace image for LiveChat: Rust, Node, ffmpeg and the Linux libraries
# of the overlay. Built on the Docker host by main.tf.
FROM node:24-bookworm-slim AS node

FROM ubuntu:24.04

# Keep in sync with deploy/server.Dockerfile.
ARG YTDLP_VERSION=2026.10.26
ARG YTDLP_SHA256=767ba9dce7052aa196f8b12652f433d76de128ba168966fa84b6394d5e6c6795
# Keep in sync with apps/lc-admin-web/package-lock.json.
ARG PLAYWRIGHT_VERSION=1.65.1
# Keep in sync with .github/workflows/verification-nightly.yml.
ARG NEXTEST_VERSION=0.9.151
ARG MUTANTS_VERSION=27.1.0
# `cargo coverage` (.cargo/config.toml); same version as the coverage job of rust.yml.
ARG LLVM_COV_VERSION=0.9.4
# Keep in sync with android/build-logic versions (compileSdk, buildToolsVersion)
# and with the JDK of .github/workflows/android.yml.
ARG ANDROID_CMDLINE_TOOLS_BUILD=17093898
ARG ANDROID_CMDLINE_TOOLS_SHA256=c71a5ad028f8cd0ed744b0876beb0007f93d082a7ba3e215685bb2b6420da9d3
ARG ANDROID_PLATFORM=android-36
ARG ANDROID_BUILD_TOOLS=36.1.0

# The Tauri part of the list mirrors scripts/ci/install-linux-tauri-deps.sh.
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        build-essential ca-certificates curl wget file \
        libwebkit2gtk-4.1-dev libgtk-3-dev libxdo-dev libayatana-appindicator3-dev \
        librsvg2-dev libssl-dev pkg-config patchelf \
        ffmpeg fonts-noto-color-emoji fonts-noto-core \
        gh git jq less openssh-client procps ripgrep sqlite3 tmux unzip util-linux xz-utils \
        openjdk-21-jdk-headless \
    && rm -rf /var/lib/apt/lists/*

COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node /usr/local/lib/node_modules /usr/local/lib/node_modules
RUN ln -s ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm \
    && ln -s ../lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx \
    && npm install --global @anthropic-ai/claude-code \
    && npx --yes "playwright@${PLAYWRIGHT_VERSION}" install-deps chromium \
    && rm -rf /root/.npm /var/lib/apt/lists/*

RUN set -eu; \
    curl --fail --silent --show-error --location --retry 3 \
        --output /usr/local/bin/yt-dlp \
        "https://github.com/yt-dlp/yt-dlp/releases/download/${YTDLP_VERSION}/yt-dlp_linux"; \
    echo "${YTDLP_SHA256}  /usr/local/bin/yt-dlp" | sha256sum --check --status; \
    chmod 0755 /usr/local/bin/yt-dlp

# The base image ships an `ubuntu` user on uid 1000: replace it.
RUN userdel --remove ubuntu \
    && useradd --uid 1000 --create-home --shell /bin/bash coder \
    && install -d -o coder -g coder /opt/rustup /opt/cargo /opt/android-sdk

# Android SDK for android/ (the share app). Owned by coder so that the Android
# Gradle plugin can add a component it asks for; the pinned ones are enough for
# the versions named above.
ENV JAVA_HOME=/usr/lib/jvm/java-21-openjdk-amd64
ENV ANDROID_HOME=/opt/android-sdk
USER coder
RUN set -eu; \
    curl --fail --silent --show-error --location --retry 3 \
        --output /tmp/cmdline-tools.zip \
        "https://dl.google.com/android/repository/commandlinetools-linux-${ANDROID_CMDLINE_TOOLS_BUILD}_latest.zip"; \
    echo "${ANDROID_CMDLINE_TOOLS_SHA256}  /tmp/cmdline-tools.zip" | sha256sum --check --status; \
    mkdir -p "${ANDROID_HOME}/cmdline-tools"; \
    unzip -q /tmp/cmdline-tools.zip -d "${ANDROID_HOME}/cmdline-tools"; \
    mv "${ANDROID_HOME}/cmdline-tools/cmdline-tools" "${ANDROID_HOME}/cmdline-tools/latest"; \
    rm /tmp/cmdline-tools.zip; \
    yes | "${ANDROID_HOME}/cmdline-tools/latest/bin/sdkmanager" --licenses > /dev/null; \
    "${ANDROID_HOME}/cmdline-tools/latest/bin/sdkmanager" \
        "platform-tools" "platforms;${ANDROID_PLATFORM}" "build-tools;${ANDROID_BUILD_TOOLS}" > /dev/null; \
    rm -rf /home/coder/.android
USER root

# gh uses the GitHub access that Coder gives to git. /usr/local/bin comes first.
RUN printf '%s\n' '#!/bin/sh' \
        'if [ -z "${GH_TOKEN:-}" ]; then' \
        '  GH_TOKEN=$(timeout 20 coder external-auth access-token github) || { echo "gh: no GitHub access from Coder" >&2; exit 1; }' \
        '  export GH_TOKEN' \
        'fi' \
        'exec /usr/bin/gh "$@"' > /usr/local/bin/gh \
    && chmod 0755 /usr/local/bin/gh

# A volume hides /home/coder at run time: main.tf copies this toolchain there.
ENV RUSTUP_HOME=/opt/rustup
USER coder
RUN set -eu; \
    export CARGO_HOME=/opt/cargo; \
    curl --fail --silent --show-error --location --proto '=https' https://sh.rustup.rs \
        | sh -s -- -y --no-modify-path --profile default --default-toolchain stable; \
    /opt/cargo/bin/rustup component add rustfmt clippy llvm-tools-preview; \
    curl --fail --silent --show-error --location --proto '=https' \
        https://raw.githubusercontent.com/cargo-bins/cargo-binstall/main/install-from-binstall-release.sh \
        | PATH="/opt/cargo/bin:$PATH" bash; \
    PATH="/opt/cargo/bin:$PATH" cargo binstall --no-confirm \
        "cargo-nextest@${NEXTEST_VERSION}" "cargo-mutants@${MUTANTS_VERSION}" \
        "cargo-llvm-cov@${LLVM_COV_VERSION}" \
        cargo-deny cargo-audit
USER root

ENV PATH=/home/coder/.cargo/bin:/home/coder/.local/bin:/opt/cargo/bin:/opt/android-sdk/cmdline-tools/latest/bin:/opt/android-sdk/platform-tools:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
