#!/usr/bin/env python3
"""Exercise a real Linux session using an isolated data directory and local sockets."""

import contextlib
import errno
import fcntl
import http.client
import http.server
import json
import os
from pathlib import Path
import pty
import re
import secrets
import select
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import time
import threading


CSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")


def eventually(predicate, message, terminal=None, timeout=12):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if terminal:
            terminal.drain()
        with contextlib.suppress(OSError, http.client.HTTPException):
            if value := predicate():
                return value
        time.sleep(0.025)
    if terminal:
        print(terminal.diagnostic(), file=sys.stderr)
    raise AssertionError(message)


@contextlib.contextmanager
def terminal(arguments, protected, rows=36, cols=140):
    master, slave = pty.openpty()
    try:
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        mode = termios.tcgetattr(slave)
        process = subprocess.Popen(
            arguments,
            stdin=slave,
            stdout=slave,
            stderr=slave,
            start_new_session=True,
            env={**os.environ, "TERM": "xterm-256color"},
        )
        try:
            session = Session(master, process, protected)
            yield session
            assert termios.tcgetattr(slave) == mode, "terminal modes were not restored"
        finally:
            if process.poll() is None:
                process.kill()
            process.wait(timeout=5)
    finally:
        os.close(master)
        os.close(slave)


class Session:
    def __init__(self, master, process, protected):
        self.master = master
        self.process = process
        self.output = bytearray()
        self.protected = protected

    def drain(self):
        while select.select([self.master], [], [], 0)[0]:
            try:
                data = os.read(self.master, 8192)
            except OSError as error:
                if error.errno == errno.EIO:
                    return
                raise
            if not data:
                return
            self.output.extend(data)
            del self.output[:-65536]

    def key(self, key):
        os.write(self.master, key)

    def see(self, text):
        # Ratatui skips unchanged cells and emits cursor moves across spaces.
        token = text.replace(b" ", b"")
        eventually(
            lambda: token in CSI.sub(b"", self.output).replace(b" ", b""),
            f"missing terminal text {text!r}",
            self,
        )

    def diagnostic(self):
        text = CSI.sub(b"", self.output).decode(errors="replace")
        for value in self.protected:
            text = text.replace(value, "[hidden]")
        return text[-2000:]

    def exit(self, key):
        self.key(key)
        eventually(lambda: self.process.poll() is not None, "boxtui did not exit", self)
        assert self.process.returncode == 0, self.diagnostic()
        assert b"\x1b[?2004l" in self.output, "bracketed paste was not disabled"


def allocate_ports():
    with socket.socket() as api, socket.socket() as mixed:
        api.bind(("127.0.0.1", 0))
        mixed.bind(("127.0.0.1", 0))
        return api.getsockname()[1], mixed.getsockname()[1]


def api_status(port, secret):
    with contextlib.closing(http.client.HTTPConnection("127.0.0.1", port, timeout=1)) as api:
        api.request("GET", "/configs", headers={"Authorization": f"Bearer {secret}"})
        response = api.getresponse()
        response.read()
        return response.status


def owns_listener(pid, port, bind):
    process = Path("/proc") / str(pid)
    sockets = set()
    for fd in (process / "fd").iterdir():
        with contextlib.suppress(FileNotFoundError):
            target = os.readlink(fd)
            if target.startswith("socket:["):
                sockets.add(target[8:-1])
    for version in ("tcp", "tcp6"):
        for row in (process / "net" / version).read_text().splitlines()[1:]:
            fields = row.split()
            address, number = fields[1].split(":")
            if fields[3] != "0A" or fields[9] not in sockets or int(number, 16) != port:
                continue
            if bind == "loopback" and address == "0100007F":
                return True
            if bind == "wildcard" and set(address) == {"0"}:
                return True
    return False


