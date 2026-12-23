//! The resolver on every node (D11.2): answers names under `internal.`
//! from the zone, only those a container may reach, and forwards every
//! other name to the host's resolvers.

use super::SharedZone;
use super::zone::{ZONE, normalize};
use hickory_server::proto::op::{Metadata, ResponseCode};
use hickory_server::proto::rr::rdata::{A, AAAA};
use hickory_server::proto::rr::{Name, RData, Record, RecordType};
use hickory_server::server::{Request, RequestHandler, ResponseHandler, ResponseInfo};
use hickory_server::zone_handler::MessageResponseBuilder;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;
use types::{BoxFuture, SpacePath};

/// How long a client may cache an answer from the zone, in seconds:
/// replicas move (D9.5), so not long.
const TTL: u32 = 5;

/// What the resolver answers to one question.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Answer {
    /// `NOERROR` with these records (none: the name exists, but has no
    /// record of the asked type).
    Records(Vec<Record>),
    /// Any other response code, e.g. `NXDOMAIN` or `SERVFAIL`.
    Code(ResponseCode),
}

/// Where names outside `internal.` are looked up.
pub(crate) trait Upstream: Send + Sync + 'static {
    fn lookup(&self, name: Name, record_type: RecordType) -> BoxFuture<'_, Answer>;
}

/// The space of the container with an address, if it is one.
pub(crate) type Sources = Arc<dyn Fn(IpAddr) -> Option<SpacePath> + Send + Sync>;

/// What the containers may ask about names outside `internal.`, by their
/// egress ([`crate::net::firewall::Firewall`]).
pub(crate) trait Outside: Send + Sync + 'static {
    /// Whether the container at `source` may ask for `name`. An address
    /// that is no container of this node may not: another node's resolver
    /// is no way around a container's own.
    fn allows(&self, source: IpAddr, name: &str) -> bool;

    /// Lets the container reach `addresses`, which it is about to get as
    /// an answer.
    fn learn<'a>(
        &'a self,
        source: IpAddr,
        addresses: &'a [IpAddr],
    ) -> BoxFuture<'a, anyhow::Result<()>>;
}

/// Answers DNS questions for the containers of this node.
#[derive(Clone)]
pub(crate) struct DnsHandler {
    pub(crate) zone: SharedZone,
    pub(crate) sources: Sources,
    pub(crate) upstream: Arc<dyn Upstream>,
    pub(crate) outside: Arc<dyn Outside>,
    /// The cluster's IPv6 /48, for the AAAA records (D6.9).
    pub(crate) v6_prefix: Ipv6Addr,
    /// Told of every container a name of the zone is asked for, so a
    /// container whose replicas all sleep gets woken (D14.5).
    pub(crate) asked: Option<Arc<dyn Fn(types::ContainerPath) + Send + Sync>>,
}

impl DnsHandler {
    /// The answer to `name` (`record_type`) asked from `source`.
    pub(crate) async fn answer(
        &self,
        source: IpAddr,
        name: &Name,
        record_type: RecordType,
    ) -> Answer {
        let asked = normalize(&name.to_ascii());
        if !in_zone(&asked) {
            return self.forward(source, name, &asked, record_type).await;
        }
        // A name of the zone exists only for a container that may reach it.
        let Some(space) = (self.sources)(source) else {
            return Answer::Code(ResponseCode::NXDomain);
        };
        let found = match super::zone::container_of(&asked) {
            Some(container) if crate::net::isolation::related(&space, &container.space) => {
                if let Some(told) = &self.asked {
                    told(container);
                }
                super::lock(&self.zone).lookup(&asked)
            }
            _ => Vec::new(),
        };
        if found.is_empty() {
            return Answer::Code(ResponseCode::NXDomain);
        }
        let record = |data| Record::from_rdata(name.clone(), TTL, data);
        Answer::Records(match record_type {
            RecordType::A => found.into_iter().map(|a| record(RData::A(A(a)))).collect(),
            RecordType::AAAA => found
                .into_iter()
                .map(|a| record(RData::AAAA(AAAA(crate::net::v6::mirror(self.v6_prefix, a)))))
                .collect(),
            _ => Vec::new(),
        })
    }

