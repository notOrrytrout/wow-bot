import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "check-binrw-future-compat.sh"
LINT = "pub-use-of-private-extern-crate"
ENCODED = "CARGO_ENCODED_RUSTFLAGS"
SEP = "\x1f"


class FutureCompatScriptTests(unittest.TestCase):
    def run_check(self, encoded):
        with tempfile.TemporaryDirectory() as temp:
            fake = Path(temp) / "cargo"
            fake.write_text(f"#!{sys.executable}\n"
                            'import json, os, sys\n'
                            'print(json.dumps([sys.argv[1:], os.getenv("RUSTFLAGS"), '
                            'os.getenv("CARGO_ENCODED_RUSTFLAGS")]))\n')
            fake.chmod(0o700)
            env = dict(os.environ, PATH=temp + os.pathsep + os.defpath, RUSTFLAGS="-g")
            env.pop(ENCODED, None)
            if encoded is not None:
                env[ENCODED] = encoded
            result = subprocess.run([str(SCRIPT)], env=env, text=True,
                                    capture_output=True, check=True)
            args, plain, encoded = json.loads(result.stdout)
            self.assertEqual(args, ["check", "--workspace", "--locked"])
            return plain, encoded

    def test_appends_to_plain_flags_without_replacing_them(self):
        self.assertEqual(self.run_check(None), (f"-g -D {LINT}", None))

    def test_appends_to_encoded_flags_and_handles_empty_encoded_flags(self):
        for original in ("", f"-C{SEP}debuginfo=1"):
            with self.subTest(original=original):
                plain, encoded = self.run_check(original)
                self.assertEqual(plain, "-g")
                self.assertEqual(encoded.split(SEP),
                                 (original.split(SEP) if original else []) + ["-D", LINT])
