//! Records the target triple the daemon is built for (D12): `daemon::TARGET`.

fn main() {
    let target = std::env::var("TARGET").expect("cargo sets TARGET for build scripts");
    println!("cargo:rustc-env=ORCHESTER_TARGET={target}");
    println!("cargo:rerun-if-changed=build.rs");
}
