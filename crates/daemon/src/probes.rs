//! Whether the replicas of this node work: how they are asked, and what
//! their answers make of them.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use types::{ContainerId, ContainerRuntime, Health, Probe};

/// How often a replica is asked that has not passed yet: what waits for it
/// should not wait for a whole interval.
const WHILE_STARTING: Duration = Duration::from_secs(1);
/// The most bytes of an answer that are read to find its status.
const MAX_STATUS_LINE: usize = 1024;

/// What the answers of a replica say so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    /// It has not passed since it started.
    Starting,
    Healthy,
    Unhealthy,
}

/// The health check of one replica.
#[derive(Debug, Clone)]
pub(crate) struct Check {
    pub(crate) health: Health,
    pub(crate) state: State,
    /// When the replica started.
    pub(crate) since: Instant,
    /// Failures in a row that count.
    failures: u32,
    /// Why it failed last, until it passes.
    pub(crate) trouble: Option<String>,
    next: Instant,
    /// Whether an answer is awaited.
    asked: bool,
}

impl Check {
    /// The check of a replica that just started.
    pub(crate) fn starting(health: Health, now: Instant) -> Self {
        Self {
            health,
            state: State::Starting,
            since: now,
            failures: 0,
            trouble: None,
            next: now,
            asked: false,
        }
    }

    /// The check of a replica that ran before the daemon started: it
    /// counts as healthy until it fails, so that a restart of the daemon
    /// takes nothing down.
    pub(crate) fn running(health: Health, now: Instant) -> Self {
        Self {
            state: State::Healthy,
            ..Self::starting(health, now)
        }
    }

    /// Whether to ask now; if so, an answer is awaited from then on.
    pub(crate) fn due(&mut self, now: Instant) -> bool {
        let due = !self.asked && self.next <= now;
        self.asked |= due;
        due
    }

    /// Notes an answer; returns whether the state changed.
    pub(crate) fn answered(&mut self, answer: Result<(), String>, now: Instant) -> bool {
        self.asked = false;
        let before = self.state;
        match answer {
            Ok(()) => {
                self.failures = 0;
                self.trouble = None;
                self.state = State::Healthy;
            }
            Err(trouble) => {
                self.trouble = Some(trouble);
                let excused = self.state == State::Starting
                    && now.saturating_duration_since(self.since) < self.health.start;
                if !excused {
                    self.failures = self.failures.saturating_add(1);
                }
                if self.failures >= self.health.retries {
                    self.state = State::Unhealthy;
                }
            }
        }
        self.next = now
            + match self.state {
                State::Starting => self.health.interval.min(WHILE_STARTING),
                State::Healthy | State::Unhealthy => self.health.interval,
            };
        self.state != before
    }
}

/// Asks a replica whether it works; the error says why it does not.
pub(crate) async fn ask(
    runtime: &dyn ContainerRuntime,
    id: &ContainerId,
    address: Option<Ipv4Addr>,
    health: &Health,
) -> Result<(), String> {
    let asking = async {
        let reach = |port: u16| address.map(|address| (address, port)).ok_or(NO_NETWORK);
        match &health.probe {
            Probe::Command(command) => match runtime.exec(id, command).await {
                Ok(0) => Ok(()),
                Ok(status) => Err(format!("`{}` exited with {status}", command.join(" "))),
                Err(e) => Err(format!("could not run `{}`: {e}", command.join(" "))),
            },
            Probe::Tcp { port } => TcpStream::connect(reach(*port)?)
                .await
                .map(|_| ())
                .map_err(|e| format!("port {port}: {e}")),
            Probe::Http { port, path } => {
                let status = http_status(reach(*port)?, path)
                    .await
                    .map_err(|e| format!("GET :{port}{path}: {e}"))?;
                match status {
                    200..=399 => Ok(()),
                    _ => Err(format!("GET :{port}{path} answered {status}")),
                }
            }
        }
    };
    tokio::time::timeout(health.timeout, asking)
        .await
        .unwrap_or_else(|_| Err(format!("no answer within {} s", health.timeout.as_secs())))
}

const NO_NETWORK: &str = "the container network of this node is not up";

/// The status a server answers `GET path` with.
async fn http_status(address: (Ipv4Addr, u16), path: &str) -> std::io::Result<u16> {
    let mut stream = TcpStream::connect(address).await?;
    let (host, port) = address;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUser-Agent: orchester-health-check\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    let mut answer = Vec::new();
    while !answer.contains(&b'\n') && answer.len() < MAX_STATUS_LINE {
        let mut part = [0; 256];
        match stream.read(&mut part).await? {
            0 => break,
            read => answer.extend_from_slice(&part[..read]),
        }
    }
    status_of(&answer).ok_or_else(|| std::io::Error::other("the answer is not HTTP"))
}

