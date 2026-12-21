//! Gossip between the members (§8, D2): six topics per cluster, and signed
//! envelopes so a receiver knows who wrote a message, not only which
//! neighbour passed it on.

pub(crate) mod envelope;

use iroh_gossip::proto::TopicId;

use crate::cluster_id::ClusterId;

/// The gossip topics of a cluster (§8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Topic {
    Health,
    Placement,
    Topology,
    Dns,
    Scheduler,
    Ops,
}

impl Topic {
    /// Every topic, in the order of §8.
    pub(crate) const ALL: [Topic; 6] = [
        Topic::Health,
        Topic::Placement,
        Topic::Topology,
        Topic::Dns,
        Topic::Scheduler,
        Topic::Ops,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Topic::Health => "orchester/health",
            Topic::Placement => "orchester/placement",
            Topic::Topology => "orchester/topology",
            Topic::Dns => "orchester/dns",
            Topic::Scheduler => "orchester/scheduler",
            Topic::Ops => "orchester/ops",
        }
    }

    /// The topic's id in `cluster_id`: two clusters never share a topic.
    pub(crate) fn id(self, cluster_id: ClusterId) -> TopicId {
        let mut material = cluster_id.as_bytes().to_vec();
        material.extend_from_slice(self.name().as_bytes());
        TopicId::from_bytes(blake3::derive_key("orchester gossip topic v0", &material))
    }
}
