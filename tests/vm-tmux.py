import os
from pathlib import Path
import pty
import shlex
import subprocess
import sys
import tempfile
import time


def wait_for(check):
    for _ in range(100):
        if result := check():
            return result
        time.sleep(0.05)
    raise AssertionError("timed out waiting for the tmux fixture")


def read_args(path):
    return path.read_text().split("\0")[:-1]


with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    home = root / "home"
    home.mkdir()
    (home / ".zshrc").write_text("[[ -n $ZSH_VERSION ]] && command -v vm-ssh > \"$fixture/shell-ready\"\n")
    (home / ".bashrc").write_text("export TEST_BASHRC=loaded\n")
    work = root / "work #{session_name};"
    work.mkdir()
    env = os.environ | {
        "TMUX_TMPDIR": tmp, "HOME": str(home), "fixture": tmp,
        "SHELL": sys.argv[2], "ZDOTDIR": str(home),
    }
    env.pop("TMUX", None)
    launcher = [sys.argv[1], "-qemu-option", "with spaces;", "literal"]

    def run(argv, *, check=True, **extra_env):
        return subprocess.run(
            argv, env=env | extra_env, cwd=work, stdin=subprocess.DEVNULL,
            capture_output=True, text=True, timeout=10, check=check,
        )

    def tmux(*args, check=True):
        return run(["tmux", "-L", "boreal-vm-2233", *args], check=check)

    def send(window, line):
        tmux("send-keys", "-t", f"lab:{window}", "-l", line)
        tmux("send-keys", "-t", f"lab:{window}", "Enter")

    def attach_and_detach():
        pid, terminal = pty.fork()
        if pid == 0:
            os.chdir(work)
            os.execve(launcher[0], launcher, env | {
                "TERM": "xterm", "NIX_DISK_IMAGE": "./scratch disk.qcow2",
            })

        try:
            wait_for(lambda: tmux("list-clients", "-F", "#{client_session}").stdout == "lab\n")
            tmux("detach-client", "-s", "=lab")
            assert wait_for(lambda: (result := os.waitpid(pid, os.WNOHANG))[0] and result)[1] == 0
        finally:
            os.close(terminal)

    try:
        assert "detached" in run(launcher, NIX_DISK_IMAGE="scratch disk.qcow2").stdout
        windows = tmux("list-windows", "-F", "#{window_name}:#{window_active}:#{window_id}").stdout
        assert [line.rsplit(":", 1)[0] for line in windows.splitlines()] == ["shell:1", "vm:0"], windows
        wait_for(lambda: "ready" in tmux("capture-pane", "-pt", "lab:vm").stdout)
        assert read_args(root / "vm-args") == [
            str(work / "scratch disk.qcow2"), str(work), *launcher[1:],
        ]

        attach_and_detach()
        assert tmux("list-windows", "-F", "#{window_name}:#{window_active}:#{window_id}").stdout == windows
        conflict = run(launcher, check=False, NIX_DISK_IMAGE="other.qcow2")
        assert conflict.returncode == 1 and "SSH port 2233" in conflict.stderr, conflict

        ready = root / "shell-ready"
        wait_for(lambda: ready.exists() and ready.read_text().strip())
        ssh_args = root / "ssh-args"

        def ssh(*args, data=""):
            ssh_args.unlink(missing_ok=True)
            result = subprocess.run(
                [ready.read_text().strip(), *args], input=data, text=True,
                capture_output=True, env=env, timeout=10,
            )
            return result, read_args(ssh_args) if ssh_args.exists() else []

        result, args = ssh("alice")
        assert result.returncode == 0 and args == [
            "-p", "2233", "-l", "alice", "-o", "HostName=127.0.0.1", "-o",
            "ProxyCommand=none", "-o", "UserKnownHostsFile=/dev/null", "-o",
            "StrictHostKeyChecking=accept-new", "-t", "127.0.0.1",
        ], (result, args)
        result, args = ssh("admin", "poweroff")
        assert result.returncode == 0 and args[3] == "admin", (result, args)
        assert args[-3:-1] == ["-T", "127.0.0.1"] and shlex.split(args[-1]) == ["poweroff"]

        payload = '''{ "message": "It's a test; $HOME \\u263a" }'''
        for value, data in [(payload, ""), ("-", payload)]:
            command = ["run", "greet/shared", "--input-json", value]
            result, args = ssh("alice", *command, data=data)
            assert result.returncode == 0 and shlex.split(args[-1]) == command, (result, args)
            assert (root / "stdin").read_text() == data

        result, args = ssh("-oProxyCommand=other")
        assert result.returncode == 2 and not args, (result, args)

        send("vm", "poweroff")
        wait_for(lambda: tmux("list-windows", "-F", "#{window_name}").stdout == "shell\n")
        send("shell", "exit")
        wait_for(lambda: tmux("has-session", "-t", "=lab", check=False).returncode != 0)

        run(launcher, NIX_DISK_IMAGE="", SHELL=str(root / "missing-shell"))
        ready.unlink()
        send("shell", '[[ -n $BASH_VERSION && $TEST_BASHRC == loaded ]] && command -v vm-ssh > "$fixture/shell-ready"')
        wait_for(lambda: ready.exists() and ready.read_text().strip())
        wait_for(lambda: "ready" in tmux("capture-pane", "-pt", "lab:vm").stdout)
        assert read_args(root / "vm-args")[0] == str(work / "default.qcow2")
        send("vm", "fail")
        wait_for(lambda: tmux("display-message", "-pt", "lab:vm", "#{pane_dead_status}").stdout == "1\n")
    finally:
        tmux("kill-server", check=False)
