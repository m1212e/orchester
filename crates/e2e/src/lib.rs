//! Harness of the end-to-end tests: a cluster of orchester nodes in Docker
//! containers, set up from an admin container over SSH the way an admin sets
//! up real machines. See `docker/compose.yaml`; `just e2e` runs the tests.

use std::cell::RefCell;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const COMPOSE_FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/docker/compose.yaml");
/// The machines of a cluster across NAT (D2.5): see `docker/nat.yaml`.
const NAT_COMPOSE_FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/docker/nat.yaml");
/// The port every node listens on; each has its own network address.
pub const IROH_PORT: u16 = 11204;
/// How long [`eventually`] waits for the cluster to get somewhere.
const PATIENCE: Duration = Duration::from_secs(30);

/// What a command run on a machine printed, and whether it succeeded.
#[derive(Debug)]
pub struct Output {
    pub stdout: String,
    pub stderr: String,
    pub success: bool,
    /// `None` if a signal ended it.
    pub code: Option<i32>,
}

impl Output {
    /// The command's stdout. Panics with what it said if it failed.
    #[track_caller]
    pub fn expect_success(self) -> String {
        assert!(
            self.success,
            "the command failed:\n{}\n{}",
            self.stdout, self.stderr
        );
        self.stdout
    }

    /// The command's stderr. Panics if it succeeded.
    #[track_caller]
    pub fn expect_failure(self) -> String {
        assert!(!self.success, "the command succeeded:\n{}", self.stdout);
        self.stderr
    }
}

/// The machines of one test: `admin`, and `node1`, `node2`, … which are not
/// part of a cluster until the test sets them up. Stopped and wiped when
/// dropped, unless `ORCHESTER_E2E_KEEP` is set.
pub struct Cluster {
    project: String,
    file: &'static str,
    /// The machines [`Cluster::partition`] cut off, until [`Cluster::heal`].
    cut_off: RefCell<Vec<usize>>,
}

impl Cluster {
    /// Starts the admin's machine and the given number of machines, at most
    /// four, once the registry they pull test images from is healthy and
    /// holds `registry:5000/orchester-test:1`. `name` tells the clusters of
    /// tests running side by side apart.
    pub fn start(name: &str, nodes: usize) -> Self {
        let machines: Vec<String> = std::iter::once("registry".to_string())
            .chain((1..=nodes).map(machine))
            .collect();
        Self::start_from(COMPOSE_FILE, name, &machines)
    }

    /// Starts the machines of a cluster across NAT: `node1` on the public
    /// network, configured to run the member relay; `node2` and `node3`
    /// each behind its own masquerading router (see `docker/nat.yaml`).
    pub fn start_behind_nat(name: &str) -> Self {
        let machines = ["router2", "router3", "node1", "node2", "node3"].map(String::from);
        Self::start_from(NAT_COMPOSE_FILE, name, &machines)
    }

    fn start_from(file: &'static str, name: &str, machines: &[String]) -> Self {
        let cluster = Self {
            project: format!("orchester-e2e-{name}"),
            file,
            cut_off: RefCell::new(Vec::new()),
        };
        // What an interrupted run may have left behind.
        cluster.compose(&["down", "--volumes"], None);

        let mut up = vec!["up", "--detach", "--wait", "admin"];
        up.extend(machines.iter().map(String::as_str));
        let started = cluster.compose(&up, None);
        assert!(
            started.success,
            "could not start the machines; did `just e2e-build` run?\n{}",
            started.stderr
        );

        cluster
    }

    /// Starts `vault:5000`, a registry that asks for a password (`e2e`,
    /// `e2e-password`) and holds `team/app:1`.
    pub fn start_private_registry(&self) {
        self.compose(&["up", "--detach", "--wait", "vault"], None)
            .expect_success();
        self.compose(&["run", "--rm", "vault-seed"], None)
            .expect_success();
    }

    /// Puts `registry:5000/caddy:2` into the registry.
    pub fn push_caddy(&self) {
        self.compose(&["run", "--rm", "caddy-seed"], None)
            .expect_success();
    }

    /// Runs orchester on the admin's machine, with the root key in its SSH
    /// agent.
    pub fn admin(&self, args: &[&str]) -> Output {
        self.orchester("admin", args, None)
    }

    /// Runs orchester on the machine `nodeN`.
    pub fn node(&self, n: usize, args: &[&str]) -> Output {
        self.orchester(&machine(n), args, None)
    }

    /// Runs orchester on the machine `nodeN` with the given text on stdin.
    pub fn node_with_stdin(&self, n: usize, args: &[&str], stdin: &str) -> Output {
        self.orchester(&machine(n), args, Some(stdin))
    }

