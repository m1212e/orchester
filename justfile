# Local dev cluster: N orchester instances side by side on one machine.
#
# Node N (1-based) gets its own data dir (.dev/nodeN) and iroh port
# (11203 + N) via the ORCHESTER_* env overrides (see crates/config/src/lib.rs).
#
#   just up        # set up (if needed) + start 2 daemons in the background:
#                  # node 1 starts the cluster, the others join it
#   just up 3      # same with 3 nodes
#   just ps        # which nodes are running
#   just logs 1    # follow node 1's daemon log
#   just run 2 …   # run any orchester subcommand as node 2
#   just client …  # run orchester as the admin's machine (see below)
#   just down      # stop all daemons
#   just clean     # stop and wipe all node state
#
# End-to-end tests run against a cluster of Docker containers instead (see
# crates/e2e):
#
#   just e2e       # build what the containers run, then run the e2e tests
#   just coverage  # line coverage of the unit and e2e tests together

dev_dir := justfile_directory() / ".dev"
root_key := dev_dir / "root_ed25519"
agent_sock := dev_dir / "agent.sock"
just := just_executable() + " -f " + justfile()

e2e_compose := "docker compose -f " + justfile_directory() / "crates/e2e/docker/compose.yaml"
# The builder image at work in this workspace, mounted where it is here so
# the paths in the coverage report are the ones on this machine. Builds stay
# in Docker volumes.
e2e_builder := "docker run --rm -v orchester-e2e-target:/target -v orchester-e2e-cargo:/usr/local/cargo/registry -v '" + justfile_directory() + "':'" + justfile_directory() + "':ro -w '" + justfile_directory() + "' orchester-e2e-builder"

# Shell snippet setting up node $n's environment.
node_env := 'dir="' + dev_dir + '/node$n"; mkdir -p -m 700 "$dir"; export ORCHESTER_DATA_DIR="$dir" ORCHESTER_IROH_PORT=$((11203 + n)) RUST_LOG="${RUST_LOG:-info,iroh=warn,iroh_docs=warn}"'

[private]
default:
    @{{just}} --list

# Build the binary once so all instances share it.
build:
    cargo build -p orchester

# Run all tests.
test:
    cargo test --workspace

# Format check, lint and tests — run before committing.
check:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace

# Run an orchester subcommand as dev node N, e.g.: just run 2 daemon
run n *args: build
    #!/usr/bin/env bash
    set -euo pipefail
    n={{n}}; {{node_env}}
    exec target/debug/orchester {{args}}

# Run orchester as the admin's machine: nodes are reached as "ssh" hosts
# node1, node2, …, what it learns is kept in .dev/client, and it signs with
# the dev root key.
# e.g.: just client discover node1
client *args: build dev-agent
    ORCHESTER_CLIENT_DIR={{dev_dir}}/client ORCHESTER_SSH={{justfile_directory()}}/scripts/dev-ssh SSH_AUTH_SOCK={{agent_sock}} target/debug/orchester {{args}}

# Generate a throwaway root key (SSH format) shared by all dev nodes.
dev-key:
    @mkdir -p {{dev_dir}}
    @test -f {{root_key}} || ssh-keygen -q -t ed25519 -N '' -C orchester-dev -f {{root_key}}

# Start an SSH agent holding only the dev root key, so the dev loop never
# signs with your own keys.
[private]
dev-agent: dev-key
    #!/usr/bin/env bash
    set -euo pipefail
    export SSH_AUTH_SOCK={{agent_sock}}
    status=0; ssh-add -l >/dev/null 2>&1 || status=$?
    # 2 means no agent is listening on the socket.
    if [ "$status" = 2 ]; then
        rm -f "$SSH_AUTH_SOCK"
        ssh-agent -a "$SSH_AUTH_SOCK" >/dev/null
    fi
    ssh-add -q {{root_key}} 2>/dev/null

# Initialize dev node N with the dev root key (or pass another pubkey path).
init n pubkey=(root_key + ".pub"): dev-key
    @{{just}} run {{n}} init --pubkey {{pubkey}}

# Run dev node N's daemon in the foreground.
daemon n:
    @{{just}} run {{n}} daemon

