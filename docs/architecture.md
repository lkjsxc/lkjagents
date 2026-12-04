# lkjagents architecture

`crates/crew` defines the CLI. `crates/core` owns command admission, timers, mail routing and native-session orchestration; `crates/store` is the durable SQLite kernel. `crates/session` provides process and receipt boundaries. `crates/records` and `crates/observe` read and project records. `crates/web` serves the optional local UI, built from `web/` using TypeScript. Provider adapters in `bin/` and `browser/` are separate processes.

A new command is not proof that a provider performed the requested effect. Admission, effect attempts, receipts and completion are separate durable transitions. An uncertain delivery remains fenced until positive evidence resolves it. Native sessions and Core have independent lifetimes. UI reads use bounded pages and a multiplexed event stream.

This snapshot contains no private operational state, deployment history, live credentials or provider sessions. The source is published as a single isolated release commit.
