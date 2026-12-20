# Run two local orchester instances side by side for manual testing.
#
# Each instance gets its own data dir (redb file) and iroh port via env vars
# (see crates/config/src/lib.rs for the ORCHESTER_* overrides). There is no
# join/dial CLI yet (see PLAN.md), so the two daemons will each listen but
# not connect to one another until that lands.

dev_dir := justfile_directory() / ".dev"

node1_env := "ORCHESTER_REDB_PATH=" + dev_dir + "/node1/data.db" + " ORCHESTER_IROH_PORT=11204" + " ORCHESTER_DATA_DIR=" + dev_dir + "/node1"
node2_env := "ORCHESTER_REDB_PATH=" + dev_dir + "/node2/data.db" + " ORCHESTER_IROH_PORT=11205" + " ORCHESTER_DATA_DIR=" + dev_dir + "/node2"

# Build once so both instances share the same binary.
build:
    cargo build -p orchester

# Initialize node 1's data dir. Pass a pubkey path, e.g.: just init-1 ~/.ssh/id_ed25519.pub
init-1 pubkey="":
    mkdir -p {{dev_dir}}/node1
    env {{node1_env}} cargo run -p orchester -- init {{ if pubkey != "" { "--pubkey " + pubkey } else { "" } }}

# Initialize node 2's data dir. Pass a pubkey path, e.g.: just init-2 ~/.ssh/id_ed25519.pub
init-2 pubkey="":
    mkdir -p {{dev_dir}}/node2
    env {{node2_env}} cargo run -p orchester -- init {{ if pubkey != "" { "--pubkey " + pubkey } else { "" } }}

# Run node 1's daemon (foreground).
daemon-1:
    env {{node1_env}} cargo run -p orchester -- daemon

# Run node 2's daemon (foreground).
daemon-2:
    env {{node2_env}} cargo run -p orchester -- daemon

# Wipe both instances' local state.
clean:
    rm -rf {{dev_dir}}