    /// The host's resolvers' answer to a name outside the zone, if the
    /// container at `source` may ask for it.
    async fn forward(
        &self,
        source: IpAddr,
        name: &Name,
        asked: &str,
        record_type: RecordType,
    ) -> Answer {
        if !self.outside.allows(source, asked) {
            return Answer::Code(ResponseCode::NXDomain);
        }
        let answer = self.upstream.lookup(name.clone(), record_type).await;
        if let Answer::Records(records) = &answer {
            let addresses: Vec<IpAddr> = records
                .iter()
                .filter_map(|record| match record.data {
                    RData::A(A(a)) => Some(IpAddr::V4(a)),
                    RData::AAAA(AAAA(a)) => Some(IpAddr::V6(a)),
                    _ => None,
                })
                .collect();
            if let Err(e) = self.outside.learn(source, &addresses).await {
                tracing::warn!(%source, error = %e, "could not open the addresses of a name for a container");
                return Answer::Code(ResponseCode::ServFail);
            }
        }
        answer
    }

    /// Answers one request on `handle`.
    async fn respond<R: ResponseHandler>(&self, request: &Request, mut handle: R) -> ResponseInfo {
        let builder = MessageResponseBuilder::from_message_request(request);
        let failed = |metadata: &Metadata| {
            let mut metadata = Metadata::response_from_request(metadata);
            metadata.response_code = ResponseCode::ServFail;
            ResponseInfo::from(hickory_server::proto::op::Header {
                metadata,
                counts: Default::default(),
            })
        };
        let info = match request.request_info() {
            Ok(info) => info,
            Err(_) => {
                let response = builder.error_msg(&request.metadata, ResponseCode::FormErr);
                return handle
                    .send_response(response)
                    .await
                    .unwrap_or_else(|_| failed(&request.metadata));
            }
        };
        let name: Name = info.query.name().clone().into();
        let record_type = info.query.query_type();
        let answer = self.answer(info.src.ip(), &name, record_type).await;
        let sent = match answer {
            Answer::Records(records) => {
                let mut metadata = Metadata::response_from_request(&request.metadata);
                metadata.recursion_available = true;
                metadata.authoritative = in_zone(&normalize(&name.to_ascii()));
                let response = builder.build(metadata, records.iter(), [], [], []);
                handle.send_response(response).await
            }
            Answer::Code(code) => {
                let response = builder.error_msg(&request.metadata, code);
                handle.send_response(response).await
            }
        };
        sent.unwrap_or_else(|e| {
            tracing::debug!(error = %e, "could not answer a dns request");
            failed(&request.metadata)
        })
    }
}

/// Whether a normalized name lies in `internal.`.
fn in_zone(name: &str) -> bool {
    name == ZONE || name.ends_with(&format!(".{ZONE}"))
}

// `RequestHandler` is an `async_trait`; this is its expansion.
impl RequestHandler for DnsHandler {
    fn handle_request<'life0, 'life1, 'async_trait, R, T>(
        &'life0 self,
        request: &'life1 Request,
        response_handle: R,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ResponseInfo> + Send + 'async_trait>>
    where
        R: 'async_trait + ResponseHandler,
        T: 'async_trait + hickory_server::net::runtime::Time,
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(self.respond(request, response_handle))
    }
}

const RESOLV_CONF: &str = "/etc/resolv.conf";

/// The host's resolvers, from `/etc/resolv.conf`, read again when the file
/// changes: a laptop moves to another network, or the network comes up
/// after the daemon.
pub(crate) struct HostUpstream {
    current: std::sync::Mutex<Resolvers>,
}

#[derive(Default)]
struct Resolvers {
    /// When the file they come from was changed.
    changed: Option<std::time::SystemTime>,
    resolver: Option<hickory_resolver::TokioResolver>,
}

impl HostUpstream {
    pub(crate) fn from_system() -> Self {
        let upstream = Self {
            current: Default::default(),
        };
        upstream.resolver();
        upstream
    }

    /// The resolvers the file names now; `None` while it names none.
    fn resolver(&self) -> Option<hickory_resolver::TokioResolver> {
        let changed = std::fs::metadata(RESOLV_CONF)
            .and_then(|file| file.modified())
            .ok();
        let mut current = self.current.lock().expect("resolvers lock");
        if current.resolver.is_none() || current.changed != changed {
            let read = hickory_resolver::TokioResolver::builder_tokio()
                .and_then(|builder| builder.build());
            match read {
                Ok(resolver) => {
                    *current = Resolvers {
                        changed,
                        resolver: Some(resolver),
                    }
                }
                Err(e) if current.changed != changed => {
                    tracing::warn!(error = %e, "cannot read the host's resolvers; other names than those under internal. do not resolve");
                    current.changed = changed;
                }
                Err(_) => {}
            }
        }
        current.resolver.clone()
    }
}

