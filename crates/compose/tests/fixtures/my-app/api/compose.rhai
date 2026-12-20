let api = container(#{
    image: "my-app/api:1",
    env: #{ DATABASE_URL: "postgres://app:" + secret("db_password") + "@db/myapp" },
    pin: Pin::NodeId("a3f9c12e"),
});
