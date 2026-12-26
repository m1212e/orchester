//! Who may sign what (orchester.md §7, D4): the root key without a token, or
//! a delegated key whose Biscuit token, minted by the root key, grants the
//! right the operation needs for every space it touches.

use biscuit_auth::builder::{Algorithm, Term, fact, string};
use biscuit_auth::error::{FailedCheck, Logic, Token};
use biscuit_auth::{AuthorizerBuilder, AuthorizerLimits, Biscuit};
use serde::{Deserialize, Serialize};
use ssh_key::PublicKey;
use ssh_key::public::KeyData;
use std::time::Duration;
use types::SpacePath;

use crate::{Hlc, OpHash, Operation, SignedOperation};
use std::collections::BTreeSet;

/// What a node trusts when it folds operations: the current root key, and
/// the root keys rotations retired, each with the operations it signed that
/// stay valid (D4.6).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Authority {
    pub root_key: PublicKey,
    pub retired: Vec<(PublicKey, BTreeSet<OpHash>)>,
}

impl Authority {
    /// Only `root_key`, no rotation.
    pub fn of(root_key: PublicKey) -> Self {
        Self {
            root_key,
            retired: Vec::new(),
        }
    }

    /// The keep list of `key` if it is a retired root key (and not the
    /// current one).
    fn retired_keep(&self, key: &PublicKey) -> Option<&BTreeSet<OpHash>> {
        if key.key_data() == self.root_key.key_data() {
            return None;
        }
        self.retired
            .iter()
            .find(|(retired, _)| retired.key_data() == key.key_data())
            .map(|(_, keep)| keep)
    }
}

/// The rights a delegation token can grant (Q7).
pub const RIGHTS: &[&str] = &[
    "deploy",
    "host-access",
    "secrets",
    "pin",
    "nodes",
    "join",
    "remove-node",
    "cluster-config",
    "upgrade",
];

/// A public key as the Datalog of a token names it: OpenSSH format without
/// the comment.
pub fn key_text(key: &PublicKey) -> String {
    PublicKey::from(key.key_data().clone())
        .to_openssh()
        .expect("a public key encodes in OpenSSH format")
}

/// The Biscuit root key of an SSH root key: its Ed25519 public key. Only
/// `ssh-ed25519` keys can sign Biscuit root blocks (S1).
pub fn biscuit_root_key(key: &PublicKey) -> Option<biscuit_auth::PublicKey> {
    match key.key_data() {
        KeyData::Ed25519(key) => {
            biscuit_auth::PublicKey::from_bytes(&key.0, Algorithm::Ed25519).ok()
        }
        _ => None,
    }
}

/// A date in Datalog (RFC 3339), from seconds since the Unix epoch.
pub fn datalog_date(seconds: u64) -> String {
    Term::Date(seconds).to_string()
}

/// The right an operation needs; `None` for what only the root key may do.
pub fn right_of(operation: &Operation) -> Option<&'static str> {
    // No `_` arm: a new variant must name its right.
    match operation {
        Operation::Deploy { .. } | Operation::Undeploy { .. } | Operation::Redeploy { .. } => {
            Some("deploy")
        }
        Operation::SetPin { .. } | Operation::ClearPin { .. } => Some("pin"),
        Operation::SetNodeState { .. } => Some("nodes"),
        Operation::SetSecretsKey { .. }
        | Operation::SetSecret { .. }
        | Operation::DeleteSecret { .. } => Some("secrets"),
        Operation::RegisterKey { .. } | Operation::RevokeKey { .. } => None,
        Operation::Upgrade { .. } | Operation::SetOsUpdates { .. } => Some("upgrade"),
        Operation::ApplyClusterConfig { .. } => Some("cluster-config"),
    }
}

/// The spaces an operation touches. A deploy replaces its whole root, so it
/// touches the root and every space it puts a container in.
pub fn touched_spaces(operation: &Operation) -> Vec<SpacePath> {
    match operation {
        Operation::Deploy {
            root, containers, ..
        } => {
            let mut spaces = vec![root.clone()];
            for container in containers {
                if !spaces.contains(&container.space) {
                    spaces.push(container.space.clone());
                }
            }
            spaces
        }
        Operation::Undeploy { root, .. } | Operation::Redeploy { root, .. } => vec![root.clone()],
        Operation::SetPin { container, .. } | Operation::ClearPin { container, .. } => {
            vec![container.space.clone()]
        }
        Operation::SetSecret { path, .. } | Operation::DeleteSecret { path, .. } => {
            path.scope.iter().cloned().collect()
        }
        // A node serves every space; the secrets key, cluster-wide secrets,
        // upgrades and the cluster config belong to all of them.
        Operation::RegisterKey { .. }
        | Operation::RevokeKey { .. }
        | Operation::SetNodeState { .. }
        | Operation::SetSecretsKey { .. }
        | Operation::Upgrade { .. }
        | Operation::ApplyClusterConfig { .. }
        | Operation::SetOsUpdates { .. } => vec![],
    }
}

