# Machines of the S4 NAT proofs: routers that masquerade, nodes behind them,
# and the gateway on the public network. The spike binary is mounted from the
# host (built with `cargo build --release` in spikes/s4).
FROM ubuntu:24.04
RUN apt-get update \
    && apt-get install -y --no-install-recommends iptables iproute2 iputils-ping procps \
    && rm -rf /var/lib/apt/lists/*
COPY router node /usr/local/bin/
