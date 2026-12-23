# Spike S3: a privileged machine with containerd and runc (the e2e machine
# of D7.2), and containerd 1.7 binaries next to the packaged 2.x.

# containerd 1.7.25 (static binaries of Docker's release; Debian trixie ships 1.7.24).
FROM docker:27-dind AS containerd17

FROM debian:bookworm-slim AS machine
RUN apt-get update \
    && apt-get install -y --no-install-recommends containerd runc busybox-static iproute2 curl ca-certificates openssl \
    && rm -rf /var/lib/apt/lists/*
COPY --from=containerd17 /usr/local/bin/containerd /usr/local/bin/containerd-shim-runc-v2 /opt/containerd-1.7/bin/
COPY hosts.toml /etc/containerd/certs.d/registry:5000/hosts.toml
COPY entrypoint push-test-image /usr/local/bin/