/// Whether an operation needs the `host-access` right on top of its own
/// (§7): host ports, exposed ports, directories of the node and proxy
/// backends.
pub fn needs_host_access(operation: &Operation) -> bool {
    match operation {
        Operation::Deploy { containers, .. } => containers.iter().any(|container| {
            container.spec.backend.is_some()
                || container
                    .spec
                    .volumes
                    .iter()
                    .any(|volume| volume.host_path.is_some())
                || container
                    .spec
                    .ports
                    .iter()
                    .any(|port| port.host.is_some() || port.expose)
        }),
        Operation::Undeploy { .. }
        | Operation::Redeploy { .. }
        | Operation::RegisterKey { .. }
        | Operation::RevokeKey { .. }
        | Operation::SetPin { .. }
        | Operation::ClearPin { .. }
        | Operation::SetNodeState { .. }
        | Operation::SetSecretsKey { .. }
        | Operation::SetSecret { .. }
        | Operation::DeleteSecret { .. }
        | Operation::Upgrade { .. }
        | Operation::ApplyClusterConfig { .. }
        | Operation::SetOsUpdates { .. } => false,
    }
}

/// The limits of one authorizer run: `biscuit-auth`'s defaults, except the
/// time limit, raised from 1 ms so a busy node does not judge a token
/// differently from the others. The step, fact and iteration limits bound
/// the work deterministically.
fn limits() -> AuthorizerLimits {
    AuthorizerLimits {
        max_time: Duration::from_secs(1),
        ..AuthorizerLimits::default()
    }
}

/// Whether `signer`, holding `token`, may make `operation` at `clock`.
pub(crate) fn authorize(
    signer: &PublicKey,
    token: &[u8],
    operation: &Operation,
    clock: Hlc,
    authority: &Authority,
) -> Result<(), String> {
    if token.is_empty() {
        // A retired root key's operations count only if kept: see
        // [`retired_refusal`].
        return if signer.key_data() == authority.root_key.key_data()
            || authority.retired_keep(signer).is_some()
        {
            Ok(())
        } else {
            Err("not signed by the root key".to_owned())
        };
    }
    if right_of(operation).is_none() {
        return Err("only the root key may make this change".to_owned());
    }
    let (biscuit, _) = parse(token, authority)?;
    let failed = run(&biscuit, signer, operation, clock.wall_ms / 1000)?;
    match failed.first() {
        None => Ok(()),
        Some(check) => Err(format!("the delegation token does not allow this: {check}")),
    }
}

/// The token, verified with the current root key or a retired one, and the
/// retired key's keep list if a retired key minted it.
fn parse<'a>(
    token: &[u8],
    authority: &'a Authority,
) -> Result<(Biscuit, Option<&'a BTreeSet<OpHash>>), String> {
    const NOT_ROOT: &str = "the delegation token is not signed by the root key";
    let roots = std::iter::once((&authority.root_key, None)).chain(
        authority
            .retired
            .iter()
            .map(|(key, keep)| (key, Some(keep))),
    );
    for (key, keep) in roots {
        if let Some(root) = biscuit_root_key(key)
            && let Ok(biscuit) = Biscuit::from(token, root)
        {
            return Ok((biscuit, keep));
        }
    }
    Err(NOT_ROOT.to_owned())
}

/// Whether the current root key minted `token` (and no retired one).
pub fn minted_by_current_root(token: &[u8], authority: &Authority) -> bool {
    matches!(parse(token, authority), Ok((_, None)))
}

/// Refuses an operation of a retired root key, or with a token a retired
/// root key minted, unless that key's rotation keeps it (D4.6).
pub(crate) fn retired_refusal(
    signer: &PublicKey,
    token: &[u8],
    hash: &OpHash,
    authority: &Authority,
) -> Result<(), String> {
    let keep = if token.is_empty() {
        authority.retired_keep(signer)
    } else {
        parse(token, authority).ok().and_then(|(_, keep)| keep)
    };
    match keep {
        Some(keep) if !keep.contains(hash) => Err("signed with a retired root key".to_owned()),
        _ => Ok(()),
    }
}

