"""Offline Linux integration test. Uses only a temporary HOME, fake kernel and loopback."""
import json
import fcntl
import termios
import struct
import contextlib
import pty
import os
import pathlib
import runpy
import subprocess
import sys
import tempfile

terminal_api = runpy.run_path(str(pathlib.Path(__file__).with_name("managed-session.py")))
@contextlib.contextmanager
def terminal(command, protected, rows=24, cols=80):
    master, slave = pty.openpty()
    def foreground():
        os.setsid()
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)
    try:
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        attrs = termios.tcgetattr(slave)
        with subprocess.Popen(command, stdin=slave, stdout=slave, stderr=slave, preexec_fn=foreground) as process:
            try:
                yield terminal_api["Session"](master, process, protected)
                assert attrs == termios.tcgetattr(slave)
            finally:
                if process.poll() is None:
                    process.kill()
    finally:
        os.close(slave)
        os.close(master)

binary = pathlib.Path(sys.argv[1]).resolve()

with tempfile.TemporaryDirectory(dir=pathlib.Path.cwd() / "target") as temp:
    root = pathlib.Path(temp)
    data = root / "data"
    os.environ.update(HOME=temp, SHELL="/bin/sh", XDG_CONFIG_HOME=temp, XDG_DATA_HOME=temp)
    for key in ["SUDO_UID", "PKEXEC_UID", "ENV", "BASH_ENV"]:
        os.environ.pop(key, None)
    # Never operate a real unit even on a systemd host.
    os.environ["PATH"] = temp + os.pathsep + os.environ["PATH"]
    systemctl = root / "systemctl"
    systemctl.write_text("#!/bin/sh\necho 'LoadState=not-found\nActiveState=inactive\nMainPID=0'\n")
    systemctl.chmod(0o700)
    args = [binary, "--data-dir", data]
    kernel = root / "sing-box"
    kernel.write_text("""#!/usr/bin/python3
import sys, socket, json
if sys.argv[1] == "version":
    print("sing-box version 1.14.10")
    sys.exit()
config = json.load(open(sys.argv[3]))
if sys.argv[1] == "check":
    sys.exit(int("invalid" in config))
with socket.socket() as s:
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("127.0.0.1",config["inbounds"][0]["listen_port"]))
    s.listen()
    while True:
        s.accept()[0].close()
""")
    kernel.chmod(0o700)
    port, _ = terminal_api["allocate_ports"]()
    config = root / "config.json"
    config.write_text(json.dumps({"inbounds": [{"type": "mixed", "listen": "127.0.0.1", "listen_port": port}]}))
    launch = [*args, "--sing-box", kernel, "--config", config]
    state = data / "runtime" / "core_state.json"

    def cli(*cmd, valid=True):
        result = subprocess.run(cmd, text=True, capture_output=True, timeout=15)
        assert (result.returncode == 0) == valid, (cmd, result.stdout, result.stderr)
        return result.stdout

    def pid():
        return json.loads(state.read_text())["identity"]["pid"]

    assert "Stopped" in cli(*args, "status")
    assert not data.exists()
    try:
        cli(*launch, "start")
        initial = pid()
        assert str(initial) in cli(*args, "start")
        assert f"Mixed 127.0.0.1:{port}" in cli(*args, "status")
        cli(*args, "shell", valid=False)
        with terminal([*args, "shell"], ()) as session:
            session.see(b"Proxy shell")
            session.key(b'echo "$http_proxy $https_proxy $all_proxy"\n')
            session.see(f"http://127.0.0.1:{port} http://127.0.0.1:{port} socks5h://127.0.0.1:{port}".encode())
            session.key(b"exit 7\n")
            assert session.process.wait(timeout=5) == 7
        os.environ["SHELL"] = str(root / "absent-shell")
        with terminal(args, ()) as session:
            session.see(b"Copy Env")
            session.key(b"\x0f")
            session.see(b"Invalid SHELL")
            session.key(b"q")
            session.see(b"Stop kernel")
            session.exit(b"\r")
        assert pid() == initial
        os.environ["SHELL"] = "/bin/bash"
        with terminal(args, (), rows=24, cols=80) as session:
            session.see(b"Copy Env")
            session.key(b"2")
            session.see(b"Groups")
            session.key(b"\x0f")
            session.see(b"Proxy shell")
            session.output.clear()
            session.key(b'echo "$all_proxy"\n')
            session.see(f"socks5h://127.0.0.1:{port}".encode())
            session.key(b"echo ready-\"interrupt\"; sleep 5; echo shell-\"continued\"\n")
            session.see(b"ready-interrupt")
            session.key(b"\x03")
            session.see(b"^C")
            session.key(b"stty -echo; echo SIGINT-\"returned\"\n")
            session.see(b"SIGINT-returned")
            fcntl.ioctl(session.master, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
            session.key(b"\x04")
            session.see(b"Groups")
            session.key(b"q")
            session.see(b"Stop kernel")
            session.exit(b"\r")
        assert pid() == initial
        bad = root / "invalid.json"
        bad.write_text('{"invalid":true}')
        cli(*args, "--config", bad, "restart", valid=False)
        assert pid() == initial
        cli(*launch, "restart")
        assert pid() != initial
        cli(*args, "stop")
        assert not state.exists()
        assert "Already stopped" in cli(*args, "stop")
    finally:
        if state.exists():
            cli(*args, "stop")
    if pathlib.Path("/run/systemd/system").is_dir():
        unit = root / "unit-state"
        systemctl.write_text("""#!/bin/sh
set -eu
test "$1" = --system
test "$2" = --no-pager
case "$3" in
    --no-ask-password)
        echo LoadState=loaded
        if test -f "$HOME/unit-state"; then
            echo ActiveState=active
            echo MainPID=99999
        else
            echo ActiveState=inactive
            echo MainPID=0
        fi
        ;;
    start|restart|stop)
        test "$4" = -- && test "$5" = boxtui-core.service
        case "$3" in
            stop) rm "$HOME/unit-state" ;;
            *) echo "$3" > "$HOME/unit-state" ;;
        esac
        ;;
    *) exit 1 ;;
esac
""")
        assert "inactive" in cli(*args, "status")
        cli(*args, "start", "--service")
        assert unit.read_text().strip() == "start"
        assert "99999" in cli(*args, "status")
        cli(*args, "restart")
        assert unit.read_text().strip() == "restart"
        journal = root / "journalctl"
        journal.write_text("#!/bin/sh\necho 'redaction-check token=fixture_private_value'\n")
        journal.chmod(0o700)
        with terminal(args, ()) as session:
            session.see(b"F4 Service")
            session.key(b"\x1bOS")
            session.see(b"Toggle live journal")
            session.key(b"L")
            session.see(b"redaction-check")
            assert b"fixture_private_value" not in session.output
            session.key(b"\x03")
            session.exit(b"q")
        assert unit.exists()
        cli(*args, "stop")
        assert not unit.exists()
        print("Mock systemd control, journal redaction and detach passed")
    print("CLI lifecycle, validation failure, status and proxy shell PTY passed")
