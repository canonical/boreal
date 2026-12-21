# Run and inspect workflows

If you have a lab account, connect with `ssh alice@lab.example` (substitute
your own username and host). Boreal opens a restricted workflow shell, not a
general-purpose Unix shell. To try the same workflow interface without a
deployed lab or to work offline, use the [local QEMU VM](vm.md).

## Use the interactive shell

Type `workers` to see workers, workflow aliases, and access levels. Worker
selectors use `worker/user`. To start another user's worker, you need `write`
access and the worker must be configured to serve your account.
For example, the starter lab has an `example` worker with one public workflow:

```text
run example --id job-42
```

Forms and choice lists open below the command without clearing earlier output.
The form asks for input and shows a summary. The target starts only after final
confirmation.
Press Enter to accept a default, Esc to edit a previous answer, or Ctrl+C to
abandon the form without printing the draft. In a choice list, Up/Down moves
the selection and Left/Right changes pages. Field help comes from the Rust
input type's doc comments.

- If a worker exports several workflows, Boreal uses its declared default, if
  any. Otherwise, choose an alias in the form. Pass `--workflow ALIAS` to select
  explicitly, for example `--workflow count-characters`.
- Use `run example/bob` to select Bob's worker. For a worker in your own
  account, you can omit the `/user` suffix, as in `run example`. The run
  belongs to **you** either way; the selected worker keeps its own credentials.
- If you omit `--id`, Boreal generates a workflow ID.
- Use `--input-json` to skip the form or to supply input the form cannot
  represent. Use `--no-ask` when you want missing required values to produce an
  error rather than a prompt.
- Use `run example --id job-42 --follow` to print the workflow ID on
  submission, wait for that run, and print its final result. Leaving the wait
  with Ctrl+C does not cancel the workflow.

After submission, use `list` to find executions, `status job-42` to check the
state, `view job-42` to inspect a live run, or `result job-42` to see the output
when it is available. These commands respect lab permissions. Only the run
owner can cancel a workflow; `cancel job-42` asks for confirmation (`[y/N]`).
Use `permissions` to inspect the policy visible to your account.

Use `list bob` to list workflows you can read in Bob's account. This excludes
private runs Bob started on another account's worker. For a specific execution,
append `/bob` to its ID, as in `result job-42/bob`. The final slash separates
the owner, so if an ID contains a slash, always append the owner explicitly:
`result suite/job-42/alice` looks up the ID `suite/job-42` in Alice's account.

### Browse field candidates

If a field offers **Ctrl+F Browse candidates**, you can still type it manually.
Ctrl+F opens a separate form for the lookup workflow. Press Enter to fetch
after completing that form, even when it has no fields. This starts only the
lookup, with a separate `boreal-lookup-…` workflow ID.

Type to search without case sensitivity. An optional label is shown instead
of the raw value, but both match the query. Use Up/Down or Ctrl+P/Ctrl+N to
move. Enter fills the field with the exact selected value; review it and press
Enter again to accept the field. The target still requires final confirmation.

Esc leaves the picker or lookup wait without changing your draft; Ctrl+C
abandons the target form. Neither cancels a dispatched lookup. If the wait
times out, returns no candidates, or fails, continue manually or explicitly
try browsing again. An unknown start may still have reached Temporal; use the
lookup ID to identify it. The UI does not retry starts automatically. Scripts,
`--input-json` (including `-`), and `--no-ask` bypass browsing entirely.

### Navigate the live view

In `view`, long Steps & IO text and live event summaries wrap to fit the
terminal. Press Tab to switch panes, or `1` for Steps & IO and `2` for the event
log. Scroll the active pane with Up/Down (or `k`/`j`) and Page Up/Page Down. Use
Home (`g`) to jump to the top or End (`G`) to jump to the bottom.

The event log follows new events by default. Scrolling it pauses follow;
press End (`G`) to jump to the latest event and resume, or `f` to toggle follow.
Press `r` to refresh or `q`/Esc to return to the shell without affecting the run.

## Send a message to a workflow

Use the workflow's Temporal signal, query, or update handler by name. For
example, if a workflow exposes handlers named `resume`, `progress`, and
`set-label`:

```text
send-message signal job-42 resume
send-message query job-42 progress
send-message update job-42 set-label '"reviewed"'
```

The syntax is `send-message signal|query|update ID[/OWNER] NAME [JSON]`.
Queries require `read`; signals and updates require `write`. Neither permission
implies the other. An update can return its handler's response without granting
access to workflow results or history. As with `result`, append `/OWNER`
explicitly if the ID itself contains a slash.

Use handler names documented by your lab; Boreal does not discover names or
prompt for arguments. Append one JSON value (for example, `1`), or use
`--input-json JSON` instead. Use `--input-json -` to read non-interactive stdin.
An array is one argument, and `null` is different from omitting the argument.
Messaging uses Temporal's standard JSON payload encoding; custom codecs and
binary payloads are not supported.

`Signal accepted.` means Temporal accepted the signal, not that the workflow
handled it. A query reads workflow state and pretty-prints JSON in the
interactive shell; non-interactive commands keep the original JSON. An update
can change state and prints the handler's result as JSON. The broker allows up
to 8 seconds to resolve the workflow and then up to 15 seconds for Temporal to
respond. If a signal or update times out after dispatch or the connection drops,
it may still have been accepted or applied. Do not blindly retry; check workflow
state or use a handler designed to tolerate retries.

The standalone mock preview does not support messaging.

## Run from a script

Use non-interactive SSH without a pseudo-terminal. It does not prompt:

```sh
printf '%s\n' '{"message":"hello"}' |
  ssh -T alice@lab.example 'run example --id job-42 --input-json -'
ssh -T alice@lab.example 'status job-42'
ssh -T alice@lab.example 'result job-42'
```

You can also send a workflow message from a script:

```sh
printf '%s\n' '"reviewed"' |
  ssh -T alice@lab.example 'send-message update job-42 set-label --input-json -'
```

`--input-json -` reads from stdin, avoiding remote command-line quoting for
the payload. By default, `run` returns after submission. Add `--follow` to wait
for completion: the start message and result go to stdout, while workflow or
follow errors go to stderr with a nonzero exit status. If the workflow ID now
refers to a different run, `--follow` stops rather than printing that run's
result. A failed follow does not undo a successful submission.

## History and secrets

In a deployed lab, `~/boreal.history` keeps up to 2,000 interactive command
selectors, not workflow inputs or scripted invocations. Up Arrow can recall
an exact `run` line (up to 16 KiB) during the same session. After reconnecting,
only the selectors remain. For `send-message`, history saves the message kind,
workflow selector, and handler name. Payloads are never saved, even within the
same session. Re-enter any payload before resending.

Never put secrets in workflow inputs, results, or messages, including message
responses. Temporal can retain workflow data, and command lines can be logged.
Use `secrets set NAME` at the Boreal prompt to enter a value without echo, or
follow the [SSH secret provisioning example](host.md#user-secrets-and-restricted-administration).