impl Upstream for HostUpstream {
    fn lookup(&self, name: Name, record_type: RecordType) -> BoxFuture<'_, Answer> {
        Box::pin(async move {
            use hickory_resolver::net::{DnsError, NetError};
            let Some(resolver) = self.resolver() else {
                return Answer::Code(ResponseCode::ServFail);
            };
            match resolver.lookup(name, record_type).await {
                Ok(lookup) => Answer::Records(lookup.answers().to_vec()),
                Err(NetError::Dns(DnsError::NoRecordsFound(none))) => match none.response_code {
                    ResponseCode::NoError => Answer::Records(Vec::new()),
                    code => Answer::Code(code),
                },
                Err(e) => {
                    tracing::debug!(error = %e, "the host's resolvers did not answer");
                    Answer::Code(ResponseCode::ServFail)
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dns::zone::Zone;
    use std::collections::BTreeMap;
    use std::net::Ipv4Addr;
    use std::sync::Mutex;
    use std::time::Instant;
    use types::ContainerPath;

    const WEB: Ipv4Addr = Ipv4Addr::new(10, 213, 1, 2);
    const API: Ipv4Addr = Ipv4Addr::new(10, 213, 1, 3);
    const WORKER: Ipv4Addr = Ipv4Addr::new(10, 213, 2, 2);

    fn path(space: &str, name: &str) -> ContainerPath {
        ContainerPath::new(space.parse().unwrap(), name)
    }

    fn name(text: &str) -> Name {
        Name::from_ascii(text).unwrap()
    }

    /// Asks no one; counts the questions and answers `example.com.` only.
    #[derive(Default)]
    struct FakeUpstream {
        asked: Mutex<Vec<(Name, RecordType)>>,
    }

    impl Upstream for FakeUpstream {
        fn lookup(&self, asked: Name, record_type: RecordType) -> BoxFuture<'_, Answer> {
            Box::pin(async move {
                self.asked
                    .lock()
                    .unwrap()
                    .push((asked.clone(), record_type));
                if asked == name("example.com.") && record_type == RecordType::A {
                    Answer::Records(vec![Record::from_rdata(
                        asked,
                        300,
                        RData::A(A(Ipv4Addr::new(93, 184, 216, 34))),
                    )])
                } else {
                    Answer::Code(ResponseCode::NXDomain)
                }
            })
        }
    }

    /// `my-app/api` may ask for anything, `my-app` for example.com only;
    /// remembers the addresses it opened.
    #[derive(Default)]
    struct FakeOutside {
        opened: Mutex<Vec<(IpAddr, Vec<IpAddr>)>>,
    }

    impl Outside for FakeOutside {
        fn allows(&self, source: IpAddr, name: &str) -> bool {
            source == IpAddr::V4(API) || (source == IpAddr::V4(WEB) && name == "example.com.")
        }

        fn learn<'a>(
            &'a self,
            source: IpAddr,
            addresses: &'a [IpAddr],
        ) -> BoxFuture<'a, anyhow::Result<()>> {
            Box::pin(async move {
                self.opened
                    .lock()
                    .unwrap()
                    .push((source, addresses.to_vec()));
                Ok(())
            })
        }
    }

    fn handler(upstream: Arc<FakeUpstream>) -> DnsHandler {
        let mut zone = Zone::default();
        zone.announce(
            iroh::SecretKey::from_bytes(&[1; 32]).public(),
            vec![
                (path("my-app", "web"), 0, WEB),
                (path("my-app/api", "api"), 0, API),
                (path("my-app/workers", "worker"), 0, WORKER),
            ],
            Instant::now(),
        );
        let sources: BTreeMap<IpAddr, SpacePath> = [
            (IpAddr::V4(WEB), "my-app".parse().unwrap()),
            (IpAddr::V4(API), "my-app/api".parse().unwrap()),
            (IpAddr::V4(WORKER), "my-app/workers".parse().unwrap()),
        ]
        .into();
        DnsHandler {
            zone: Arc::new(Mutex::new(zone)),
            sources: Arc::new(move |source| sources.get(&source).cloned()),
            upstream,
            outside: Arc::new(FakeOutside::default()),
            v6_prefix: "fd12:3456:789a::".parse().unwrap(),
            asked: None,
        }
    }

    fn addresses(answer: &Answer) -> Vec<IpAddr> {
        match answer {
            Answer::Records(records) => records
                .iter()
                .filter_map(|record| match record.data {
                    RData::A(A(a)) => Some(IpAddr::V4(a)),
                    RData::AAAA(AAAA(a)) => Some(IpAddr::V6(a)),
                    _ => None,
                })
                .collect(),
            Answer::Code(code) => panic!("answered {code}"),
        }
    }

    #[tokio::test]
    async fn answers_a_name_in_the_same_space_and_hides_a_sibling() {
        let upstream = Arc::new(FakeUpstream::default());
        let handler = handler(upstream.clone());
        let api = IpAddr::V4(API);

        // Its parent space, its own, in any case and without the final dot.
        let web = handler
            .answer(api, &name("web.my-app.internal."), RecordType::A)
            .await;
        assert_eq!(addresses(&web), [IpAddr::V4(WEB)]);
        let own = handler
            .answer(api, &name("API.api.my-app.internal"), RecordType::A)
            .await;
        assert_eq!(addresses(&own), [IpAddr::V4(API)]);
        // The AAAA record mirrors the A one.
        let web_v6 = handler
            .answer(api, &name("web.my-app.internal."), RecordType::AAAA)
            .await;
        assert_eq!(
            addresses(&web_v6),
            [IpAddr::V6(crate::net::v6::mirror(handler.v6_prefix, WEB))]
        );
        // A parent sees its child.
        let child = handler
            .answer(
                IpAddr::V4(WEB),
                &name("api.api.my-app.internal."),
                RecordType::A,
            )
            .await;
        assert_eq!(addresses(&child), [IpAddr::V4(API)]);

        // The sibling space does not exist for it.
        assert_eq!(
            handler
                .answer(api, &name("worker.workers.my-app.internal."), RecordType::A)
                .await,
            Answer::Code(ResponseCode::NXDomain)
        );
        // Nor does anything for an address that is no container's.
        assert_eq!(
            handler
                .answer(
                    IpAddr::V4(Ipv4Addr::new(10, 213, 9, 9)),
                    &name("web.my-app.internal."),
                    RecordType::A
                )
                .await,
            Answer::Code(ResponseCode::NXDomain)
        );
        // A name of the zone that no replica has.
        assert_eq!(
            handler
                .answer(api, &name("db.my-app.internal."), RecordType::A)
                .await,
            Answer::Code(ResponseCode::NXDomain)
        );
        // A known name has no record of another type.
        assert_eq!(
            handler
                .answer(api, &name("web.my-app.internal."), RecordType::MX)
                .await,
            Answer::Records(Vec::new())
        );
        // Names of the zone never leave the node.
        assert!(upstream.asked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn names_outside_are_answered_as_the_egress_says() {
        let upstream = Arc::new(FakeUpstream::default());
        let outside = Arc::new(FakeOutside::default());
        let handler = DnsHandler {
            outside: outside.clone(),
            ..handler(upstream.clone())
        };
        let web = IpAddr::V4(WEB);
        let address = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));

        let listed = handler
            .answer(web, &name("example.com."), RecordType::A)
            .await;
        assert_eq!(addresses(&listed), [address]);
        assert_eq!(*outside.opened.lock().unwrap(), [(web, vec![address])]);

        for source in [web, IpAddr::V4(Ipv4Addr::new(10, 213, 9, 9))] {
            assert_eq!(
                handler
                    .answer(source, &name("other.example."), RecordType::A)
                    .await,
                Answer::Code(ResponseCode::NXDomain)
            );
        }
        assert_eq!(
            *upstream.asked.lock().unwrap(),
            [(name("example.com."), RecordType::A)],
            "a refused name never leaves the node"
        );
    }

    #[tokio::test]
    async fn forwards_other_names() {
        let upstream = Arc::new(FakeUpstream::default());
        let handler = handler(upstream.clone());

        let answer = handler
            .answer(IpAddr::V4(API), &name("example.com."), RecordType::A)
            .await;

        assert_eq!(
            addresses(&answer),
            [IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]
        );
        assert_eq!(
            handler
                .answer(IpAddr::V4(API), &name("nothing.example."), RecordType::A)
                .await,
            Answer::Code(ResponseCode::NXDomain)
        );
        assert_eq!(
            *upstream.asked.lock().unwrap(),
            [
                (name("example.com."), RecordType::A),
                (name("nothing.example."), RecordType::A)
            ]
        );
    }
}
