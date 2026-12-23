#!/usr/bin/env python3
"""Exercise the Boreal shell's terminal interactions, confirmation prompts, and secret safety."""

import fcntl
import json
import os
import pathlib
import pty
import re
import select
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
from contextlib import contextmanager
from types import SimpleNamespace


def assert_inline(data):
    assert b"\r\x1b[J" in data, data
    for sequence in (b"\x1b[?1049", b"\x1b[2J", b"\x1b[3J"):
        assert sequence not in data, data


def assert_inline_exit(data):
    assert_inline(data)
    assert b"\x1b[?2004l\x1b[0m\r\x1b[J\x1b[?25h" in data, data


def require_no_lab_catalog():
    # The shell prefers a system catalog over all test overrides. Reject even
    # a dangling symlink or an uncheckable path instead of assuming it's absent.
    try:
        pathlib.Path("/etc/boreal").lstat()
    except FileNotFoundError:
        return
    except OSError as err:
        raise SystemExit(f"shell-pty: cannot verify that /etc/boreal is absent: {err}") from err
    raise SystemExit("shell-pty: refusing to run while /etc/boreal exists; use a development host")


def run_interactive(command, env):
    print(
        "Boreal picker preview: fixture data and a fake broker; no real workflows start.\n"
        "Enter: run tools --id picked-target\n"
        "Press Ctrl+F, then Enter to fetch. Type café to search, or use ↑/↓ to move.\n"
        "Enter fills the field; press Enter twice more to accept and simulate a start.\n"
        "Esc goes back, Ctrl+C cancels the form, and exit leaves the preview.",
        flush=True,
    )
    # Keep the child in the foreground terminal group. A caught (not ignored)
    # SIGINT handler resets on exec, so only the parent stays out of Ctrl+C.
    previous = signal.signal(signal.SIGINT, lambda *_: None)
    try:
        result = subprocess.run(command, env=env)
    except OSError as err:
        raise SystemExit(f"shell-pty: cannot launch {command[0]}: {err}") from err
    finally:
        signal.signal(signal.SIGINT, previous)
    return 128 - result.returncode if result.returncode < 0 else result.returncode


