"""Verify upgrade order and failure handling without a device or network."""

from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import maven_smoke as run


def report(version, step, start):
    return (f"INSTRUMENTATION_RESULT: room={version} {step} {start} {start + 900} "
            f"{start + 1500} {start + 1600}\nINSTRUMENTATION_CODE: -1\n")


class Upgrade(unittest.TestCase):
    def test_one_app_and_room_survive_all_replacements(self):
        commands = []

        def adb(argv, **kwargs):
            command = argv[1:]
            commands.append(command)
            if "instrument" in command:
                step = int(command[command.index("step") + 1])
                return report("0.1.4" if step == 1 else "0.1.3", step, 1600 * step)
            return ""

        with TemporaryDirectory() as temp, patch("subprocess.check_output", adb):
            run.replace(["adb"], {"0.1.3": "old.apk", "0.1.4": "next.apk"}, "0.1.4", "1234", Path(temp), {})
            self.assertEqual(len(list(Path(temp).glob("install-*.log"))), 3)
        self.assertEqual([c[0] for c in commands],
                         ["reverse", "install", "shell", "install", "shell", "install", "shell", "reverse", "uninstall"])
        self.assertEqual([c[1:] for c in commands if c[0] == "install"],
                         [["-r", "--abi", "x86_64", apk] for apk in ["old.apk", "next.apk", "old.apk"]])

    def test_reject_stale_reports_missing_room_state_and_stalled_playback(self):
        valid = report("0.1.4", 1, 1600)
        for invalid in [report("0.1.3", 1, 1600), report("0.1.4", 0, 1600), report("0.1.4", 1, 0),
                        valid.replace("3100", "2500"), valid.replace("3200", "0"), valid.replace("-1", "0")]:
            with self.subTest(report=invalid), self.assertRaises(ValueError):
                run.validate(invalid, "0.1.4", 1, 1600)

    def test_failed_install_cleans_up_without_trying_the_next_version(self):
        with TemporaryDirectory() as temp, patch("subprocess.check_output", side_effect=[
                "", OSError("install failed"), "", ""]) as adb:
            with self.assertRaisesRegex(OSError, "install failed"):
                run.replace(["adb"], {"0.1.3": "old.apk"}, "0.1.4", "1234", Path(temp), {})
            self.assertEqual([call.args[0][1] for call in adb.call_args_list],
                             ["reverse", "install", "reverse", "uninstall"])


if __name__ == "__main__":
    unittest.main()
