# Operations

## Servers and firewall

A server needs Linux with systemd, x86_64 or aarch64, and containerd 1.7 or newer.
With Linux 5.14 or newer, a proxy drops no request when its routes change.
`orchester init` and `orchester join` install containerd and the other packages over
SSH, as root or as a user whose `sudo` asks for no password. This was tried on
Ubuntu 24.04. Debian, Fedora, RHEL, openSUSE and Arch should work, but were not
tried yet.

Open these ports between your servers, and those that your containers use:

| Port | For |
|---|---|
| UDP 11204 | orchester itself |
| UDP 51820 | The containers' network, over WireGuard. Without it their traffic goes through UDP 11204, which is slower. |
| TCP 22 | Your access |

Servers behind NAT can take part. They then meet through public relays of
[iroh](https://iroh.computer), which see encrypted traffic only, or through a server
of yours that is reachable. If no server should ever talk to the relays, set
`n0_services = false` in `/etc/orchester/config.toml` and restart orchester.

As root, orchester runs as the user `orchester`; only its helper, which starts
containers and sets up the network, is root.

```bash
systemctl status orchester orchester-helper
journalctl -u orchester -f
```

## Keys

The key that `orchester init` used is the root key. Whoever has it controls the
cluster. Keep a copy offline: without it you cannot change the cluster any more.
Give others, and your CI, keys of their own that can do less:

```bash
orchester keys add ci --pubkey ci.pub --allow deploy,host-access --space shop
```

`host-access` is for deployments that use ports or directories of the servers, or a
proxy. Whoever has it can listen on any free port of every server; without it a key
deploys only what other containers reach.

That writes `ci.biscuit`, a token for this key. With both, a pipeline deploys:

```bash
ORCHESTER_IDENTITY=ci_key orchester deploy shop --token ci.biscuit
```

`orchester keys list` shows the keys, `orchester keys revoke` ends one, and
`orchester root-key rotate` replaces the root key.

A server cannot deploy anything, but it can read the secrets of the cluster, as it
may have to run any container. If one was broken into, remove it and make new
secrets:

```bash
orchester node remove <id> --rotate-secrets-key
```

Until you remove it, such a server can also do harm to the others: it takes part in
keeping replicated volumes, so it can change their data, and it can fill disks, as
there is no limit yet on what a member reports. It cannot deploy, let servers in, or
open a shell in containers of other servers.

## Upgrades

```bash
orchester cluster upgrade --version 1.2.0
orchester cluster upgrade --status
orchester cluster upgrade --rollback
```

Servers are upgraded one after the other, and containers go on meanwhile. A server
on which the new version does not start goes back to the old one. Where the
containers' network cannot use WireGuard, connections between servers are
interrupted for a few seconds while one restarts its daemon. Upgrade the command on
your machine first, by installing it again.

## Backups

A backup of the cluster has the deployments, pins and secrets, encrypted with a
passphrase or to a key. It does not have the data of volumes:

```bash
orchester cluster backup cluster.age
orchester volumes list
orchester volumes backup shop/db data -o db.tar
```

The container is paused while its volume is read, so that the files fit together.
A replicated volume is not a backup: what a program deletes is gone everywhere.

To run them from cron, give the passphrase in `ORCHESTER_BACKUP_PASSPHRASE`, or
encrypt to an SSH key with `--recipient`.

To bring everything back, also in a new cluster:

```bash
orchester init root@new-server
orchester cluster restore cluster.age
orchester volumes restore shop/db data -i db.tar
```

## Monitoring

`orchester status` shows the cluster live. For Prometheus, name an address in
`/etc/orchester/config.toml` on each server, and restart orchester:

```toml
metrics_listen = "127.0.0.1:9464"
```

There is no password, so do not use a public address. Worth an alert:

| Metric | |
|---|---|
| `orchester_node_up == 0` | A server is gone. |
| `orchester_replica_running == 0` | A replica does not run. |
| `orchester_volume_copy_in_sync == 0` | A copy of a volume is behind. |
| `increase(orchester_container_oom_kills_total[1h]) > 0` | A container had too little memory. |

## Maintenance

```bash
orchester node drain <id>            # move its containers away
orchester node drain <id> --cancel   # it takes containers again
orchester node cordon <id>           # no new ones, those there stay
```

After a restart a server comes back by itself. Containers whose volume is static
cannot move: they are down until their server is back.

## When a server fails

- **For a while**: with three servers or more, its containers start on others after
  about a minute. When it is back, it stops what runs elsewhere now.
- **For good**: `orchester node remove <id>`, then `orchester join` a new one. The
  copies of replicated volumes are made anew on the servers that are left. Data of
  static volumes that was on it is gone; restore it from a backup.
- **More than half at once**: what runs goes on, but nothing is started or moved
  until more than half of the servers see each other again.

## Servers that sleep

A server at home can suspend itself when it is idle, and the others wake it when
they need it. Describe this in a `cluster.rhai`:

```rhai
node(#{
    name: "server-3",
    power: power(#{ enabled: true, idle_timeout: "30m", mode: PowerMode::Suspend }),
});
```

```bash
orchester cluster apply cluster.rhai
```

The server needs Wake-on-LAN, and one in the same network stays awake to wake it.
A container keeps its server awake unless it has
`power: AwakeWhen::Busy(#{ busy_check: ["/app", "is-busy"] })`.

## When something does not work

```bash
orchester ps                 # says why a container does not run
orchester logs shop/web
orchester nodes              # who is there, and how they reach each other
orchester -v <command>       # what the command does
```

On the server, `sudo orchester helper check` tells what is missing to run
containers.

## Remove orchester from a server

Remove it from the cluster first, with `orchester node remove <id>`. Then, on it:

```bash
systemctl disable --now orchester orchester-helper
rm -r /etc/orchester /etc/systemd/system/orchester.service \
      /etc/systemd/system/orchester-helper.service \
      /usr/local/lib/orchester /usr/local/bin/orchester /var/lib/orchester
```

The data of volumes is in `/var/lib/orchester-volumes`. Containers that still run
end with the next restart of the machine.
