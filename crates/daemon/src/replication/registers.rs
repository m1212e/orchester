//! What the members agree on about each volume (`volume::register`): this
//! node's part of it, on disk, and the rounds it runs.

use anyhow::Context;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::task::JoinSet;
use volume::register::{Accepted, Acceptor, Answer, Ask, Ballot, Promises};
use volume::state::Refusal;
use volume::{NodeId, VolumeId, VolumeState};

/// How long a round goes on before there is no majority.
const ROUND: Duration = Duration::from_secs(8);
/// How long one member may take to answer.
const MEMBER: Duration = Duration::from_secs(3);

/// Asks another member.
pub(crate) trait Members: Clone + Send + Sync + 'static {
    fn ask(
        &self,
        node: NodeId,
        volume: VolumeId,
        ask: Ask,
    ) -> impl Future<Output = anyhow::Result<Answer>> + Send;
}

/// How a round ended that a majority took part in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Outcome {
    /// What counts now.
    pub(crate) state: VolumeState,
    /// Why nothing changed.
    pub(crate) refused: Option<Refusal>,
    /// The members are the ones whose majority counts.
    pub(crate) settled: bool,
}

#[derive(Clone)]
pub(crate) struct Registers<M>(Arc<Inner<M>>);

struct Inner<M> {
    dir: PathBuf,
    own: NodeId,
    members: M,
    acceptors: Mutex<BTreeMap<VolumeId, Acceptor>>,
    /// The rounds of this node that count, as far as they were the last.
    chosen: Mutex<BTreeMap<VolumeId, Ballot>>,
    /// This node runs one round per volume at a time.
    turns: Mutex<BTreeMap<VolumeId, Arc<tokio::sync::Mutex<()>>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<M: Members> Registers<M> {
    /// Reads what this node promised and accepted before.
    pub(crate) fn open(dir: &Path, own: NodeId, members: M) -> anyhow::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let mut acceptors = BTreeMap::new();
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().is_some() {
                continue; // Written halfway.
            }
            let bytes = std::fs::read(&path)?;
            let (volume, acceptor): (VolumeId, Acceptor) = postcard::from_bytes(&bytes)
                .with_context(|| format!("{} is damaged", path.display()))?;
            acceptors.insert(volume, acceptor);
        }
        Ok(Self(Arc::new(Inner {
            dir: dir.to_owned(),
            own,
            members,
            acceptors: Mutex::new(acceptors),
            chosen: Mutex::default(),
            turns: Mutex::default(),
        })))
    }

    /// What this node accepted last about each volume. It may not count.
    pub(crate) fn accepted(&self) -> Vec<(VolumeId, Accepted, VolumeState)> {
        lock(&self.0.acceptors)
            .iter()
            .filter_map(|(volume, acceptor)| {
                let accepted = acceptor.accepted()?;
                let state = postcard::from_bytes(&accepted.value).ok()?;
                Some((volume.clone(), accepted.clone(), state))
            })
            .collect()
    }

    /// Answers a member that runs a round.
    pub(crate) async fn answer(&self, volume: VolumeId, ask: Ask) -> anyhow::Result<Answer> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            // Held while it is written: the answers follow each other.
            let mut acceptors = lock(&this.0.acceptors);
            let known = acceptors.get(&volume).cloned().unwrap_or_default();
            let mut next = known.clone();
            let answer = next.answer(ask);
            if next != known {
                this.0.save(&volume, &next)?;
                acceptors.insert(volume, next);
            }
            Ok(answer)
        })
        .await?
    }

    /// Runs rounds until one counts. `decide` gets the state that counts so
    /// far and returns the next one. A refusal counts as well: whatever an
    /// earlier round left behind has no effect any more.
    ///
    /// A round that seems to fail can count after all, when another node
    /// builds on it. `decide` is asked again then, unless what counts is
    /// just what this change made.
    pub(crate) async fn change(
        &self,
        volume: &VolumeId,
        members: &BTreeSet<NodeId>,
        decide: impl Fn(&VolumeState) -> Result<VolumeState, Refusal>,
    ) -> anyhow::Result<Outcome> {
        let turn = lock(&self.0.turns)
            .entry(volume.clone())
            .or_default()
            .clone();
        let _turn = turn.lock().await;
        let begin = Instant::now();
        let mut round = 0;
        let mut attempt = 0;
        let mut missing = String::new();
        let mut made = None;
        loop {
            // Later than any this node ran, also before it was restarted.
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |now| now.as_millis() as u64);
            round = now.max(round + 1);
            let ballot = Ballot {
                round,
                node: self.0.own,
            };
            match self
                .round(volume, members, ballot, &decide, &mut made)
                .await?
            {
                Tried::Done(outcome) => return Ok(outcome),
                Tried::Later(promised) => round = round.max(promised.round),
                Tried::Alone(failures) => missing = failures.join(", "),
            }
            anyhow::ensure!(
                begin.elapsed() < ROUND,
                "No majority of the nodes answers, so nothing about the volume can change ({missing})"
            );
            // Two that try at the same time must not do so forever.
            attempt += 1;
            let wait = 20 + u64::from(self.0.own[0]) * attempt.min(4);
            tokio::time::sleep(Duration::from_millis(wait)).await;
        }
    }

    async fn round(
        &self,
        volume: &VolumeId,
        members: &BTreeSet<NodeId>,
        ballot: Ballot,
        decide: &impl Fn(&VolumeState) -> Result<VolumeState, Refusal>,
        made: &mut Option<VolumeState>,
    ) -> anyhow::Result<Tried> {
        let mut everyone = members.clone();
        if let Some(accepted) = lock(&self.0.acceptors)
            .get(volume)
            .and_then(Acceptor::accepted)
        {
            everyone.extend(&accepted.voters);
            everyone.extend(&accepted.voters_before);
        }
        let mut failures = Vec::new();
        let mut failed = |node: NodeId, e: anyhow::Error| {
            failures.push(format!(
                "{}: {e:#}",
                data_encoding::HEXLOWER.encode(&node[..5])
            ));
        };
        let mut promises = Promises::default();
        let mut answers = self.ask_all(&everyone, volume, &Ask::Prepare { ballot });
        let latest = loop {
            match answers.join_next().await {
                None => return Ok(Tried::Alone(failures)),
                Some(Ok((node, Ok(Answer::Promised { accepted })))) => {
                    promises.add(node, accepted);
                    if let Some(latest) = promises.latest(members) {
                        break latest;
                    }
                }
                Some(Ok((_, Ok(Answer::Refused { promised })))) => {
                    return Ok(Tried::Later(promised));
                }
                Some(Ok((node, Err(e)))) => failed(node, e),
                Some(_) => {}
            }
        };
        drop(answers);
        let current: VolumeState = match &latest {
            Some(latest) => postcard::from_bytes(&latest.value)?,
            None => VolumeState::default(),
        };
        let (state, refused) = if made.as_ref() == Some(&current) {
            (current, None)
        } else {
            match decide(&current) {
                Ok(state) => {
                    *made = Some(state.clone());
                    (state, None)
                }
                Err(refusal) => (current, Some(refusal)),
            }
        };
        let proposed = Accepted::after(
            latest.as_ref(),
            lock(&self.0.chosen).get(volume).copied(),
            ballot,
            members,
            postcard::to_allocvec(&state)?,
        );
        everyone.extend(&proposed.voters);
        everyone.extend(&proposed.voters_before);
        let mut accepted = BTreeSet::new();
        let mut answers = self.ask_all(&everyone, volume, &Ask::Accept(proposed.clone()));
        while let Some(answer) = answers.join_next().await {
            match answer {
                Ok((node, Ok(Answer::Accepted))) => {
                    accepted.insert(node);
                    if proposed.is_chosen(&accepted) {
                        // The others hear of it as well.
                        tokio::spawn(async move { while answers.join_next().await.is_some() {} });
                        lock(&self.0.chosen).insert(volume.clone(), ballot);
                        let settled =
                            proposed.voters == *members && proposed.voters_before == *members;
                        return Ok(Tried::Done(Outcome {
                            state,
                            refused,
                            settled,
                        }));
                    }
                }
                Ok((_, Ok(Answer::Refused { promised }))) => return Ok(Tried::Later(promised)),
                Ok((node, Err(e))) => failed(node, e),
                _ => {}
            }
        }
        Ok(Tried::Alone(failures))
    }

    fn ask_all(
        &self,
        nodes: &BTreeSet<NodeId>,
        volume: &VolumeId,
        ask: &Ask,
    ) -> JoinSet<(NodeId, anyhow::Result<Answer>)> {
        let mut answers = JoinSet::new();
        for node in nodes {
            let (this, node) = (self.clone(), *node);
            let (volume, ask) = (volume.clone(), ask.clone());
            answers.spawn(async move {
                let answer = async {
                    match node == this.0.own {
                        true => this.answer(volume, ask).await,
                        false => this.0.members.ask(node, volume, ask).await,
                    }
                };
                let answer = tokio::time::timeout(MEMBER, answer).await;
                (
                    node,
                    answer.unwrap_or_else(|_| Err(anyhow::anyhow!("timed out"))),
                )
            });
        }
        answers
    }
}