def main():
    shell_command = sys.argv[1:]
    interactive = shell_command[:1] == ["--interactive"]
    if interactive:
        shell_command = shell_command[1:]
    if not shell_command:
        raise SystemExit("usage: python3 tests/shell-pty.py [--interactive] SHELL_COMMAND [ARG ...]")
    if interactive and not (sys.stdin.isatty() and sys.stdout.isatty()):
        raise SystemExit("shell-pty: --interactive requires a terminal on stdin and stdout")
    require_no_lab_catalog()

    preferred_tmp = pathlib.Path("/tmp/opencode")
    tmp_dir = preferred_tmp if preferred_tmp.is_dir() else None
    with tempfile.TemporaryDirectory(prefix="boreal-shell-test-", dir=tmp_dir) as tmp:
        tmp_path = pathlib.Path(tmp)
        marker = tmp_path / "must-not-exist"
        base_env = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith(("SSH_", "BOREAL_TEST_"))
        }
        env = {
            **base_env,
            "HOME": tmp,
            "BOREAL_TEST_HOME": tmp,
        }
        if interactive:
            with live_fixture(tmp_path, env) as live_env, fake_broker(live_env):
                return run_interactive(shell_command, live_env)
        env["TERM"] = "xterm-256color"

        # Unsupported SSH -c commands and inline secret args must fail closed.
        for bad_cmd in ["/bin/sh", "sftp-server", "workers", "secrets set tok inline"]:
            res = subprocess.run(
                [*shell_command, "-c", bad_cmd],
                input=b"data",
                capture_output=True,
                env=env,
            )
            assert res.returncode != 0, f"expected failure for -c {bad_cmd!r}"

        # Non-interactive stdin secret upload writes 0700 dir + 0600 file without echoing value.
        piped = subprocess.run(
            [*shell_command, "-c", "secrets set piped_item"],
            input=b"non-echoed-test-payload",
            capture_output=True,
            env=env,
            check=True,
        )
        assert b"non-echoed-test-payload" not in piped.stdout
        assert b"non-echoed-test-payload" not in piped.stderr
        secrets_dir = tmp_path / ".config/boreal/secrets"
        piped_file = secrets_dir / "piped_item"
        assert (secrets_dir.stat().st_mode & 0o777) == 0o700
        assert (piped_file.stat().st_mode & 0o777) == 0o600

        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
        # Crossterm prefers /dev/tty for size; don't let it see the runner's terminal.
        process = subprocess.Popen(
            shell_command, stdin=slave, stdout=slave, stderr=slave, env=env, start_new_session=True
        )
        os.close(slave)

        def wait_until(expected, matches):
            data = bytearray()
            deadline = time.monotonic() + 10
            cursor_replies = 0
            while not matches(data):
                timeout = deadline - time.monotonic()
                if timeout <= 0 or not select.select([master], [], [], timeout)[0]:
                    raise AssertionError(f"missing {expected!r} in {bytes(data)!r}")
                try:
                    chunk = os.read(master, 8192)
                except OSError as err:
                    raise AssertionError(f"shell closed before {expected!r}: {bytes(data)!r}") from err
                if not chunk:
                    raise AssertionError(f"shell closed before {expected!r}: {bytes(data)!r}")
                data.extend(chunk)
                # Crossterm asks the terminal for its cursor position; the PTY
                # is not a terminal emulator, so answer the query ourselves.
                requests = data.count(b"\x1b[6n")
                for _ in range(requests - cursor_replies):
                    os.write(master, b"\x1b[1;1R")
                cursor_replies = requests
            return bytes(data)

        def wait_for(*needles):
            return wait_until(needles, lambda data: all(needle in data for needle in needles))

        ok_arrow = "\x1b[1;32m❯\x1b[0m ".encode()
        err_arrow = "\x1b[1;31m❯\x1b[0m ".encode()
        norm_arrow = "\x1b[1;36m❮\x1b[0m ".encode()
        sel_arrow = "\x1b[1;35m❮\x1b[0m ".encode()
        drain_badge = "\x1b[31m󰞴\x1b[0m ".encode()

        try:
            wait_for(
                b"mock-only",
                b"\x1b[22;0t\x1b]0;Boreal alice@mock\x07",
                "\x1b[36malice\x1b[0m on \x1b[35m󰇅 mock\x1b[0m".encode(),
                "\x1b[90m[\x1b[0m\x1b[92m 1\x1b[0m\x1b[90m]\x1b[0m".encode(),
                " is \u2744\ufe0f \x1b[36munknown\x1b[0m".encode(),
                ok_arrow,
                b"\x1b[6 q",
            )

            # Partial commands are underlined; the selected match uses the
            # terminal defaults in reverse, while inactive text is bright black.
            os.write(master, b"r")
            wait_for(b"\x1b[4mr", b"\x1b[6 q")
            os.write(master, b"\t")
            wait_for(
                b"\x1b[4;7;49;39mr",
                b"\x1b[7;49;39mun",
                b"\x1b[7;49;39m     Run a workflow",
                b"\x1b[4;90mr",
                b"\x1b[90mesult",
                b"\x1b[33mShow a workflow result",
            )
            # Selection follows Tab without coloring the selected description's
            # background; inactive descriptions retain their original yellow.
            os.write(master, b"\t")
            wait_for(
                b"\x1b[7;49;39m  Show a workflow result",
                b"\x1b[33mRun a workflow",
            )
            os.write(master, b"\x03")
            wait_for(ok_arrow, b"\x1b[6 q")

            # Unknown commands are red and recognized commands are green.
            os.write(master, b"unknown")
            wait_for(b"\x1b[31munknown", b"\x1b[6 q")
            os.write(master, b"\x03")
            wait_for(ok_arrow, b"\x1b[6 q")
            os.write(master, b"workers")
            wait_for(b"\x1b[32mworkers", b"\x1b[6 q")
            os.write(master, b"\x03")
            wait_for(ok_arrow, b"\x1b[6 q")

            # Submitting an invalid command turns the prompt indicator red;
            # `help` succeeds and restores the green indicator.
            os.write(master, b"badcmd\r")
            wait_for(b"unrecognized subcommand", err_arrow, b"\x1b[6 q")
            os.write(master, b"help\r")
            wait_for(b"Boreal lab shell", ok_arrow, b"\x1b[6 q")
            # Clear 'badcmd' / 'help' from top of history by running workers below.

            # Options include their dashes, but not the value after '='.
            os.write(master, b"run greet/bob --id=test")
            wait_for(b"\x1b[33m--id", b"=test", b"\x1b[6 q")
            os.write(master, b"\x03")
            wait_for(ok_arrow, b"\x1b[6 q")

            # Single-candidate Tab immediately applies completion without opening the menu.
            os.write(master, b"work")
            wait_for(b"\x1b[4mwork", b"\x1b[6 q")
            os.write(master, b"\t")
            single_tab = wait_for(b"\x1b[32mworkers\x1b[0m ", b"\x1b[6 q")
            assert b"List available workers" not in single_tab
            os.write(master, b"\r")
            wait_for(b"[mock] greet/alice (DemoWorkflow)", b"[mock] greet/bob (DemoWorkflow)", ok_arrow)

            # The previous command is available through Up and as a light-black right-arrow hint.
            os.write(master, b"\x1b[A\r")
            wait_for(b"[mock] greet/alice (DemoWorkflow)", ok_arrow)
            os.write(master, b"wo")
            wait_for(b"\x1b[90mrkers")
            os.write(master, b"\x1b[C\r")
            wait_for(b"[mock] greet/alice (DemoWorkflow)", ok_arrow)

            # Even shell metacharacters passed as an argument have no side effects;
            # starting a workflow updates the prompt status bracket to '[ 2]'.
            payload = json.dumps({"name": f"$(touch {marker})", "wait_seconds": 5})
            line = f"run greet/alice --id test --input-json '{payload}'\r".encode()
            os.write(master, line)
            wait_for(
                b"[mock] started DemoWorkflow 'test' on greet/alice",
                "\x1b[90m[\x1b[0m\x1b[92m 2\x1b[0m\x1b[90m]\x1b[0m".encode(),
                ok_arrow,
            )
            assert not marker.exists(), "a shell metacharacter was executed"

            for command, output in [
                (b"list", b"test  status=running  worker=greet/alice (DemoWorkflow)"),
                (b"status test", b"worker:      greet/alice (DemoWorkflow)"),
                (b"permissions bob", b"greet/bob (package greet): read=allowed, write=allowed"),
            ]:
                os.write(master, command + b"\r")
                wait_for(output, ok_arrow)

            # 'v' + Tab immediately completes 'view '; running 'view test' enters the
            # alternate-screen live TUI and 'q' cleanly restores the prompt.
            os.write(master, b"v\t")
            wait_for(b"\x1b[32mview\x1b[0m ", b"\x1b[6 q")
            os.write(master, b"test\r")
            wait_for(
                b"\x1b[?1049h",
                b"DemoWorkflow",
                b"'test'",
                b"STEPS & IO",
                b"LIVE EVENT LOG",
                b"WorkflowStarted",
            )
            os.write(master, b"q")
            wait_for(b"\x1b[?1049l", ok_arrow, b"\x1b[6 q")

            # Cancel requires confirmation: 'n' aborts, 'y' proceeds.
            os.write(master, b"cancel run-1/bob\r")
            wait_for(b"only the run owner can cancel", ok_arrow)
            os.write(master, b"cancel sample-1\r")
            wait_for(b"Cancel DemoWorkflow 'sample-1'", b"[y/N]: ")
            os.write(master, b"n\r")
            wait_for(b"cancellation aborted.", ok_arrow)

            # Cancelling both of alice's workflows drops the count to 0 and omits '[...]'.
            os.write(master, b"cancel sample-1\r")
            wait_for(b"Cancel DemoWorkflow 'sample-1'", b"[y/N]: ")
            os.write(master, b"y\r")
            wait_for(
                b"[mock] cancellation requested for DemoWorkflow 'sample-1'",
                "\x1b[90m[\x1b[0m\x1b[92m 1\x1b[0m\x1b[90m]\x1b[0m".encode(),
                ok_arrow,
            )

            os.write(master, b"cancel test\r")
            wait_for(b"Cancel DemoWorkflow 'test'", b"[y/N]: ")
            os.write(master, b"y\r")
            zero_out = wait_for(
                b"[mock] cancellation requested for DemoWorkflow 'test'",
                "\x1b[35m󰇅 mock\x1b[0m is \u2744\ufe0f \x1b[36munknown\x1b[0m".encode(),
                ok_arrow,
            )
            assert "".encode() not in zero_out.split(b"cancellation requested")[-1]

            # Interactive secret entry disables echo and never prints secret contents.
            os.write(master, b"secrets set tty_item\r")
            wait_for(b"input hidden): ")
            os.write(master, b"quiet-tty-value\n")
            secret_out = wait_for(b"Stored secret 'tty_item' (15 bytes).")
            assert b"quiet-tty-value" not in secret_out, "secret value was echoed to terminal"
            assert ((secrets_dir / "tty_item").stat().st_mode & 0o777) == 0o600

            os.write(master, b"secrets list\r")
            list_out = wait_for(b"piped_item (23 bytes, mode 0600)", b"tty_item (15 bytes, mode 0600)")
            assert b"quiet-tty-value" not in list_out

            os.write(master, b"secrets remove tty_item\r")
            wait_for(b"Remove secret 'tty_item'? [y/N]: ")
            os.write(master, b"y\r")
            wait_for(b"Removed secret 'tty_item'.")
            assert not (secrets_dir / "tty_item").exists()

            # Recall the editable, quoted line exactly, and submit it a second time.
            raw_run = b"run greet --input-json '{ \"name\": \"Alice\", \"wait_seconds\": 5 }'"
            os.write(master, raw_run + b"\r")
            wait_for(b"[mock] started DemoWorkflow", ok_arrow)
            os.write(master, b"\x1b[A")
            wait_for(b"greet ", b"--input-json", b"'{ \"name\": \"Alice\", \"wait_seconds\": 5 }'")
            os.write(master, b"\r")
            wait_for(b"[mock] started DemoWorkflow", ok_arrow)
            os.write(master, b"send-message signal sample-1 notify '\"message-history-marker\"'\r")
            wait_for(b"send-message is unavailable in the standalone mock preview", err_arrow)
            disk_history = (tmp_path / "boreal.history").read_bytes()
            assert disk_history.splitlines()[-2:] == [
                b"run greet",
                b"send-message signal sample-1 notify",
            ]
            assert b"--input-json" not in disk_history
            assert b"message-history-marker" not in disk_history
            os.write(master, b"\x1b[A")
            recalled = wait_for(b"sample-1", b"notify")
            assert b"--input-json" not in recalled
            assert b"message-history-marker" not in recalled
            os.write(master, b"\x03")
            wait_for(err_arrow, b"\x1b[6 q")

            # The launch form stays inline through resize, paste, and validation.
            form_id = b"--id: inline-confirmed"
            os.write(master, b"run greet --id inline-confirmed\r")
            assert_inline(wait_for(b"\x1b[?2004h", b"Recipient name", form_id))
            fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 4, 80, 0, 0))
            # The isolated PTY has no foreground group to receive SIGWINCH.
            os.kill(process.pid, signal.SIGWINCH)
            # Full-height frames reserve rows immediately after the clear.
            # Wait for the complete one-line repaint and inspect it alone.
            compact_frame = re.compile(rb"\r\x1b\[J[^\r\n]*  name \(string\): [^\r\n]*\r")
            compact_output = wait_until(compact_frame.pattern, compact_frame.search)
            assert_inline(compact_output)
            compact = compact_frame.search(compact_output).group()
            assert b"--input:" not in compact, compact
            fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
            os.kill(process.pid, signal.SIGWINCH)
            assert_inline(wait_for(b"Recipient name", form_id))

            os.write(master, b"\x1b[200~Inline Recipient\x1b[201~")
            assert_inline(wait_for(b"Inline Recipient", form_id))
            os.write(master, b"\r")
            wait_for(b"Durable timer duration", form_id)
            os.write(master, b"not-an-integer\r")
            assert_inline(wait_for(b"enter an integer in range", form_id))
            os.write(master, b"\x150\r")
            preview = wait_for(b"Enter to start", form_id)
            assert_inline(preview)
            assert b"started DemoWorkflow" not in preview
            os.write(master, b"\r")
            assert_inline_exit(wait_for(
                form_id + b"\r\n--input:\r\n  name (string): Inline Recipient",
                b"[mock] started DemoWorkflow 'inline-confirmed'", ok_arrow,
            ))

            os.write(master, b"run greet --id inline-cancelled\r")
            wait_for(b"Recipient name", b"--id: inline-cancelled")
            os.write(master, b"discard-this-draft")
            wait_for(b"discard-this-draft", b"--id: inline-cancelled")
            os.write(master, b"\x03")
            cancelled = wait_for(ok_arrow)
            assert_inline_exit(cancelled)
            assert b"discard-this-draft" not in cancelled
            assert b"started DemoWorkflow" not in cancelled

            # Standalone text prompts still use their original screen.
            os.write(master, b"secrets set\r")
            wait_for(b"\x1b[?1049h", b"Secret name:")
            os.write(master, b"\x1b")
            wait_for(b"\x1b[?1049l", ok_arrow)

            os.write(master, b"exit\r")
            data = bytearray()
            replies = 0
            deadline = time.monotonic() + 10
            while True:
                timeout = deadline - time.monotonic()
                if timeout <= 0:
                    raise AssertionError(f"shell did not exit: {bytes(data)!r}")
                if not select.select([master], [], [], timeout)[0]:
                    if process.poll() is not None:
                        break
                    continue
                try:
                    chunk = os.read(master, 8192)
                except OSError:
                    break
                if not chunk:
                    break
                data.extend(chunk)
                requests = data.count(b"\x1b[6n")
                for _ in range(requests - replies):
                    os.write(master, b"\x1b[1;1R")
                replies = requests
            assert process.wait(timeout=5) == 0, bytes(data)
            assert b"\x1b[0 q" in data, "terminal cursor was not reset on exit"
            assert b"\x1b]0;\x07\x1b[23;0t" in data, "terminal title was not restored on exit"
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
            os.close(master)

        def run_rc_pty_session(rc_contents: str, steps):
            rc_file = tmp_path / ".borealrc"
            rc_file.write_text(rc_contents, encoding="utf-8")
            rc_file.chmod(0o600)

            rc_master, rc_slave = pty.openpty()
            fcntl.ioctl(rc_slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
            proc = subprocess.Popen(
                shell_command, stdin=rc_slave, stdout=rc_slave, stderr=rc_slave, env=env,
                start_new_session=True,
            )
            os.close(rc_slave)

            def expect(*needles):
                buf = bytearray()
                limit = time.monotonic() + 10
                replies = 0
                while not all(n in buf for n in needles):
                    rem = limit - time.monotonic()
                    if rem <= 0 or not select.select([rc_master], [], [], rem)[0]:
                        raise AssertionError(f"missing {needles!r} in {bytes(buf)!r}")
                    try:
                        part = os.read(rc_master, 8192)
                    except OSError as err:
                        raise AssertionError(f"closed before {needles!r}: {bytes(buf)!r}") from err
                    if not part:
                        raise AssertionError(f"closed before {needles!r}: {bytes(buf)!r}")
                    buf.extend(part)
                    reqs = buf.count(b"\x1b[6n")
                    for _ in range(reqs - replies):
                        os.write(rc_master, b"\x1b[1;1R")
                    replies = reqs
                return bytes(buf)

            try:
                steps(rc_master, expect)
                os.write(rc_master, b"exit\r")
                tail = bytearray()
                replies = 0
                limit = time.monotonic() + 10
                while True:
                    rem = limit - time.monotonic()
                    if rem <= 0:
                        raise AssertionError(f"shell did not exit: {bytes(tail)!r}")
                    if not select.select([rc_master], [], [], rem)[0]:
                        if proc.poll() is not None:
                            break
                        continue
                    try:
                        part = os.read(rc_master, 8192)
                    except OSError:
                        break
                    if not part:
                        break
                    tail.extend(part)
                    reqs = tail.count(b"\x1b[6n")
                    for _ in range(reqs - replies):
                        os.write(rc_master, b"\x1b[1;1R")
                    replies = reqs
                assert proc.wait(timeout=5) == 0, bytes(tail)
                assert b"\x1b[0 q" in tail
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=5)
                os.close(rc_master)

        def verify_reconnect_and_picker(fd, expect):
            expect(ok_arrow)
            os.write(fd, b"\x1b[A")
            recalled = expect(b"greet", b"\x1b[6 q")
            assert b"--input-json" not in recalled
            os.write(fd, b"\x03")
            expect(ok_arrow)
            for i in range(1, 8):
                os.write(fd, f"run greet --id pager-{i} --input-json '{{\"name\":\"A\"}}'\r".encode())
                expect(f"[mock] started DemoWorkflow 'pager-{i}'".encode(), ok_arrow)

            os.write(fd, b"status\r")
            assert_inline(expect(b"Page 1/2", "› pager-1".encode(), b"pager-5"))
            os.write(fd, b"\x1b[B" * 3)
            expect("› pager-4".encode())
            os.write(fd, b"\x1b[C")
            assert_inline(expect(b"Page 2/2", "› sample-1".encode()))
            os.write(fd, b"\x1b[D")
            expect(b"Page 1/2", "› pager-4".encode())
            os.write(fd, b"\r")
            assert_inline_exit(expect(b"workflow ID: pager-4", ok_arrow))

            os.write(fd, b"status\r")
            assert_inline(expect(b"Page 1/2", "› pager-1".encode()))
            os.write(fd, b"\x1b")
            dismissed = expect(ok_arrow)
            assert_inline_exit(dismissed)
            assert b"workflow ID:" not in dismissed

        run_rc_pty_session("edit_mode: emacs\n", verify_reconnect_and_picker)

        # ~/.borealrc edit_mode: vi (bar cursor + ❯ in insert, block cursor + ❮ in normal).
        def verify_vi(fd, expect):
            expect(b"mock-only", ok_arrow, b"\x1b[6 q")
            os.write(fd, b"bad work")
            expect(b"work")
            os.write(fd, b"\x1b")
            expect(norm_arrow, b"\x1b[2 q")
            os.write(fd, b"0dwA")
            expect(ok_arrow, b"\x1b[6 q")
            os.write(fd, b"\t")
            expect(b"\x1b[32mworkers\x1b[0m ")
            os.write(fd, b"\x1b")
            expect(norm_arrow, b"\x1b[2 q")
            os.write(fd, b"\r")
            expect(b"[mock] greet/alice (DemoWorkflow)", ok_arrow)

        run_rc_pty_session("edit_mode: vi\n", verify_vi)

        # ~/.borealrc edit_mode: helix (❯ insert, cyan ❮ normal, purple ❮ select, normal Enter).
        def verify_helix(fd, expect):
            expect(b"mock-only", ok_arrow, b"\x1b[6 q")
            os.write(fd, b"bad work")
            expect(b"work")
            os.write(fd, b"\x1b")
            expect(norm_arrow, b"\x1b[2 q")
            os.write(fd, b"v")
            expect(sel_arrow)
            os.write(fd, b"\x1b")
            expect(norm_arrow)
            os.write(fd, b"ghwdgla")
            expect(ok_arrow, b"\x1b[6 q")
            os.write(fd, b"\t")
            expect(b"\x1b[32mworkers\x1b[0m ")
            os.write(fd, b"\x1b")
            expect(norm_arrow, b"\x1b[2 q")
            os.write(fd, b"\r")
            expect(b"[mock] greet/alice (DemoWorkflow)", ok_arrow)

        run_rc_pty_session("edit_mode: helix\n", verify_helix)

        # Invalid ~/.borealrc warns and falls back safely to emacs mode without locking out login.
        def verify_fallback(_, expect):
            expect(b"warning: invalid ~/.borealrc", b"falling back to emacs mode", ok_arrow, b"\x1b[6 q")

        run_rc_pty_session("edit_mode: unsupported\n", verify_fallback)

        # Standalone mock-broker harness (live mode without VM): verify alice@demo-lab,
        # live running count + draining badge, and silent fallback when broker is offline.
        with live_fixture(tmp_path, env) as env:
            (tmp_path / ".borealrc").unlink(missing_ok=True)

            # 1) No broker status or deployed revision; the legacy version is not shown.
            def verify_offline_broker(_, expect):
                out = expect(
                    b"Boreal lab shell (alice)",
                    b"\x1b[22;0t\x1b]0;Boreal alice@demo-lab\x07",
                    "\x1b[36malice\x1b[0m on \x1b[35m󰇅 demo-lab\x1b[0m is \u2744\ufe0f \x1b[36munknown\x1b[0m".encode(),
                    ok_arrow,
                )
                assert "".encode() not in out
                assert "".encode() not in out
                assert "󰞴".encode() not in out
                assert b"connect broker" not in out

            run_rc_pty_session("edit_mode: emacs\n", verify_offline_broker)

            # 2) Mock Unix-socket broker serves prompt summaries, messages, and results.
            with fake_broker(env) as fixture:
                def verify_live_summary(fd, expect):
                    expect(
                        "\x1b[36malice\x1b[0m on \x1b[35m󰇅 demo-lab\x1b[0m".encode(),
                        "\x1b[90m[\x1b[0m\x1b[94m 1\x1b[0m \x1b[92m 2\x1b[0m\x1b[90m]\x1b[0m".encode(),
                        " is \u2744\ufe0f \x1b[36munknown\x1b[0m".encode(),
                        b"\r\n" + drain_badge + b"\x1b[39m" + ok_arrow,
                    )
                    os.write(fd, b"send-message query suite/job/alice progress\r")
                    expect(
                        b'{\r\n  "status": "waiting",\r\n  "candidates": [\r\n    {\r\n      "id": 1',
                        ok_arrow,
                    )
                    os.write(fd, b"send-message signal suite/job/alice select-image 1\r")
                    expect(b"Signal accepted.", ok_arrow)

                run_rc_pty_session("edit_mode: emacs\n", verify_live_summary)

                for args, stdin, stdout in [
                    ("query suite/job/alice progress", b"", fixture.progress + b"\n"),
                    ("signal suite/job/alice select-image 1", b"", b"Signal accepted.\n"),
                    ("update suite/job/alice set_label --input-json -", b'"reviewed"\n', b'"reviewed"\n'),
                ]:
                    result = subprocess.run(
                        [*shell_command, "-c", f"send-message {args}"],
                        input=stdin, capture_output=True, env=env, check=True, timeout=5,
                    )
                    assert result.stdout == stdout and result.stderr == b"", result

                for args, stdin, error in [
                    ("update suite/job/alice missing", b"", b"handler not found"),
                    ("signal suite/job/alice notify --input-json -", b"private-value", b"invalid JSON input"),
                ]:
                    result = subprocess.run(
                        [*shell_command, "-c", f"send-message {args}"],
                        input=stdin, capture_output=True, env=env, timeout=5,
                    )
                    assert result.returncode != 0 and result.stdout == b"", result
                    assert error in result.stderr and b"private-value" not in result.stderr, result

                run_command = f"run greet --id suite/follow --input-json '{fixture.payload.decode()}'"
                started = b"started DemoWorkflow 'suite/follow' on greet/alice (run ID: fixture-run)\n"
                plain = subprocess.run(
                    [*shell_command, "-c", run_command], capture_output=True, env=env, check=True, timeout=5,
                )
                assert plain.stdout == started and plain.stderr == b"" and not fixture.result_checked.is_set(), plain

                with subprocess.Popen(
                    [*shell_command, "-c", f"{run_command} --follow"],
                    stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env,
                ) as follower:
                    try:
                        assert select.select([follower.stdout], [], [], 5)[0], "missing start acknowledgment"
                        assert os.read(follower.stdout.fileno(), 4096) == started
                        assert fixture.result_checked.wait(5) and follower.poll() is None
                        fixture.replies[fixture.result_req] = b"\x05\x01" + fixture.run_id + wire_str(b"Hello Alice")
                        stdout, stderr = follower.communicate(timeout=5)
                        assert follower.returncode == 0 and stderr == b""
                        assert stdout == b"completed (run ID: fixture-run):\nHello Alice\n", stdout
                    finally:
                        if follower.poll() is None:
                            follower.kill()

                for reply, error in [
                    (b"\x05\x03" + fixture.run_id + wire_str(b"failed") + wire_str(b"fixture failure"), b"fixture failure"),
                    (b"\x05\x01" + wire_str(b"different-run") + wire_str(b"wrong output"), b"different run"),
                    (b"\x09\x01" + wire_str(b"lacks read access"), b"lacks read access"),
                ]:
                    fixture.replies[fixture.result_req] = reply
                    result = subprocess.run(
                        [*shell_command, "-c", "run greet --id suite/follow --follow --input-json -"],
                        input=fixture.payload, capture_output=True, env=env, timeout=5,
                    )
                    assert result.returncode != 0 and result.stdout == started, result
                    assert error in result.stderr and b"wrong output" not in result.stderr, result

                def verify_follow_interrupt(fd, expect):
                    expect(ok_arrow)
                    os.write(fd, f"{run_command} --follow\r".encode())
                    expect(started.rstrip())
                    assert fixture.result_checked.wait(5), "did not start waiting for the result"
                    os.write(fd, b"\x03")
                    expect(b"stopped waiting; workflow was not cancelled", err_arrow)

                fixture.replies[fixture.result_req] = fixture.running
                fixture.result_checked.clear()
                run_rc_pty_session("edit_mode: emacs\n", verify_follow_interrupt)

                def verify_candidates(fd, expect):
                    command = b"run tools --id picked-target\r"
                    browse = b"Ctrl+F Browse candidates"
                    expect(ok_arrow)
                    os.write(fd, command)
                    expect(browse)
                    os.write(fd, b"keep-manual\x06")
                    first = expect(b"Lookup provider: list-builds", b"Enter to fetch candidates")
                    assert_inline(first)
                    assert not fixture.lookup_starts and not fixture.target_runs

                    fixture.lookup_mode = "unsupported"
                    os.write(fd, b"\r")
                    expect(b"broker does not support candidate browsing", b"keep-manual", browse)
                    assert len(fixture.lookup_starts) == 1 and not fixture.lookup_results and not fixture.target_runs

                    fixture.lookup_mode = "empty"
                    os.write(fd, b"\x06")
                    expect(b"Enter to fetch candidates")
                    os.write(fd, b"\r")
                    expect(b"no candidates returned", b"keep-manual", browse)
                    assert not fixture.target_runs

                    def show_picker():
                        os.write(fd, b"\x06")
                        expect(b"Enter to fetch candidates")
                        os.write(fd, b"\r")
                        return expect(b"plain:recovery", "Build B — recovery".encode(), "█".encode())

                    fixture.lookup_mode = "normal"
                    first = show_picker()
                    assert_inline(first)
                    assert fixture.target_value.encode() not in first, first
                    os.write(fd, b"\x0e")  # Ctrl+N
                    expect("\x1b[7m› Build B — recovery".encode())
                    os.write(fd, b"\x10")  # Ctrl+P
                    expect("\x1b[7m› plain:recovery".encode())
                    os.write(fd, b"\x1b[B")  # Down
                    expect("\x1b[7m› Build B — recovery".encode())
                    os.write(fd, b"\x1b[A")  # Up
                    expect("\x1b[7m› plain:recovery".encode())
                    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 80, 0, 0))
                    os.write(fd, b"\x0e")  # Repaint on PTYs without a foreground group.
                    large = expect(b"extra-23", "\x1b[7m› Build B — recovery".encode())
                    assert "█".encode() not in large and "│".encode() not in large, large

                    os.write(fd, b"does-not-match")
                    expect(b"No matches")
                    os.write(fd, b"\r")
                    expect(b"No matches")
                    assert not fixture.target_runs
                    os.write(fd, b"\x1b")
                    expect(b"keep-manual", browse)

                    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
                    show_picker()
                    os.write(fd, "CAFÉ\r".encode())  # Match hidden value, not the label.
                    expect(fixture.target_value.encode(), browse)
                    assert not fixture.target_runs
                    os.write(fd, b"\r")
                    expect(b"Enter to start")
                    assert not fixture.target_runs
                    os.write(fd, b"\r")
                    assert_inline_exit(expect(b"started RestoreWorkflow 'picked-target'", ok_arrow))
                    assert fixture.target_runs == [{"source": fixture.target_value}], fixture.target_runs

                    fixture.lookup_mode = "block"
                    os.write(fd, command)
                    expect(browse)
                    os.write(fd, b"\x06")
                    expect(b"Enter to fetch candidates")
                    os.write(fd, b"\r")
                    expect(b"Starting lookup", b"Lookup ID: boreal-lookup-")
                    assert fixture.blocked_start.wait(2)
                    try:
                        start = time.monotonic()
                        os.write(fd, b"\x03")
                        assert_inline_exit(expect(b"start unknown; lookup may still run", ok_arrow))
                        assert time.monotonic() - start < 3, "abort waited for the blocked broker"
                    finally:
                        fixture.release_start.set()
                    assert len(fixture.lookup_starts) == 5 and len(fixture.target_runs) == 1

                run_rc_pty_session("edit_mode: emacs\n", verify_candidates)

                scripted = subprocess.run(
                    [*shell_command, "-c", "run tools --id picked-target --input-json -"],
                    input=b'{"source":"manual script"}', capture_output=True, env=env, check=True, timeout=5,
                )
                assert b"started RestoreWorkflow 'picked-target'" in scripted.stdout
                assert len(fixture.lookup_starts) == 5 and fixture.target_runs[-1] == {"source": "manual script"}
                no_ask = subprocess.run(
                    [*shell_command, "-c", "run tools --id picked-target --no-ask"],
                    capture_output=True, env=env, timeout=5,
                )
                assert no_ask.returncode != 0 and len(fixture.target_runs) == 2 and len(fixture.lookup_starts) == 5

    print("PTY prompt, editing, history, forms, candidate lookups, pickers, messaging, follow, and secrets: passed")


