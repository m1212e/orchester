use anyhow::Context;
use clap::Args;
use ssh_key::PublicKey;
use std::ffi::OsString;
use std::fs::Permissions;
use std::io::{IsTerminal, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use daemon::node_info::NodeInfo;
use state::OpHash;

use crate::join::Peer;
use crate::known_nodes::KnownNodes;
use crate::op;

/// Names a mirror of the releases, for this command and the install script.
pub const RELEASES_VARIABLE: &str = "ORCHESTER_RELEASES";

/// Which node a command talks to.
#[derive(Args, Debug, Clone)]
pub struct TargetArgs {
    #[arg(
        long,
        conflicts_with = "via",
        help = "Ask the daemon on this machine, which must be a node of the cluster"
    )]
    pub local: bool,
    #[arg(
        long,
        value_name = "[USER@]HOST",
        help = "The node to ask, reached over SSH [default: the nodes in the cluster file]"
    )]
    pub via: Option<String>,
    #[arg(
        long,
        conflicts_with_all = ["local", "via"],
        help = "Reach the nodes in the cluster file over iroh instead of SSH"
    )]
    pub iroh: bool,
    #[command(flatten)]
    pub remote: RemoteArgs,
}

/// Runs `action` on the first node that answers: the one given with --via,
/// else each node in the cluster file. `except` is a node id to leave out.
pub fn on_any_node<T>(
    target: &TargetArgs,
    known: &KnownNodes,
    except: Option<&str>,
    action: impl Fn(&Remote) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    if target.iroh {
        anyhow::bail!("This command does not work over --iroh yet. Use --via or --local.");
    }
    let targets: Vec<String> = match &target.via {
        Some(via) => vec![via.clone()],
        None => known
            .nodes
            .iter()
            .filter(|node| Some(node.node_id.as_str()) != except)
            .filter_map(|node| node.ssh.clone())
            .collect(),
    };
    if targets.is_empty() {
        anyhow::bail!("No node to ask is known. Pass one with --via.");
    }

    for target_name in &targets {
        match Remote::new(target_name, &target.remote).and_then(|remote| action(&remote)) {
            Ok(result) => return Ok(result),
            Err(e) => eprintln!("Could not reach {target_name}: {e:#}"),
        }
    }
    anyhow::bail!("None of the nodes could be asked.")
}

/// How orchester is run on a machine reached over SSH.
#[derive(Args, Debug, Clone)]
#[command(next_help_heading = "Remote machine")]
pub struct RemoteArgs {
    #[arg(
        long,
        env = "ORCHESTER_REMOTE_BIN",
        default_value = "orchester",
        help = "The orchester binary to run on the remote machine, if it is not on the PATH of SSH sessions"
    )]
    pub remote_bin: String,
    #[arg(
        long,
        env = "ORCHESTER_SSH",
        default_value = "ssh",
        help = "The ssh client to run"
    )]
    pub ssh: OsString,
}

/// A machine reached over SSH, as `[user@]host`, with orchester installed.
pub struct Remote {
    target: String,
    bin: String,
    ssh: OsString,
}

impl Remote {
    pub fn new(target: &str, args: &RemoteArgs) -> anyhow::Result<Self> {
        // ssh would read a leading dash as one of its own options.
        if target.is_empty() || target.starts_with('-') {
            anyhow::bail!("Invalid SSH target `{target}`. Expected [user@]host.");
        }

        Ok(Self {
            target: target.to_owned(),
            bin: args.remote_bin.clone(),
            ssh: args.ssh.clone(),
        })
    }

    /// Sends any control request to the daemon on the remote machine.
    pub fn ask(&self, request: &types::ControlRequest) -> anyhow::Result<types::ControlResponse> {
        let command = format!("{} op ask --local", self.bin);
        let answer = self.run(&command, Some(&op::encode_hex(request)))?;
        op::decode_hex(&answer, "answer")
    }

