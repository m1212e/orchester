//! The Rhai engine `compose.rhai` files run in. serde does all type
//! checking of the values; nothing is validated by hand per field.

use rhai::serde::{from_dynamic, to_dynamic};
use rhai::{Dynamic, Engine, EvalAltResult, Map, Module, module_resolvers::DummyModuleResolver};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use types::{
    AwakeWhen, ContainerSpec, HealthCheck, LoadBalance, Pin, Port, ProxyBackend, ProxyConfig,
    ResourceHints, VolumeMode, VolumeSpec,
};

type Result<T> = std::result::Result<T, Box<EvalAltResult>>;

pub(crate) fn engine() -> Engine {
    let mut engine = Engine::new();

    // A compose file only describes containers. It must not run forever,
    // use up memory or load other code.
    engine
        .set_max_operations(1_000_000)
        .set_max_call_levels(32)
        .set_max_expr_depths(64, 32)
        .set_max_string_size(64 * 1024)
        .set_max_array_size(1024)
        .set_max_map_size(1024)
        .set_module_resolver(DummyModuleResolver::new())
        .disable_symbol("eval")
        .set_allow_shadowing(false);
    engine.on_print(|text| tracing::info!("{text}"));
    engine.on_debug(|text, _, _| tracing::info!("{text}"));

    engine.register_type_with_name::<ContainerSpec>("Container");
    engine.register_fn("container", |map: Map| -> Result<ContainerSpec> {
        from_dynamic(&map.into())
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

    engine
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
