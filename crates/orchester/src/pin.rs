use clap::Subcommand;

#[derive(Subcommand, Debug)]
pub enum PinCommand {
    /// pin a container to a node, or let the scheduler choose one.
    Set {
        #[arg(help = "The container to pin")]
        container: String,
        #[arg(
            conflicts_with = "auto",
            required_unless_present = "auto",
            help = "The node to pin it to, by name or node id"
        )]
        node: Option<String>,
        #[arg(long, help = "Let the scheduler choose the node again")]
        auto: bool,
    },
    /// remove the pin of a container.
    Clear {
        #[arg(help = "The container to unpin")]
        container: String,
    },
    /// show where a container is pinned.
    Show {
        #[arg(help = "The container to look at")]
        container: String,
    },
}

pub fn handle(command: &PinCommand) -> anyhow::Result<()> {
    crate::not_implemented(match command {
        PinCommand::Set { .. } => "pin set",
        PinCommand::Clear { .. } => "pin clear",
        PinCommand::Show { .. } => "pin show",
    })
}
