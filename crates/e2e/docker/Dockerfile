# The images of the end-to-end test cluster (see compose.yaml).

# Builds orchester with coverage instrumentation, runs the unit tests and
# writes the coverage report. The workspace is mounted, not copied.
FROM rust:1-slim-bookworm AS builder
RUN rustup component add llvm-tools-preview \
    && cargo install cargo-llvm-cov --locked
ENV CARGO_TARGET_DIR=/target
COPY builder /usr/local/bin/builder
ENTRYPOINT ["builder"]

# A machine: a node of the cluster, or the admin's machine. The orchester
# binary comes from the builder's target volume.
FROM debian:bookworm-slim AS machine
RUN apt-get update \
    && apt-get install -y --no-install-recommends openssh-server openssh-client iproute2 iptables \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /run/sshd /root/.ssh \
    && ln -s /target/e2e/orchester /usr/local/bin/orchester
COPY sshd.conf /etc/ssh/sshd_config.d/orchester.conf
COPY ssh.conf /etc/ssh/ssh_config.d/orchester.conf
COPY systemctl node-entrypoint admin-entrypoint router-entrypoint /usr/local/bin/
