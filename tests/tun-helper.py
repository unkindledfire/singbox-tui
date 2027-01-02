"""Exercise the optional privileged helper with all OS changes mocked."""
import io
import runpy
import stat
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

helper = runpy.run_path(str(Path(__file__).parents[1] / "packaging/systemd/enable-tun"))
enable = helper["enable"]
unit = helper["UNIT"]
timer = helper["TIMER"] + ".timer"


class TunTests(unittest.TestCase):
    def exercise(self, answer, success, *, broken=False):
        calls = []

        def command(*args, **kwargs):
            calls.append(args)
            if broken and args[-2:] == ("start", unit):
                raise RuntimeError("mock config check failed")
            return ""

        def prop(name):
            return {"FragmentPath": "/etc/systemd/system/" + unit,
                    "User": "boxtui-core", "MainPID": "42",
                    "ActiveState": "active" if calls else "inactive"}[name]

        config = io.StringIO('{"inbounds":[{"type":"tun","auto_route":true}]}')
        with patch.dict(enable.__globals__, command=command, unit_property=prop,
                        trusted=lambda path: None, has_tun=lambda pid: pid == "42",
                        confirmed=lambda seconds: success), \
                patch("os.stat", return_value=SimpleNamespace(st_mode=stat.S_IFCHR)), \
                patch.object(Path, "open", return_value=config), \
                patch("sys.stdin", io.StringIO(answer)), patch("sys.stdout", io.StringIO()):
            if success:
                enable()
            else:
                with self.assertRaises(RuntimeError):
                    enable()
        return calls

    def test_cancel(self):
        self.assertEqual(self.exercise("cancel", False), [])

    def test_timeout_and_start_failure(self):
        for broken in [False, True]:
            calls = self.exercise("start", False, broken=broken)
            self.assertEqual(calls[0][0], "/usr/bin/systemd-run")
            self.assertEqual(calls[1][-2:], ("start", unit))
            self.assertEqual(calls[2][-2:], ("stop", unit))
            self.assertEqual(calls[-1][-2:], ("stop", timer))

    def test_keep(self):
        calls = self.exercise("start", True)
        self.assertEqual(len(calls), 3)
        self.assertEqual(calls[-1][-2:], ("stop", timer))


if __name__ == "__main__":
    unittest.main()
