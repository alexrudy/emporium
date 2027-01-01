# Emporium

Rust clients for various services and APIs

## Service clients

| Crate                               | What it is                                                                      |
|-------------------------------------|---------------------------------------------------------------------------------|
| [`b2-client`](services/b2-client)   | A Backblaze B2 API client and storage driver                                    |
| [`linode`](services/linode)         | A client for the Linode API                                                     |
| [`mailgun`](services/mailgun)       | A client for sending email with the Mailgun API                                 |
| [`octocat`](services/octocat)       | A GitHub App client: installation tokens, API access, and git credential helpers |
| [`onepassword`](services/onepassword) | Access 1Password secrets via the 1Password Connect API                        |
| [`tailscale`](services/tailscale)   | A minimal Tailscale API client and host tailnet address lookup                  |

## Storage

| Crate                              | What it is                                                                       |
|------------------------------------|----------------------------------------------------------------------------------|
| [`storage`](storage)               | Unified storage backends (local, memory, B2) built on `storage-driver`           |
| [`storage-driver`](storage-driver) | Traits that storage drivers implement to plug into the `storage` crate           |

## Building blocks

| Crate                      | What it is                                                                                 |
|----------------------------|--------------------------------------------------------------------------------------------|
| [`api-client`](api-client) | Building blocks for typed HTTP API clients: authentication, retries, timeouts, and pagination |
| [`echocache`](echocache)   | A simple cache for the results of async functions                                          |
| [`formdata`](formdata)     | Serialize serde values into `multipart/form-data` request bodies                           |
| [`mtls`](mtls)             | `rustls` configurations for mutual TLS between services, from PEM files                    |
| [`secret`](secret)         | A wrapper for secret values that keeps them out of debug output and zeroizes them on drop  |
| [`service-config`](service-config) | Load TOML configuration, warning about unknown settings instead of refusing them   |
| [`telemetry`](telemetry)   | Serde configuration for `tracing`: console, log file, journald and OpenTelemetry output    |
| [`tower-embed`](tower-embed) | Serve files embedded with `rust-embed` as a `tower` service                              |
| [`web-server`](web-server) | Serve an `axum` router with `hyperdriver`: standard middleware and graceful shutdown       |
| [`web-templates`](web-templates) | `minijinja` pages from embedded templates, with a shared Bootstrap layout             |