/// Runs the authorizer once per touched space (once without a `space` fact
/// for an operation that touches none) with `time(seconds)`. Returns the
/// rules of the checks that failed, in order; an error if the token cannot
/// be evaluated at all.
fn run(
    biscuit: &Biscuit,
    signer: &PublicKey,
    operation: &Operation,
    seconds: u64,
) -> Result<Vec<String>, String> {
    let Some(right) = right_of(operation) else {
        return Err("only the root key may make this change".to_owned());
    };
    let spaces = touched_spaces(operation);
    let runs: Vec<Option<&SpacePath>> = if spaces.is_empty() {
        vec![None]
    } else {
        spaces.iter().map(Some).collect()
    };
    let mut failed = Vec::new();
    for space in runs {
        failed.extend(run_once(
            biscuit,
            signer,
            right,
            needs_host_access(operation),
            space,
            seconds,
        )?);
    }
    Ok(failed)
}

fn run_once(
    biscuit: &Biscuit,
    signer: &PublicKey,
    right: &str,
    host_access: bool,
    space: Option<&SpacePath>,
    seconds: u64,
) -> Result<Vec<String>, String> {
    let error = |e: Token| format!("the delegation token cannot be checked: {e}");
    let mut builder = AuthorizerBuilder::new()
        .set_limits(limits())
        .fact(fact("operation", &[string(right)]))
        .and_then(|b| b.fact(fact("signer", &[string(&key_text(signer))])))
        .and_then(|b| b.fact(fact("time", &[Term::Date(seconds)])))
        .map_err(error)?;
    let mut code = String::from(
        "check if signer($k), holder($k);\n\
         check if operation($r), right($r);\n",
    );
    // One check per need: biscuit's `check all needs($r), right($r)` fails
    // when nothing is needed, and passes when a need is not granted.
    if host_access {
        builder = builder
            .fact(fact("needs", &[string("host-access")]))
            .map_err(error)?;
        code.push_str("check if needs(\"host-access\"), right(\"host-access\");\n");
    }
    match space {
        Some(space) => {
            builder = builder
                .fact(fact("space", &[string(space.as_str())]))
                .map_err(error)?;
            code.push_str(
                "check if space($s), space_prefix($p), $s == $p || $s.starts_with($p + \"/\") \
                 or all_spaces(true);\n",
            );
        }
        None => code.push_str("check if all_spaces(true);\n"),
    }
    code.push_str("allow if true;\n");
    let mut authorizer = builder
        .code(code)
        .and_then(|b| b.build(biscuit))
        .map_err(error)?;
    match authorizer.authorize() {
        Ok(_) => Ok(vec![]),
        Err(Token::FailedLogic(
            Logic::Unauthorized { checks, .. } | Logic::NoMatchingPolicy { checks },
        )) => Ok(checks
            .iter()
            .map(|check| explain(&rule_of(check), right, space))
            .collect()),
        Err(e) => Err(error(e)),
    }
}

/// What a failed check means, for whoever holds the token.
fn explain(rule: &str, right: &str, space: Option<&SpacePath>) -> String {
    let meaning = if rule.contains("holder(") {
        "it belongs to another key".to_owned()
    } else if rule.contains("needs(") {
        "it lacks the right `host-access`, which ports and directories of the nodes and \
         proxies need"
            .to_owned()
    } else if rule.contains("operation(") {
        format!("it lacks the right `{right}`")
    } else if rule.contains("all_spaces(") {
        match space {
            Some(space) => format!("it is not for the space `{space}`"),
            None => "it is for some spaces only, not for the whole cluster".to_owned(),
        }
    } else if rule.contains("time(") {
        "it has expired".to_owned()
    } else {
        return rule.to_owned();
    };
    format!("{meaning} ({rule})")
}

fn rule_of(check: &FailedCheck) -> String {
    match check {
        FailedCheck::Block(check) => check.rule.clone(),
        FailedCheck::Authorizer(check) => check.rule.clone(),
    }
}

