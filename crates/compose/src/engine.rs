//! The Rhai engine `compose.rhai` files run in. serde does all type
//! checking of the values; nothing is validated by hand per field.

use rhai::serde::{from_dynamic, to_dynamic};
use rhai::{
    Array, Dynamic, Engine, EvalAltResult, Map, Module, module_resolvers::DummyModuleResolver,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use types::{
    AwakeWhen, ContainerSpec, Egress, HealthCheck, LoadBalance, NodeSection, NodeSelector, Pin,
    Port, PowerMode, PowerPolicy, Protocol, ProxyBackend, ProxyConfig, ResourceHints, Restart,
    VolumeMode, VolumeSpec,
};

/// The longest string a file can hold or make.
const MAX_STRING: usize = 64 * 1024;

type Result<T> = std::result::Result<T, Box<EvalAltResult>>;

/// An engine with the limits every file runs under and nothing
/// registered.
fn sandbox() -> Engine {
    let mut engine = Engine::new();

    // A compose file only describes containers. It must not run forever,
    // use up memory or load other code.
    engine
        .set_max_operations(1_000_000)
        .set_max_call_levels(32)
        .set_max_expr_depths(64, 32)
        .set_max_string_size(MAX_STRING)
        .set_max_array_size(1024)
        .set_max_map_size(1024)
        .set_module_resolver(DummyModuleResolver::new())
        .disable_symbol("eval")
        .set_allow_shadowing(false);
    engine.on_print(|text| tracing::info!("{text}"));
    engine.on_debug(|text, _, _| tracing::info!("{text}"));
    engine
}

/// Where `file("...")` reads: the directory of the compose file that runs,
/// inside the directory that is deployed.
#[derive(Debug, Default)]
pub(crate) struct FileScope {
    /// Both canonical.
    pub(crate) root: PathBuf,
    pub(crate) dir: PathBuf,
}

/// The text of a file next to the compose file. Only files of the deployed
/// directory: a compose file from somewhere else must not read, say, the
/// admin's keys into a container.
fn read_file(scope: &FileScope, name: &str) -> Result<String> {
    let fail = |why: &dyn std::fmt::Display| format!("file `{name}`: {why}");
    let path = scope.dir.join(name).canonicalize().map_err(|e| fail(&e))?;
    if !path.starts_with(&scope.root) {
        return Err(fail(&"is outside of the deployed directory").into());
    }
    let size = std::fs::metadata(&path).map_err(|e| fail(&e))?.len();
    if size > MAX_STRING as u64 {
        return Err(fail(&format!("is larger than {} KiB", MAX_STRING / 1024)).into());
    }
    Ok(std::fs::read_to_string(&path).map_err(|e| fail(&e))?)
}

pub(crate) fn engine(files: Rc<RefCell<FileScope>>) -> Engine {
    let mut engine = sandbox();
    engine.register_type_with_name::<ContainerSpec>("Container");
    engine.register_fn("container", |map: Map| -> Result<ContainerSpec> {
        let spec: ContainerSpec = from_dynamic(&map.into())?;
        spec.validate()?;
        Ok(spec)
    });

    // Nested values stay maps; their constructors only report a mistake at
    // the line it was made on.
    engine.register_fn("volume", checked::<VolumeSpec>);
    engine.register_fn("port", checked::<Port>);
    engine.register_fn("resources", checked::<ResourceHints>);
    engine.register_fn("proxy", checked::<ProxyConfig>);
    engine.register_fn("health_check", checked::<HealthCheck>);

    register_enum(&mut engine, "VolumeMode", |module| {
        unit(module, "Static", VolumeMode::Static)?;
        unit(module, "Dynamic", VolumeMode::Dynamic)
    });
    register_enum(&mut engine, "Protocol", |module| {
        unit(module, "Tcp", Protocol::Tcp)?;
        unit(module, "Udp", Protocol::Udp)
    });
    register_enum(&mut engine, "Restart", |module| {
        unit(module, "Always", Restart::Always)?;
        unit(module, "OnFailure", Restart::OnFailure)?;
        unit(module, "Never", Restart::Never)
    });
    register_enum(&mut engine, "LoadBalance", |module| {
        unit(module, "RoundRobin", LoadBalance::RoundRobin)?;
        unit(module, "LeastConnections", LoadBalance::LeastConnections)?;
        unit(module, "Sticky", LoadBalance::Sticky)?;
        unit(module, "Random", LoadBalance::Random)
    });
    register_enum(&mut engine, "ProxyBackend", |module| {
        unit(module, "Caddy", ProxyBackend::Caddy)?;
        unit(module, "Traefik", ProxyBackend::Traefik)
    });
    register_enum(&mut engine, "Pin", |module| {
        unit(module, "Auto", Pin::Auto)?;
        module.set_native_fn("Node", |name: &str| to_dynamic(Pin::Node(name.to_owned())));
        module.set_native_fn("NodeId", |id: &str| to_dynamic(Pin::NodeId(id.to_owned())));
        Ok(())
    });
    register_enum(&mut engine, "Egress", |module| {
        unit(module, "All", Egress::All)?;
        unit(module, "Overlay", Egress::Overlay)?;
        unit(module, "None", Egress::None)?;
        module.set_native_fn("Domains", |domains: Array| {
            to_dynamic(Egress::Domains(from_dynamic(&domains.into())?))
        });
        Ok(())
    });
    register_enum(&mut engine, "AwakeWhen", |module| {
        unit(module, "Running", AwakeWhen::Running)?;
        module.set_native_fn("Busy", |map: Map| {
            let busy: Busy = from_dynamic(&map.into())?;
            to_dynamic(AwakeWhen::Busy {
                busy_check: busy.busy_check,
            })
        });
        Ok(())
    });

    // Nothing is resolved here: the node replaces the placeholder when it
    // starts the container.
    engine.register_fn("secret", |name: &str| format!("${{secret:{name}}}"));
    engine.register_fn("file", move |name: &str| read_file(&files.borrow(), name));

    engine
}

/// The engine `cluster.rhai` runs in (D14.3): `node(..)` and `power(..)`.
/// Every node section made is pushed to `sections`.
pub(crate) fn cluster_engine(sections: Rc<RefCell<Vec<NodeSection>>>) -> Engine {
    let mut engine = sandbox();
    engine.register_type_with_name::<NodeSection>("Node");
    engine.register_type_with_name::<PowerPolicy>("Power");
    engine.register_fn("power", power_policy);
    engine.register_fn("node", move |mut map: Map| -> Result<NodeSection> {
        let power = match map.remove("power") {
            None => PowerPolicy::default(),
            Some(value) if value.is::<PowerPolicy>() => value.cast::<PowerPolicy>(),
            Some(value) => match value.try_cast::<Map>() {
                Some(map) => power_policy(map)?,
                None => return Err("power: expected power(#{ .. })".into()),
            },
        };
        let selector: Selector = from_dynamic(&map.into())?;
        let selector = match (selector.name, selector.id) {
            (Some(name), None) => NodeSelector::Name(name),
            (None, Some(id)) => NodeSelector::Id(id),
            (Some(_), Some(_)) => {
                return Err("a node section takes `name` or `id`, not both".into());
            }
            (None, None) => return Err("a node section needs `name` or `id`".into()),
        };
        let section = NodeSection { selector, power };
        sections.borrow_mut().push(section.clone());
        Ok(section)
    });
    register_enum(&mut engine, "PowerMode", |module| {
        unit(module, "Suspend", PowerMode::Suspend)?;
        unit(module, "Hibernate", PowerMode::Hibernate)
    });
    engine
}

/// The map `node(..)` takes besides `power`. `wake_hook` is not a field:
/// it runs a command, so only the node's own `config.toml` sets it (§19).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selector {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    id: Option<String>,
}

