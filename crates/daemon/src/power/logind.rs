//! Suspend through logind over D-Bus (§19, D14.1).

use n0_future::StreamExt;
use types::{BoxFuture, InhibitorGuard, PowerControl, PowerError, SleepSignals};
use zbus::{Connection, Proxy};

const DESTINATION: &str = "org.freedesktop.login1";
const PATH: &str = "/org/freedesktop/login1";
const INTERFACE: &str = "org.freedesktop.login1.Manager";

/// `org.freedesktop.login1.Manager` on the system bus.
#[derive(Debug, Clone)]
pub(crate) struct LogindPower {
    connection: Connection,
}

fn unavailable(e: zbus::Error) -> PowerError {
    PowerError::Unavailable(e.to_string())
}

impl LogindPower {
    /// Connects to the system bus and checks that logind answers on it.
    pub(crate) async fn connect() -> Result<Self, PowerError> {
        let connection = Connection::system().await.map_err(unavailable)?;
        let power = Self { connection };
        power.can_suspend_now().await?;
        Ok(power)
    }

    async fn manager(&self) -> Result<Proxy<'static>, PowerError> {
        Proxy::new(&self.connection, DESTINATION, PATH, INTERFACE)
            .await
            .map_err(unavailable)
    }

    async fn can_suspend_now(&self) -> Result<bool, PowerError> {
        let answer: String = self
            .manager()
            .await?
            .call("CanSuspend", &())
            .await
            .map_err(unavailable)?;
        Ok(answer == "yes")
    }

    async fn sleep(&self, method: &'static str) -> Result<(), PowerError> {
        self.manager()
            .await?
            .call::<_, _, ()>(method, &(false,))
            .await
            .map_err(|e| PowerError::Other(format!("logind refused {method}: {e}")))
    }
}

impl PowerControl for LogindPower {
    fn suspend(&self) -> BoxFuture<'_, Result<(), PowerError>> {
        Box::pin(self.sleep("Suspend"))
    }

    fn hibernate(&self) -> BoxFuture<'_, Result<(), PowerError>> {
        Box::pin(self.sleep("Hibernate"))
    }

    fn can_suspend(&self) -> BoxFuture<'_, Result<bool, PowerError>> {
        Box::pin(self.can_suspend_now())
    }

    fn hold_delay_inhibitor(&self) -> BoxFuture<'_, Result<InhibitorGuard, PowerError>> {
        Box::pin(async move {
            let fd: zbus::OwnedFd = self
                .manager()
                .await?
                .call(
                    "Inhibit",
                    &("sleep", "orchester", "report power state", "delay"),
                )
                .await
                .map_err(unavailable)?;
            Ok(InhibitorGuard::new(fd))
        })
    }

    fn held_by_others(&self) -> BoxFuture<'_, Result<bool, PowerError>> {
        Box::pin(async move {
            let manager = self.manager().await?;
            let inhibitors: Vec<(String, String, String, String, u32, u32)> = manager
                .call("ListInhibitors", &())
                .await
                .map_err(unavailable)?;
            let inhibited = inhibitors.iter().any(|(what, who, _, mode, _, _)| {
                who != "orchester"
                    // Programs that only want to know hold a delay lock
                    // all the time (NetworkManager, desktops).
                    && mode == "block"
                    && what
                        .split(':')
                        .any(|what| what == "sleep" || what == "idle")
            });
            if inhibited {
                return Ok(true);
            }
            let sessions: Vec<(String, u32, String, String, zbus::OwnedObjectPath)> = manager
                .call("ListSessions", &())
                .await
                .map_err(unavailable)?;
            for (.., path) in sessions {
                let properties = Proxy::new(
                    &self.connection,
                    DESTINATION,
                    path,
                    "org.freedesktop.DBus.Properties",
                )
                .await
                .map_err(unavailable)?;
                let class: zbus::OwnedVariant = properties
                    .call("Get", &("org.freedesktop.login1.Session", "Class"))
                    .await
                    .map_err(unavailable)?;
                // A user's service manager has a session too; only people
                // logged in hold the node.
                if String::try_from(class).is_ok_and(|class| class == "user") {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }

    fn sleep_signals(&self) -> BoxFuture<'_, Result<SleepSignals, PowerError>> {
        Box::pin(async move {
            let signals = self
                .manager()
                .await?
                .receive_signal("PrepareForSleep")
                .await
                .map_err(unavailable)?;
            let signals: SleepSignals =
                Box::pin(signals.filter_map(|message| message.body().deserialize::<bool>().ok()));
            Ok(signals)
        })
    }
}
