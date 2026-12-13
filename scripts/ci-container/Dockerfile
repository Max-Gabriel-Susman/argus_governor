# CI's checks job as an image, for running scripts/ci.sh on a workstation
# the way .github/workflows/ci.yml runs it: Ubuntu 22.04, the same system
# packages, Rust as pinned in rust-toolchain.toml and cargo-deny checked
# against its published checksum. scripts/ci-local.sh builds and runs it.
# Keep the package list, CARGO_DENY_VERSION and CARGO_DENY_SHA256 the same
# as ci.yml's; scripts/ci-local.sh refuses to run when they differ.
FROM ubuntu:22.04
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install --yes --no-install-recommends \
    ca-certificates curl git gcc libc6-dev binutils qemu-system-x86 ovmf sqlite3 \
    python3 python3-venv mosquitto openssl iproute2 nftables strace \
    g++ xz-utils systemd swtpm swtpm-tools tpm2-tools sbsigntool efitools \
    openssh-client openssh-server autossh dnsmasq-base gcc-multilib \
 && rm -rf /var/lib/apt/lists/*
COPY rust-toolchain.toml /tmp/toolchain/rust-toolchain.toml
RUN curl --proto '=https' --tlsv1.2 -sSf --retry 5 --retry-all-errors --retry-delay 5 \
        -o /tmp/rustup-init.sh https://sh.rustup.rs \
 && sh /tmp/rustup-init.sh -y --profile minimal --default-toolchain none \
 && cd /tmp/toolchain && /root/.cargo/bin/rustup toolchain install
ARG CARGO_DENY_VERSION
ARG CARGO_DENY_SHA256
RUN name="cargo-deny-$CARGO_DENY_VERSION-x86_64-unknown-linux-musl" \
 && curl --proto '=https' --tlsv1.2 -sSfL --retry 5 --retry-all-errors --retry-delay 5 \
        -o "/tmp/$name.tar.gz" \
        "https://github.com/EmbarkStudios/cargo-deny/releases/download/$CARGO_DENY_VERSION/$name.tar.gz" \
 && echo "$CARGO_DENY_SHA256  /tmp/$name.tar.gz" | sha256sum --check \
 && tar -xzf "/tmp/$name.tar.gz" -C /tmp \
 && install -m 755 "/tmp/$name/cargo-deny" /root/.cargo/bin/
ENV PATH=/root/.cargo/bin:$PATH
