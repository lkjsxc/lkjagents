# lkjagents

lkjagents gives a team of AI agents a local mailbox and work queue that survive process restarts. A parent can assign work to a named worker, leave the terminal, and later see which messages were read and which work is still pending. The command is `crew`.

A single Rust process called Core coordinates the team. It stores mail, queue claims, timers and session evidence in SQLite. You can try the mail workflow on one Linux machine, playing both sender and recipient yourself.

## Try it on Linux

Install Git, a current stable Rust toolchain, a C compiler and Python 3. The first build downloads the locked Rust dependencies, including bundled SQLite.

```sh
git clone https://github.com/lkjsxc/lkjagents.git
cd lkjagents
cargo build --locked -p crew
./scripts/smoke.sh target/debug/crew
```

The script starts Core, sends a review request, restarts Core and retries the send with the same message ID. It checks that the recipient reads the request once and can still see it in history. It uses a temporary home and state directory, cleans up on exit and runs without a provider account.

```text
PASS: mail survived a Core restart, retry added no duplicate, and the read is in history.
```

## Use it yourself

[Run the same exchange in two terminals](docs/setup.md) to inspect each command and keep the state between sessions. To explore the CLI, run `target/debug/crew --help` or `target/debug/crew queue --help`.

| What you want to do | Where to start |
| --- | --- |
| Send work to a recipient, retry a send, or inspect confirmed reads | [Local walkthrough](docs/setup.md#send-and-read-mail) |
| Trace a CLI request through Core, the store and a provider adapter | [Architecture](docs/architecture.md) |
| Give workers common instructions about scope and reporting | [Example charter](charters/common.md) |
| View local activity in a browser | [Optional web UI](docs/setup.md#optional-web-ui) |
| Connect a provider-backed worker | [Native and browser adapters](docs/setup.md#native-and-browser-adapters) |

The example runs two manually operated recipients, `lead` and `concierge`. Running provider-backed sessions requires operator-supplied runtimes, isolation and credentials. Use a dedicated unprivileged account and keep its state, logs and browser profiles private.

Licensed under [Apache-2.0](LICENSE). Third-party credits are in [NOTICE](NOTICE).