/// The map `power(..)` takes; see [`Selector`] for `wake_hook`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PowerMap {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    idle_timeout: Option<String>,
    #[serde(default)]
    mode: Option<PowerMode>,
}

fn power_policy(map: Map) -> Result<PowerPolicy> {
    let map: PowerMap = from_dynamic(&map.into())?;
    let defaults = PowerPolicy::default();
    let idle_timeout_secs = match map.idle_timeout {
        None => defaults.idle_timeout_secs,
        Some(text) => humantime::parse_duration(&text)
            .map_err(|e| format!("idle_timeout `{text}`: {e}"))?
            .as_secs(),
    };
    Ok(PowerPolicy {
        enabled: map.enabled.unwrap_or(defaults.enabled),
        idle_timeout_secs,
        mode: map.mode.unwrap_or(defaults.mode),
    })
}

/// The map `AwakeWhen::Busy` takes.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Busy {
    #[serde(default)]
    busy_check: Option<Vec<String>>,
}

/// Reads a map as a `T` and gives it back as a map.
fn checked<T: Serialize + DeserializeOwned>(map: Map) -> Result<Dynamic> {
    to_dynamic(from_dynamic::<T>(&map.into())?)
}

fn unit<T: Serialize>(module: &mut Module, name: &str, value: T) -> Result<()> {
    module.set_var(name, to_dynamic(value)?);
    Ok(())
}

fn register_enum(engine: &mut Engine, name: &str, fill: impl FnOnce(&mut Module) -> Result<()>) {
    let mut module = Module::new();
    // The values are plain data, so filling cannot fail.
    fill(&mut module).expect("enum variants serialize");
    engine.register_static_module(name, module.into());
}
