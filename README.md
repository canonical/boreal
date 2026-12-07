# Beijing Boreal lab

The Beijing lab is under development. `pseudoc` is setting it up and is the
first individual user. As more people join, they'll sign in with their own
accounts and use `sutton` for shared lab work.

## Choose a worker account

| Launch target | Use it for | Credentials, if needed |
| --- | --- | --- |
| `<worker>/sutton` | Shared lab tasks, such as downloading OEM builds | `sutton`'s vault |
| `<worker>/{user}` | Personal tasks, such as sending email or filing GitHub or Jira issues | That user's vault |

The suffix selects the worker's account, not the run owner. For example, when
`pseudoc` launches `image-download/sutton`, the run belongs to `pseudoc` and the
download uses `sutton`'s vault. Use the workflow ID without `/sutton` in
`status`, `result`, and `send-message`. The suffix neither grants access nor
exposes credentials. Email, GitHub issue filing, and Jira are examples of the
intended personal-worker model, not features configured in this lab today.

[The lab configuration](lab.nix) registers `image-download` and `image-flash`
under `sutton` for both `chopstick` and the Beijing VM. Today, `pseudoc` can
launch both workers. To onboard a member, add their individual account. For
each shared worker they'll use, grant `write` permission and include the
account in `executionNamespaces`. The current config also lets `pseudoc` sign
in as `sutton`; use your individual account for routine work.

## Download an OEM build

`run image-download/sutton` defaults to `ask`: list build directories under a
preset or custom share path, then select a directory to copy. Pass
`--workflow direct` to provide the full `remote:path` up front. See the
[download commands and presets](temporal/cachy/README.md#image-downloads) for
examples. Live OEM downloads require
[vault setup](temporal/cachy/README.md#vault-deployment-prerequisites).
If a run doesn't progress, see [download troubleshooting](temporal/cachy/README.md#troubleshoot-a-download).

## Flash a fixture image

The flash worker simulates USB writes and doesn't need OEM access. From your
individual account, launch the default `ask` workflow on `sutton`:

```text
run image-flash/sutton --id flash-1 --input-json '{}'
send-message query flash-1 candidates
send-message signal flash-1 select-flash --input-json '{"candidate_id":1,"usb_target":"usb-01"}'
result flash-1
```

Or supply the fixture and target up front:

```text
run image-flash/sutton --workflow direct --input-json '{"image_ref":"fixture-iso:smoke","usb_target":"usb-01"}'
```

The flash worker does not accept references to downloads in the vault's spool.

## Run locally

For download and flash verification, follow the
[disposable fixture guide](temporal/cachy/README.md#verification). To check
the lab against the framework checkout without changing the lockfile:

```sh
framework="git+file://$(git -C ../.. rev-parse --show-toplevel)"
nix flake check --override-input boreal "$framework" --no-write-lock-file
```

Build the workers and vault with their default compiled dependency caches:

```sh
nix build --no-link '.#image-download^*' '.#image-flash^*' '.#cachy-vault^*'
```

For a disposable SSH check, add your public key to the VM's
`boreal.vm.devAuthorizedKeys` and start the VM:

```sh
nix run --override-input boreal "$framework" --no-write-lock-file .#vm
```

In another terminal, connect with `ssh -p 2222 pseudoc@127.0.0.1` and follow the
[fixture flash example](#flash-a-fixture-image). No OEM credentials are needed.