# Start COUNT daemons in the background. A new node 1 starts the cluster,
# other new nodes join it.
up count="2": build dev-key
    #!/usr/bin/env bash
    set -euo pipefail
    for n in $(seq 1 {{count}}); do
        if [ ! -d "{{dev_dir}}/node$n" ]; then
            if [ "$n" = 1 ]; then
                {{just}} client init node1 --pubkey {{root_key}}.pub
            else
                {{just}} client join node$n
            fi
        fi
        {{node_env}}
        if [ -f "$dir/pid" ] && kill -0 "$(cat "$dir/pid")" 2>/dev/null; then
            echo "node $n already running (pid $(cat "$dir/pid"))"
            continue
        fi
        NO_COLOR=1 setsid nohup target/debug/orchester daemon >"$dir/daemon.log" 2>&1 </dev/null &
        echo $! >"$dir/pid"
        echo "node $n started (pid $!, port $ORCHESTER_IROH_PORT, log $dir/daemon.log)"
    done

# Show which dev nodes are running.
ps:
    #!/usr/bin/env bash
    shopt -s nullglob
    for pidfile in {{dev_dir}}/node*/pid; do
        node=$(basename "$(dirname "$pidfile")")
        if kill -0 "$(cat "$pidfile")" 2>/dev/null; then
            echo "$node running (pid $(cat "$pidfile"))"
        else
            echo "$node stopped"
        fi
    done

# Follow dev node N's daemon log.
logs n:
    tail -n 50 -f {{dev_dir}}/node{{n}}/daemon.log

# Stop all background dev daemons.
down:
    #!/usr/bin/env bash
    shopt -s nullglob
    for pidfile in {{dev_dir}}/node*/pid; do
        pid=$(cat "$pidfile")
        # The daemon shuts down cleanly on SIGINT (ctrl-c).
        if kill -INT "$pid" 2>/dev/null; then
            for _ in $(seq 1 30); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
            kill -0 "$pid" 2>/dev/null && kill -TERM "$pid"
            echo "$(basename "$(dirname "$pidfile")") stopped"
        fi
        rm -f "$pidfile"
    done

# Stop the daemons and wipe all instances' local state.
clean: down
    -pkill -f "ssh-agent -a {{agent_sock}}"
    rm -rf {{dev_dir}}

# Build the images of the e2e cluster and the orchester binary it runs,
# instrumented for coverage.
e2e-build:
    docker build -q --target builder -t orchester-e2e-builder crates/e2e/docker
    {{e2e_compose}} build -q
    {{e2e_builder}} build

# Run the end-to-end tests against clusters of Docker containers, e.g.:
# just e2e, or: just e2e a_machine_joins_over_ssh
e2e *args: e2e-build
    cargo test -p e2e --no-fail-fast -- --ignored --test-threads 4 {{args}}

# Every `parts`-th file of the end-to-end tests, from the `part`-th on: CI runs
# the parts side by side.
e2e-part part parts: e2e-build
    cargo test -p e2e --no-fail-fast $(ls crates/e2e/tests/*.rs | awk 'NR % {{parts}} == {{part}} % {{parts}} { gsub(/.*\/|\.rs$/, ""); print "--test", $0 }') -- --ignored --test-threads 4

# Start the machines of an e2e cluster to try things by hand; they are not
# nodes yet. Then e.g.: just e2e-admin init node1
e2e-up *machines="admin node1 node2 node3": e2e-build
    {{e2e_compose}} up --detach --wait {{machines}}

# Run an orchester subcommand on the admin's machine of the e2e cluster.
e2e-admin *args:
    {{e2e_compose}} exec admin orchester {{args}}

# Stop and wipe the e2e cluster started by e2e-up.
e2e-down:
    {{e2e_compose}} down --volumes

# Measure the line coverage of the unit tests and the e2e tests together.
# The report ends up in target/coverage.
coverage: e2e-build
    {{e2e_builder}} clean
    {{e2e_builder}} test
    cargo test -p e2e --no-fail-fast -- --ignored --test-threads 4
    rm -rf target/coverage && mkdir -p target/coverage
    {{e2e_builder}} report | tar -x -C target/coverage
    @cat target/coverage/summary.txt
    @echo "HTML report: target/coverage/html/index.html, lcov: target/coverage/lcov.info"

# Remove the images and build caches of the e2e cluster.
e2e-clean:
    -{{e2e_compose}} down --volumes --rmi local
    -docker image rm orchester-e2e-builder
    -docker volume rm orchester-e2e-target orchester-e2e-cargo

# Build the node image (orchester.md §27; needs Nix).
os-image:
    nix build -f nix image -o target/os-image

# Boot the node image in VMs and run one of its tests, or all of them.
# e.g.: just os-test boot
os-test *names:
    #!/usr/bin/env bash
    set -euo pipefail
    names="{{names}}"
    if [ -z "$names" ]; then
        exec nix build -f nix tests -L --no-link
    fi
    for name in $names; do nix build -f nix "tests.$name" -L --no-link; done
