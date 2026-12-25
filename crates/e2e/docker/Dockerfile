# The images of the end-to-end test cluster (see compose.yaml).

# Builds orchester with coverage instrumentation, runs the unit tests and
# writes the coverage report. The workspace is mounted, not copied.
FROM rust:1-slim-bookworm AS builder
RUN rustup component add llvm-tools-preview \
    && cargo install cargo-llvm-cov --locked
# protoc for containerd-client's build script (docs/findings/S3.md): the
# release binary the protoc-bin-vendored crate ships, so the image needs
# nothing but crates.io.
RUN cargo new --quiet /tmp/protoc \
    && cd /tmp/protoc \
    && cargo add --quiet protoc-bin-vendored@3 \
    && echo 'fn main() { print!("{}", protoc_bin_vendored::protoc_bin_path().unwrap().display()) }' >src/main.rs \
    && cp "$(cargo run --quiet)" /usr/local/bin/protoc \
    && cd / && rm -rf /tmp/protoc \
    && protoc --version
ENV PROTOC=/usr/local/bin/protoc
ENV CARGO_TARGET_DIR=/target
COPY builder /usr/local/bin/builder
ENTRYPOINT ["builder"]

# A machine: a node of the cluster, or the admin's machine. The orchester
# binary comes from the builder's target volume; each machine runs its own
# copy (the entrypoints install it), so an upgrade (D12.3) replaces only
# that machine's. Ubuntu 24.04 for its
# containerd 2.x (docs/findings/S3.md: Debian bookworm's 1.6 has no transfer
# service, and only 2.x reads hosts.toml for plain-HTTP registries);
# busybox-static and curl build and push the test images (push-test-image),
# one of them with caddy.
FROM ubuntu:24.04 AS machine
RUN apt-get update \
    && apt-get install -y --no-install-recommends openssh-server openssh-client iproute2 iptables nftables e2fsprogs \
       containerd runc busybox-static caddy curl ca-certificates wireguard-tools \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /run/sshd /root/.ssh
COPY sshd.conf /etc/ssh/sshd_config.d/orchester.conf
COPY ssh.conf /etc/ssh/ssh_config.d/orchester.conf
# containerd reaches the test registry over plain HTTP.
COPY registry-hosts.toml /etc/containerd/certs.d/registry:5000/hosts.toml
RUN mkdir /etc/containerd/certs.d/vault:5000 \
    && sed 's/registry/vault/' /etc/containerd/certs.d/registry:5000/hosts.toml >/etc/containerd/certs.d/vault:5000/hosts.toml
COPY systemctl node-entrypoint admin-entrypoint router-entrypoint push-test-image /usr/local/bin/