enum Tried {
    Done(Outcome),
    /// Another node runs a later round.
    Later(Ballot),
    /// Too few answered: why the others did not.
    Alone(Vec<String>),
}

impl<M> Inner<M> {
    fn save(&self, volume: &VolumeId, acceptor: &Acceptor) -> anyhow::Result<()> {
        use std::io::Write;
        let path = self
            .dir
            .join(blake3::hash(volume.0.as_bytes()).to_hex().as_str());
        let new = path.with_extension("new");
        let mut file = std::fs::File::create(&new)?;
        file.write_all(&postcard::to_allocvec(&(volume, acceptor))?)?;
        file.sync_all()?;
        std::fs::rename(&new, &path)?;
        std::fs::File::open(&self.dir)?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use volume::Change;

    /// The members in one process; those in `away` do not answer.
    #[derive(Clone, Default)]
    struct Cluster {
        nodes: Arc<Mutex<BTreeMap<NodeId, Registers<Cluster>>>>,
        away: Arc<Mutex<BTreeSet<NodeId>>>,
    }

    impl Members for Cluster {
        async fn ask(&self, node: NodeId, volume: VolumeId, ask: Ask) -> anyhow::Result<Answer> {
            anyhow::ensure!(!lock(&self.away).contains(&node), "away");
            let there = lock(&self.nodes).get(&node).cloned().context("no node")?;
            there.answer(volume, ask).await
        }
    }

    fn id(n: u8) -> NodeId {
        [n; 32]
    }

    fn set(nodes: &[u8]) -> BTreeSet<NodeId> {
        nodes.iter().map(|n| id(*n)).collect()
    }

    fn add(cluster: &Cluster, dir: &Path, n: u8) -> Registers<Cluster> {
        let dir = dir.join(n.to_string());
        let registers = Registers::open(&dir, id(n), cluster.clone()).unwrap();
        lock(&cluster.nodes).insert(id(n), registers.clone());
        registers
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn changes_from_several_nodes_at_once_all_count() {
        let dir = tempfile::tempdir().unwrap();
        let cluster = Cluster::default();
        let members = set(&[1, 2, 3]);
        let nodes: Vec<_> = (1..=3).map(|n| add(&cluster, dir.path(), n)).collect();
        let volume = VolumeId("a/db/0/data".into());

        let mut changes = JoinSet::new();
        for node in &nodes {
            for n in 0..5 {
                let (node, volume, members) = (node.clone(), volume.clone(), members.clone());
                let change = [node.0.own[0], n];
                changes.spawn(async move {
                    let count = |state: &VolumeState| {
                        let mut state = state.clone();
                        state.in_sync.insert(std::array::from_fn(|i| change[i % 2]));
                        state.version += 1;
                        Ok(state)
                    };
                    node.change(&volume, &members, count).await.unwrap()
                });
            }
        }
        changes.join_all().await;

        // A restarted node still knows.
        let again = add(&cluster, dir.path(), 1);
        let nothing = |_: &VolumeState| Err(Refusal::Nothing);
        let read = again.change(&volume, &members, nothing).await.unwrap();
        assert_eq!(read.state.in_sync.len(), 15);
        assert_eq!(read.refused, Some(Refusal::Nothing));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_volume_follows_the_members_and_needs_their_majority() {
        let dir = tempfile::tempdir().unwrap();
        let cluster = Cluster::default();
        let nodes: Vec<_> = (1..=5).map(|n| add(&cluster, dir.path(), n)).collect();
        let volume = VolumeId("a/db/0/data".into());
        let attach = |state: &VolumeState| {
            Change::Attach {
                node: id(1),
                previous_gone: false,
                size_bytes: 1,
            }
            .apply(Some(state))
        };
        let outcome = nodes[0]
            .change(&volume, &set(&[1, 2, 3]), attach)
            .await
            .unwrap();
        assert!(outcome.settled);

        let nothing = |_: &VolumeState| Err(Refusal::Nothing);
        let five = set(&[1, 2, 3, 4, 5]);
        let mut rounds = 0;
        while !nodes[3]
            .change(&volume, &five, nothing)
            .await
            .unwrap()
            .settled
        {
            rounds += 1;
            assert!(rounds < 5);
        }
        // Now the new nodes know of it without two of the first three.
        lock(&cluster.away).extend(set(&[1, 2]));
        let read = nodes[4].change(&volume, &five, nothing).await.unwrap();
        assert_eq!(read.state.primary, Some(id(1)));

        lock(&cluster.away).extend(set(&[3]));
        let error = nodes[4].change(&volume, &five, nothing).await.unwrap_err();
        assert!(error.to_string().contains("majority"), "{error}");
    }
}