/// The status in the first line of an HTTP answer.
fn status_of(answer: &[u8]) -> Option<u16> {
    let line = answer.split(|b| *b == b'\n').next()?;
    let mut words = std::str::from_utf8(line).ok()?.split_ascii_whitespace();
    words.next()?.starts_with("HTTP/").then_some(())?;
    words.next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn health(probe: Probe) -> Health {
        Health {
            probe,
            interval: Duration::from_secs(10),
            timeout: Duration::from_secs(1),
            retries: 3,
            start: Duration::from_secs(60),
            restart: true,
        }
    }

    fn failed() -> Result<(), String> {
        Err("no".to_owned())
    }

    #[test]
    fn a_starting_replica_may_fail_until_its_start_is_over() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut check = Check::starting(health(Probe::Tcp { port: 1 }), start);

        assert!(check.due(at(0)));
        assert!(!check.due(at(5)), "an answer is awaited");
        for secs in 0..59 {
            assert!(!check.answered(failed(), at(secs)));
        }
        assert_eq!(check.state, State::Starting);
        assert!(check.due(at(60)), "asked every second until it passes");
        check.answered(failed(), at(60));
        check.answered(failed(), at(61));
        assert!(check.answered(failed(), at(62)));
        assert_eq!(check.state, State::Unhealthy);
        assert_eq!(check.trouble.as_deref(), Some("no"));
    }

    #[test]
    fn a_healthy_replica_fails_only_after_several_failures_in_a_row() {
        let start = Instant::now();
        let mut check = Check::starting(health(Probe::Tcp { port: 1 }), start);

        assert!(check.answered(Ok(()), start));
        for _ in 0..5 {
            assert!(!check.answered(failed(), start));
            assert!(!check.answered(failed(), start));
            assert!(!check.answered(Ok(()), start));
        }
        assert_eq!(check.state, State::Healthy);
        for _ in 0..3 {
            check.answered(failed(), start);
        }
        assert_eq!(check.state, State::Unhealthy);
        assert!(check.answered(Ok(()), start), "it can recover");
        assert_eq!(check.trouble, None);
        assert!(!check.due(start + Duration::from_secs(9)));
        assert!(check.due(start + Duration::from_secs(10)));
    }

    /// Answers one connection with `answer`; returns the port.
    async fn serve_once(answer: &'static str) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let _ = stream.read(&mut request).await.unwrap();
            stream.write_all(answer.as_bytes()).await.unwrap();
        });
        port
    }

    #[tokio::test]
    async fn an_http_check_passes_below_400() {
        let runtime = crate::runtime::HelperRuntime::new("/nonexistent");
        let id = ContainerId("my-app/web/0".to_owned());
        let ask = async |answer: &'static str| {
            let health = health(Probe::Http {
                port: serve_once(answer).await,
                path: "/health".to_owned(),
            });
            super::ask(&runtime, &id, Some(Ipv4Addr::LOCALHOST), &health).await
        };

        assert_eq!(ask("HTTP/1.1 204 No Content\r\n\r\n").await, Ok(()));
        assert_eq!(ask("HTTP/1.0 302 Found\r\n\r\n").await, Ok(()));
        let error = ask("HTTP/1.1 503 Service Unavailable\r\n\r\n").await;
        assert!(error.unwrap_err().ends_with("/health answered 503"));
        assert!(ask("SSH-2.0-OpenSSH\r\n").await.is_err());
        assert!(ask("").await.is_err());
    }

    #[tokio::test]
    async fn a_server_that_accepts_and_says_nothing_fails_in_time() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let runtime = crate::runtime::HelperRuntime::new("/nonexistent");
        let id = ContainerId("my-app/web/0".to_owned());
        let local = Some(Ipv4Addr::LOCALHOST);

        let http = health(Probe::Http {
            port,
            path: "/".to_owned(),
        });
        let error = ask(&runtime, &id, local, &http).await.unwrap_err();
        assert_eq!(error, "no answer within 1 s");
        let tcp = health(Probe::Tcp { port });
        assert_eq!(ask(&runtime, &id, local, &tcp).await, Ok(()));
        assert!(ask(&runtime, &id, None, &tcp).await.is_err());
    }
}