@contextmanager
def live_fixture(tmp_path, env):
    etc_dir = tmp_path / "etc-boreal"
    (etc_dir / "users" / "alice").mkdir(parents=True)
    etc_dir.chmod(0o700)
    (etc_dir / "users").chmod(0o700)
    (etc_dir / "users" / "alice").chmod(0o700)
    version_file = etc_dir / "version"
    version_file.write_text("0.2.0\n", encoding="utf-8")
    version_file.chmod(0o400)
    schema_dir = tmp_path / "schema"
    schema_dir.mkdir()
    schema_dir.chmod(0o755)
    schema_yaml = schema_dir / "schema.yaml"
    schema_yaml.write_text(
        "greet:\n  workflow: DemoWorkflow\n  args:\n  - name: name\n    type: string\n"
        """tools:
  default_workflow: restore
  workflows:
    restore:
      workflow: RestoreWorkflow
      input_schema: |-
        {"type":"object","required":["source"],"properties":{"source":{"type":"string"}}}
      input_candidates:
        field: source
        provider: list-builds
    list-builds:
      workflow: ListBuilds
      input_schema: |-
        {"type":"object","properties":{},"additionalProperties":false}
""",
        encoding="utf-8",
    )
    schema_yaml.chmod(0o444)
    schemas_yaml = etc_dir / "schemas.yaml"
    schemas_yaml.write_text(
        f"directories:\n  - {schema_dir}\n",
        encoding="utf-8",
    )
    schemas_yaml.chmod(0o400)
    perms_yaml = etc_dir / "users" / "alice" / "perms.yaml"
    perms_yaml.write_text(
        "user: alice\npermissions: {read: false, write: false}\nworkers:\n  greet:\n    package: greet\n    permissions: {read: false, write: false}\n"
        "  tools:\n    package: tools\n    permissions: {read: false, write: false}\n",
        encoding="utf-8",
    )
    perms_yaml.chmod(0o400)

    try:
        yield {
            **env,
            "BOREAL_TEST_ETC_DIR": str(etc_dir),
            "BOREAL_TEST_CALLER": "alice",
            "BOREAL_TEST_HOSTNAME": "demo-lab",
            "BOREAL_TEST_BROKER_SOCKET": str(tmp_path / "broker.sock"),
        }
    finally:
        version_file.chmod(0o600)
        schemas_yaml.chmod(0o600)
        schema_yaml.chmod(0o600)
        perms_yaml.chmod(0o600)


