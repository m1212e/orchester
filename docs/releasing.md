# Releasing orchester-os

The design is in `orchester.md` §27, the spec of the workflows in D19.11. This
is how to set the keys up once and how to release after that.

## Once: the keys

On a machine you trust, with Nix installed, in a checkout of this repository:

```bash
nix run -f nix keys -- os-keys
ssh-keygen -t ed25519 -N "" -C orchester-os-release -f os-keys/release
```

`os-keys` now holds every key. Keep a copy offline, in two places:

- `release` signs releases. Whoever has it can run code on every node that
  updates automatically.
- `PK.key` and `KEK.key` are needed only to change the Secure Boot keys of
  machines that enrolled them. They never go to GitHub.
- `pcr.key` decides whether a node opens its `/var` after an update. **If it is
  lost or replaced at once, every encrypted node loses its data.** A new one has
  to be enrolled by a version still signed with the old one.

Build the public half of the release key into orchester. It replaces a throwaway
key whose private half is public:

```bash
cp os-keys/release.pub crates/helper/src/release.pub
```

Commit that to main. No image made before this commit may be handed out.

Then create two environments (repository settings, Environments):

| Environment | Protection | Used by |
|---|---|---|
| `os-release` | required reviewer: you; deployment tags: `os-v*` | `os-release.yml` |
| `os-packages` | no reviewer; deployment branches: `main` | `os-packages.yml` |

Both hold the same two secrets:

```bash
for environment in os-release os-packages; do
  gh secret set OS_RELEASE_KEY --env "$environment" < os-keys/release
  tar -cz -C os-keys db.key db.pem pcr.key pcr.pub auto | base64 -w0 |
    gh secret set OS_KEYS --env "$environment"
done
```

Protect `main` and tags `os-v*` in the repository settings. Whoever can push to
`main` can change `os-packages.yml`, and that gets at the keys without a reviewer.

`db` also trusts Microsoft's UEFI certificates for third parties, because the
firmware of many network and storage cards is signed with them and a server may
not start without it. The certificates for Windows are not in it.

## A new version

1. Raise `nix/os/version` on main. If the daily workflow released since the last
   version, also take over `nix/nixpkgs.nix` of its last tag, and choose a
   version above that tag; the workflow refuses the release otherwise.
2. `git tag os-v<version> && git push origin os-v<version>`
3. Approve the run once the image tests passed.

Clusters with `orchester cluster os-updates` turned on install it by themselves.
Nodes look at GitHub's latest release, so other releases of this repository must
not be marked as the latest.

## Newer system packages

`os-packages.yml` runs every day and needs nobody. It builds the last release
with the newest packages of the stable NixOS branch. If that closes a CVE of
CVSS 7 or higher, it releases at once; otherwise once a week. It opens an issue if
it fails, if a CVE of CVSS 9 or higher stays without a fix for 3 days, and 30
days before the NixOS release loses its support.