def open_kernel_pidfd(pid, kernel, runtime):
    try:
        fd = os.pidfd_open(pid)
    except OSError:
        return None
    try:
        proc = Path("/proc") / str(pid)
        argv = (proc / "cmdline").read_bytes().rstrip(b"\0").split(b"\0")
        config = Path(os.fsdecode(argv[argv.index(b"-c") + 1]))
        if (proc / "exe").resolve(strict=True) == kernel and config.is_relative_to(runtime):
            return fd
    except (OSError, ValueError, IndexError):
        pass
    os.close(fd)
    return None


def cleanup(fd):
    poll = select.poll()
    poll.register(fd, select.POLLIN)
    if poll.poll(0):
        return
    with contextlib.suppress(ProcessLookupError):
        signal.pidfd_send_signal(fd, signal.SIGTERM)
    if not poll.poll(3000):
        with contextlib.suppress(ProcessLookupError):
            signal.pidfd_send_signal(fd, signal.SIGKILL)
        assert poll.poll(3000), "test kernel did not exit"


def verify(app, kernel, root):
    data = root / "data"
    runtime = data / "runtime"
    state_path = runtime / "core_state.json"
    settings = data / "settings.toml"
    config = root / "original.json"
    api_port, mixed_port = allocate_ports()
    secret = secrets.token_hex(16)
    password = secrets.token_hex(16)
    original = json.dumps(
        {
            "inbounds": [
                {
                    "type": "mixed",
                    "tag": "mixed",
                    "listen": "127.0.0.1",
                    "listen_port": mixed_port,
                    "users": [{"username": "smoke-test", "password": password}],
                }
            ],
            "outbounds": [{"type": "direct", "tag": "direct"}],
            "experimental": {
                "clash_api": {"external_controller": f"127.0.0.1:{api_port}", "secret": secret}
            },
        }
    )
    config.write_text(original, encoding="utf-8")
    commands = [app, "--data-dir", data, "--sing-box", kernel]
    with contextlib.ExitStack() as stack:
        try:
            with terminal([*commands, "--config", config], (secret, password), rows=24, cols=80) as session:
                session.see(b"Stopped")
                session.key(b"2")
                session.see(b"strategy groups")
                session.key(b"s")
                state = eventually(
                    lambda: json.loads(state_path.read_text(encoding="utf-8")),
                    "sing-box was not registered",
                    session,
                )
                pid = state["identity"]["pid"]
                fd = open_kernel_pidfd(pid, kernel, runtime)
                assert fd is not None, "could not verify the managed process"
                stack.callback(os.close, fd)
                stack.callback(cleanup, fd)
                session.key(b"1")
                session.see(b"Running")
                eventually(lambda: owns_listener(pid, mixed_port, "loopback"), "Missing loopback listener", session)
                assert api_status(api_port, secret) == 200
                status = subprocess.check_output([*commands, "status"], text=True, timeout=8)
                assert f"Managed · PID {pid}" in status and "TUN off" in status
                assert "B/s" in status and secret not in status and password not in status
                # Ratatui writes only cells changed by each filter keystroke.
                # Verify the operation itself instead of a contiguous frame label.
                session.key(b":privacy\r")
                eventually(
                    lambda: b"privacy_mask = true" in settings.read_bytes(),
                    "Actions did not persist Privacy Mask",
                    session,
                )
                session.see(b"Privacy")
                session.key(b"q")
                session.see(b"Detach to Background")
                session.exit(b"\r")

            assert api_status(api_port, secret) == 200, "API did not survive detaching"
            assert json.loads(state_path.read_text())["identity"]["pid"] == pid
            with terminal(commands, (secret, password)) as session:
                session.see(b"Attached")
                session.see(b"Privacy")
                session.key(b"L")
                session.see(b"Change LAN access")
                session.key(b"\r")
                eventually(
                    lambda: owns_listener(pid, mixed_port, "wildcard"),
                    "LAN change did not rebind the original process",
                    session,
                )
                eventually(
                    lambda: api_status(api_port, secret) == 200,
                    "API did not recover after LAN change",
                    session,
                )
                eventually(
                    lambda: b"allow_lan = true" in settings.read_bytes(),
                    "LAN change was not committed",
                    session,
                )
                before = (settings.read_bytes(), state_path.read_bytes())
                session.key(b":doctor\r")
                session.see(b"Environment diagnostics")
                session.see(b"Authenticated /version request succeeded")
                assert (settings.read_bytes(), state_path.read_bytes()) == before
                session.output.clear()
                session.key(b"\x1b")
                session.see(b"Uptime")
                session.key(b"q")
                session.see(b"Stop kernel")
                session.key(b"s")
                session.see(b"moved")
                assert api_status(api_port, secret) == 200
                session.exit(b"x")

            observed_exit = select.poll()
            observed_exit.register(fd, select.POLLIN)
            assert observed_exit.poll(3000), "Stop and quit left the kernel running"
            assert not state_path.exists(), "Stop and quit left the runtime registration"
            assert config.read_text(encoding="utf-8") == original, "source config was modified"
        except BaseException:
            # If startup fails before the state is written, find this test's
            # private instance by executable and unique runtime path.
            for process in Path("/proc").iterdir():
                if process.name.isdecimal():
                    remaining = open_kernel_pidfd(int(process.name), kernel, runtime)
                    if remaining is not None:
                        try:
                            cleanup(remaining)
                        finally:
                            os.close(remaining)
            raise


