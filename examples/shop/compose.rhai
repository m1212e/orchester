// A small shop: a web server with two replicas behind Caddy, which gets
// certificates for BASE_DOMAIN by itself, and a database whose data is on
// two nodes.
//
//   orchester secrets set shop/db_password
//   orchester deploy examples/shop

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
    env: #{ BASE_DOMAIN: "example.com" },
});

let web = container(#{
    image: "traefik/whoami:v1.10",
    replicas: 2,
    ports: [port(#{ container: 80 })],
    env: #{ DATABASE_URL: "postgres://shop:" + secret("db_password") + "@db.shop:5432/shop" },
    resources: resources(#{ memory_mb: 128, cpu_millicores: 250 }),
    proxy: proxy(#{
        subdomain: "www",
        port: 80,
        health_check: health_check(#{ path: "/health" }),
    }),
});

let db = container(#{
    image: "postgres:17-alpine",
    volumes: [volume(#{
        name: "data",
        mount: "/var/lib/postgresql/data",
        mode: VolumeMode::Dynamic,
        replicas: 2,
        size_gb: 1,
    })],
    env: #{
        POSTGRES_USER: "shop",
        POSTGRES_PASSWORD: secret("db_password"),
        PGDATA: "/var/lib/postgresql/data/db",
    },
});
