// A database with a volume on every replica, and a proxy in front of the web server.
let helper_image = "postgres:16";

let db = container(#{
    image: helper_image,
    replicas: 3,
    volumes: [volume(#{ name: "pgdata", mount: "/var/lib/postgresql/data", mode: VolumeMode::Dynamic, replicas: 2 })],
    env: #{ POSTGRES_PASSWORD: secret("db_password"), POSTGRES_DB: "myapp" },
    ports: [port(#{ container: 5432 })],
    resources: resources(#{ memory_mb: 512, cpu_millicores: 250 }),
    pin: Pin::Auto,
});

let web_server = container(#{
    image: "nginx:1",
    proxy: proxy(#{
        subdomain: "www",
        port: 80,
        strategy: LoadBalance::LeastConnections,
        health_check: health_check(#{ path: "/health" }),
    }),
    backend: ProxyBackend::Caddy,
    pin: Pin::Node("node-4"),
});
