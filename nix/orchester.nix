# The orchester binary, built from this repository.
{
  lib,
  rustPlatform,
  pkg-config,
  protobuf,
  zstd,
}:
rustPlatform.buildRustPackage {
  pname = "orchester";
  version = (lib.importTOML ../crates/orchester/Cargo.toml).package.version;
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../crates
      # `orchester init <server>` runs it there.
      ../scripts/install.sh
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;
  cargoBuildFlags = [
    "-p"
    "orchester"
  ];
  nativeBuildInputs = [
    pkg-config
    protobuf
  ];
  # nixpkgs builds with its own zstd, so its fixes come with newer packages.
  buildInputs = [ zstd ];
  # CI's `check` job runs the tests.
  doCheck = false;
}
