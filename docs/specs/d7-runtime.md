# D7 — Privileged helper and the containerd runtime

`orchester.md` §16. Depends on Q14, Q15, Q19. The helper is built first
(§23: "Build the helper skeleton first"); D6 adds its network requests.

The daemon stays an unprivileged user service. `orchester helper` runs as
root, owns the containerd client, and builds every OCI spec itself from a
validated request, so the daemon user can never ask for more than a
container orchestrator needs.

---

## S3

**Spike: `containerd-client` against containerd 2.x.**

Questions to answer in `docs/specs/findings/S3.md`:

1. Which `containerd-client` version works with the current tonic/prost and containerd 2.x (and 1.7)? Name versions.
2. The exact call sequence to pull an image (transfer service or content/images API), create a container with a runtime spec in a given namespace, create and start its task, stop it (SIGTERM, then SIGKILL after a timeout), delete task and container, read its status, and stream its stdout/stderr (FIFO paths or a log file). Which of these need the `oci-spec` crate?
3. How a task's network namespace is set (a netns path in the OCI spec's `linux.namespaces`), so D6 can hand one over.
4. Does it work inside a privileged Docker container with containerd and runc installed (the e2e machine of D7.2)?

Proof: a scratch crate `spikes/s3/` (not a workspace member) and a Dockerfile; paste commands and output into the findings file. `done_when` checks the file exists.

---

## D7.1

**The helper skeleton: install, socket, peer check, version.**

Steps:

1. New crate `crates/helper` (workspace member, library), dependencies `tokio`, `serde`, `postcard`, `anyhow`, `tracing`, `nix` (feature `socket`, `user`) for `SO_PEERCRED`.
   - `protocol.rs`: `pub enum HelperRequest { Version }`, `pub enum HelperResponse { Version { version: String }, Error { message: String } }`. Both only grow at the end. One request, one response per connection, postcard, at most 1 MiB, like the control socket. (`Logs` in D7.3 streams.)
   - `config.rs`: `/etc/orchester/helper.toml` → `HelperConfig { user: String, uid: u32, root_key: String }`.
   - `server.rs`: `pub async fn serve(socket: &Path, config: HelperConfig, handler: impl Handler) -> anyhow::Result<()>`; creates the socket's directory (`/run/orchester/` in production, 0755) and the socket (0660); when running as root it sets owner root and group = the configured user's primary group (`chown` only as root; tests run unprivileged and skip it, so `serve` takes the socket path and the tests use a temp dir); for each connection, reads the peer's uid with `SO_PEERCRED` and closes the connection unless it equals `config.uid` (log `warn`); 5 s read timeout.
   - `client.rs`: `pub async fn request(socket: &Path, &HelperRequest) -> anyhow::Result<HelperResponse>`.
2. `crates/orchester/src/helper.rs`: `orchester helper` (hidden; runs the service; refuses to run unless uid 0: "orchester helper must run as root"), `orchester helper install --user <name>` (root only: writes `helper.toml`, `/etc/systemd/system/orchester-helper.service` with `ExecStart=<this binary> helper`, `Restart=always`, then `systemctl daemon-reload` and `systemctl enable --now orchester-helper`), `orchester helper check` (as the daemon user: asks `Version` and prints `Helper {version} is reachable`).
3. `orchester init` and `orchester join` on the machine (not the SSH side): after registering the user service, try `sudo -n <this binary> helper install --user $USER`; if that fails, print "Run `sudo orchester helper install --user {user}` on this machine to let orchester run containers." and continue.

Tests (write first):

- `server::tests::answers_version_to_the_configured_uid` — socket in a temp dir, `uid` = the test process's uid; `Version` answers the crate version.
- `server::tests::refuses_a_peer_with_another_uid` — `uid` = test uid + 1; the connection closes without a response.
- `protocol::tests::requests_survive_a_postcard_round_trip`.

---

## D7.2

**e2e machines with containerd and a local registry.**

Steps (all in `crates/e2e/docker/` and `crates/e2e/src/lib.rs`; no `justfile` change):

1. The `machine` image installs `containerd` and `runc` (Debian packages); node services run `privileged: true` with a `tmpfs` at `/run`, and the node entrypoint starts `containerd` before sshd and runs the helper (`orchester helper`) the way the systemctl stand-in runs the user unit — a second unit file `/etc/systemd/system/orchester-helper.service` written by `helper install`; extend the `systemctl` stand-in to start system units on `enable --now`.
2. A `registry` service (`registry:2` image, or `distribution` from Debian) and a one-shot build stage that pushes a test image `registry:5000/orchester-test:1` built `FROM scratch` with a static busybox (`busybox-static` package) and `CMD ["busybox", "httpd", "-f", "-p", "8080"]`. containerd on the nodes trusts `registry:5000` over plain HTTP (`/etc/containerd/certs.d/registry:5000/hosts.toml`).
3. `Cluster::start` waits for the registry to be healthy.

Tests (write first, e2e `crates/e2e/tests/runtime.rs`):

- `helper_check_reaches_the_helper_on_a_joined_node` — init node1; `orchester helper check` on node1 prints "is reachable".

---

## D7.3

**Container requests: the helper builds the OCI spec.**

Steps:

1. `cargo add -p helper containerd-client oci-spec` (versions from S3). Append to `HelperRequest` in this order: `PullImage { image: String }`, `CreateContainer { id: HelperContainerId, spec: HelperContainerSpec }`, `Start { id }`, `Stop { id, timeout_secs: u32 }`, `Delete { id }`, `Status { id }`, `Logs { id }`; to `HelperResponse`: `Done`, `Status { status: types::ContainerStatus }`, `LogLine { line: String }` (a `Logs` connection gets many `LogLine`s, then `Done`).
   ```rust
   pub struct HelperContainerId { pub space: SpacePath, pub name: String, pub replica: u32 }   // namespace "orchester-" + space with '/' → '.'; containerd id "<name>-<replica>"
   pub struct HelperContainerSpec { pub image: String, pub command: Option<Vec<String>>, pub env: BTreeMap<String, String>, pub memory_mb: Option<u64>, pub cpu_millicores: Option<u32>, pub netns: Option<PathBuf> /* D6 */, pub resolv_conf: Option<String> /* D11 */ }
   ```
   `command` is `ContainerSpec::command` (D3.1, Q20): when set, it replaces the image's entrypoint and cmd as the process args.

2. `oci.rs`: `pub fn runtime_spec(id: &HelperContainerId, spec: &HelperContainerSpec, image_config: &ImageConfig) -> anyhow::Result<oci_spec::runtime::Spec>` — pure: the image's entrypoint/cmd (or `spec.command` instead of both, when set), workdir and user, the env (image env overlaid by `spec.env`), default Linux namespaces (pid, ipc, uts, mount, network), no extra mounts beyond the runtime defaults (`/proc`, `/dev`, `/sys` read-only, `/dev/shm`), no added capabilities beyond the containerd defaults, `no_new_privileges = true`, memory limit `memory_mb × 2^20`, CPU quota `cpu_millicores × 100` per 100 000 µs period, the netns path when given, and, when `resolv_conf` is given, a read-only bind mount of a helper-written file at `/etc/resolv.conf` (the only mount a request can cause; the content is checked to hold only `nameserver`, `search` and `options` lines). Nothing else from the request can add a mount, a device, a capability or a host namespace.
3. `containerd.rs`: the calls S3 found, in the namespace from the id. Validation before any call: `image` is a plain reference (no whitespace, at most 255 bytes), `command` (when set) has 1–64 arguments of at most 4096 bytes each, env keys match `[A-Za-z_][A-Za-z0-9_]*`, the namespace starts with `orchester-`.
4. The `orchester helper` service handles the new requests.

Tests (write first, `helper` crate):

- `oci::tests::the_spec_has_the_image_command_and_the_env`.
- `oci::tests::a_command_replaces_the_image_entrypoint_and_cmd` — image entrypoint `["/bin/a"]`, cmd `["b"]`, request command `["busybox", "sh", "-c", "echo hi"]`: the process args are exactly the request's.
- `oci::tests::limits_become_cgroup_values`.
- `oci::tests::nothing_in_the_request_adds_a_mount_or_capability` — the spec's mounts and capabilities equal those of a request with an empty env and no limits.
- `containerd::tests::refuses_an_invalid_image_or_env_key` (validation only, no containerd needed).
- e2e `crates/e2e/tests/runtime.rs` `helper_check_runs_the_test_image` — extend `orchester helper check` with `--image <ref>`: pulls the image, runs it for 2 s, reads its status `Running`, stops and deletes it, prints "ran {image}". Run on node1 with `registry:5000/orchester-test:1`.

---

## D7.4

**The daemon runs containers through the helper.**

Steps:

1. New `crates/daemon/src/runtime.rs`: `pub struct HelperRuntime { socket: PathBuf }` implementing `types::ContainerRuntime` by translating to helper requests. `ContainerRuntime::create_container` takes a `&ContainerSpec` today; change the trait (in `types/src/runtime.rs`) to `create_container(&self, id: &ContainerId, spec: &RunSpec)` where `RunSpec { space, name, replica, image, command, env (placeholders already resolved, D13), memory_mb, cpu_millicores, netns, resolv_conf }` — the trait has no implementations but `testkit::MockContainerRuntime`, which is updated with it.
2. `daemon::run_until` gets a variant that takes the runtime: `pub async fn run_until_with(db, config, runtime: Arc<dyn ContainerRuntime>, shutdown)`; `run_until` picks `HelperRuntime` for `Runtime::Containerd`, and fails with "The podman runtime is not supported yet" for `Runtime::Podman` (Q2). `testkit` starts nodes with `MockContainerRuntime`.
3. The runtime goes into the `Node` handle as `Arc<dyn ContainerRuntime>`, so `Node` and the later phases stay non-generic. Today's trait returns `impl Future`, which is not object-safe: change every method to return `futures_core::future::BoxFuture<'_, Result<…, RuntimeError>>` (`futures-core` is already a dependency of `types`; update `MockContainerRuntime` with `Box::pin(async move { … })`). `run_until_with` then takes `Arc<dyn ContainerRuntime>` instead of a generic `R`.

Tests (write first):

- `runtime::tests::helper_runtime_translates_calls` — a fake helper server on a temp socket records requests; `create_container`, `start_container`, `stop_container`, `container_status` produce the expected `HelperRequest`s and results.
- `testkit` `cluster.rs` keeps passing with the mock runtime (no new test).