    /// The command that opens a session with a container there and carries
    /// it on its input and output.
    pub fn session_command(&self) -> tokio::process::Command {
        let command = self.command(&format!("{} session", self.bin));
        let mut command = tokio::process::Command::from(command);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    /// Whether orchester is there.
    pub fn has_orchester(&self) -> anyhow::Result<bool> {
        let probe = format!("command -v {} >/dev/null && echo yes || echo no", self.bin);
        Ok(self.run(&probe, None)?.trim() == "yes")
    }

    /// The processor of the machine, as Rust's targets name it.
    pub fn processor(&self) -> anyhow::Result<String> {
        Ok(match self.run("uname -m", None)?.trim() {
            "arm64" => "aarch64".to_owned(),
            "amd64" => "x86_64".to_owned(),
            other => other.to_owned(),
        })
    }

    /// Runs the install script there: for `what` (`--node` or `--helper`),
    /// with `binary` or the release `version`.
    pub fn install(
        &self,
        script: &str,
        what: &str,
        binary: Option<&Path>,
        version: &str,
    ) -> anyhow::Result<()> {
        // Only this user may change what root will run.
        let directory = self.run("mktemp -d", None)?.trim().to_owned();
        anyhow::ensure!(
            directory.starts_with('/') && !directory.contains(['\'', '\n']),
            "Unexpected answer to mktemp: `{directory}`"
        );
        let installed = || {
            self.run(&format!("cat > '{directory}/install.sh'"), Some(script))?;
            let which = match binary {
                Some(binary) => {
                    self.upload(binary, &format!("cat > '{directory}/orchester'"))?;
                    format!("--binary '{directory}/orchester'")
                }
                None => format!("--version '{version}'"),
            };
            let from = match std::env::var(RELEASES_VARIABLE) {
                Ok(from) => {
                    anyhow::ensure!(
                        !from.contains('\''),
                        "Invalid {RELEASES_VARIABLE}: `{from}`"
                    );
                    format!("{RELEASES_VARIABLE}='{from}' ")
                }
                Err(_) => String::new(),
            };
            // sudo may ask for a password.
            let asks = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
            let mut ssh = self.ssh(asks);
            ssh.arg(format!("{from}sh '{directory}/install.sh' {what} {which}"));
            let status = ssh.status().context("Failed to run ssh")?;
            anyhow::ensure!(
                status.success(),
                "Could not install orchester on {}",
                self.target
            );
            Ok(())
        };
        let result = installed();
        let _ = self.run(&format!("rm -rf '{directory}'"), None);
        result
    }

    /// Runs `command` with `file` as its input and returns its output.
    fn upload(&self, file: &Path, command: &str) -> anyhow::Result<String> {
        let input =
            std::fs::File::open(file).with_context(|| format!("Cannot read {}", file.display()))?;
        let output = self
            .command(command)
            .stdin(Stdio::from(input))
            .stdout(Stdio::piped())
            .output()
            .context("Failed to run ssh")?;
        if !output.status.success() {
            anyhow::bail!(
                "`{command}` on {} failed with {}",
                self.target,
                output.status
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Asks the remote node for its id.
    pub fn node_info(&self) -> anyhow::Result<NodeInfo> {
        NodeInfo::parse(&self.run(&format!("{} id", self.bin), None)?)
    }

    /// Initializes a cluster on the remote machine with the given root key
    /// and returns the new node's id.
    pub fn init(&self, root_key: &PublicKey) -> anyhow::Result<NodeInfo> {
        let command = format!("{} init --pubkey -", self.bin);
        NodeInfo::parse(&self.run(&command, Some(&root_key.to_openssh()?))?)
    }

    /// The target as given, `[user@]host` or an SSH alias.
    pub fn target(&self) -> &str {
        &self.target
    }

    /// Removes a node from the cluster through the node on the remote
    /// machine, with a removal signed by the root key.
    pub fn remove_node(&self, node_id: &iroh::PublicKey, removal: &str) -> anyhow::Result<()> {
        let command = format!(
            "{} node remove --local {node_id} --removal-file -",
            self.bin
        );
        self.run(&command, Some(removal))?;
        Ok(())
    }

    /// Asks the remote node to wake `node` (D14.5).
    pub fn wake_node(&self, node: &iroh::PublicKey) -> anyhow::Result<()> {
        self.run(&format!("{} node wake --local {node}", self.bin), None)?;
        Ok(())
    }

    /// Hands the remote node a signed sleep request, hex-encoded (D14.5).
    pub fn sleep_node(&self, node: &iroh::PublicKey, statement: &str) -> anyhow::Result<()> {
        let command = format!("{} node sleep --local {node} --statement-file -", self.bin);
        self.run(&command, Some(statement))?;
        Ok(())
    }

    /// Hands the remote node a signed reset request, hex-encoded (D19.10).
    pub fn reset_node(&self, node: &iroh::PublicKey, statement: &str) -> anyhow::Result<()> {
        let command = format!("{} node reset --local {node} --statement-file -", self.bin);
        self.run(&command, Some(statement))?;
        Ok(())
    }

    /// Asks the remote node for the members of the cluster, as text.
    pub fn nodes(&self) -> anyhow::Result<String> {
        self.run(&format!("{} nodes --local", self.bin), None)
    }

    /// Asks the remote node what a root rotation needs.
    pub fn root_state(&self) -> anyhow::Result<op::RootState> {
        op::RootState::parse(&self.run(&format!("{} op root --local", self.bin), None)?)
    }

    /// Hands an encoded root rotation to the remote node and returns its
    /// sequence.
    pub fn store_rotation(&self, encoded: &str) -> anyhow::Result<u64> {
        let command = format!("{} root-key store --local --rotation-file -", self.bin);
        let output = self.run(&command, Some(encoded))?;
        output
            .trim()
            .parse()
            .with_context(|| format!("Unexpected answer: `{}`", output.trim()))
    }

    /// Asks the remote node what a revocation of the key `name` names.
    pub fn revocation(&self, name: &str) -> anyhow::Result<op::Revocation> {
        let command = format!("{} op revocation --local '{name}'", self.bin);
        op::Revocation::parse(&self.run(&command, None)?)
    }

    /// Asks the remote node for the delegated keys, as text.
    pub fn keys(&self) -> anyhow::Result<String> {
        self.run(&format!("{} keys list --local", self.bin), None)
    }

    /// Streams `file` into the remote node's blob store and returns the
    /// hash it stored it under (D12.2).
    pub fn add_blob(&self, file: &Path) -> anyhow::Result<[u8; 32]> {
        let stored = self.upload(file, &format!("{} blob add --local --file -", self.bin))?;
        let hash: OpHash = stored.trim().parse()?;
        Ok(hash.0)
    }

    /// Asks the remote node for the published upgrade (D12.2).
    pub fn upgrade(&self) -> anyhow::Result<Option<types::UpgradeEntry>> {
        op::decode_upgrade(&self.run(&format!("{} op upgrade --local", self.bin), None)?)
    }

    /// Asks the remote node for the machines that wait for approval (D19.4).
    pub fn pending_nodes(&self) -> anyhow::Result<Vec<types::PendingEntry>> {
        let text = self.run(&format!("{} op pending-nodes --local", self.bin), None)?;
        op::decode_hex(&text, "list of waiting machines")
    }

    /// Hands the remote node the join token of an approved machine (D19.4).
    pub fn admit_node(&self, token: &str) -> anyhow::Result<()> {
        let command = format!("{} op admit-node --local --token-file -", self.bin);
        self.run(&command, Some(token))?;
        Ok(())
    }

    /// Asks the remote node for the members with their liveness (D19.4).
    pub fn node_status(&self) -> anyhow::Result<Vec<types::NodeStatusEntry>> {
        let text = self.run(&format!("{} op node-status --local", self.bin), None)?;
        op::decode_hex(&text, "list of members")
    }

    /// Asks the remote node how orchester-os updates itself (D19.8).
    pub fn os_updates(&self) -> anyhow::Result<types::OsUpdateStatus> {
        let text = self.run(&format!("{} op os-updates --local", self.bin), None)?;
        op::decode_hex(&text, "update status")
    }

    /// Asks the remote node for the members' version reports (D12.4).
    pub fn upgrade_status(&self) -> anyhow::Result<Vec<types::VersionEntry>> {
        let text = self.run(&format!("{} op upgrade-status --local", self.bin), None)?;
        op::decode_hex(&text, "version list")
    }

    /// Asks the remote node for the applied cluster config, as text
    /// (D14.3).
    pub fn cluster_show(&self) -> anyhow::Result<String> {
        self.run(&format!("{} cluster show --local", self.bin), None)
    }

    /// Asks the remote node for the secrets in `scope`, as text.
    pub fn secrets_list(&self, scope: Option<&types::SpacePath>) -> anyhow::Result<String> {
        let scope = scope.map_or_else(String::new, |scope| format!(" {scope}"));
        self.run(&format!("{} secrets list --local{scope}", self.bin), None)
    }

    /// Asks the remote node how a container is pinned, as text.
    pub fn pin_show(&self, container: &types::ContainerPath) -> anyhow::Result<String> {
        self.run(&format!("{} pin show --local {container}", self.bin), None)
    }

    /// Joins the remote machine to the cluster through one of the given
    /// peers and returns the new node's id.
    pub fn join(&self, token: &str, peers: &[Peer]) -> anyhow::Result<NodeInfo> {
        // Peers only hold host name characters, but an IPv6 address comes in
        // brackets, which the shell would expand.
        let peer_args: String = peers
            .iter()
            .map(|peer| format!(" --peer '{peer}'"))
            .collect();
        let command = format!("{} join --token-file -{peer_args}", self.bin);
        NodeInfo::parse(&self.run(&command, Some(token))?)
    }

    /// The host name ssh connects to for this target, with the user's SSH
    /// config (aliases) applied.
    pub fn host(&self) -> String {
        let configured = Command::new(&self.ssh)
            .args(["-G", "--", &self.target])
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .find_map(|line| line.strip_prefix("hostname ").map(str::to_owned))
            });

        configured.unwrap_or_else(|| host_of(&self.target).to_owned())
    }

    /// The ssh that runs `command` in the remote shell.
    fn command(&self, command: &str) -> Command {
        let mut ssh = self.ssh(false);
        ssh.arg(command);
        ssh
    }

    /// The ssh to the machine, without a command yet.
    fn ssh(&self, terminal: bool) -> Command {
        let mut ssh = Command::new(&self.ssh);
        if terminal {
            ssh.arg("-t");
        }
        // Another program than OpenSSH may not know its options.
        if self.ssh == "ssh"
            && let Some(sockets) = shared_connections()
        {
            ssh.args(["-o", "ControlMaster=auto", "-o", "ControlPersist=60"])
                // A connection to a machine that is gone must not be used
                // for long.
                .args(["-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=2"])
                .arg("-o")
                .arg(format!("ControlPath={}/%C", sockets.display()));
        }
        ssh.args(["--", &self.target]);
        ssh
    }

    /// Runs a command in the remote shell and returns its stdout. The
    /// remote's stderr goes to our own.
    fn run(&self, command: &str, stdin: Option<&str>) -> anyhow::Result<String> {
        let mut child = self
            .command(command)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .spawn()
            .context("Failed to run ssh")?;

        if let Some(input) = stdin {
            // Dropping the handle closes the pipe so the remote sees EOF.
            let mut pipe = child.stdin.take().expect("stdin is piped");
            pipe.write_all(input.as_bytes())?;
        }

        let output = child.wait_with_output()?;
        if !output.status.success() {
            anyhow::bail!(
                "`{command}` on {} failed with {}",
                self.target,
                output.status
            );
        }

        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

/// The directory with the sockets through which one SSH connection carries
/// many commands: a command asks a node several times, and each connection
/// of its own would take a while. `None` where that does not work.
fn shared_connections() -> Option<PathBuf> {
    // What ssh adds to the directory: a hash, and a suffix while it connects.
    const NAME: usize = 1 + 40 + 1 + 16;
    // The longest path of a socket, on macOS.
    const LONGEST: usize = 103;

    let directory = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(runtime) => PathBuf::from(runtime).join("orchester-ssh"),
        None => dirs::home_dir()?.join(".orchester/ssh"),
    };
    let text = directory.to_str()?;
    // ssh would expand these.
    if text.len() + NAME > LONGEST || text.contains(['%', '$', '"', ' ']) {
        return None;
    }
    std::fs::create_dir_all(&directory).ok()?;
    // Whoever can open a socket can run commands on the machine.
    std::fs::set_permissions(&directory, Permissions::from_mode(0o700)).ok()?;
    Some(directory)
}

fn host_of(target: &str) -> &str {
    target.rsplit_once('@').map_or(target, |(_, host)| host)
}

#[cfg(test)]
mod tests {
    use super::{Remote, RemoteArgs, TargetArgs, host_of};
    use clap::Parser;

    #[derive(Parser, Debug)]
    struct Cli {
        #[command(flatten)]
        target: TargetArgs,
    }

    #[test]
    fn iroh_conflicts_with_local_and_via() {
        let parsed = Cli::try_parse_from(["orchester", "--iroh"]).unwrap();
        assert!(parsed.target.iroh);
        assert!(!parsed.target.local);

        assert!(Cli::try_parse_from(["orchester", "--iroh", "--local"]).is_err());
        assert!(Cli::try_parse_from(["orchester", "--iroh", "--via", "node1"]).is_err());
    }

    fn args() -> RemoteArgs {
        RemoteArgs {
            remote_bin: "orchester".into(),
            ssh: "ssh".into(),
        }
    }

    #[test]
    fn rejects_targets_ssh_would_read_as_options() {
        assert!(Remote::new("-oProxyCommand=evil", &args()).is_err());
        assert!(Remote::new("", &args()).is_err());
    }

    #[test]
    fn host_of_strips_the_user() {
        assert_eq!(host_of("admin@server1"), "server1");
        assert_eq!(host_of("server1"), "server1");
    }
}
