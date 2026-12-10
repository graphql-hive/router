<p align="center">
  <img src="https://the-guild.dev/graphql/hive/github-org-image.png" alt="Hive GraphQL Platform" />
</p>

<h1 align="center">Hive Router</h1>

<p align="center">
  A fully open-source, MIT-licensed GraphQL <a href="https://the-guild.dev/graphql/hive/federation">Federation</a> router, built in Rust for performance and robustness.
</p>

<p align="center">
  <a href="https://the-guild.dev/graphql/hive/docs/router"><strong>Documentation</strong></a> ·
  <a href="https://github.com/graphql-hive/router/releases"><strong>Releases</strong></a> ·
  <a href="https://github.com/graphql-hive/router/pkgs/container/router"><strong>Docker image</strong></a> ·
  <a href="https://the-guild.dev/graphql/hive/blog"><strong>Blog</strong></a>
</p>

---

## Overview

Hive Router runs as a standalone binary or a Docker image. The query planner is bundled into the `hive-router` crate, so it can also be used as a library.

- **Federation-ready:** routes operations across subgraphs using a supergraph schema.
- **High performance:** built in Rust. See the [federation gateway performance comparison](https://the-guild.dev/graphql/hive/federation-gateway-performance).
- **Open source:** MIT licensed.

## Getting started

Head to the [documentation](https://the-guild.dev/graphql/hive/docs/router) for installation, configuration, and deployment guides.

## Documentation

The full documentation covers:

- Installation (binary, Docker, and more)
- Configuration reference
- Supergraph sources
- Deployment and operations

## Contributing

Contributions are welcome. To run the test suites locally:

```bash
cargo test_all   # unit tests
cargo test_e2e   # end-to-end tests
cargo test_qp    # query planner tests
cargo test_qpe   # plan executor tests
```

For exploring the query planner, see [bin/dev-cli/README.md](bin/dev-cli/README.md).

## License

Hive Router is released under the [MIT License](LICENSE_MIT).
