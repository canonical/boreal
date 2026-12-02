# Cachy Git cache

Cachy keeps named Git remotes in a bare cache and manages linked worktrees
with `git2`. It is not registered as a worker on the Beijing host.

## Authenticated HTTPS remotes

Keep the URL credential-free. `https_auth` holds the HTTPS login and a Boreal
secret name, not the token itself. For example:

| Remote URL | `https_auth` |
| --- | --- |
| `https://github.com/example/project.git` | `Some(("github-login", "cachy-github-token"))` |
| `https://git.launchpad.net/~example/+git/project` | `Some(("launchpad-login", "cachy-launchpad-token"))` |

Set `https_auth: None` for remotes that don't need a Boreal token. If fetch and
push use different repositories or credentials, configure separate named
remotes rather than overriding `pushurl`.

Provision each secret for the vault owner with Boreal's `secrets set` command.
The secret value is the raw token (a trailing newline is fine), not a URL or
a YAML document. For example, with a local file containing just the token:

```sh
ssh -T <vault-owner>@<boreal-host> 'secrets set cachy-github-token' < ./github-token
```

`CacheManager` reads the token only when the configured HTTPS remote asks
for credentials. It does not persist the token in Git config. Authenticated
transfers reject effective URL overrides and disable cross-host redirects.

Use the `vault` Cargo feature only in the dedicated central vault package.
Ordinary Cachy builds cannot use secret-backed remotes; opening the cache and
managing local worktrees do not require a token. The activity registration,
cache access, and vault egress to the configured Git hosts are deployment work
and are not configured here.

## File-based credentials

For a future `rclone` vault Activity, configure a private systemd
`RuntimeDirectory` (`0700`). Read the configured secret with the Boreal SDK and
give `StagedSecretFile` the borrowed bytes and that runtime directory. Pass only
the staged path to `rclone --config`, never the original Boreal secret path.
Keep the guard alive until the process exits, including when cancelling the
Activity. The guard removes the staged file and its sidecars; this is not
secure erasure. The runtime directory provides cleanup on service stop after a
crash. Changes `rclone` makes to the staged config are not saved to the vault.

The guard is not wired to deployed Activities. An optional test uses `rclone`
with a synthetic config and the local backend (no network or real secrets):

```sh
cargo test --locked --manifest-path temporal/Cargo.toml -p cachy --bin cachy \
  test_rclone_reads_staged_config -- --ignored
```

## Verification

Run the unit tests with and without the vault feature. On Linux, the optional
HTTPS fixture also needs Git, OpenSSL, Python 3, and unprivileged user and
mount namespaces. It uses a temporary Boreal home and a loopback Git server,
not your real secrets or hosted repositories.

```sh
nix develop -c cargo test --locked --manifest-path temporal/Cargo.toml -p cachy --bin cachy
nix develop -c cargo test --locked --manifest-path temporal/Cargo.toml -p cachy --bin cachy --features vault
nix develop -c python3 tests/cachy-https.py
```
