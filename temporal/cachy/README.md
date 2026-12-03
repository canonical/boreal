# Cachy

Cachy is the activity-only vault behind the public `image-download` worker.
It does not expose a `run cachy` command. Its `git2` cache for named remotes
and linked worktrees is a separate proof of concept.

## Image downloads

| Launch | Input |
| --- | --- |
| `run image-download` (`ask`) | `share`, optional `directory`. Query `candidates`, then Signal `select-image` with `{"candidate_id":1}`. |
| `run image-download --workflow direct` | `share`, `source`, optional `expected_bytes` for an exact ISO. Pass an ISO path, a directory that contains exactly one ISO, or a `latest` marker. |

Share aliases are `sutton` (root `releases/resolute`) and `lyoncore` (root
`github-artifacts/oem-pc-image-builder/bootstrap-resolute-generic-hwe-26.04`).
Paths are relative to the configured share root; an empty path means that root.
A `latest` marker must point to a sibling build directory; if the marker
contains a relative path, only its final component is used. Candidates are
sorted by source path and capped at 100. Narrow the scope if it exceeds the
limit.

Once the worker is registered, connect as the workflow owner and run:

```text
run image-download --id choose-iso --input-json '{"share":"sutton","directory":"latest"}'
send-message query choose-iso candidates
send-message signal choose-iso select-image --input-json '{"candidate_id":1}'
result choose-iso
```

Wait for the Query to report `waiting` before sending the Signal. An invalid
ID leaves the run waiting and appears in `rejection`. The first valid selection
wins; it starts the `direct` child with the exact path and size rather
than resolving `latest` again. Unselected runs expire after ten minutes.
Automation can start `--workflow direct` without messaging the run.
When Beijing pins a Boreal revision with caller-owned runs, enable
`boreal.users.sutton.workers.image-download.executionNamespaces = [ "pseudoc" ];`.
Then `pseudoc` can start `run image-download/sutton` and use `status`, `result`,
and `send-message` on the resulting ID in their own account. The download still
uses the vault selected by the deployment queue (`sutton-vault`), not the run
namespace. The current lockfile does not yet enable delegated execution.

The public download worker keeps one candidate snapshot per share, keyed by
directory scope and fresh for 60 seconds. Reads never touch the secret store.
On a miss or stale snapshot, `ask` requests a vault listing and atomically
replaces the snapshot. `direct` resolves and checks the source at download time.

Both return `{image_ref, source, bytes}`. The vault stages and verifies the
transfer before publishing a private `cachy-local:<run-id>` reference to
`<run-id>.iso` in its spool. This is not a shared artifact store, and the
synthetic flash worker does not consume it. A same-size replacement
upstream is not detected by selection alone. No complete directory archive or
Mattermost notification is produced.

## Vault deployment prerequisites

`lab.nix` registers the public workers and Cachy vault for `sutton` on the
Beijing host and VM. The vault enables `read-secrets`; only `image-download`
may invoke `cachy-list-images` and `cachy-download-image`. Its package supplies
`rclone`. Boreal supplies private systemd directories for the candidate cache,
staged configs, and the spool.

Before using OEM downloads, configure vault egress to the approved OEM hosts.
Provision the service owner's `oem-share-rclone.conf` secret via `secrets set`
with the config bytes on stdin. The config defines the `oem-share.sutton`
or `oem-share.lyoncore` remotes needed by that vault. The vault
passes only a staged copy to `rclone`; OAuth/config edits are not persisted.
Plan spool capacity and an
operator-managed retention policy before using it with real ISOs. Transfers
are capped at 32 GiB per image; they do not enforce a total spool quota.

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

The Git proof of concept uses the `vault` Cargo feature for its isolated HTTPS
test. Ordinary builds cannot use secret-backed remotes; opening the cache and
managing local worktrees do not require a token. The activity registration,
cache access, and vault egress to the configured Git hosts are deployment work
and are not configured here.

## Verification

Run the locked workspace tests. The image smoke test starts a disposable
Temporal dev server, both public workers and the vault against a local
`rclone` share and a synthetic config in an isolated home. It needs Python 3,
the Temporal CLI, `rclone`, and unprivileged user and mount namespaces on Linux.
The optional HTTPS Git fixture also needs Git and OpenSSL.

Until the framework changes are published and pinned, use a temporary
override to the framework checkout from the Beijing worktree:

```sh
framework="git+file://$(git -C ../.. rev-parse --show-toplevel)"
nix develop --override-input boreal "$framework" --no-write-lock-file
```

In that shell:

```sh
cargo test --locked --manifest-path temporal/Cargo.toml --workspace
python3 tests/cachy-download.py
cargo test --locked --manifest-path temporal/Cargo.toml -p cachy --lib --features vault
python3 tests/cachy-https.py
```

With a multi-namespace Boreal SDK, pass `--delegated` to
`tests/cachy-download.py` to run the same workflows in a different Temporal
namespace while keeping the worker and vault queues unchanged.

To also verify the packaged vault can run `rclone` without inheriting it from
the shell, run in the same dev shell:

```sh
vault="$(nix build --override-input boreal "git+file://$(git -C ../.. rev-parse --show-toplevel)" \
  --no-write-lock-file --no-link --print-out-paths '.#cachy-vault^cachy-vault')"
python3 tests/cachy-download.py --vault "$vault/bin/cachy-vault"
```
