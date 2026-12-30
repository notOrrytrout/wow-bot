import json
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile
import unittest


REPO_ROOT = Path(__file__).resolve().parents[2]
SERVICE_SCRIPT = REPO_ROOT / "tools" / "wow-bot-service.sh"


@unittest.skipUnless(sys.platform == "darwin" and Path("/bin/zsh").is_file(),
                     "wow-bot-service.sh requires macOS and zsh")
class WowBotServiceScriptTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if binary := os.environ.get("WOWCTL_TEST_BIN"):
            cls.wowctl = str(Path(binary).resolve(strict=True))
            return
        # The fake Cargo executable below handles service builds. Only the
        # real offline file helpers are built and run, never a bot executable.
        result = subprocess.run(
            ["cargo", "build", "--offline", "--locked", "-p", "wowctl",
             "--message-format=json-render-diagnostics"],
            cwd=REPO_ROOT, check=True, capture_output=True, text=True,
        )
        for line in result.stdout.splitlines():
            record = json.loads(line)
            if (record.get("reason") == "compiler-artifact"
                    and record.get("target", {}).get("name") == "wowctl"
                    and "bin" in record["target"]["kind"] and record.get("executable")):
                cls.wowctl = str(Path(record["executable"]).resolve())
        if not hasattr(cls, "wowctl"):
            raise RuntimeError("Cargo did not report wowctl")

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="wow-bot-service-test-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve() / "repo & <copy>"
        self.root.mkdir()
        (self.root / "tools").mkdir()
        self.script = self.root / "tools" / "wow-bot-service.sh"
        shutil.copy2(SERVICE_SCRIPT, self.script)
        self.bin_dir = Path(self.temp.name) / "bin"
        self.bin_dir.mkdir()
        self.tmp_dir = Path(self.temp.name) / "tmp"
        self.tmp_dir.mkdir()
        self.state_file = Path(self.temp.name) / "launchctl-state"
        self.cargo_log = Path(self.temp.name) / "cargo.log"
        self.launchctl_log = Path(self.temp.name) / "launchctl.log"
        self.config = self.root.parent / "config.toml"
        self.roster = self.root.parent / "bots.toml"
        self.data = self.root / "wow-bot-data"
        self.config_json = self.data / "config.json"
        self.write_private(self.config, "data_dir = 'data'\n")
        self.write_private(self.roster, """version = 1
[[accounts]]
id = 'fixture'
username = 'FIXTURE'
password = 'not-a-real-password'
[[bots]]
id = 'fixture-bot'
account = 'fixture'
character = 'Fixture'
enabled = true
""")
        for kind in ("dbc", "maps", "vmaps", "mmaps"):
            path = self.root.parent / "data" / kind
            path.mkdir(parents=True)
            (path / "fixture").touch()
        self.write_command("cargo", self.fake_cargo())
        self.write_command("launchctl", self.fake_launchctl())
        self.write_command("sleep", "#!/bin/sh\nexit 0\n")
        self.write_command("pgrep", "#!/bin/sh\nexit 1\n")

    @staticmethod
    def write_private(path, text):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        path.chmod(0o600)

    def write_json_fixture(self):
        cfg = json.loads((REPO_ROOT / "config.example.json").read_text())
        cfg["runtime"]["runtime_data"]["root"] = "../data"
        cfg["accounts"] = [{
            "lane": 1, "account": 1, "account_name": "FIXTURE",
            "password": "not-a-real-password", "character": "Fixture",
        }]
        self.write_private(self.config_json, json.dumps(cfg))

    def write_command(self, name, contents):
        command = self.bin_dir / name
        command.write_text(contents)
        command.chmod(0o755)

    @staticmethod
    def fake_cargo():
        return """#!/bin/sh
set -eu
if [ "$1" = run ]; then
    while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do shift; done
    [ "$#" -gt 0 ]; shift
    exec "$FAKE_WOWCTL" "$@"
fi
printf '%s\\n' "$*" >> "$FAKE_CARGO_LOG"
if [ "${FAKE_CARGO_FAIL:-0}" = 1 ]; then exit 1; fi
python3 - <<'PY'
import json
import os
from pathlib import Path

target = (Path.cwd() / os.environ.get("CARGO_TARGET_DIR", "target")).resolve()
for package in ("wow-bot-supervisor", "wow-bot-worker"):
    if package == "wow-bot-worker" and os.environ.get("FAKE_MISSING_WORKER") == "1":
        continue
    binary = target / "debug" / package
    binary.parent.mkdir(parents=True, exist_ok=True)
    binary.write_text(f"#!/bin/sh\\n# Built in {target}\\nexit 0\\n")
    binary.chmod(0o644 if package == "wow-bot-worker" and os.environ.get("FAKE_NOT_EXECUTABLE") == "1" else 0o755)
    print(json.dumps({"reason": "compiler-artifact",
        "target": {"name": package, "kind": ["bin"]}, "executable": str(binary)}))
PY
"""

    @staticmethod
    def fake_launchctl():
        return """#!/bin/sh
set -eu
printf '%s\\n' "$1" >> "$FAKE_LAUNCHCTL_LOG"
case "$1" in
  print)
    if [ -f "$FAKE_LAUNCHCTL_STATE" ]; then
      if grep -q inactive "$FAKE_LAUNCHCTL_STATE"; then
        echo "service inactive"
        exit 0
      fi
      printf 'pid = 4242\\n'
      exit 0
    fi
    exit 1
    ;;
  bootstrap)
    if [ "${FAKE_START_INACTIVE:-0}" = 1 ]; then
      echo inactive > "$FAKE_LAUNCHCTL_STATE"
    else
      touch "$FAKE_LAUNCHCTL_STATE"
      if [ "${FAKE_NOT_READY:-0}" != 1 ]; then
        mkdir -p wow-bot-data/state
        printf '%s\\n' "${FAKE_READY_PID:-4242}" > wow-bot-data/state/supervisor-ready
      fi
    fi
    ;;
  bootout)
    rm -f "$FAKE_LAUNCHCTL_STATE"
    ;;
  *)
    exit 2
    ;;
esac
"""

    def run_service(self, action, *args, **overrides):
        env = os.environ.copy()
        env.update(
            {
                "PATH": f"{self.bin_dir}{os.pathsep}{env['PATH']}",
                "TMPDIR": str(self.tmp_dir),
                "FAKE_CARGO_LOG": str(self.cargo_log),
                "FAKE_WOWCTL": self.wowctl,
                "FAKE_LAUNCHCTL_STATE": str(self.state_file),
                "FAKE_LAUNCHCTL_LOG": str(self.launchctl_log),
            }
        )
        env.pop("CARGO_TARGET_DIR", None)
        env.update(overrides)
        return subprocess.run(
            ["/bin/zsh", str(self.script), action, *args],
            cwd=self.root,
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )

    def test_inactive_service_without_exit_details_reports_console_path(self):
        self.state_file.write_text("inactive")
        result = self.run_service("status")
        self.assertEqual(result.returncode, 1)
        self.assertIn("loaded but not running", result.stderr)
        self.assertIn("console log:", result.stderr)

    def test_start_writes_expected_plist_and_is_idempotent(self):
        started = self.run_service("start")
        self.assertEqual(started.returncode, 0, started.stderr)
        self.assertIn("Submitted wow-bot service launch.", started.stdout)
        self.assertIn("Supervisor readiness observed.", started.stdout)
        self.assertIn("1 enabled bot profiles", started.stdout)
        self.assertEqual(self.cargo_log.read_text().splitlines(), ["build --locked --message-format=json-render-diagnostics -p wow-bot-supervisor -p wow-bot-worker"])

        service_dir = self.root / "tmp" / "service"
        plist_path = service_dir / "com.wowbot.supervisor.plist"
        with plist_path.open("rb") as source:
            job = plistlib.load(source)
        service_bin = self.root / "tmp" / f"bin-{os.getuid()}"
        self.assertEqual(job["Label"], "com.wowbot.supervisor")
        self.assertEqual(job["WorkingDirectory"], str(self.root))
        self.assertEqual(
            job["ProgramArguments"],
            [str(service_bin / "wow-bot-supervisor"), "--worker-bin", str(service_bin / "wow-bot-worker"), "--config", str(self.root.parent / "config.toml")],
        )
        self.assertEqual(job["EnvironmentVariables"]["WOW_BOT_HOME"], str(self.root / "wow-bot-data"))
        self.assertEqual(job["EnvironmentVariables"]["TMPDIR"], str(self.root / "tmp"))
        self.assertEqual(job["EnvironmentVariables"]["RUST_LOG"], "info")
        self.assertEqual(job["EnvironmentVariables"]["PATH"], "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin")
        self.assertIs(job["KeepAlive"], True)
        self.assertIs(job["RunAtLoad"], True)
        self.assertEqual(job["ThrottleInterval"], 10)
        self.assertEqual(job["ProcessType"], "Background")
        self.assertEqual(job["StandardOutPath"], str(self.root / "tmp/logs/supervisor-console.log"))
        self.assertEqual(job["StandardErrorPath"], job["StandardOutPath"])
        self.assertTrue((service_dir / f"com.wowbot.supervisor.{os.getuid()}.plist").is_file())
        self.assertTrue((service_bin / "wow-bot-supervisor").is_file())
        self.assertTrue((service_bin / "wow-bot-worker").is_file())

        repeated = self.run_service("start")
        self.assertEqual(repeated.returncode, 0, repeated.stderr)
        self.assertIn("wow-bot service is already running.", repeated.stdout)
        self.assertEqual(len(self.cargo_log.read_text().splitlines()), 1)

    def test_default_falls_back_to_existing_bot_owned_json_when_toml_is_absent(self):
        self.config.unlink()
        self.write_json_fixture()
        started = self.run_service("start")
        self.assertEqual(started.returncode, 0, started.stderr)
        job = plistlib.loads((self.root / "tmp/service/com.wowbot.supervisor.plist").read_bytes())
        self.assertEqual(job["ProgramArguments"][-2:], ["--config", str(self.config_json)])

    def test_restart_preserves_service_when_config_or_roster_preflight_fails(self):
        self.assertEqual(self.run_service("start").returncode, 0)
        self.state_file.write_text("original running service")
        self.launchctl_log.write_text("")
        installed = self.root / "tmp" / f"bin-{os.getuid()}"
        plist_path = self.root / "tmp/service/com.wowbot.supervisor.plist"
        prior = {path: path.read_bytes() for path in (
            plist_path, installed / "wow-bot-supervisor", installed / "wow-bot-worker",
        )}

        # A valid fallback must not mask a missing explicit path.
        self.write_json_fixture()
        args = ("--config", "explicit-missing.toml")
        baseline_roster = self.roster.read_text()
        for case, expected in (
            ("missing explicit", "invalid --config path"),
            ("invalid default path", "not a regular file"),
            ("nonprivate roster", "bot roster"),
            ("missing roster", "bot roster"),
            ("disabled roster", "no enabled bot account"),
            ("missing runtime assets", "missing required dbc data"),
        ):
            with self.subTest(case=case):
                self.write_private(self.roster, baseline_roster)
                self.write_private(self.config, "data_dir = 'data'\n")
                if case == "invalid default path":
                    self.config.unlink()
                    self.config.mkdir()
                if case == "nonprivate roster":
                    self.roster.chmod(0o644)
                if case == "missing roster":
                    self.roster.unlink()
                if case == "disabled roster":
                    self.write_private(self.roster, baseline_roster.replace("enabled = true", "enabled = false"))
                if case == "missing runtime assets":
                    self.write_private(self.config, "data_dir = 'absent-data'\n")
                result = self.run_service("restart", *(args if case == "missing explicit" else ()))
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(expected, result.stderr)
                self.assertEqual(self.state_file.read_text(), "original running service")
                self.assertNotIn("bootout", self.launchctl_log.read_text().splitlines())
                self.assertNotIn("bootstrap", self.launchctl_log.read_text().splitlines())
                for path, contents in prior.items():
                    self.assertEqual(path.read_bytes(), contents)
                self.assertEqual(list(installed.glob(".install-*")), [])
                if case == "invalid default path":
                    self.config.rmdir()
                if case == "nonprivate roster":
                    self.assertEqual(self.roster.stat().st_mode & 0o777, 0o644)

    def test_restart_uses_valid_explicit_config_instead_of_adjacent_toml(self):
        self.assertEqual(self.run_service("start").returncode, 0)
        self.state_file.write_text("original running service")
        self.launchctl_log.write_text("")
        self.write_private(self.config, "invalid TOML")
        explicit = self.root / "explicit test.toml"
        self.write_private(explicit, "data_dir = '../data'\n[bots]\nroster_file = '../bots.toml'\n")
        result = self.run_service("restart", "--config", explicit.name)
        self.assertEqual(result.returncode, 0, result.stderr)
        job = plistlib.loads((self.root / "tmp/service/com.wowbot.supervisor.plist").read_bytes())
        self.assertEqual(job["ProgramArguments"][-2:], ["--config", str(explicit)])
        calls = self.launchctl_log.read_text().splitlines()
        self.assertLess(calls.index("bootout"), calls.index("bootstrap"))
        self.assertIn("1 enabled bot profiles", result.stdout)

    def test_start_copies_reported_artifacts_instead_of_stale_default_binaries(self):
        default = self.root / "target" / "debug"
        default.mkdir(parents=True)
        for name in ("wow-bot-supervisor", "wow-bot-worker"):
            (default / name).write_text("stale default")
        custom = self.root / "non default target"
        started = self.run_service("start", CARGO_TARGET_DIR=str(custom))
        self.assertEqual(started.returncode, 0, started.stderr)
        service_bin = self.root / "tmp" / f"bin-{os.getuid()}"
        for name in ("wow-bot-supervisor", "wow-bot-worker"):
            self.assertIn(str(custom), (service_bin / name).read_text())
            self.assertEqual((default / name).read_text(), "stale default")

    def test_restart_leaves_running_service_and_binaries_untouched_on_failed_build_or_missing_artifact(self):
        self.assertEqual(self.run_service("start").returncode, 0)
        installed = self.root / "tmp" / f"bin-{os.getuid()}"
        prior = {name: (installed / name).read_bytes() for name in ("wow-bot-supervisor", "wow-bot-worker")}
        for failure in ("FAKE_CARGO_FAIL", "FAKE_MISSING_WORKER", "FAKE_NOT_EXECUTABLE"):
            with self.subTest(failure=failure):
                self.state_file.write_text("original running service")
                result = self.run_service("restart", **{failure: "1"})
                self.assertNotEqual(result.returncode, 0)
                self.assertTrue(self.state_file.is_file(), result.stderr)
                self.assertEqual(self.state_file.read_text(), "original running service")
                for name, contents in prior.items():
                    self.assertEqual((installed / name).read_bytes(), contents)
                self.assertEqual(list(installed.glob(".install-*")), [])

    def test_restart_installs_one_staged_pair(self):
        self.assertEqual(self.run_service("start").returncode, 0)
        self.state_file.write_text("original running service")
        custom = self.root / "new target"
        restarted = self.run_service("restart", CARGO_TARGET_DIR=str(custom))
        self.assertEqual(restarted.returncode, 0, restarted.stderr)
        self.assertIn("Stopped wow-bot service.", restarted.stdout)
        self.assertEqual(self.state_file.read_text(), "")
        self.assertEqual(len(self.cargo_log.read_text().splitlines()), 2)
        installed = self.root / "tmp" / f"bin-{os.getuid()}"
        for name in ("wow-bot-supervisor", "wow-bot-worker"):
            self.assertIn(str(custom), (installed / name).read_text())
        self.assertEqual(list(installed.glob(".install-*")), [])

    def test_live_pid_without_current_readiness_reports_pending_without_unloading(self):
        for settings in ({"FAKE_NOT_READY": "1"}, {"FAKE_READY_PID": "4141"}):
            with self.subTest(settings=settings):
                # Start a new fake service for each readiness case.
                self.state_file.unlink(missing_ok=True)
                marker = self.root / "wow-bot-data/state/supervisor-ready"
                marker.parent.mkdir(parents=True, exist_ok=True)
                marker.write_text("4242\n")
                self.launchctl_log.write_text("")
                result = self.run_service("start", **settings)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("Submitted wow-bot service launch.", result.stdout)
                self.assertIn("Supervisor readiness is pending", result.stdout)
                self.assertNotIn("Supervisor readiness observed", result.stdout)
                self.assertTrue(self.state_file.exists())
                self.assertNotIn("bootout", self.launchctl_log.read_text().splitlines())

    def test_bootstrap_acceptance_is_not_running_or_ready(self):
        result = self.run_service("start", FAKE_START_INACTIVE="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Submitted wow-bot service launch.", result.stdout)
        self.assertIn("Supervisor readiness is pending", result.stdout)
        self.assertIn("loaded but not running", result.stderr)
        self.assertNotIn("bootout", self.launchctl_log.read_text().splitlines())

    def test_stop_unloads_service_and_stopped_status_fails(self):
        self.assertEqual(self.run_service("start").returncode, 0)

        stopped = self.run_service("stop")
        self.assertEqual(stopped.returncode, 0, stopped.stderr)
        self.assertIn("Stopped wow-bot service.", stopped.stdout)
        self.assertFalse(self.state_file.exists())

        status = self.run_service("status")
        self.assertEqual(status.returncode, 1)
        self.assertIn("wow-bot service is stopped.", status.stdout)

    def test_unknown_action_returns_usage_error(self):
        result = self.run_service("reload")
        self.assertEqual(result.returncode, 2)
        self.assertIn("usage:", result.stderr)


if __name__ == "__main__":
    unittest.main()
