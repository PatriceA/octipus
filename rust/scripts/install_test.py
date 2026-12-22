"""Deterministic install helper/entrypoint tests; no Docker daemon required.

Run: python3 -B -m unittest discover -s rust/scripts -p install_test.py -v
Real image/API/data preservation is checked by install-fresh.sh and
upgrade-from-node.sh; these tests exercise failure and boundary paths.
"""

from pathlib import Path
import shlex
import subprocess
import tempfile
import unittest


SCRIPTS = Path(__file__).resolve().parent
ENTRYPOINT = SCRIPTS.parent / "docker" / "entrypoint.sh"


class InstallTests(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="install tests ")
        self.addCleanup(self.scratch.cleanup)
        self.root = Path(self.scratch.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.calls = self.root / "calls"
        # Deliberately exclude inherited credentials and compose settings.
        self.env = {
            "PATH": f"{self.bin}:/usr/bin:/bin",
            "TMPDIR": str(self.root),
            "CALLS": str(self.calls),
            "MASTER_KEY": "test-fixture",
            "JWT_SECRET": "test-fixture",
            "SESSION_SECRET": "test-fixture",
            "OCTIPUS_LANE_ID": "unit-install",
        }
        self.executable("docker", 'printf "%s\\n" "$*" >> "$CALLS"\nexit 0\n')
        self.executable(
            "octipus",
            'printf "%s\\n" "$*" >> "$CALLS"\n'
            '[ "$1" != "${FAIL_STEP:-}" ] || exit 23\n',
        )

    def executable(self, name, body):
        path = self.bin / name
        path.write_text("#!/bin/sh\n" + body)
        path.chmod(0o755)

    def run_shell(self, command, **env):
        return subprocess.run(
            ["bash", "-c", command], env={**self.env, **env},
            text=True, capture_output=True, timeout=10, check=False,
        )

    def helper(self, command, **env):
        return self.run_shell(
            "set -euo pipefail\nsource "
            + shlex.quote(str(SCRIPTS / "install-lib.sh"))
            + " octipus-unit\n" + command, **env,
        )

    def assert_code(self, result, code):
        self.assertEqual(result.returncode, code, result.stdout + result.stderr)

    def call_lines(self):
        return self.calls.read_text().splitlines() if self.calls.exists() else []

    def test_external_boot_orders_migrate_seed_serve(self):
        result = self.run_shell("exec sh " + shlex.quote(str(ENTRYPOINT)), DATABASE_URL="fixture")
        self.assert_code(result, 0)
        self.assertEqual(self.call_lines(), ["migrate", "seed", "serve"])

    def test_embedded_boot_skips_external_preparation(self):
        result = self.run_shell("exec sh " + shlex.quote(str(ENTRYPOINT)))
        self.assert_code(result, 0)
        self.assertEqual(self.call_lines(), ["serve"])

    def test_empty_database_url_uses_embedded_path(self):
        result = self.run_shell("exec sh " + shlex.quote(str(ENTRYPOINT)), DATABASE_URL="")
        self.assert_code(result, 0)
        self.assertEqual(self.call_lines(), ["serve"])

    def test_migration_failure_prevents_seed_and_serve(self):
        result = self.run_shell("exec sh " + shlex.quote(str(ENTRYPOINT)), DATABASE_URL="fixture", FAIL_STEP="migrate")
        self.assert_code(result, 23)
        self.assertEqual(self.call_lines(), ["migrate"])

    def test_seed_failure_prevents_serve(self):
        result = self.run_shell("exec sh " + shlex.quote(str(ENTRYPOINT)), DATABASE_URL="fixture", FAIL_STEP="seed")
        self.assert_code(result, 23)
        self.assertEqual(self.call_lines(), ["migrate", "seed"])

    def test_serve_exit_propagates(self):
        result = self.run_shell("exec sh " + shlex.quote(str(ENTRYPOINT)), FAIL_STEP="serve")
        self.assert_code(result, 23)

    def test_clean_image_passes_and_container_is_ephemeral(self):
        result = self.helper("check_no_node")
        self.assert_code(result, 0)
        self.assertIn("ok: no node/npm/node_modules", result.stderr)
        self.assertIn("run --rm --label octipus-rust-test=1 --label octipus.lane=unit-install", self.call_lines()[0])

    def test_node_detection_rejects_each_evidence_kind(self):
        for evidence in ["/usr/local/bin/node", "npm", "libnode108", "/app/node_modules"]:
            with self.subTest(evidence=evidence):
                self.executable("docker", 'if [ "$1" = run ]; then printf "%s\\n" "$EVIDENCE"; fi\n')
                result = self.helper("check_no_node", EVIDENCE=evidence)
                self.assert_code(result, 1)
                self.assertIn("contains Node: " + evidence, result.stderr)

    def test_inspection_failure_is_not_clean_image(self):
        self.executable("docker", '[ "$1" != run ] || exit 42\n')
        result = self.helper("check_no_node")
        self.assert_code(result, 1)
        self.assertIn("cannot inspect", result.stderr)

    def check_boot_snapshot(self, before, after):
        baseline = self.root / "before.txt"
        booted = self.root / "after boot.txt"
        baseline.write_text(before)
        booted.write_text(after)
        return self.helper(
            "check_boot_snapshot " + shlex.quote(str(baseline))
            + " " + shlex.quote(str(booted))
        )

    def test_boot_snapshot_allows_runtime_writes_with_same_table_names(self):
        result = self.check_boot_snapshot(
            "public.capabilities 42 old\npublic.kv_queue 9 old\n",
            "public.kv_queue 10 scheduled\npublic.capabilities 42 refreshed\n",
        )
        self.assert_code(result, 0)

    def test_boot_snapshot_rejects_row_count_decrease(self):
        result = self.check_boot_snapshot(
            "public.notes 1 old\npublic.kv_queue 0 empty\n",
            "public.notes 0 empty\npublic.kv_queue 1 seeded\n",
        )
        self.assert_code(result, 1)
        self.assertIn("public.notes row count decreased from 1 to 0", result.stderr)

    def test_boot_snapshot_rejects_replaced_table_at_same_cardinality(self):
        result = self.check_boot_snapshot(
            "public.notes 1 old\npublic.kv_queue 0 empty\n",
            "public.kv_queue 1 seeded\npublic.replacement 1 new\n",
        )
        self.assert_code(result, 1)
        self.assertIn("missing table public.notes", result.stderr)
        self.assertIn("unexpected table public.replacement", result.stderr)

    def test_boot_snapshot_rejects_user_rows_rewritten_at_same_count(self):
        result = self.check_boot_snapshot(
            "public.notes 1 old\npublic.users 1 same\n",
            "public.notes 1 rewritten\npublic.users 1 same\n",
        )
        self.assert_code(result, 1)
        self.assertIn("public.notes rows changed by boot", result.stderr)
        self.assertNotIn("public.users", result.stderr)

    def test_boot_snapshot_rejects_rows_added_to_user_tables(self):
        result = self.check_boot_snapshot(
            "public.notes 1 old\n", "public.notes 2 grown\n",
        )
        self.assert_code(result, 1)
        self.assertIn("public.notes rows changed by boot", result.stderr)

    def test_boot_snapshot_rejects_empty_baseline(self):
        result = self.check_boot_snapshot("", "public.notes 1 new\n")
        self.assert_code(result, 1)
        self.assertIn("empty baseline snapshot", result.stderr)

    def check_migrate_snapshot(self, before, after, delta):
        baseline = self.root / "before.txt"
        migrated = self.root / "after migrate.txt"
        baseline.write_text(before)
        migrated.write_text(after)
        return self.helper(
            "check_migrate_snapshot " + shlex.quote(str(baseline))
            + " " + shlex.quote(str(migrated)) + " " + str(delta)
        )

    def test_migrate_snapshot_without_rust_migrations_is_byte_identical(self):
        node = "drizzle.__drizzle_migrations 214 j\npublic.notes 1 a\n"
        self.assert_code(self.check_migrate_snapshot(node, node, 0), 0)
        result = self.check_migrate_snapshot(node, node + "public.extra 0 e\n", 0)
        self.assert_code(result, 1)
        self.assertIn("unexpected table public.extra", result.stderr)
        result = self.check_migrate_snapshot(node, node.replace("1 a", "1 b"), 0)
        self.assert_code(result, 1)
        self.assertIn("public.notes rows changed by migrate", result.stderr)

    def test_migrate_snapshot_allows_the_rust_owned_suffix(self):
        node = "drizzle.__drizzle_migrations 214 j\npublic.notes 1 a\n"
        migrated = "drizzle.__drizzle_migrations 215 k\npublic.notes 1 altered\npublic.new 0 e\n"
        self.assert_code(self.check_migrate_snapshot(node, migrated, 1), 0)
        result = self.check_migrate_snapshot(node, migrated, 2)
        self.assert_code(result, 1)
        self.assertIn("journal has 215 rows, expected 214 + 2", result.stderr)
        result = self.check_migrate_snapshot(node, migrated.replace("notes 1", "notes 0"), 1)
        self.assert_code(result, 1)
        self.assertIn("public.notes rows changed by migrate", result.stderr)

    def test_missing_cached_image_fails_before_start(self):
        self.executable("docker", 'printf "%s\\n" "$*" >> "$CALLS"\n[ "$1" != image ] || exit 1\n')
        result = self.helper("build_image", OCTIPUS_SKIP_BUILD="1")
        self.assert_code(result, 1)
        self.assertIn("does not exist", result.stderr)
        self.assertFalse(any(" up " in call for call in self.call_lines()))

    def test_json_rejects_malformed_and_false_values(self):
        for payload in ["", "{", "null", '{"setupComplete":true}', "{}"]:
            with self.subTest(payload=payload):
                result = self.helper("json 'j[\"setupComplete\"] is False' " + shlex.quote(payload))
                self.assert_code(result, 1)
        self.assert_code(self.helper("json 'j[\"setupComplete\"] is False' '{\"setupComplete\":false}'"), 0)

    def test_exit_trap_preserves_failure_and_removes_scratch(self):
        result = self.helper('printf "%s" "$work"\nexit 7')
        self.assert_code(result, 7)
        self.assertFalse(Path(result.stdout).exists())
        self.assertIn("down -v --remove-orphans", self.call_lines()[-1])

    def test_signals_preserve_status_and_run_cleanup(self):
        for signal, code in [("INT", 130), ("TERM", 143)]:
            with self.subTest(signal=signal):
                result = self.helper('printf "%s" "$work"\nkill -' + signal + ' "$$"')
                self.assert_code(result, code)
                self.assertFalse(Path(result.stdout).exists())
                self.assertIn("down -v --remove-orphans", self.call_lines()[-1])

    def test_host_db_url_uses_custom_password(self):
        self.executable("docker", 'case " $* " in *" port octipus-db 5432 "*) echo 0.0.0.0:54321;; esac\n')
        result = self.helper("host_db_url", POSTGRES_PASSWORD="Custom-Pass_42")
        self.assert_code(result, 0)
        self.assertEqual(result.stdout, "postgresql://octipus:Custom-Pass_42@127.0.0.1:54321/octipus")

    def test_host_db_url_defaults_to_compose_password(self):
        self.executable("docker", 'case " $* " in *" port octipus-db 5432 "*) echo 0.0.0.0:54321;; esac\n')
        result = self.helper("host_db_url")
        self.assertEqual(result.stdout, "postgresql://octipus:octipus@127.0.0.1:54321/octipus")

    def test_password_needing_url_encoding_is_refused(self):
        for password in ["p@ss", "a/b", "x:y", "with space", "%41"]:
            with self.subTest(password=password):
                result = self.helper("echo started", POSTGRES_PASSWORD=password)
                self.assert_code(result, 1)
                self.assertIn("must be URL-safe", result.stderr)
                self.assertNotIn("started", result.stdout)

    def test_cleanup_failure_cannot_report_success(self):
        self.executable("docker", "exit 42\n")
        result = self.helper(":")
        self.assert_code(result, 1)
        self.assertIn("cleanup failed", result.stderr)

    def test_cleanup_failure_keeps_original_failure(self):
        self.executable("docker", "exit 42\n")
        result = self.helper("exit 7")
        self.assert_code(result, 7)
        self.assertIn("cleanup failed", result.stderr)


if __name__ == "__main__":
    unittest.main()