/// Checks the token of a statement a delegated key signed outside the
/// state document (D4.8: join tokens, removals, sleep requests): rooted in
/// one of `roots`, held by `signer`, granting `right` for all spaces, with
/// `time(seconds)` taken from the statement's own time field. Returns the
/// token's revocation ids, for the caller to check against revocations.
pub fn check_statement_token(
    token: &[u8],
    roots: &[PublicKey],
    signer: &PublicKey,
    right: &str,
    seconds: u64,
) -> Result<Vec<Vec<u8>>, String> {
    let biscuit = roots
        .iter()
        .filter_map(biscuit_root_key)
        .find_map(|root| Biscuit::from(token, root).ok())
        .ok_or("the delegation token is not signed by the root key")?;
    let failed = run_once(&biscuit, signer, right, false, None, seconds)?;
    match failed.first() {
        None => Ok(biscuit.revocation_identifiers()),
        Some(check) => Err(format!("the delegation token does not allow this: {check}")),
    }
}

/// Whether `token`, rooted in `root`, lets `signer` use `right` for `space`
/// (all spaces for `None`) at `time` (D0.1: requests over iroh). The same
/// authorizer run as for operations, for one space.
pub fn token_allows(
    token: &[u8],
    root: &PublicKey,
    signer: &PublicKey,
    right: &str,
    space: Option<&SpacePath>,
    time: Hlc,
) -> Result<(), String> {
    let biscuit = biscuit_root_key(root)
        .and_then(|root| Biscuit::from(token, root).ok())
        .ok_or("the delegation token is not signed by the root key")?;
    let failed = run_once(&biscuit, signer, right, false, space, time.wall_ms / 1000)?;
    match failed.first() {
        None => Ok(()),
        Some(check) => Err(format!("the delegation token does not allow this: {check}")),
    }
}

/// Checks the token of a session (D0.1): rooted in `root`, held by
/// `signer`, and its own checks (such as its expiry) pass at `seconds`. No
/// right is needed to open a session. Returns the token's revocation ids.
pub fn check_session_token(
    token: &[u8],
    root: &PublicKey,
    signer: &PublicKey,
    seconds: u64,
) -> Result<Vec<Vec<u8>>, String> {
    let error = |e: Token| format!("the delegation token cannot be checked: {e}");
    let biscuit = biscuit_root_key(root)
        .and_then(|root| Biscuit::from(token, root).ok())
        .ok_or("the delegation token is not signed by the root key")?;
    let mut authorizer = AuthorizerBuilder::new()
        .set_limits(limits())
        .fact(fact("signer", &[string(&key_text(signer))]))
        .and_then(|b| b.fact(fact("time", &[Term::Date(seconds)])))
        .and_then(|b| b.code("check if signer($k), holder($k);\nallow if true;\n"))
        .and_then(|b| b.build(&biscuit))
        .map_err(error)?;
    match authorizer.authorize() {
        Ok(_) => Ok(biscuit.revocation_identifiers()),
        Err(Token::FailedLogic(
            Logic::Unauthorized { checks, .. } | Logic::NoMatchingPolicy { checks },
        )) => Err(format!(
            "the delegation token does not allow this: {}",
            checks.first().map(rule_of).unwrap_or_default()
        )),
        Err(e) => Err(error(e)),
    }
}

/// Mints a delegation token with a private root key at hand, for the tests
/// of other crates: `holder(<holder>)` plus `block` in the root block.
#[cfg(any(test, feature = "test-util"))]
pub fn mint_for_tests(root: &ssh_key::PrivateKey, holder: &PublicKey, block: &str) -> Vec<u8> {
    let keypair = root.key_data().ed25519().expect("an Ed25519 test key");
    let private =
        biscuit_auth::PrivateKey::from_bytes(&keypair.private.to_bytes(), Algorithm::Ed25519)
            .expect("an Ed25519 private key");
    Biscuit::builder()
        .code(format!("holder(\"{}\");\n{block}", key_text(holder)))
        .and_then(|builder| builder.build(&private))
        .and_then(|token| token.to_vec())
        .expect("the test token builds")
}

/// The revocation ids of a token rooted in the root key, one per block; none
/// if it does not verify.
pub fn revocation_ids(token: &[u8], authority: &Authority) -> Vec<Vec<u8>> {
    parse(token, authority)
        .map(|(biscuit, _)| biscuit.revocation_identifiers())
        .unwrap_or_default()
}