def verify_quick_import(app, kernel, root):
    class Feed(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Profile-Title", "Fixture")
            self.end_headers()
            self.wfile.write(b"ss://YWVzLTEyOC1nY206Zml4dHVyZQ==@127.0.0.1:445/#Example")

        def log_message(self, *args):
            pass

    data = root / "quick"
    data.mkdir()
    api_port, mixed_port = allocate_ports()
    (data / "settings.toml").write_text(
        f"[preferences]\napi_port = {api_port}\nmixed_port = {mixed_port}\n",
        encoding="utf-8",
    )
    token = secrets.token_hex(12)
    args = [app, "--data-dir", data, "--sing-box", kernel]
    with http.server.HTTPServer(("127.0.0.1", 0), Feed) as server, contextlib.ExitStack() as stack:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        stack.callback(server.shutdown)
        url = f"http://127.0.0.1:{server.server_port}/feed?token={token}"

        def cleanup_quick():
            runtime = data / "runtime"
            state = runtime / "core_state.json"
            if state.exists():
                pid = json.loads(state.read_text())["identity"]["pid"]
                fd = open_kernel_pidfd(pid, kernel, runtime)
                if fd is not None:
                    try:
                        cleanup(fd)
                    finally:
                        os.close(fd)

        stack.callback(cleanup_quick)
        with terminal(args, (url, token), rows=24, cols=80) as session:
            session.see(b"Quick Import")
            session.key(b"i")
            session.see(b"Import & start")
            session.key(b"\x1b[200~" + url.encode() + b"\x1b[201~\r")
            session.see(b"Copy Env")
            session.key(b"c")
            session.see(b"export all_proxy=")
            assert token.encode() not in session.output
            assert (data / "subscriptions.json").is_file()
            assert (data / "profiles/Default.toml").is_file()
            eventually(lambda: not (data / ".quick-import.json").exists(), "pending import remained")
            session.key(b"\rq")
            session.see(b"Stop kernel")
            session.exit(b"x")


if __name__ == "__main__":
    workspace = Path(__file__).resolve().parents[1]
    app = Path(os.environ.get("BOXTUI_BIN", workspace / "target/debug/boxtui")).resolve(strict=True)
    kernel = Path(os.environ["BOXTUI_TEST_SING_BOX"]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="managed-session-", dir=workspace / "target") as temp:
        verify(app, kernel, Path(temp))
        verify_quick_import(app, kernel, Path(temp))
    print("PASS Quick Import, profile binding, startup and shell proxy copy")
    print("PASS start, detach/attach, same-PID LAN reload, privacy persistence, diagnostics, stop")