    /// Runs any command on a machine.
    pub fn exec(&self, machine: &str, command: &[&str], stdin: Option<&str>) -> Output {
        let mut args = vec!["exec", "--no-TTY", machine];
        args.extend(command);
        self.compose(&args, stdin)
    }

    /// The id of the node on the machine `nodeN`. A machine that is not a
    /// node yet gets its id here, as it does before it joins.
    #[track_caller]
    pub fn node_id(&self, n: usize) -> String {
        self.node_info(n, "node_id")
            .expect("`orchester id` prints the node id")
    }

    /// The id of the cluster the machine `nodeN` is part of, if any.
    #[track_caller]
    pub fn cluster_id(&self, n: usize) -> Option<String> {
        self.node_info(n, "cluster_id")
    }

    /// Makes the machine `node1` the first node of a new cluster and returns
    /// its id.
    #[track_caller]
    pub fn init(&self) -> String {
        self.admin(&["init", "node1"]).expect_success();
        self.node_id(1)
    }

    /// Joins the machine `nodeN` to the cluster over SSH and returns its id.
    #[track_caller]
    pub fn join(&self, n: usize) -> String {
        self.admin(&["join", &machine(n)]).expect_success();
        self.node_id(n)
    }

    /// The cluster file on the admin's machine.
    #[track_caller]
    pub fn cluster_file(&self) -> String {
        self.exec("admin", &["cat", "/root/.orchester/cluster.toml"], None)
            .expect_success()
    }

    /// What the daemon on the machine `nodeN` logged so far.
    pub fn daemon_log(&self, n: usize) -> String {
        let logs = self.compose(&["logs", "--no-log-prefix", &machine(n)], None);
        logs.stdout + &logs.stderr
    }

    /// Waits until the daemon on the machine `nodeN` logged the given text.
    #[track_caller]
    pub fn eventually_logs(&self, n: usize, text: &str) {
        eventually(&format!("node{n} logs `{text}`"), || {
            self.daemon_log(n).contains(text)
        });
    }

    /// What the daemon on the machine `nodeN` lists as the members of the
    /// cluster, or nothing while it does not answer yet.
    fn listed_by(&self, n: usize) -> String {
        let nodes = self.node(n, &["nodes", "--local"]);
        if nodes.success {
            nodes.stdout
        } else {
            String::new()
        }
    }

    /// Waits until the daemon on the machine `nodeN` lists the node.
    #[track_caller]
    pub fn eventually_lists(&self, n: usize, node_id: &str) {
        eventually(&format!("node{n} lists {node_id}"), || {
            self.listed_by(n).contains(node_id)
        });
    }

    /// Waits until the daemon on the machine `nodeN` answers and no longer
    /// lists the node.
    #[track_caller]
    pub fn eventually_drops(&self, n: usize, node_id: &str) {
        eventually(&format!("node{n} drops {node_id}"), || {
            let listed = self.listed_by(n);
            !listed.is_empty() && !listed.contains(node_id)
        });
    }

    /// Stops the machine `nodeN` the way a shutdown does and starts it
    /// again, with its state kept.
    #[track_caller]
    pub fn restart(&self, n: usize) {
        let restarted = self.compose(&["restart", &machine(n)], None);
        assert!(restarted.success, "{}", restarted.stderr);
    }

    /// Stops the machine `nodeN` the way a shutdown does, with its state
    /// kept.
    #[track_caller]
    pub fn stop(&self, n: usize) {
        let stopped = self.compose(&["stop", &machine(n)], None);
        assert!(stopped.success, "{}", stopped.stderr);
    }

    /// Starts the machine `nodeN` again after [`Cluster::stop`], and waits
    /// (up to a minute) until its healthcheck passes and its daemon
    /// answers. The node entrypoint starts the daemon on boot.
    #[track_caller]
    pub fn start_machine(&self, n: usize) {
        let started = self.compose(&["start", &machine(n)], None);
        assert!(started.success, "{}", started.stderr);
        eventually_within(
            Duration::from_secs(60),
            &format!("node{n} is healthy and its daemon answers"),
            || {
                let health = self.compose(&["ps", "--format", "{{.Health}}", &machine(n)], None);
                health.success
                    && health.stdout.trim() == "healthy"
                    && self.node(n, &["nodes", "--local"]).success
            },
        );
    }

    /// Cuts the machines `alone` off the cluster's network: each is
    /// disconnected from the compose project's default network. The
    /// admin's machine stays on it and reaches the other side; commands run
    /// on a cut-off machine with [`Cluster::node`], which does not use the
    /// network.
    #[track_caller]
    pub fn partition(&self, alone: &[usize]) {
        for &n in alone {
            let cut = self.docker(&["network", "disconnect", &self.network(), &self.container(n)]);
            assert!(cut.success, "{}", cut.stderr);
            self.cut_off.borrow_mut().push(n);
        }
    }

