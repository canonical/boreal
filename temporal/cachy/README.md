# Cachy

Cachy is `sutton`'s activity-only vault for the shared `image-download` worker
in Beijing. It does not expose a `run cachy` command. Its `git2` cache for
named remotes and linked worktrees is a separate proof of concept.

## Image downloads

Sign in with your individual account (`pseudoc` in the current setup) and
launch `image-download/sutton`. The workflow belongs to your account, so
queries, signals, and results use the bare workflow ID. Cachy uses `sutton`'s
credentials, not yours. For live OEM downloads, an operator must complete
the [vault setup](#vault-deployment-prerequisites) first.

| Launch | Input |
| --- | --- |
| `run image-download/sutton` (`ask`) | `source`: a named preset or `{"custom":"remote:path"}`. Query `candidates`, then signal `select-image` with a JSON integer such as `1`. |
| `run image-download/sutton --workflow direct` | `source`: the full `remote:path` of the build directory. No preset or separate build ID. |

| `ask` source | Browse root |
| --- | --- |
| `bootstrap` | `oem-share.lyoncore:github-artifacts/oem-pc-image-builder/bootstrap-resolute-generic-hwe-26.04` |
| `oem-26.04a` | `oem-share.sutton:releases/resolute/sutton-resolute-oem-26.04a` |
| `oem-26.04b` | `oem-share.sutton:releases/resolute/sutton-resolute-oem-26.04b` |
| `{"custom":"remote:path"}` | A directory on `oem-share.sutton` or `oem-share.lyoncore`, with a nonempty relative path. |

Candidates come from non-recursive `rclone lsd`. Each candidate has a numeric
`id` and a full `source` path. Candidates are sorted by path. If the listing
has more than 100 candidates, narrow the browse root and try again. Files are
not candidates, including files named `latest`.

```text
run image-download/sutton --id choose-build --input-json '{"source":"oem-26.04b"}'
send-message query choose-build candidates
send-message signal choose-build select-image 1
result choose-build
```

Wait for the query to report `waiting` before sending the signal. An unknown
ID leaves the run waiting and appears in `rejection`. Missing or malformed
payloads, including the old object form, are ignored. The first valid selection
wins; it starts the `direct` child with the exact path without listing again.
Unselected runs expire after ten minutes. If your Boreal shell predates
positional JSON, use `send-message signal choose-build select-image --input-json 1`.
Before deploying this worker, make sure no run needs to replay a selection
recorded with the old object payload. For automation, pass the selected path
directly:

```text
run image-download/sutton --workflow direct --input-json '{"source":"oem-share.sutton:releases/resolute/sutton-resolute-oem-26.04b/20261127-1458"}'
```

New `ask` runs always list the share live through the vault. Before offering
candidates, the ordinary worker records each discovered build in
`$STATE_DIRECTORY/builds.sqlite3` using the [artifact store](../artifact-store/README.md).
The full normalized source path is the key, so browsing the same root by preset
or custom path does not create duplicates. Candidate IDs are local to the run
and are not stored. Catalog records are not a fallback for an unavailable
share, do not expire, and are not pruned automatically. They do not retain the
build contents. `direct` does not browse, write catalog records, or resolve a
`latest` marker.

Older `ask` histories continue to use their original snapshot activities for
replay. New runs neither read nor import the old `build-*.json` files.

Both modes return `{directory_ref, source, bytes}`. The vault copies the entire
build tree, including manifests, checksums, and empty subdirectories supported
by the source backend. A build does not need to contain an ISO, and a file
cannot be downloaded on its own. The vault checks the file count and total size
before publishing the tree as `cachy-local-dir:<run-id>`.
The reference points at `<run-id>/` in the private spool; it is not shareable
and the synthetic flash worker does not consume it. The selection pins a path,
not the contents of a mutable directory. No archive or Mattermost notification
is produced.

## Troubleshoot a download

`started` acknowledges submission, not a successful listing or copy. If two
submissions print the same run ID, inspect that run rather than starting it
again. In your own Boreal SSH session, use the workflow ID:

```text
status choose-build
send-message query choose-build candidates
view choose-build
result choose-build
```

- `waiting`: discovery succeeded. Signal `select-image` with an ID from this
  run's candidates to start the copy. A run with no selection expires.
- `discovering`: use `view` to see whether `cachy-list-builds` is waiting on the
  vault or `cachy-record-builds` is writing to the local catalog. If the listing
  activity is only scheduled, check the vault journal for an `rclone` start.
- Copying: open `view` on the workflow executing `cachy-download-build`. For
  `ask`, find the `cachy-download-…` child workflow ID in the parent's `view`
  and open `view <child-workflow-id>`. Its activity heartbeat shows bytes
  transferred against the measured build size, completed files, and transfer
  rate, for example `203 MB / 6.81 GB (3.0%) · 2/6 files · 5.93 MB/s`.
  Samples arrive about every ten seconds. A full transfer still has to pass
  verification and be published before `result` returns a receipt.
- Failed: `result` shows the failure chain. An error about leading or trailing
  whitespace means the share returned an unsupported directory name. `lsd`
  preserves those spaces; they are not stripped from the remote path.

If `rclone` works on your workstation but listing fails in the lab, check the
vault and the Boreal egress service. The vault has no direct network route;
it reaches the OEM share through its private proxy listener. `secrets list`
only confirms that the secret file exists. From the privileged console:

```sh
systemctl status boreal-egress
journalctl -u boreal-egress -u boreal-worker-sutton-vault -b --no-pager
```

The vault journal identifies each `rclone` operation by workflow run ID and
elapsed time. It prints the same progress samples during the copy. A copy
failure includes the last sample, if available, and a fixed hint when
recognized (for example, an interrupted transfer or a local write failure).
The journal never prints filenames from the copy, command arguments, config,
or raw `rclone` stderr. For `ask`, look for the child run ID in the journal.

## Vault deployment prerequisites

[`lab.nix`](../../lab.nix) registers the workers and Cachy vault under `sutton`
on `chopstick` and in the Beijing VM. The vault enables `read-secrets`; only
`image-download` may invoke `cachy-list-builds` and `cachy-download-build`.
The vault package supplies `rclone`. Boreal supplies
private systemd directories for the build catalog, staged configs, and the
spool.

The lab does not ship credentials. Before running live downloads:

1. As `sutton`, provision `oem-share-rclone.conf` with `secrets set`, passing
   the config bytes on stdin. Define the `oem-share.sutton` or
   `oem-share.lyoncore` remotes that the vault needs as HTTPS WebDAV remotes
   on `oem-share.canonical.com`, for example at `/share/sutton`. Do not
   provision a copy for each lab member or commit the config. The vault stages
   a copy for `rclone`; OAuth and config edits are not persisted.
2. Plan spool capacity and retention. A build must contain files of known
   size totaling at most 32 GiB; there is no total spool quota. The `rclone`
   traffic budget allows 10% above the measured size, capped at 512 MiB
   of extra traffic (at least one byte). The staged tree must still match
   the original byte total and file count before publication.

### Configure vault egress

[`workers.nix`](../../workers.nix) grants `boreal.users.sutton.vault.egress`
exactly one destination, `oem-share.canonical.com` on TCP port 443, on both
`chopstick` and the Beijing VM. Boreal resolves the hostname when it connects;
there are no static IPs or lab-specific routes to maintain. `image-download`
and `image-flash` have no egress of their own.

The vault uses `BOREAL_EGRESS_PROXY` to set `HTTPS_PROXY` for `rclone` without
inheriting the rest of its environment. `rclone` still verifies the server's
TLS certificate. The gateway allowlists the hostname and port, not URL paths;
the share server enforces access to each path. Redirects to other hosts are
blocked unless separately approved and listed.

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
namespace while keeping the worker and vault queues unchanged.

To also verify the packaged vault can run `rclone` without inheriting it from
the shell, run in the same dev shell:

```sh
vault="$(nix build --no-link --print-out-paths '.#cachy-vault^cachy-vault')"
python3 tests/cachy-download.py --vault "$vault/bin/cachy-vault"
```
