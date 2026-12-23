# The nixpkgs that the node image is built from: a release of the stable branch.
fetchTarball {
  url = "https://releases.nixos.org/nixos/26.11/nixos-26.11.3221.1fbe61b5b277/nixexprs.tar.xz";
  sha256 = "1niikf4381q610xlrx1p8bv2yqjyrnwf2ck0307p3apnygks51r8";
}