def wire_str(value):
    return struct.pack(">I", len(value)) + value


@contextmanager
def fake_broker(env):
    def send_message_req(kind, name, payload=None):
        return (
            b"\x0d" + wire_str(b"alice") + wire_str(b"suite/job")
            + bytes([kind]) + wire_str(name)
            + (b"\x00" if payload is None else b"\x01" + wire_str(payload))
        )

    owner = wire_str(b"alice")
    worker = wire_str(b"greet")
    workflow_id = wire_str(b"suite/follow")
    run_id = wire_str(b"fixture-run")
    payload = b'{"name":"Alice"}'
    run_req = b"\x0c" + owner + worker + workflow_id + b"\x00" + wire_str(payload)
    result_req = b"\x05" + owner + workflow_id
    running = b"\x05\x02" + run_id
    progress = b'{"status":"waiting","candidates":[{"id":1}]}'
    replies = {
        b"\x09": b"\x0a\x01\x00\x00\x00\x01\x00\x00\x00\x02\x01",
        send_message_req(1, b"select-image", b"1"): b"\x0c",
        send_message_req(2, b"progress"): b"\x0d" + wire_str(progress),
        send_message_req(3, b"set_label", b'"reviewed"\n'): b"\x0d" + wire_str(b'"reviewed"'),
        send_message_req(3, b"missing"): b"\x09\x03" + wire_str(b"handler not found"),
        run_req: b"\x02" + owner + worker + wire_str(b"DemoWorkflow") + workflow_id + run_id,
        result_req: running,
    }
    fixture = SimpleNamespace(
        replies=replies, payload=payload, progress=progress, result_req=result_req, run_id=run_id,
        running=running, result_checked=threading.Event(),
        lookup_starts=[], lookup_results=[], target_runs=[], lookup_mode="normal",
        blocked_start=threading.Event(), release_start=threading.Event(),
        target_value="  café:recovery-42  ",
    )
    target_wire = wire_str(b"picked-target")
    tools = wire_str(b"tools")
    candidate_target = owner + tools + b"\x00" + wire_str(b"source")
    candidate_rows = [(None, b"plain:recovery"), ("Build B — recovery".encode(), fixture.target_value.encode())]
    candidate_rows += [(None, f"extra-{i:02}".encode()) for i in range(24)]
    rows_reply = b"\x10" + struct.pack(">I", len(candidate_rows)) + b"".join(
        (b"\x00" if label is None else b"\x01" + wire_str(label)) + wire_str(value)
        for label, value in candidate_rows
    )

    def dynamic_reply(req):
        if req.startswith(b"\x0e" + candidate_target + target_wire):
            lookup_wire = req[len(b"\x0e" + candidate_target + target_wire):-len(wire_str(b"{}"))]
            assert req.endswith(wire_str(b"{}")) and lookup_wire[4:].startswith(b"boreal-lookup-")
            assert lookup_wire not in fixture.lookup_starts
            fixture.lookup_starts.append(lookup_wire)
            if fixture.lookup_mode == "block":
                fixture.blocked_start.set()
                fixture.release_start.wait(5)
            if fixture.lookup_mode == "unsupported":
                return b"\x09\x02" + wire_str(b"unknown Request tag")
            return b"\x0e" + run_id
        if fixture.lookup_starts and req == b"\x0f" + candidate_target + fixture.lookup_starts[-1] + run_id:
            fixture.lookup_results.append(req)
            if fixture.lookup_mode == "empty":
                return b"\x10\x00\x00\x00\x00"
            # Check a pending response before showing the picker.
            return b"\x0f" if fixture.lookup_results.count(req) == 1 else rows_reply
        if req.startswith(b"\x0c" + owner + tools + target_wire + b"\x00"):
            offset = len(b"\x0c" + owner + tools + target_wire + b"\x00")
            fixture.target_runs.append(json.loads(req[offset + 4:]))
            return b"\x02" + owner + tools + wire_str(b"RestoreWorkflow") + target_wire + run_id
        return replies.get(req)

    stop_server = threading.Event()

    def serve_broker():
        while not stop_server.is_set():
            try:
                conn, _ = srv.accept()
            except TimeoutError:
                continue
            with conn, conn.makefile("rb") as reader:
                conn.settimeout(2)
                try:
                    hdr = reader.read(4)
                    if len(hdr) == 4:
                        (plen,) = struct.unpack(">I", hdr)
                        req = reader.read(plen)
                        body = dynamic_reply(req)
                        if req == result_req:
                            fixture.result_checked.set()
                        if body is not None:
                            conn.sendall(struct.pack(">I", len(body)) + body)
                except (ConnectionError, TimeoutError):
                    pass  # The cancelled shell may already have exited.

    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as srv:
        srv.bind(env["BOREAL_TEST_BROKER_SOCKET"])
        srv.listen(4)
        srv.settimeout(0.2)
        thread = threading.Thread(target=serve_broker)
        thread.start()
        try:
            yield fixture
        finally:
            stop_server.set()
            fixture.release_start.set()
            thread.join()


if __name__ == "__main__":
    sys.exit(main())