/// Whether the operation's token has expired at the node's wall clock
/// `now_ms` (§7, "expiry at the door"): its checks run with `time(now)`
/// instead of the operation's clock, and only a failed check on `time`
/// counts. The fold never calls it: it judges by the operation's clock.
pub fn token_expired_at(operation: &SignedOperation, root: &Authority, now_ms: u64) -> bool {
    if operation.token.is_empty() {
        return false;
    }
    let Ok((signer, payload)) = operation.verify() else {
        return false;
    };
    let Ok((biscuit, _)) = parse(&operation.token, root) else {
        return false;
    };
    match run(&biscuit, &signer, &payload, now_ms / 1000) {
        Ok(failed) => failed.iter().any(|rule| rule.contains("time(")),
        Err(_) => false,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::fold::tests::{Signer, container, root};
    use crate::{Hlc, sign_with};
    use biscuit_auth::BlockBuilder;
    use ssh_key::PrivateKey;
    use types::Port;

    /// A Biscuit private key from the test root key's Ed25519 private bytes.
    pub(crate) fn biscuit_key(root: &PrivateKey) -> biscuit_auth::PrivateKey {
        let keypair = root.key_data().ed25519().expect("an Ed25519 test key");
        biscuit_auth::PrivateKey::from_bytes(&keypair.private.to_bytes(), Algorithm::Ed25519)
            .unwrap()
    }

    /// A token for `holder`, minted by `root`, with `facts` and `checks` in
    /// its root block.
    pub(crate) fn mint(root: &PrivateKey, holder: &PrivateKey, block: &str) -> Vec<u8> {
        let source = format!("holder(\"{}\");\n{block}", key_text(holder.public_key()));
        Biscuit::builder()
            .code(source)
            .unwrap()
            .build(&biscuit_key(root))
            .unwrap()
            .to_vec()
            .unwrap()
    }

    pub(crate) fn clock(wall_ms: u64) -> Hlc {
        Hlc {
            wall_ms,
            logical: 0,
        }
    }

    fn deploy_of(name: &str, spaces: &[&str]) -> Operation {
        Operation::Deploy {
            root: root(name),
            containers: spaces
                .iter()
                .enumerate()
                .map(|(i, space)| container(space, &format!("c{i}")))
                .collect(),
            seq: 1,
        }
    }

    fn check(
        signer: &PrivateKey,
        token: &[u8],
        operation: &Operation,
        root: &Signer,
    ) -> Result<(), String> {
        check_at(signer, token, operation, root, 1_000_000)
    }

    fn check_at(
        signer: &PrivateKey,
        token: &[u8],
        operation: &Operation,
        root: &Signer,
        wall_ms: u64,
    ) -> Result<(), String> {
        authorize(
            signer.public_key(),
            token,
            operation,
            clock(wall_ms),
            &root.authority(),
        )
    }

    fn refused_because(result: Result<(), String>, rule: &str) {
        let error = result.expect_err("refused");
        assert!(
            error.starts_with("the delegation token does not allow this: ") && error.contains(rule),
            "{error}"
        );
    }

    #[test]
    fn a_refusal_says_what_the_token_lacks() {
        let space: SpacePath = "shop".parse().unwrap();
        let said = |rule: &str| explain(rule, "deploy", Some(&space));

        assert!(said("check if operation($r), right($r)").contains("the right `deploy`"));
        assert!(
            said("check if needs(\"host-access\"), right(\"host-access\")")
                .contains("the right `host-access`")
        );
        assert!(
            said("check if space($s), space_prefix($p) or all_spaces(true)")
                .contains("the space `shop`")
        );
        assert!(said("check if time($t), $t < 2026-01-01T00:00:00Z").contains("expired"));
        assert_eq!(said("check if other(1)"), "check if other(1)");
    }

    #[test]
    fn a_delegated_key_may_deploy_within_its_space() {
        let root = Signer::new();
        let k = Signer::new().key;
        let token = mint(
            &root.key,
            &k,
            "right(\"deploy\");\nspace_prefix(\"my-app\");",
        );

        let operation = deploy_of("my-app", &["my-app", "my-app/api"]);

        assert_eq!(check(&k, &token, &operation, &root), Ok(()));
        assert_eq!(
            touched_spaces(&operation),
            vec![root_space("my-app"), root_space("my-app/api")]
        );
    }

    fn root_space(text: &str) -> SpacePath {
        text.parse().unwrap()
    }

    #[test]
    fn a_prefix_does_not_match_a_longer_segment() {
        let root = Signer::new();
        let k = Signer::new().key;
        let token = mint(
            &root.key,
            &k,
            "right(\"deploy\");\nspace_prefix(\"my-app\");",
        );

        refused_because(
            check(&k, &token, &deploy_of("my-app2", &["my-app2"]), &root),
            "space_prefix",
        );
        assert_eq!(
            check(&k, &token, &deploy_of("my-app", &["my-app"]), &root),
            Ok(())
        );
    }

    #[test]
    fn an_attenuated_token_is_narrower() {
        let root = Signer::new();
        let k = Signer::new().key;
        let token = mint(
            &root.key,
            &k,
            "right(\"deploy\");\nspace_prefix(\"my-app\");",
        );
        let attenuated = Biscuit::from(&token, biscuit_root_key(root.key.public_key()).unwrap())
            .unwrap()
            .append(
                BlockBuilder::new()
                    .code("check if space($s), $s.starts_with(\"my-app/api\");")
                    .unwrap(),
            )
            .unwrap()
            .to_vec()
            .unwrap();

        let operation = deploy_of("my-app", &["my-app/api"]);
        assert_eq!(check(&k, &token, &operation, &root), Ok(()));
        refused_because(
            check(&k, &attenuated, &operation, &root),
            "$s.starts_with(\"my-app/api\")",
        );
    }

    #[test]
    fn host_ports_need_the_host_access_right() {
        let root = Signer::new();
        let k = Signer::new().key;
        let mut web = container("my-app", "web");
        web.spec.ports.push(Port {
            container: 80,
            host: Some(80),
            expose: false,
            protocol: Default::default(),
        });
        let operation = Operation::Deploy {
            root: root_space("my-app"),
            containers: vec![web],
            seq: 1,
        };
        assert!(needs_host_access(&operation));
        assert!(!needs_host_access(&deploy_of("my-app", &["my-app"])));

        let token = mint(
            &root.key,
            &k,
            "right(\"deploy\");\nspace_prefix(\"my-app\");",
        );
        refused_because(check(&k, &token, &operation, &root), "needs");

        let token = mint(
            &root.key,
            &k,
            "right(\"deploy\");\nright(\"host-access\");\nspace_prefix(\"my-app\");",
        );
        assert_eq!(check(&k, &token, &operation, &root), Ok(()));
    }

    /// A token for `deploy` in `my-app` that expires at `expiry_s`.
    fn expiring(root: &Signer, k: &PrivateKey, expiry_s: u64) -> Vec<u8> {
        mint(
            &root.key,
            k,
            &format!(
                "right(\"deploy\");\nspace_prefix(\"my-app\");\ncheck if time($t), $t <= {};",
                datalog_date(expiry_s)
            ),
        )
    }

    #[test]
    fn expiry_is_judged_by_the_operation_clock() {
        let root = Signer::new();
        let k = Signer::new().key;
        // T lies far in the past and far in the future of any test run.
        for t_s in [1_000_000_u64, 4_000_000_000] {
            let token = expiring(&root, &k, t_s);
            let operation = deploy_of("my-app", &["my-app"]);

            assert_eq!(
                check_at(&k, &token, &operation, &root, (t_s - 1) * 1000),
                Ok(())
            );
            refused_because(
                check_at(&k, &token, &operation, &root, (t_s + 1) * 1000),
                "time($t)",
            );
        }
    }

    #[test]
    fn an_operation_signed_by_another_key_than_the_holder_is_refused() {
        let root = Signer::new();
        let k = Signer::new().key;
        let thief = Signer::new().key;
        let token = mint(
            &root.key,
            &k,
            "right(\"deploy\");\nspace_prefix(\"my-app\");",
        );
        let operation = deploy_of("my-app", &["my-app"]);

        refused_because(check(&thief, &token, &operation, &root), "holder($k)");
        assert_eq!(check(&k, &token, &operation, &root), Ok(()));
    }

    #[test]
    fn a_token_from_another_root_key_is_refused() {
        let root = Signer::new();
        let other_root = Signer::new();
        let k = Signer::new().key;
        let token = mint(
            &other_root.key,
            &k,
            "right(\"deploy\");\nspace_prefix(\"my-app\");",
        );

        assert_eq!(
            check(&k, &token, &deploy_of("my-app", &["my-app"]), &root),
            Err("the delegation token is not signed by the root key".to_owned())
        );
    }

    #[test]
    fn a_backdated_operation_with_an_expired_token_is_refused_at_the_door() {
        let root = Signer::new();
        let k = Signer::new().key;
        let t_s = 2_000_000_000;
        let token = expiring(&root, &k, t_s);
        let operation = sign_with(
            &k,
            &deploy_of("my-app", &["my-app"]),
            token,
            clock((t_s - 1) * 1000),
        );

        assert!(token_expired_at(
            &operation,
            &root.authority(),
            (t_s + 1) * 1000
        ));
        assert!(!token_expired_at(
            &operation,
            &root.authority(),
            (t_s - 2) * 1000
        ));
    }
}
