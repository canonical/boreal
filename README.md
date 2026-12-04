# Beijing Boreal lab

`lab.nix` registers `image-download` and `image-flash` for `sutton` on
`chopstick` and in the Beijing VM. Both default to `ask`; pass `--workflow direct`
when supplying all inputs up front. The
[Cachy vault](temporal/cachy/README.md) supplies credentialed Activities only;
it is not a launch target. OEM downloads require approved vault egress and
provisioned configs; neither is supplied by the lab configuration.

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

`image-download` pilots compiled dependency caching with a Boreal revision
that supports it. To try it before updating the deployment pin, build the
worker with that same local override:

```sh
nix build --override-input boreal "$framework" --no-write-lock-file --no-link '.#image-download^*'
```

For an SSH check, add your public key to the VM's `boreal.vm.devAuthorizedKeys`
and run `nix run --override-input boreal "$framework" --no-write-lock-file .#vm`.
Connect as `sutton` on port `2222` to try the fixture flash workflow.
