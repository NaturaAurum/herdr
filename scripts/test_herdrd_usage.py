"""Run after building the macOS herdrd-dev binary and usage collector."""

import json
from pathlib import Path
import subprocess
import tempfile
import unittest


BINARY = Path(__file__).resolve().parents[1] / "target/debug/herdrd"


class ForkUsageTest(unittest.TestCase):
    def test_antigravity_link_refresh_failure_and_removal(self):
        with tempfile.TemporaryDirectory() as temp:
            home = Path(temp).resolve()
            config = home / ".config"
            bin_dir = home / ".local/bin"
            bin_dir.mkdir(parents=True)
            fixture = {"status": "SUCCESS", "command": {"name": "usage", "data": {
                "groups": [{"name": "Gemini Models", "buckets": [{
                    "window": "weekly", "remaining_fraction": 0.75,
                    "reset_time": "2030-01-01T00:00:00Z",
                }]}, {"name": "Claude and GPT models", "buckets": [{
                    "window": "5h", "remaining_fraction": 0.5,
                    "reset_time": "1970-01-01T00:00:00Z",
                }]}],
            }}}
            reply = home / "agy-response.json"
            reply.write_text(json.dumps(fixture))
            agy = bin_dir / "agy"
            agy.write_text('#!/bin/sh\ncase "$*" in\n--version) echo 1.1.11;;\n'
                           '"-p /usage --output-format json") cat "$HOME/agy-response.json";;\n'
                           '*) exit 2;;\nesac\n')
            agy.chmod(0o700)
            env = {"HOME": str(home), "XDG_CONFIG_HOME": str(config),
                   "PATH": f"{bin_dir}:/usr/bin:/bin", "SHELL": "/bin/sh"}

            def usage(*args, ok=True):
                p = subprocess.run([BINARY, "usage", *args], cwd=home, env=env,
                                   capture_output=True, text=True, timeout=30)
                self.assertEqual(p.returncode == 0, ok, (args, p.stdout, p.stderr))
                return p.stdout.strip()

            account = usage("link", "antigravity")
            self.assertEqual(account, "antigravity-1")
            usage("link", "antigravity", ok=False)
            usage("refresh", account)
            path = config / "herdrd/usage/reports" / f"{account}.json"
            before = json.loads(path.read_text())
            limits = {limit["name"]: limit for limit in before["limits"]}
            self.assertEqual(limits["Gemini 1w"]["used"], 25)
            self.assertEqual(limits["Gemini 1w"]["resets_at"], "2030-01-01T00:00:00Z")
            self.assertEqual(limits["Claude/GPT 5h"]["used"], 50)
            self.assertFalse(limits["Claude/GPT 5h"].get("resets_at"))
            usage("label", account, "Work")
            registry = config / "herdrd/usage/accounts.json"
            registered = registry.read_bytes()
            fixture["command"]["data"]["groups"][0]["buckets"][0]["remaining_fraction"] = 0.6
            reply.write_text(json.dumps(fixture))
            self.assertEqual(usage("relink", account), account)
            self.assertEqual(usage("list"), f"{account}\tantigravity")
            self.assertEqual(registry.read_bytes(), registered)
            before = json.loads(path.read_text())
            self.assertEqual(next(l["used"] for l in before["limits"] if l["name"] == "Gemini 1w"), 40)
            reply.unlink()
            usage("refresh", account, ok=False)
            after = json.loads(path.read_text())
            self.assertEqual(after["limits"], before["limits"])
            self.assertEqual(after["fetched_at"], before["fetched_at"])
            self.assertTrue(after["err"] and after["retry_until"])
            usage("relink", account, ok=False)
            self.assertEqual(json.loads(path.read_text()), after)
            self.assertEqual(registry.read_bytes(), registered)
            usage("remove", account)
            self.assertEqual(usage("list"), "")
            self.assertFalse(path.exists())
            self.assertFalse((config / "herdr").exists())


if __name__ == "__main__":
    unittest.main()