    /// Reconnects every machine [`Cluster::partition`] cut off.
    #[track_caller]
    pub fn heal(&self) {
        let cut_off = std::mem::take(&mut *self.cut_off.borrow_mut());
        for n in cut_off {
            let healed = self.reconnect(n);
            assert!(healed.success, "{}", healed.stderr);
        }
    }

    /// Connects the machine `nodeN` to the default network again, under
    /// its own name.
    fn reconnect(&self, n: usize) -> Output {
        self.docker(&[
            "network",
            "connect",
            "--alias",
            &machine(n),
            &self.network(),
            &self.container(n),
        ])
    }

    /// The compose project's default network.
    fn network(&self) -> String {
        format!("{}_default", self.project)
    }

    /// The Docker container of the machine `nodeN`.
    fn container(&self, n: usize) -> String {
        format!("{}-{}-1", self.project, machine(n))
    }

    /// The network namespaces on the machine `nodeN` (`ip netns list`),
    /// by name.
    #[track_caller]
    pub fn netns(&self, n: usize) -> Vec<String> {
        self.exec(&machine(n), &["ip", "netns", "list"], None)
            .expect_success()
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .map(str::to_owned)
            .collect()
    }

    /// Runs `command` on the machine `nodeN` inside the network namespace
    /// `netns` (`nsenter --net`).
    pub fn in_netns(&self, n: usize, netns: &str, command: &[&str]) -> Output {
        let path = format!("--net=/run/netns/{netns}");
        let mut args = vec!["nsenter", path.as_str()];
        args.extend(command);
        self.exec(&machine(n), &args, None)
    }

    #[track_caller]
    fn node_info(&self, n: usize, key: &str) -> Option<String> {
        let info = self.node(n, &["id"]).expect_success();
        info.lines()
            .filter_map(|line| line.split_once('='))
            .find(|(k, _)| *k == key)
            .map(|(_, value)| value.to_owned())
    }

    fn orchester(&self, machine: &str, args: &[&str], stdin: Option<&str>) -> Output {
        let mut command = vec!["orchester"];
        command.extend(args);
        self.exec(machine, &command, stdin)
    }

    fn compose(&self, args: &[&str], stdin: Option<&str>) -> Output {
        let mut command = vec!["compose", "--file", self.file, "--project-name"];
        command.push(&self.project);
        command.extend(args);
        self.run_docker(&command, stdin)
    }

    fn docker(&self, args: &[&str]) -> Output {
        self.run_docker(args, None)
    }

    fn run_docker(&self, args: &[&str], stdin: Option<&str>) -> Output {
        let mut child = Command::new("docker")
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("docker should be installed");

        if let Some(input) = stdin {
            // Dropping the handle closes the pipe so the command sees EOF.
            let mut pipe = child.stdin.take().expect("stdin is piped");
            pipe.write_all(input.as_bytes())
                .expect("the command should read its stdin");
        }

        let output = child.wait_with_output().expect("docker compose should run");
        Output {
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            success: output.status.success(),
            code: output.status.code(),
        }
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        // Heal a partition first, so `down` finds every machine where
        // compose put it.
        let cut_off = std::mem::take(&mut *self.cut_off.borrow_mut());
        for n in cut_off {
            let _ = self.reconnect(n);
        }
        if std::thread::panicking() {
            let logs = self.compose(&["logs"], None);
            eprintln!("--- machines of {} ---\n{}", self.project, logs.stdout);
        }
        if std::env::var_os("ORCHESTER_E2E_KEEP").is_some() {
            eprintln!("keeping the machines of {}", self.project);
            return;
        }
        // Stopping lets the daemons shut down cleanly, which is when they
        // write their coverage.
        self.compose(&["down", "--volumes"], None);
    }
}

/// The compose service of the machine `nodeN`, which is also its host name.
fn machine(n: usize) -> String {
    format!("node{n}")
}

/// A node as the `--peer` of a join: how another machine reaches it.
pub fn peer(node_id: &str, n: usize) -> String {
    format!("{node_id}@{}:{IROH_PORT}", machine(n))
}

/// Waits until the condition holds. Panics if it does not within half a
/// minute.
#[track_caller]
pub fn eventually(what: &str, condition: impl FnMut() -> bool) {
    eventually_within(PATIENCE, what, condition);
}

/// Waits until the condition holds. Panics if it does not within
/// `patience`.
#[track_caller]
pub fn eventually_within(patience: Duration, what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + patience;
    while !condition() {
        assert!(Instant::now() < deadline, "gave up waiting until {what}");
        std::thread::sleep(Duration::from_millis(250));
    }
}
