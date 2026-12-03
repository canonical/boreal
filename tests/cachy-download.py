"""Exercise the image workflows with a disposable Temporal server and local share."""

import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import shlex
import shutil
import socket
import subprocess
import tempfile
import time


ROOT = Path(__file__).resolve().parents[1]
NAMESPACE = "cachy-fixture"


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
    home, runtime, spool, empty, cache = (root / name for name in ("home", "runtime", "spool", "empty", "cache"))
    for path in (home, runtime, spool, empty, cache):
        path.mkdir(mode=0o700)
    passwd = root / "passwd"
    passwd.write_text(f"root:x:0:0:Cachy fixture:{home}:/bin/sh\n")
    secrets = home / ".config/boreal/secrets"
    secrets.mkdir(mode=0o700, parents=True)
    config = secrets / "oem-share-rclone.conf"
    config.write_text(f"[oem-share.sutton]\ntype = alias\nremote = {root / 'share'}\n")
    config.chmod(0o600)

    source = root / "share/releases/resolute"
    original = b"original fixture ISO"
    for relative, content in {
        "build-1/a.iso": original,
        "build-1/z.iso": b"second image",
        "build-2/b.iso": b"new build fixture ISO",
        "cancel/hold.iso": b"fixture ISO to interrupt",
        "latest": b"branch/build-1\r\n",
    }.items():
        path = source / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content)

    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    address = f"127.0.0.1:{port}"
    tool_names = ["temporal", "unshare", "sh"]
    if packaged_vault is None:
        tool_names.extend(["rclone", "sleep"])
    tools = {name: shutil.which(name) for name in tool_names}
    assert all(tools.values()), tools
    target = ROOT / os.environ.get("CARGO_TARGET_DIR", "temporal/target") / "debug"
    if packaged_vault is None:
        vault = target / "cachy-vault"
        vault_path = root / "fixture-bin"
        vault_path.mkdir()
        wrapper = vault_path / "rclone"
        wrapper.write_text(f"""#!{tools['sh']}
copy= hold=
for arg do
    case "$arg" in
        copyto) copy=yes ;;
        oem-share.sutton:*/cancel/hold.iso) hold=yes ;;
    esac
    target=$arg
done
if [ "$copy:$hold" = yes:yes ]; then
    printf partial > "$target"
    exec {shlex.quote(tools['sleep'])} 60
fi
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

    def stored(receipt, path, content):
        assert receipt["source"] == path, receipt
        assert receipt["bytes"] == len(content), receipt
        reference = receipt["image_ref"].removeprefix("cachy-local:")
        assert reference != receipt["image_ref"], receipt
        file = spool / f"{reference}.iso"
        assert file.read_bytes() == content
        assert file.stat().st_mode & 0o777 == 0o600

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
            launch("download-worker", target / "image-download", "image-download",
                   variables=dict(env, STATE_DIRECTORY=str(cache)))
            launch("flash-worker", target / "image-flash", "image-flash")
            launch("vault", tools["unshare"], "--user", "--map-root-user", "--mount", tools["sh"], "-ec",
                   'mount --bind "$1" /etc/passwd; '
                   'if [ -d /var/run/nscd ]; then mount --bind "$2" /var/run/nscd; fi; '
                   'test "$(getent passwd 0 | cut -d: -f6)" = "$HOME"; '
                   'export PATH="$4"; exec "$3"',
                   "sh", passwd, empty, vault, vault_path)

            workflow("image-download", "interactive", share="sutton", directory="latest")

            def snapshot():
                return output("query", "interactive", "--type", "candidates")

            def signal(candidate_id):
                cli("workflow", "signal", "--workflow-id", "interactive", "--name", "select-image",
                    "--input", json.dumps({"candidate_id": candidate_id}))

            def waiting():
                state = snapshot()
                return state if state["status"] == "waiting" else None

            ready = wait_for(waiting)
            assert [entry["source"] for entry in ready["candidates"]] == ["build-1/a.iso", "build-1/z.iso"]
            signal(99)
            wait_for(lambda: snapshot().get("rejection", {}) == {"candidate_id": 99, "reason": "unknown candidate id"})
            (source / "latest").write_text("build-2\n")
            signal(1)
            stored(output("result", "interactive"), "build-1/a.iso", original)

            workflow("image-download", "cached", share="sutton", directory="latest")

            def cached():
                state = output("query", "cached", "--type", "candidates")
                return state if state["status"] == "waiting" else None

            assert wait_for(cached)["candidates"] == ready["candidates"]
            cli("workflow", "cancel", "--workflow-id", "cached")

            workflow("image-download-direct", "direct", share="sutton", source="latest")
            stored(output("result", "direct"), "build-2/b.iso", b"new build fixture ISO")

            workflow("image-download-direct", "ambiguous", share="sutton", source="build-1")
            err = cli("workflow", "result", "--workflow-id", "ambiguous", check=False)
            assert err.returncode != 0 and "exactly one ISO" in err.stdout + err.stderr, err

            if packaged_vault is None:
                workflow("image-download-direct", "cancelled", share="sutton", source="cancel/hold.iso")
                wait_for(lambda: list(spool.glob(".transfer-*/image.iso")))
                cli("workflow", "cancel", "--workflow-id", "cancelled")
                err = cli("workflow", "result", "--workflow-id", "cancelled", check=False)
                assert err.returncode != 0 and "cancel" in (err.stdout + err.stderr).lower(), err
            assert len(list(spool.glob("*.iso"))) == 2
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
