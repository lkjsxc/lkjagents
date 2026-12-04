# lkjagents

lkjagents is a local orchestration system for AI agent teams. Its `crew` CLI and Rust Core maintain durable addressed mail, assignments, queues, timers and native session evidence in SQLite. The optional browser UI observes the same state; provider adapters are opt-in.

- Durable mail and inbox reservations; explicit acknowledgement and replay fences.
- Independent native session lifetimes, queue admission and parent/child delegation.
- SQLite-backed scheduling, bounded observer APIs and an optional TypeScript UI.
- Provider integration code for Codex, Claude and browser-backed assistants. Native/provider installation requires separate configuration, supported runtimes and credentials; it is not part of the offline quickstart.

## Quickstart (Linux)

Install a current Rust toolchain (edition 2024), a C toolchain, Git, Python 3 and, for the UI, Node.js and npm. Dependencies are fetched from crates.io and npm; no provider account is required for the smoke test.

```sh
cargo build --locked -p crew
./scripts/smoke.sh target/debug/crew
```

To include the web UI before building:

```sh
npm --prefix web ci
npm --prefix web run check
npm --prefix web run build
cargo build --locked -p crew
```

Run `crew` against an explicitly chosen private directory and configuration, not an existing installation:

```sh
export CREW_STATE="$(mktemp -d)"
chmod 700 "$CREW_STATE"
cp examples/core.json "$CREW_STATE/core.json"
target/debug/crew core --config "$CREW_STATE/core.json"
```

In another terminal, export the same `CREW_STATE`, then run `target/debug/crew status` and `target/debug/crew --help`. The default example has no sessions, remote services, detached jobs, or automations. To start the optional local UI, copy `examples/ui.toml`, replace its `state_dir` with the absolute private directory, and run `target/debug/crew ui --config PATH`. Keep it on loopback; never expose it without independent authentication and authorization. Stop the processes before removing the state directory.

See [configuration](docs/setup.md), [architecture](docs/architecture.md) and the [example worker charter](charters/common.md). `cargo test --locked --workspace` runs the Rust unit tests. Provider-dependent fixtures are not included in the public smoke guarantee.

## Security and scope

Run with a dedicated unprivileged account. Do not share state, browser profiles, provider credentials, logs or session recordings. Native launch and optional browser transports require deployment-specific configuration; host-specific operational integrations are not distributed. Review provider terms and local security requirements before enabling them. This is an initial source release, not a turn-key production deployment.

Apache-2.0; see [LICENSE](LICENSE) and [NOTICE](NOTICE).
