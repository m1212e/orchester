# orchester

Run containers on a few of your own servers, without a control plane.

orchester is one program. On a server it is the daemon that runs containers; on
your laptop it is the command you deploy with. All servers are equal: none is a
manager that the others need, and any of them can fail.

- **Deploys without downtime.** Health checks, one replica at a time, and a
  broken version stops at the first one.
- **HTTPS by itself.** Caddy or Traefik get their routes and certificates from
  what you deploy.
- **Data that survives a server.** A replicated volume is on several servers at
  once, and its container moves to one that has it.
- **A private network.** Containers find each other by name on every server,
  over WireGuard, or through NAT where WireGuard cannot go.
- **Signed by you.** Every change is signed with your SSH key. A server that is
  broken into cannot deploy anything or let others in.

> [!NOTE]
> orchester is new. Try it with something you can lose first, and keep
> [backups](docs/operations.md#backups).

## Start

You need a Linux server with systemd (x86_64 or aarch64) that you can reach over
SSH as root, and an Ed25519 key in your SSH agent (`ssh-add -l` lists it). That
key becomes the root key of your cluster, so keep a copy somewhere safe.

Install the command on your machine, Linux or macOS:

```bash
curl -fsSL https://raw.githubusercontent.com/m1212e/orchester/main/scripts/install.sh | sh
```

Make the first server a cluster, and let others join. This installs what they
need:

```bash
orchester init root@server-1
orchester join root@server-2
orchester join root@server-3
orchester nodes
```

Describe what to run in `hello/compose.rhai`:

```rhai
let web = container(#{
    image: "traefik/whoami:v1.10",
    replicas: 2,
    ports: [port(#{ container: 80, host: 8080, expose: true })],
    health_check: health_check(#{ path: "/health", port: 80 }),
});
```

Replicas run on different servers, so with a single one write `replicas: 1`.
Deploy it; the command ends when every replica works:

```bash
orchester deploy hello
curl http://server-1:8080
```

And look around:

```bash
orchester status              # the cluster, live in the terminal
orchester ps                  # where containers run
orchester logs -f hello/web
```

`orchester exec shop/db` opens a shell in a container that has one.

[examples/shop](examples/shop/compose.rhai) is a bigger example: a website with
HTTPS and a replicated database.

## Read on

- [The compose file](docs/compose.md): everything a container can have
- [Operations](docs/operations.md): firewall, updates, backups, monitoring,
  access for others, and what to do when a server fails
- [orchester.md](orchester.md): how it works inside, and why

## How many servers

| Servers | What works |
|---|---|
| 1 | Everything but surviving its failure. |
| 2 | When one fails, the replicas on the other go on, but nothing starts anew until it is back: one of two is no majority, and it cannot tell a failure from a broken connection. Do not use replicated volumes. |
| 3 or more | One can fail: its containers start elsewhere, with their replicated data. The third can be a small one that runs no containers (`orchester node cordon`). |

## Build it yourself

You need [Rust](https://rustup.rs) and `protoc`.

```bash
cargo build --release -p orchester
cargo test --workspace        # the end-to-end tests need Docker: just e2e
```
