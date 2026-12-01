"""Exercise Cachy and the Boreal SDK with an isolated home and HTTPS remote."""

import base64
import http.server
import json
import os
from pathlib import Path
import shutil
import ssl
import subprocess
import tempfile
import threading
from urllib.parse import urlsplit


TOKEN = b"fixture-test-token"
AUTH = "Basic " + base64.b64encode(b"fixture:" + TOKEN).decode()
ROOT = Path(__file__).resolve().parents[1]


class GitHandler(http.server.BaseHTTPRequestHandler):
    def body(self):
        if self.headers.get("Transfer-Encoding") != "chunked":
            return self.rfile.read(int(self.headers.get("Content-Length", 0)))
        data = bytearray()
        while size := int(self.rfile.readline().strip(), 16):
            data.extend(self.rfile.read(size))
            self.rfile.read(2)
        self.rfile.readline()
        return data

    def serve_git(self):
        body = self.body()
        if self.headers.get("Authorization") != AUTH:
            self.send_response(401)
            self.send_header("WWW-Authenticate", 'Basic realm="Cachy fixture"')
            self.send_header("Content-Length", "0")
            self.end_headers()
            return

        url = urlsplit(self.path)
        output = subprocess.run(
            ["git", "http-backend"],
            env=dict(
                self.server.git_env,
                PATH_INFO=url.path,
                QUERY_STRING=url.query,
                REQUEST_METHOD=self.command,
                CONTENT_TYPE=self.headers.get("Content-Type", ""),
                CONTENT_LENGTH=str(len(body)),
                REMOTE_USER="fixture",
            ),
            input=body,
            stdout=subprocess.PIPE,
            check=True,
        ).stdout
        headers, payload = output.split(b"\r\n\r\n", 1)
        headers = dict(line.decode().split(": ", 1) for line in headers.splitlines())
        self.send_response(int(headers.pop("Status", "200").split()[0]))
        for key, value in headers.items():
            self.send_header(key, value)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    do_GET = do_POST = serve_git

    def log_message(self, fmt, *args):
        pass


def build_test():
    artifacts = subprocess.check_output(
        [
            "cargo", "test", "--locked", "--manifest-path", "temporal/Cargo.toml",
            "-p", "cachy", "--bin", "cachy", "--features", "vault", "--no-run",
            "--message-format=json",
        ],
        cwd=ROOT,
        text=True,
    )
    for artifact in map(json.loads, artifacts.splitlines()):
        if artifact.get("executable") and artifact["target"]["name"] == "cachy":
            return ROOT / artifact["executable"]
    raise RuntimeError("could not find Cachy test executable")


def main():
    if os.geteuid() == 0:
        raise RuntimeError("run this fixture as an unprivileged user")
    binary = build_test()
    with tempfile.TemporaryDirectory(prefix="cachy-https-") as temp:
        root = Path(temp).resolve()
        home = root / "home"
        passwd = root / "passwd"
        passwd.write_text(f"root:x:0:0:Cachy fixture:{home}:/bin/sh\n")
        empty = root / "empty"
        empty.mkdir()
        secrets = home / ".config/boreal/secrets"
        secrets.mkdir(mode=0o700, parents=True)
        token = secrets / "cachy-test-token"
        token.write_bytes(TOKEN + b"\n")
        token.chmod(0o600)
        fixture_binary = root / "cachy-test"
        shutil.copy2(binary, fixture_binary)

        git_env = {
            "PATH": os.environ["PATH"],
            "HOME": str(home),
            "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_PROJECT_ROOT": str(root),
            "GIT_HTTP_EXPORT_ALL": "1",
        }
        subprocess.run(["git", "init", "--bare", "-q", root / "remote.git"], env=git_env, check=True)
        cert, key = root / "tls.crt", root / "tls.key"
        subprocess.run(
            [
                "openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
                "-noenc", "-days", "1", "-subj", "/CN=127.0.0.1", "-addext",
                "subjectAltName=IP:127.0.0.1", "-keyout", key, "-out", cert,
            ],
            check=True,
            stderr=subprocess.PIPE,
        )

        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(cert, key)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), GitHandler) as server:
            server.git_env = git_env
            server.socket = tls.wrap_socket(server.socket, server_side=True)
            threading.Thread(target=server.serve_forever, daemon=True).start()
            test_env = dict(
                git_env,
                TMPDIR=str(root),
                SSL_CERT_FILE=str(cert),
                CACHY_TEST_HTTPS_URL=f"https://127.0.0.1:{server.server_port}/remote.git",
            )
            try:
                subprocess.run(
                    [
                        "unshare", "--user", "--map-root-user", "--mount", "sh", "-ec",
                        'mount --bind "$1" /etc/passwd; '
                        'if [ -d /var/run/nscd ]; then mount --bind "$2" /var/run/nscd; fi; '
                        'test "$(getent passwd 0 | cut -d: -f6)" = "$HOME"; '
                        'exec "$3" --ignored test_vault_token_authenticates_fetch_and_push',
                        "sh", passwd, empty, fixture_binary,
                    ],
                    env=test_env,
                    cwd=root,
                    check=True,
                    timeout=30,
                )
            finally:
                server.shutdown()


if __name__ == "__main__":
    main()
