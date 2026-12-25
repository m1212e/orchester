# The compose file

A deployment is a directory. Its name is the root *space*, its `compose.rhai`
describes containers, and each subdirectory with a `compose.rhai` is a space
below:

```
shop/
  compose.rhai          # shop/edge, shop/db
  api/compose.rhai      # shop/api/server
  workers/compose.rhai  # shop/workers/mailer
```

Files are written in [Rhai](https://rhai.rs), a small scripting language. Every
variable at the top that holds a `container(#{ … })` is a container with the name
of the variable (`_` becomes `-`). You can use other variables, functions, `if`
and loops around that.

```bash
orchester validate shop          # check it, without a cluster
orchester deploy shop --dry-run  # what would change
orchester deploy shop
```

What the directory no longer describes, a deployment removes. Data of volumes
stays until `orchester volumes remove`.

## A container

```rhai
let server = container(#{
    image: "ghcr.io/example/server:1.4.2",
    replicas: 2,
    command: ["/server", "--verbose"],
    env: #{ LOG_LEVEL: "info", TOKEN: secret("api_token") },
    ports: [port(#{ container: 8080 })],
    resources: resources(#{ memory_mb: 512, cpu_millicores: 500 }),
    health_check: health_check(#{ path: "/health", port: 8080 }),
});
```

| Field | Default | |
|---|---|---|
| `image` | | What to run. Without a registry it comes from Docker Hub. |
| `replicas` | `1` | How many. Each runs on a server of its own. |
| `share_node` | `false` | Let replicas share a server when there are too few. |
| `command` | the image's | A list: the program and its arguments. |
| `env` | | Environment variables. |
| `files` | | [Files](#files-and-secrets) to put into the container. |
| `ports` | | What it [listens on](#ports). |
| `volumes` | | [Data](#volumes) that outlives the container. |
| `proxy` | | The [website](#websites) it serves. |
| `backend` | | Makes it [the proxy](#websites) itself. |
| `health_check` | | How to tell [whether it works](#health-checks-and-updates). |
| `resources` | no limit | `memory_mb` and `cpu_millicores` (1000 is one core) at most. |
| `egress` | `Egress::All` | What it may [connect to](#network). |
| `pin` | | `Pin::Node("server-2")` or `Pin::NodeId("a3f9c12e")` for one server, `Pin::Auto` to stay where it first ran. |
| `restart` | `Restart::Always` | `Restart::OnFailure` or `Restart::Never` for jobs. |
| `stop_seconds` | `10` | Time to end after SIGTERM, before SIGKILL. |
| `parallel_updates` | `1` | How many replicas a deployment replaces at once. |
| `power` | `AwakeWhen::Running` | With [power management](operations.md#servers-that-sleep): `AwakeWhen::Busy(#{ … })` lets the server sleep while the container is idle. |

## Files and secrets

Store a secret once. It is encrypted, and only the servers can read it:

```bash
orchester secrets set shop/db_password
```

`secret("db_password")` stands for its value in `env` and `files`. It is looked up
in the space of the container and then in those above. `file("…")` is the text of
a file of the deployed directory.

```rhai
let server = container(#{
    image: "ghcr.io/example/server:1.4.2",
    env: #{ DATABASE_URL: "postgres://shop:" + secret("db_password") + "@db:5432/shop" },
    files: #{
        "/etc/server/config.toml": "listen = \":8080\"\n",
        "/run/secrets/token": secret("api_token"),
    },
});
```

After changing a secret, `orchester redeploy shop` restarts what uses it.

## Ports

Containers reach each other on any port; `ports` is for reaching them from
outside, and tells the other parts of orchester what a container listens on.

```rhai
let game = container(#{
    image: "ghcr.io/example/game:3",
    ports: [
        port(#{ container: 8080 }),                              // only inside
        port(#{ container: 9000, host: 9000 }),                  // on servers with a replica
        port(#{ container: 25565, host: 25565, expose: true }),  // on every server
        port(#{ container: 19132, host: 19132, protocol: Protocol::Udp }),
    ],
});
```

With `expose` every server passes connections on to a replica that works. When the
replica is on another server, the container sees that server as the client.

## Websites

One container is the proxy: `backend: ProxyBackend::Caddy` or
`ProxyBackend::Traefik`, with that image. Others say with `proxy` what they serve,
in the same space or one below. Routes and certificates follow by themselves.

```rhai
let edge = container(#{
    image: "caddy:2",
    backend: ProxyBackend::Caddy,
    ports: [
        port(#{ container: 80, host: 80, expose: true }),
        port(#{ container: 443, host: 443, expose: true }),
    ],
    volumes: [volume(#{
        name: "certificates",
        mount: "/data",
        mode: VolumeMode::Dynamic,
        size_gb: 1,
    })],
    env: #{ BASE_DOMAIN: "example.com", ACME_EMAIL: "admin@example.com" },
});

let web = container(#{
    image: "ghcr.io/example/web:7",
    replicas: 2,
    proxy: proxy(#{
        subdomain: "www",  // www.example.com
        port: 3000,
        health_check: health_check(#{ path: "/health" }),
    }),
});

let api = container(#{
    image: "ghcr.io/example/api:7",
    proxy: proxy(#{ domain: "shop.example.org", path: "/api", port: 8080 }),
});
```

Point the DNS records of the names at one or more of your servers.

- **The proxy's `env`**: `BASE_DOMAIN`; `HTTPS`, which is `auto` (Let's Encrypt,
  the default), `internal` (a certificate of its own) or `off`; `ACME_EMAIL`.
- **`strategy`**: `LoadBalance::RoundRobin` (the default), `LeastConnections`,
  `Random` or `Sticky`. Traefik has no `Random`.
- **Your own Caddyfile**: put it in with `files` at `/etc/caddy/Caddyfile` and
  write `import /etc/orchester/Caddyfile` in it.
- Use one replica of the proxy: several do not share their certificates. With the
  certificates in a replicated volume, as here, the proxy starts on another server
  within a minute when its own fails. With one or two servers, leave out `mode` and
  `size_gb`; the proxy then waits for its server.

## Volumes

```rhai
let db = container(#{
    image: "postgres:17-alpine",
    env: #{ POSTGRES_PASSWORD: secret("db_password"), PGDATA: "/var/lib/postgresql/data/db" },
    volumes: [
        volume(#{
            name: "data",
            mount: "/var/lib/postgresql/data",
            mode: VolumeMode::Dynamic,
            replicas: 3,
            size_gb: 20,
        }),
        volume(#{ name: "cache", mount: "/cache" }),
    ],
});
```

| `mode` | |
|---|---|
| `VolumeMode::Static` (the default) | The data is on the server where the container first ran, and the container stays there. When that server fails, it waits for it. |
| `VolumeMode::Dynamic` | The data is on `replicas` servers (3 by default). A write that the program asked to be safe (`fsync`) is on all of them that keep up. When a server fails, the container starts on another one with the data. Needs three servers. |

- Each replica of a container has volumes of its own. Replicated volumes are not a
  shared directory.
- `size_gb` (10 by default) is the most a replicated volume holds. It takes only
  the space its data needs, and can grow later but not shrink.
- A replicated volume is an ext4 disk with a `lost+found` in it. Databases want an
  empty directory, so give them one below, like `PGDATA` above.
- `host_path: "/srv/media"` mounts a directory of the server. Whoever deploys it
  needs the `host-access` right, and root has to allow it on the server once:
  `orchester helper allow-host-path /srv/media`.
- `read_only: true` mounts it so that the container cannot write.

## Health checks and updates

```rhai
let server = container(#{
    image: "ghcr.io/example/server:1.4.2",
    replicas: 3,
    health_check: health_check(#{ path: "/health", port: 8080, interval_seconds: 5 }),
});

let worker = container(#{
    image: "ghcr.io/example/worker:1.4.2",
    health_check: health_check(#{ command: ["/worker", "check"] }),
});
```

A `path` is asked over HTTP and has to answer with a status below 400, a `port`
alone has to accept connections, a `command` in the container has to exit with 0.

| Field | Default | |
|---|---|---|
| `interval_seconds` | `10` | Between two checks. |
| `timeout_seconds` | `5` | For one check. |
| `retries` | `3` | Failures in a row that count. |
| `start_seconds` | `60` | How long a new replica may fail before it counts. |
| `restart` | `true` | Restart a replica that fails. |

A replica that fails gets no more connections. A deployment replaces a replica only
when those before it work, so with two replicas or more a new version causes no
interruption, and one that does not work stops at the first. Without a health check
a replica counts as working 10 seconds after its start.

## Network

A container finds another by its name in the same space (`db`), and with the space
from elsewhere: `db.shop`, or in full `db.shop.internal`. A name leads to all
replicas that work.

Containers reach those in their own space, above it and below it, but not in spaces
beside it: `shop/api` and `shop/workers` both reach `shop`, not each other. Put what
they share into `shop`.

`egress` limits what a container connects to: `Egress::All`, `Egress::Overlay` (only
other containers), `Egress::None`, or some names:

```rhai
let mailer = container(#{
    image: "ghcr.io/example/mailer:2",
    egress: Egress::Domains(["smtp.example.com", "*.example.org"]),
});
```

## Jobs

```rhai
let migrate = container(#{
    image: "ghcr.io/example/server:1.4.2",
    command: ["/server", "migrate"],
    restart: Restart::OnFailure,
});
```

A job that ended runs again when its container changes, or with `orchester redeploy`.

## Private images

```bash
orchester registry login ghcr.io --username example
```

With `--space shop` only the containers below `shop` use it.
