# How a message moves through crew

1. `crew send` admits local mail to the SQLite store in the selected state directory. The sender can retry with the same ID and payload to identify a send that already committed.
2. For a manually operated recipient, `crew inbox` reserves unread mail, writes it to the terminal and records the read after the output flushes. A later invocation can show confirmed reads with `--all`. If output was interrupted, the claim stays fenced. `crew inbox RECIPIENT --fenced` explicitly retries eligible unconfirmed local output and can repeat a prior flush.
3. For a native worker, Core manages wake attempts and tracks receipt evidence from the addressed session and turn. Sending, reading and completing work are separate records. Core and native sessions have independent lifetimes.

The [provider-free example](setup.md) exercises the first two steps.

## Source map

| Component | Responsibility |
| --- | --- |
| [CLI](../crates/crew/src/main.rs) | Parse commands, select private state, submit requests and print inbox output. |
| [Core daemon](../crates/core/src/daemon.rs) | Own the Unix control socket, apply configuration and drive scheduling and recovery. |
| [Store](../crates/store/src) | Commit durable mail, inbox claims, queue and lifecycle state in SQLite. |
| [Sessions](../crates/session/src) and [launcher](../crates/core/src/launch.rs) | Manage native processes and their receipt boundaries. |
| [Records](../crates/records/src) and [observers](../crates/observe/src) | Read runtime records and project bounded views of crew activity. |
| [Web server](../crates/web/src) and [web client](../web) | Serve the optional local UI and its event stream. |
| [Command adapters](../bin) and [browser adapters](../browser) | Integrate configured providers in separate processes. |
