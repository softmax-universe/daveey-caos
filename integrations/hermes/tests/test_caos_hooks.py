"""The caos-hooks plugin says why a record was dropped, and stays fail-open.

Not part of the suite; `.github/workflows/test.yml` runs it. From the repository
root:

    python3 -m unittest discover -s integrations/hermes/tests
"""

import importlib.util
import logging
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

_PLUGIN = Path(__file__).resolve().parents[1] / "plugins" / "caos-hooks" / "__init__.py"
# The name Hermes imports it under, hence the logger's.
_SPEC = importlib.util.spec_from_file_location("hermes_plugins.caos_hooks", _PLUGIN)
hooks = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(hooks)

SERVER = "http://user:hunter2@caos.invalid:9090"
READERS = "reader-key-one reader-key-two"
PROMPT = "please deploy the zanzibar-migration now"
PAYLOAD = {"hook_event_name": "UserPromptSubmit", "session_id": "s", "prompt": PROMPT}
PRIVATE = ("hunter2", "caos.invalid", "reader-key", "zanzibar", "ghp_abc123")
# A child that echoes back everything it must not get into the log.
ECHO = f"echo 'boom {SERVER} {READERS} zanzibar-migration ghp_abc123' >&2"


class RunHookLogging(unittest.TestCase):
    def run_hook(self, script, **profile):
        with tempfile.TemporaryDirectory() as tmp:
            caos = Path(tmp) / "caos"
            caos.write_text(f"#!/bin/sh\n{script}\n")
            caos.chmod(0o755)
            env = {
                "CAOS_BIN": str(caos),
                "CAOS_MCP_DEFAULT_SERVER": SERVER,
                "CAOS_SECRET_READERS": READERS,
                **profile,
            }
            with mock.patch.object(hooks, "_read_profile_env", return_value=env), \
                    mock.patch.object(hooks, "_llm_step_arg", return_value="--llm-step:@@=x"), \
                    mock.patch.object(hooks, "_base_args", return_value=[]):
                return hooks._run_hook(dict(PAYLOAD))

    def one_line(self, script, level=logging.WARNING, **profile):
        with self.assertLogs(hooks._log, logging.DEBUG) as logs:
            self.assertIsNone(self.run_hook(script, **profile))
        self.assertEqual(len(logs.records), 1, logs.output)
        record = logs.records[0]
        self.assertEqual(record.levelno, level)
        self.assertIsNone(record.exc_info)
        line = record.getMessage()
        self.assertNotIn("\n", line)
        for private in PRIVATE:
            self.assertNotIn(private, line)
        return line

    def test_crash(self):
        line = self.one_line(f"{ECHO}; exit 1")
        self.assertIn("caos exit 1: boom", line)

    def test_stderr_is_bounded(self):
        line = self.one_line("head -c 100000 /dev/zero | tr '\\0' x >&2; echo END >&2; exit 1")
        self.assertLess(len(line), hooks._STDERR_TAIL + 100)
        self.assertTrue(line.endswith("END"), line)

    def test_timeout(self):
        with mock.patch.object(hooks, "_HOOK_TIMEOUT", 0.2):
            line = self.one_line("exec sleep 30")
        self.assertIn("timed out after 0.2s", line)

    def test_bad_json(self):
        line = self.one_line("echo zanzibar-migration")
        self.assertIn("not JSON", line)

    def test_missing_binary(self):
        with mock.patch.object(hooks, "_REPO_ROOT", Path("/nonexistent")):
            line = self.one_line("", CAOS_BIN="/nonexistent/caos")
        self.assertIn("no caos binary", line)

    def test_no_server(self):
        line = self.one_line("", CAOS_MCP_DEFAULT_SERVER="${CAOS_MCP_DEFAULT_SERVER}")
        self.assertIn("no server", line)

    def test_refusal_is_not_a_warning(self):
        line = self.one_line(f"{ECHO}; exit 2", level=logging.INFO)
        self.assertIn("refused (exit 2): boom", line)

    def test_failed_stop_answer(self):
        # `caos mcp hook` reports a failed Stop as exit 0 with a systemMessage.
        answer = '{"systemMessage":"caos did NOT record the end of this turn: zanzibar-migration"}'
        with self.assertLogs(hooks._log, logging.DEBUG) as logs:
            self.assertIn("systemMessage", self.run_hook(f"echo '{answer}'"))
        self.assertEqual(len(logs.records), 1, logs.output)
        self.assertIn("did NOT record", logs.output[0])
        self.assertNotIn("zanzibar", logs.output[0])

    def test_success_is_silent(self):
        with self.assertNoLogs(hooks._log, logging.DEBUG):
            self.assertEqual(self.run_hook("echo '{}'"), {})


class ProbeLogging(unittest.TestCase):
    def test_timeout_does_not_log_the_command_line(self):
        expired = subprocess.TimeoutExpired(["git", "ls-remote", SERVER], 10)
        with mock.patch.object(hooks.subprocess, "run", side_effect=expired), \
                self.assertLogs(hooks._log) as logs:
            self.assertIsNone(hooks._dev_sha({"CAOS_MCP_DEFAULT_SERVER": SERVER}))
            self.assertIsNone(hooks._session_sha())
        self.assertEqual(len(logs.output), 2, logs.output)
        self.assertNotIn("caos.invalid", "".join(logs.output))

    def test_absent_dev_ref_is_silent(self):
        absent = subprocess.CompletedProcess([], 0, stdout="", stderr="")
        with mock.patch.object(hooks.subprocess, "run", return_value=absent), \
                self.assertNoLogs(hooks._log, logging.DEBUG):
            self.assertIsNone(hooks._dev_sha({"CAOS_MCP_DEFAULT_SERVER": SERVER}))


if __name__ == "__main__":
    unittest.main()
