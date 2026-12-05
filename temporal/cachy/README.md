# Cachy

Cachy is the activity-only vault behind the public `image-download` worker.
It does not expose a `run cachy` command. Its `git2` cache for named remotes
and linked worktrees is a separate proof of concept.

## Image downloads

| Launch | Input |
| --- | --- |
| `run image-download` (`ask`) | `source`: a named preset or `{"custom":"remote:path"}`. Query `candidates`, then Signal `select-image` with `{"candidate_id":1}`. |
| `run image-download --workflow direct` | `source`: the full `remote:path` of the build directory. No preset or separate build ID. |

| `ask` source | Browse root |
| --- | --- |
| `bootstrap` | `oem-share.lyoncore:github-artifacts/oem-pc-image-builder/bootstrap-resolute-generic-hwe-26.04` |
| `oem-26.04a` | `oem-share.sutton:releases/resolute/sutton-resolute-oem-26.04a` |
| `oem-26.04b` | `oem-share.sutton:releases/resolute/sutton-resolute-oem-26.04b` |
| `{"custom":"remote:path"}` | A directory on `oem-share.sutton` or `oem-share.lyoncore`, with a nonempty relative path. |

Candidates come from non-recursive `rclone lsd`. Each candidate has a numeric
`id` and a full `source` path. Candidates are sorted by path and capped at
100; narrow the browse root if it exceeds the limit. Files are not candidates,
including files named `latest`.

```text
run image-download --id choose-build --input-json '{"source":"oem-26.04b"}'
send-message query choose-build candidates
send-message signal choose-build select-image --input-json '{"candidate_id":1}'
result choose-build
```

Wait for the Query to report `waiting` before sending the Signal. An invalid
ID leaves the run waiting and appears in `rejection`. The first valid selection
wins; it starts the `direct` child with the exact path without listing again.
Unselected runs expire after ten minutes. For automation, pass that same path
directly:

```text
run image-download --workflow direct --input-json '{"source":"oem-share.sutton:releases/resolute/sutton-resolute-oem-26.04b/20261127-1458"}'
```

The ordinary worker caches directory listings for 60 seconds by resolved
browse root, with one slot per preset and one for other custom roots. Cache
reads do not require the vault. Only a stale or missing snapshot requests a
fresh listing. `direct` does not browse or resolve a `latest` marker.

Both modes return `{directory_ref, source, bytes}`. The vault copies the tree,
including empty subdirectories supported by the source backend, and checks the
file count and total size before publishing it as `cachy-local-dir:<run-id>`.
The reference points at `<run-id>/` in the private spool; it is not shareable
and the synthetic flash worker does not consume it. The selection pins a path,
not the contents of a mutable directory. No archive or Mattermost notification
is produced. Existing ISO histories keep their original payloads, activities,
and `cachy-local:<run-id>` receipts.

## Vault deployment prerequisites

`lab.nix` registers the public workers and Cachy vault for `sutton` on the
Beijing host and VM. The vault enables `read-secrets`; only `image-download`
may invoke `cachy-list-builds`, `cachy-download-build`, and the legacy ISO
operations. The vault uses the deployment queue's owner (`sutton`), not the
run namespace. Its package supplies `rclone`. Boreal supplies private systemd
directories for the candidate cache, staged configs, and the spool.

Before using OEM downloads, configure vault egress to the approved OEM hosts.
Provision the service owner's `oem-share-rclone.conf` secret via `secrets set`
with the config bytes on stdin. The config defines the `oem-share.sutton`
or `oem-share.lyoncore` remotes needed by that vault. The vault
passes only a staged copy to `rclone`; OAuth/config edits are not persisted.
Plan spool capacity and an operator-managed retention policy before using it
with real builds. A build must contain files of known size totaling at most
32 GiB; there is no total spool quota.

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

In `nix develop`:

```sh
cargo test --locked --manifest-path temporal/Cargo.toml --workspace
python3 tests/cachy-download.py
cargo test --locked --manifest-path temporal/Cargo.toml -p cachy --lib --features vault
python3 tests/cachy-https.py
```

With a multi-namespace Boreal SDK, pass `--delegated` to
`tests/cachy-download.py` to run the same workflows in a different Temporal
namespace while keeping the worker and vault queues unchanged. Pass
`--legacy-worker /path/to/old/image-download` to start an ISO run on the previous
worker and finish it on the new worker.

To also verify the packaged vault can run `rclone` without inheriting it from
the shell, run in the same dev shell:

```sh
vault="$(nix build --no-link --print-out-paths '.#cachy-vault^cachy-vault')"
python3 tests/cachy-download.py --vault "$vault/bin/cachy-vault"
```
