use anyhow::Context;
use clap::Args;
use ssh_key::PublicKey;
use std::ffi::OsString;
use std::io::Write;
use std::process::{Command, Stdio};

use daemon::node_info::NodeInfo;
use state::OpHash;
use types::{ObjectKey, OperationStatus};

use crate::join::Peer;
use crate::known_nodes::KnownNodes;
use crate::op;

/// Which node a command talks to.
#[derive(Args, Debug)]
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
#[derive(Args, Debug)]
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

    /// Hands an encoded signed operation to the remote node and returns its
    /// hash.
    pub fn submit_operation(&self, encoded: &str) -> anyhow::Result<OpHash> {
        let command = format!("{} op submit --local --op-file -", self.bin);
        self.run(&command, Some(encoded))?.trim().parse()
    }

    /// Asks the remote node what became of an operation.
    pub fn operation_status(&self, hash: OpHash) -> anyhow::Result<OperationStatus> {
        let command = format!("{} op status --local {hash}", self.bin);
        op::parse_status(&self.run(&command, None)?)
    }

    /// Asks the remote node for an object's `seq` and whether it is live.
    pub fn object_version(&self, object: &ObjectKey) -> anyhow::Result<(u64, bool)> {
        let command = format!(
            "{} op version --local {}",
            self.bin,
            op::format_object(object)
        );
        op::parse_version(&self.run(&command, None)?)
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

    /// Asks the remote node for the deployments, as text.
    pub fn deployments(&self) -> anyhow::Result<String> {
        self.run(&format!("{} deployments --local", self.bin), None)
    }

    /// Asks the remote node where the replicas in `space` run, as text;
    /// with the full node ids if `ids`.
    pub fn ps(
        &self,
        space: Option<&types::SpacePath>,
        ids: bool,
        wide: bool,
    ) -> anyhow::Result<String> {
        let space = space.map_or_else(String::new, |space| format!(" {space}"));
        let ids = if ids { " --ids" } else { "" };
        let wide = if wide { " --wide" } else { "" };
        self.run(&format!("{} ps --local{ids}{wide}{space}", self.bin), None)
    }

    /// Asks the remote node for the last lines of a replica it runs, as
    /// text.
    pub fn logs(
        &self,
        container: &types::ContainerPath,
        replica: u32,
        lines: u32,
    ) -> anyhow::Result<String> {
        let command = format!(
            "{} logs --local {container} --replica {replica} --lines {lines}",
            self.bin
        );
        self.run(&command, None)
    }

    /// Asks the remote node for the newest generation of the secrets key.
    pub fn secrets_key(&self) -> anyhow::Result<crate::secrets::KeyState> {
        let command = format!("{} op secrets-key --local", self.bin);
        crate::secrets::KeyState::parse(&self.run(&command, None)?)
    }

    /// Streams `file` into the remote node's blob store and returns the
    /// hash it stored it under (D12.2).
    pub fn add_blob(&self, file: &std::path::Path) -> anyhow::Result<[u8; 32]> {
        let input =
            std::fs::File::open(file).with_context(|| format!("Cannot read {}", file.display()))?;
        let command = format!("{} blob add --local --file -", self.bin);
        let output = Command::new(&self.ssh)
            .args(["--", &self.target, &command])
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
        let hash: OpHash = String::from_utf8_lossy(&output.stdout).trim().parse()?;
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

    /// Runs a command in the remote shell and returns its stdout. The
    /// remote's stderr goes to our own.
    fn run(&self, command: &str, stdin: Option<&str>) -> anyhow::Result<String> {
        let mut child = Command::new(&self.ssh)
            .args(["--", &self.target, command])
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
