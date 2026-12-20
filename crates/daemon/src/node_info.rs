use iroh::PublicKey;

use crate::cluster_id::ClusterId;

/// What another machine needs to know to reach this node.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeInfo {
    pub node_id: PublicKey,
    pub iroh_port: u16,
    /// None until the node has been initialized or has joined a cluster.
    pub cluster_id: Option<ClusterId>,
}

impl NodeInfo {
    /// The `key=value` lines printed by `orchester id`.
    pub fn render(&self) -> String {
        let mut text = format!("node_id={}\niroh_port={}\n", self.node_id, self.iroh_port);
        if let Some(cluster_id) = self.cluster_id {
            text.push_str(&format!("cluster_id={cluster_id}\n"));
        }
        text
    }

    /// Parses the output of `orchester id`. Other lines are ignored, since a
    /// remote shell may print its own output around it.
    pub fn parse(output: &str) -> anyhow::Result<Self> {
        let optional = |key: &str| {
            output
                .lines()
                .filter_map(|line| line.trim().split_once('='))
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v)
        };
        let value = |key: &str| {
            optional(key).ok_or_else(|| anyhow::anyhow!("Missing `{key}` in the node's id output"))
        };

        Ok(Self {
            node_id: value("node_id")?
                .parse()
                .map_err(|e| anyhow::anyhow!("Invalid node id: {e}"))?,
            iroh_port: value("iroh_port")?
                .parse()
                .map_err(|e| anyhow::anyhow!("Invalid iroh port: {e}"))?,
            cluster_id: optional("cluster_id").map(str::parse).transpose()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::NodeInfo;
    use crate::cluster_id::ClusterId;
    use iroh::SecretKey;

    fn test_info() -> NodeInfo {
        NodeInfo {
            node_id: SecretKey::from_bytes(&[7; 32]).public(),
            iroh_port: 11204,
            cluster_id: Some(ClusterId::from_bytes([3; 16])),
        }
    }

    #[test]
    fn parse_reads_back_rendered_output() {
        let info = test_info();
        assert_eq!(NodeInfo::parse(&info.render()).unwrap(), info);
    }

    #[test]
    fn parse_ignores_surrounding_lines() {
        let info = test_info();
        let output = format!("Welcome to server1\n{}bye\n", info.render());

        assert_eq!(NodeInfo::parse(&output).unwrap(), info);
    }

    #[test]
    fn cluster_id_is_left_out_before_the_node_is_in_a_cluster() {
        let info = NodeInfo {
            cluster_id: None,
            ..test_info()
        };

        assert!(!info.render().contains("cluster_id"));
        assert_eq!(NodeInfo::parse(&info.render()).unwrap(), info);
    }

    #[test]
    fn parse_fails_without_node_id() {
        assert!(NodeInfo::parse("iroh_port=11204\n").is_err());
    }
}
