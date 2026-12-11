"""Exercise the image workflows with a disposable Temporal server and local share."""

import argparse
from contextlib import ExitStack, closing
import json
import os
from pathlib import Path
import shlex
import shutil
import socket
import sqlite3
import subprocess
import tempfile
import time


ROOT = Path(__file__).resolve().parents[1]
NAMESPACE = "cachy-fixture"
SUTTON = "oem-share.sutton"
LYONCORE = "oem-share.lyoncore"
OEM_A = "releases/resolute/sutton-resolute-oem-26.04a"
OEM_B = "releases/resolute/sutton-resolute-oem-26.04b"
BOOTSTRAP = "github-artifacts/oem-pc-image-builder/bootstrap-resolute-generic-hwe-26.04"


def wait_for(predicate):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.2)
    raise AssertionError("timed out waiting for fixture")


def run_fixture(root, packaged_vault, delegated):
    execution_namespace = "cachy-caller" if delegated else NAMESPACE
    home, runtime, spool, empty, catalog = (root / name for name in ("home", "runtime", "spool", "empty", "catalog"))
    private_catalog = root / "private" / "catalog"
    for path in (home, runtime, spool, empty, private_catalog.parent, private_catalog):
        path.mkdir(mode=0o700)
    # Match the state-directory alias that systemd gives a DynamicUser worker.
    catalog.symlink_to(private_catalog.relative_to(root), target_is_directory=True)
    passwd = root / "passwd"
    passwd.write_text(f"root:x:0:0:Cachy fixture:{home}:/bin/sh\n")
    secrets = home / ".config/boreal/secrets"
    secrets.mkdir(mode=0o700, parents=True)
    config = secrets / "oem-share-rclone.conf"
    config.write_text(f"[{SUTTON}]\ntype = alias\nremote = {root / 'sutton'}\n"
                      f"[{LYONCORE}]\ntype = alias\nremote = {root / 'lyoncore'}\n")
    config.chmod(0o600)

    def populate(parent, files):
        for relative, content in files.items():
            path = parent / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)

    source = root / "sutton" / OEM_B
    build_1 = {"a.iso": b"original fixture ISO", "z.iso": b"second fixture ISO",
               "meta/SHA256SUMS": b"fixture checksums", "meta/nested/build.log": b"fixture log"}
    build_2 = {"SHA256SUMS": b"fixture checksums without an ISO",
               "meta/nested/manifest.json": b'{"build":"metadata-only"}'}
    populate(source / "20261127-1458", build_1)
    (source / "20261127-1458/empty").mkdir()
    populate(source / "20261128-1500", build_2)
    populate(source, {"latest": b"20261127-1458\n", "stray.iso": b"not in a build"})
    populate(root / "sutton" / OEM_A / "20261125-1200", {"a.iso": b"fixture A"})
    populate(root / "lyoncore" / BOOTSTRAP / "20261126-1000", {"a.iso": b"bootstrap fixture"})
    populate(root / "lyoncore/custom/build with spaces", {"a.iso": b"custom fixture"})
    populate(root / "sutton/tests", {"cancel-build/hold.iso": b"x" * (1024 * 1024),
                                      "cancel-build/done.txt": b"",
                                      "failed-build/hold.iso": b"x" * 1024,
                                      "within-budget/hold.iso": b"x" * 1050,
                                      "over-budget/hold.iso": b"x" * 1200,
                                     "partial-build/hold.iso": b"fixture for size mismatch",
                                     "invalid-name/build /a.iso": b"fixture with trailing space"})

    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    address = f"127.0.0.1:{port}"
    tool_names = ["temporal", "unshare", "sh"]
    if packaged_vault is None:
        tool_names.append("rclone")
    tools = {name: shutil.which(name) for name in tool_names}
    assert all(tools.values()), tools
    target = ROOT / os.environ.get("CARGO_TARGET_DIR", "temporal/target") / "debug"
    if packaged_vault is None:
        vault = target / "cachy-vault"
        vault_path = root / "fixture-bin"
        vault_path.mkdir()
        wrapper = vault_path / "rclone"
        wrapper.write_text(f"""#!{tools['sh']}
if [ "${{HTTPS_PROXY-}}" != "http://127.0.0.1:18080" ] ||
   [ -n "${{HTTP_PROXY+x}}${{NO_PROXY+x}}${{RCLONE_CONFIG_FIXTURE_PASSWORD+x}}" ]; then
    printf 'unexpected rclone subprocess environment\\n' >&2
    exit 1
fi
copy= list= measure= action=
for arg do
    case "$arg" in
        copy) copy=yes ;;
        lsd) list=yes ;;
        size) measure=yes ;;
        {SUTTON}:tests/cancel-build) action=cancel ;;
        {SUTTON}:tests/failed-build) action=failed ;;
        {SUTTON}:tests/within-budget|{SUTTON}:tests/over-budget) action=grown ;;
        {SUTTON}:tests/partial-build) action=partial ;;
        {SUTTON}:tests/unreachable) action=unreachable ;;
    esac
    target=$arg
done
if [ "$list:$action" = yes:unreachable ]; then
    printf 'CACHY_TEST_PRIVATE: dial tcp: network is unreachable\\n' >&2
    printf '%131072s' '' >&2
    exit 1
fi
if [ "$measure:$action" = yes:grown ]; then
    printf '%s\\n' '{{"count":1,"bytes":1000}}'
    exit 0
fi
case "$copy:$action" in
    yes:cancel)
        exec {shlex.quote(tools['rclone'])} --bwlimit 32k "$@" ;;
    yes:failed)
        printf partial > "$target/hold.iso"
        printf '%s\\n' '{{"stats":{{"bytes":512,"speed":256,"transfers":0}},"msg":"CACHY_TEST_PRIVATE"}}' >&2
        printf '%s\\n' '{{"msg":"CACHY_TEST_PRIVATE: read: unexpected EOF"}}' >&2
        exit 1 ;;
    yes:partial)
        printf partial > "$target/hold.iso"
        exit 0 ;;
esac
exec {shlex.quote(tools['rclone'])} "$@"
""")
        wrapper.chmod(0o700)
    else:
        vault = packaged_vault
        # The packaged executable must find its own rclone, not the test shell's.
        vault_path = empty
    env = {
        "PATH": os.environ["PATH"],
        "HOME": str(home),
        "TEMPORAL_ADDRESS": address,
        "TEMPORAL_NAMESPACE": NAMESPACE,
        "STATE_DIRECTORY": str(spool),
        "RUNTIME_DIRECTORY": str(runtime),
    }
    if delegated:
        env["BOREAL_EXECUTION_NAMESPACES"] = execution_namespace

    def cli(*args, check=True):
        process = subprocess.run(
            [tools["temporal"], "--address", address, "--namespace", execution_namespace, *args],
            env=env, cwd=root, capture_output=True, text=True, timeout=30,
        )
        if check:
            assert process.returncode == 0, (args, process.stdout, process.stderr)
        return process

    def workflow(kind, job, *, worker="image-download", **payload):
        cli("workflow", "start", "--type", kind, "--workflow-id", job,
            "--task-queue", f"{NAMESPACE}-{worker}", "--input", json.dumps(payload))

    def output(operation, job, *args):
        result = cli("workflow", operation, "--workflow-id", job, "--output", "json", *args)
        document = json.loads(result.stdout)
        if operation == "query":
            [payload] = document["queryResult"]
            return payload
        return document["result"]

    def stored(receipt, path, files, directories=()):
        assert receipt["source"] == path, receipt
        assert receipt["bytes"] == sum(map(len, files.values())), receipt
        reference = receipt["directory_ref"]
        assert reference.startswith("cachy-local-dir:"), receipt
        tree = spool / reference.removeprefix("cachy-local-dir:")
        assert tree.stat().st_mode & 0o777 == 0o700
        assert {str(item.relative_to(tree)): item.read_bytes()
                for item in tree.rglob("*") if item.is_file()} == files
        assert all((tree / name).is_dir() for name in directories)

    with ExitStack() as stack:
        logs = []

        def launch(name, *command, variables=env):
            path = root / f"{name}.log"
            logs.append(path)
            stream = stack.enter_context(path.open("w"))
            process = subprocess.Popen(command, env=variables, cwd=root, stdout=stream, stderr=stream, umask=0o077)

            def cleanup():
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()

            stack.callback(cleanup)

        launch("server", tools["temporal"], "server", "start-dev", "--headless", "--ip", "127.0.0.1",
               "--port", str(port), "--namespace", NAMESPACE)
        try:
            wait_for(lambda: cli("operator", "cluster", "health", check=False).returncode == 0)
            if delegated:
                cli("operator", "namespace", "create")
            launch("flash-worker", target / "image-flash", "image-flash")
            vault_env = dict(env, BOREAL_EGRESS_PROXY="127.0.0.1:18080",
                             HTTPS_PROXY="http://proxy.invalid:3128", HTTP_PROXY="http://proxy.invalid:3128",
                             NO_PROXY="*", RCLONE_CONFIG_FIXTURE_PASSWORD="synthetic")
            launch("vault", tools["unshare"], "--user", "--map-root-user", "--mount", tools["sh"], "-ec",
                   'mount --bind "$1" /etc/passwd; '
                   'if [ -d /var/run/nscd ]; then mount --bind "$2" /var/run/nscd; fi; '
                   'test "$(getent passwd 0 | cut -d: -f6)" = "$HOME"; '
                   'export PATH="$4"; exec "$3"',
                   "sh", passwd, empty, vault, vault_path, variables=vault_env)

            def snapshot(job):
                return output("query", job, "--type", "candidates")

            def signal(job, payload=None):
                args = () if payload is None else ("--input", json.dumps(payload))
                cli("workflow", "signal", "--workflow-id", job, "--name", "select-image", *args)

            def waiting(job):
                def status():
                    state = snapshot(job)
                    return state if state["status"] == "waiting" else None
                return wait_for(status)

            download_env = dict(env, STATE_DIRECTORY=str(catalog))
            launch("download-worker", target / "image-download", "image-download", variables=download_env)

            scope = f"{SUTTON}:{OEM_B}"
            first = f"{scope}/20261127-1458"
            second = f"{scope}/20261128-1500"
            workflow("image-download", "interactive", source="oem-26.04b")
            ready = waiting("interactive")
            assert ready["candidates"] == [{"id": 1, "source": first}, {"id": 2, "source": second}]
            signal("interactive", {"candidate_id": 2})
            signal("interactive")
            signal("interactive", 99)
            wait_for(lambda: snapshot("interactive").get("rejection") == {"candidate_id": 99, "reason": "unknown candidate id"})
            populate(source / "20261126-1000", {"new.iso": b"inserted after listing"})
            (source / "latest").write_text("20261128-1500\n")
            signal("interactive", 1)
            stored(output("result", "interactive"), first, build_1, ["empty"])

            hidden = config.with_suffix(".hidden")
            config.rename(hidden)
            try:
                workflow("image-download", "offline", source={"custom": scope + "/"})
                err = cli("workflow", "result", "--workflow-id", "offline", check=False)
                assert err.returncode != 0 and "could not read OEM share configuration" in err.stdout + err.stderr, err
            finally:
                hidden.rename(config)

            workflow("image-download", "browse-again", source={"custom": scope + "/"})
            added = f"{scope}/20261126-1000"
            assert waiting("browse-again")["candidates"] == [
                {"id": index, "source": path} for index, path in enumerate([added, first, second], 1)
            ]
            database = (catalog / "builds.sqlite3").as_uri()
            with closing(sqlite3.connect(f"{database}?mode=ro", uri=True)) as connection:
                rows = connection.execute("SELECT key, payload FROM records ORDER BY key").fetchall()
            assert [(key, json.loads(payload)) for key, payload in rows] == [
                (path, {"source": path}) for path in [added, first, second]
            ], rows
            cli("workflow", "cancel", "--workflow-id", "browse-again")

            for job, preset, expected in [
                ("oem-a", "oem-26.04a", f"{SUTTON}:{OEM_A}/20261125-1200"),
                ("bootstrap", "bootstrap", f"{LYONCORE}:{BOOTSTRAP}/20261126-1000"),
                ("custom", {"custom": f"{LYONCORE}:custom"}, f"{LYONCORE}:custom/build with spaces"),
            ]:
                workflow("image-download", job, source=preset)
                assert waiting(job)["candidates"] == [{"id": 1, "source": expected}]
                cli("workflow", "cancel", "--workflow-id", job)

            workflow("image-download-direct", "direct", source=second)
            stored(output("result", "direct"), second, build_2)
            history = json.loads(cli("workflow", "show", "--workflow-id", "direct", "--output", "json").stdout)
            scheduled = [event["activityTaskScheduledEventAttributes"]["activityType"]["name"]
                         for event in history["events"] if "activityTaskScheduledEventAttributes" in event]
            assert scheduled == ["cachy-download-build"], scheduled

            for job, path, expected in [
                ("single-file", f"{first}/a.iso", "source is not a build directory"),
                ("latest-file", f"{scope}/latest", "source is not a build directory"),
                ("unauthorized", "other:builds/test", "invalid OEM build directory"),
            ]:
                workflow("image-download-direct", job, source=path)
                err = cli("workflow", "result", "--workflow-id", job, check=False)
                assert err.returncode != 0 and expected in err.stdout + err.stderr, err

            workflow("image-download", "bad-name", source={"custom": f"{SUTTON}:tests/invalid-name"})
            err = cli("workflow", "result", "--workflow-id", "bad-name", check=False)
            assert err.returncode != 0 and "leading or trailing whitespace" in err.stdout + err.stderr, err

            if packaged_vault is None:
                workflow("image-download", "unreachable", source={"custom": f"{SUTTON}:tests/unreachable"})
                err = cli("workflow", "result", "--workflow-id", "unreachable", check=False)
                output_text = err.stdout + err.stderr
                assert err.returncode != 0, err
                hint = "rclone lsd (list build directories): exit status: 1; possible network connection failure"
                assert hint in output_text and "CACHY_TEST_PRIVATE" not in output_text, err
                vault_log = (root / "vault.log").read_text()
                assert hint in vault_log and "CACHY_TEST_PRIVATE" not in vault_log

                workflow("image-download-direct", "partial", source=f"{SUTTON}:tests/partial-build")
                err = cli("workflow", "result", "--workflow-id", "partial", check=False)
                assert err.returncode != 0 and "does not match its file count and size" in err.stdout + err.stderr, err

                # Both trees are larger than the preflight sample. Only the one within
                # the traffic budget reaches verification, and neither may publish.
                for job, expected in [
                    ("within-budget", "does not match its file count and size"),
                    ("over-budget", "exit status: 8; possible transfer limit reached"),
                ]:
                    workflow("image-download-direct", job, source=f"{SUTTON}:tests/{job}")
                    err = cli("workflow", "result", "--workflow-id", job, check=False)
                    assert err.returncode != 0 and expected in err.stdout + err.stderr, err

                workflow("image-download-direct", "failed", source=f"{SUTTON}:tests/failed-build")
                err = cli("workflow", "result", "--workflow-id", "failed", check=False)
                expected = "possible interrupted transfer; last progress: 512 B / 1.02 KB (50.0%) · 0/1 files · 256 B/s"
                assert err.returncode != 0 and expected in err.stdout + err.stderr, err
                assert "CACHY_TEST_PRIVATE" not in err.stdout + err.stderr

                workflow("image-download-direct", "cancelled", source=f"{SUTTON}:tests/cancel-build")

                def copy_progress():
                    status = cli("workflow", "describe", "--workflow-id", "cancelled", "--output", "json")
                    for activity in json.loads(status.stdout).get("pendingActivities", []):
                        for sample in activity.get("heartbeatDetails", []):
                            if isinstance(sample, str) and "/ 1.05 MB (" in sample and " · 1/2 files · " in sample:
                                return sample

                progress = wait_for(copy_progress)
                percent = float(progress.partition(" (")[2].split("%)", 1)[0])
                assert 0 < percent < 100, progress
                cli("workflow", "cancel", "--workflow-id", "cancelled")
                err = cli("workflow", "result", "--workflow-id", "cancelled", check=False)
                assert err.returncode != 0 and "cancel" in (err.stdout + err.stderr).lower(), err
                vault_log = (root / "vault.log").read_text()
                assert f"rclone copy progress: {progress}" in vault_log
                assert expected in vault_log and "CACHY_TEST_PRIVATE" not in vault_log
                assert "hold.iso" not in vault_log
            assert len(list(spool.iterdir())) == 2
            assert not list(spool.glob(".transfer-*")) and not list(runtime.iterdir())

            workflow("image-flash-ask", "flash", worker="image-flash")
            choices = output("query", "flash", "--type", "candidates")
            assert choices["usb_targets"] == ["usb-01", "usb-02"]
            cli("workflow", "signal", "--workflow-id", "flash", "--name", "select-flash",
                "--input", '{"candidate_id":1,"usb_target":"usb-02"}')
            assert output("result", "flash") == "Simulated flash of fixture-iso:smoke to usb-02"
        except Exception:
            for path in logs:
                print(f"=== {path.name} ===\n{path.read_text()}")
            raise


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--vault", type=Path, help="Use the packaged vault executable")
    parser.add_argument("--delegated", action="store_true", help="Run in a namespace other than the worker owner's; requires the multi-namespace SDK")
    options = parser.parse_args()
    vault = options.vault.absolute() if options.vault else None
    command = ["cargo", "build", "--locked", "--manifest-path", "temporal/Cargo.toml",
               "--bin", "image-download", "--bin", "image-flash"]
    if vault is None:
        command.extend(["--bin", "cachy-vault"])
    subprocess.run(command, cwd=ROOT, check=True)
    preferred = Path(os.environ.get("TMPDIR", "/tmp")) / "opencode"
    with tempfile.TemporaryDirectory(prefix="cachy-download-", dir=preferred if preferred.is_dir() else None) as temp:
        run_fixture(Path(temp).resolve(), vault, options.delegated)
    print("Cachy download smoke test passed")
