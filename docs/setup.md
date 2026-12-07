# Local setup

Build the CLI from the [repository root](../README.md#try-it-on-linux). Run the following commands from that checkout in two terminals.

## Start Core

In terminal one, create a private state directory. Copy the path printed by `printf` for terminal two. Core stays in the foreground.

```sh
export CREW_STATE="$(mktemp -d)"
printf '%s\n' "$CREW_STATE"
target/debug/crew core --config examples/core.json
```

The directory must be an absolute, canonical path owned by your user with mode 0700. Core creates its SQLite database, lock and Unix socket there. The [example configuration](../examples/core.json) enables the two external recipients and starts no provider sessions or detached jobs.

## Send and read mail

In terminal two, set `CREW_STATE` to the path printed in terminal one. Add the local binary directory to this shell's path.

```sh
export CREW_STATE=/replace/with/printed/path
export PATH="$PWD/target/debug:$PATH"
crew status
crew send lead --from owner --id parser-review 'Please review the parser change.'
crew inbox lead
crew inbox lead
```

The send returns JSON with `"outcome":"admitted"`. The first inbox read prints the review request. The second prints `(no unread mail for lead)`. A successful inbox read records the acknowledgement.

Stop Core with Ctrl-C in terminal one and rerun its last command with the same state directory. In terminal two, retry the original send and inspect the mailbox.

```sh
crew send lead --from owner --id parser-review 'Please review the parser change.'
crew inbox lead
crew inbox lead --all
```

The retry returns `"outcome":"noop"` with the original message ID. The ordinary inbox stays empty. The final command shows previously acknowledged mail and then reads any current unread mail. Use a new ID for a new request.

Stop Core with Ctrl-C when finished. Keep the directory to resume later, or remove the disposable directory after stopping all processes that use it.

## Optional web UI

Build the assets before compiling the binary that will serve them. You need Node.js and npm for this step.

```sh
npm --prefix web ci
npm --prefix web run check
npm --prefix web run build
cargo build --locked -p crew
```

With Core running, use terminal two to generate a UI configuration from the example and start the server. This command assumes the temporary directory created above.

```sh
sed "s|/absolute/path/to/private/state|$CREW_STATE|" examples/ui.toml > "$CREW_STATE/ui.toml"
target/debug/crew ui --config "$CREW_STATE/ui.toml"
```

Open `http://127.0.0.1:8080`. To change the port, update `listen`, `allowed_hosts` and `allowed_origins` together. Keep the server on loopback. Remote access requires independent authentication and authorization.

## Native and browser adapters

The public snapshot includes provider adapters and the Rust session manager. Native launch requires executable pins, a service account with appropriate permissions, and an operator-provided isolation helper. The bundled native isolation entry point refuses launch until configured. Lead and concierge holders use `CREW_WORKSPACE` as their working directory, with `~/workspace` as the default. Create that directory before launching a holder. Remote browser work additionally requires an explicit SSH destination in `EDGE_HOST` and an installed broker. Use dedicated profiles and keep credentials and session recordings outside the checkout.

Read the [architecture](architecture.md) for the configuration and session entry points. Run `cargo test --locked --workspace` for the Rust suite and `./scripts/smoke.sh target/debug/crew` for the local mail workflow.
