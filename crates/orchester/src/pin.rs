//! `orchester pin set|clear|show` (D8.7): the operator's pins, signed
//! operations that win over the `pin` in `compose.rhai`.

use clap::{Args, Subcommand};
use orchester_config::AppConfig;
use state::Operation;
use types::{ContainerPath, ObjectKey, Pin};

use crate::iroh_client;
use crate::known_nodes;
use crate::node_api::{ControlSocket, NodeApi};
use crate::ops;
use crate::remote::{TargetArgs, on_any_node};
use crate::root_key::RootKeyArgs;

#[derive(Subcommand, Debug)]
pub enum PinCommand {
    /// pin a container to a node, or let the scheduler choose one.
    Set {
        #[arg(help = "The container to pin, as <space>/<name>")]
        container: ContainerPath,
        #[arg(
            conflicts_with = "auto",
            required_unless_present = "auto",
            help = "The node to pin it to, by name or by at least 8 hex characters of its id"
        )]
        node: Option<String>,
        #[arg(
            long,
            help = "Let the scheduler choose the node once and keep the container there"
        )]
        auto: bool,
        #[command(flatten)]
        common: PinArgs,
    },
    /// remove the pin of a container.
    Clear {
        #[arg(help = "The container to unpin, as <space>/<name>")]
        container: ContainerPath,
        #[command(flatten)]
        common: PinArgs,
    },
    /// show where a container is pinned.
    Show {
        #[arg(help = "The container to look at, as <space>/<name>")]
        container: ContainerPath,
        #[command(flatten)]
        common: PinArgs,
    },
}

#[derive(Args, Debug)]
pub struct PinArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

pub async fn handle(command: &PinCommand, config: &AppConfig) -> anyhow::Result<()> {
    match command {
        PinCommand::Set {
            container,
            node,
            auto,
            common,
        } => {
            let pin = match (node, auto) {
                (_, true) => Pin::Auto,
                (Some(node), false) => pin_of(node),
                (None, false) => anyhow::bail!("Name a node, or pass --auto"),
            };
            set(container, pin, common, config).await
        }
        PinCommand::Clear { container, common } => clear(container, common, config).await,
        PinCommand::Show { container, common } => show(container, common, config).await,
    }
}

/// A node named on the command line: an id prefix if it reads as one (at
/// least 8 lowercase hex characters), else a name.
fn pin_of(node: &str) -> Pin {
    if state::is_id_prefix(node) {
        Pin::NodeId(node.to_owned())
    } else {
        Pin::Node(node.to_owned())
    }
}

async fn set(
    container: &ContainerPath,
    pin: Pin,
    args: &PinArgs,
    config: &AppConfig,
) -> anyhow::Result<()> {
    let (_, status) = ops::submit(
        &args.target,
        config,
        &args.root_key,
        ObjectKey::Pin(container.clone()),
        |seq, _| {
            Ok(Operation::SetPin {
                container: container.clone(),
                pin: pin.clone(),
                seq,
            })
        },
    )
    .await?;
    ops::expect_applied(container, status, "pin")?;
    println!("Pinned {container} {}", describe(&pin));
    Ok(())
}

async fn clear(
    container: &ContainerPath,
    args: &PinArgs,
    config: &AppConfig,
) -> anyhow::Result<()> {
    let (_, status) = ops::submit(
        &args.target,
        config,
        &args.root_key,
        ObjectKey::Pin(container.clone()),
        |seq, live| {
            if !live {
                anyhow::bail!("{container} has no pin set with `orchester pin set`");
            }
            Ok(Operation::ClearPin {
                container: container.clone(),
                seq,
            })
        },
    )
    .await?;
    ops::expect_applied(container, status, "unpin")?;
    println!("Unpinned {container}");
    Ok(())
}

async fn show(container: &ContainerPath, args: &PinArgs, config: &AppConfig) -> anyhow::Result<()> {
    let pins = if args.target.local {
        ControlSocket(config.control_socket_path())
            .pin(container.clone())
            .await?
    } else if args.target.iroh {
        let (_, known) = known_nodes::load_in_use(config)?;
        let signer = args.root_key.resolve(config)?;
        let client = iroh_client::connect_any(config, &known, None, &signer).await?;
        let pins = client.pin(container.clone()).await;
        client.close().await;
        pins?
    } else {
        let (_, known) = known_nodes::load_in_use(config)?;
        let text = on_any_node(&args.target, &known, None, |remote| {
            remote.pin_show(container)
        })?;
        print!("{text}");
        return Ok(());
    };
    println!("{}", render_show(container, &pins.0, &pins.1));
    Ok(())
}

/// What `pin show` prints: the pin that counts and where it comes from.
fn render_show(container: &ContainerPath, operator: &Option<Pin>, compose: &Option<Pin>) -> String {
    match (operator, compose) {
        (Some(pin), _) => format!("{container} is pinned {} (pin set)", describe(pin)),
        (None, Some(pin)) => format!("{container} is pinned {} (compose.rhai)", describe(pin)),
        (None, None) => format!("{container} is not pinned"),
    }
}

fn describe(pin: &Pin) -> String {
    match pin {
        Pin::Auto => "to the node its owner picks first (auto)".to_owned(),
        Pin::Node(name) => format!("to {name}"),
        Pin::NodeId(prefix) => format!("to node {prefix}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hex_prefix_is_an_id_and_anything_else_a_name() {
        assert_eq!(pin_of("a3f9c12e"), Pin::NodeId("a3f9c12e".to_owned()));
        assert_eq!(pin_of("node-4"), Pin::Node("node-4".to_owned()));
        assert_eq!(pin_of("abc"), Pin::Node("abc".to_owned()));
    }

    #[test]
    fn show_names_the_pin_that_counts() {
        let web: ContainerPath = "my-app/web".parse().unwrap();
        let node = |name: &str| Some(Pin::Node(name.to_owned()));

        assert_eq!(
            render_show(&web, &node("node2"), &node("node1")),
            "my-app/web is pinned to node2 (pin set)"
        );
        assert_eq!(
            render_show(&web, &None, &node("node1")),
            "my-app/web is pinned to node1 (compose.rhai)"
        );
        assert_eq!(render_show(&web, &None, &None), "my-app/web is not pinned");
    }
}
