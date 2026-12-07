# Beijing Boreal lab

`lab.nix` registers `image-download` and `image-flash` for `sutton` on
`chopstick` and in the Beijing VM. Both default to `ask`; pass `--workflow direct`
when supplying all inputs up front. The
[Cachy vault](temporal/cachy/README.md) supplies credentialed Activities only;
it is not a launch target. OEM downloads require approved vault egress and
provisioned configs; neither is supplied by the lab configuration.

When logged in as `pseudoc`, use `run image-download/sutton --id choose-build`
or `run image-flash/sutton --id flash-1`. Sutton's `write` permission and each
worker's `executionNamespaces` setting allow these launches. The runs belong
to `pseudoc`, so use their IDs without `/sutton` in `status`, `result`, and
`send-message`. Downloads still use Sutton's vault.

## Download an OEM build

`run image-download` lists build directories under a preset or custom share
path. Query `candidates` and Signal `select-image` to copy the entire selected
directory. For automation, `run image-download --workflow direct` takes a full
`remote:path`. See [download commands and presets](temporal/cachy/README.md#image-downloads).

## Flash a fixture image

The flash worker simulates USB writes. As the workflow owner:

```text
run image-flash --id flash-1 --input-json '{}'
send-message query flash-1 candidates
send-message signal flash-1 select-flash --input-json '{"candidate_id":1,"usb_target":"usb-01"}'
result flash-1
```

Or start `run image-flash --workflow direct --input-json '{"image_ref":"fixture-iso:smoke","usb_target":"usb-01"}'`.
The flash worker does not accept references to files in the vault's spool.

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

For an SSH check, add your public key to the VM's `boreal.vm.devAuthorizedKeys`
and run `nix run --override-input boreal "$framework" --no-write-lock-file .#vm`.
Connect as `pseudoc` on port `2222` and use `image-flash/sutton` to try the
fixture flash workflow without configuring OEM access.
