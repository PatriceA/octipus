"""Tests of the Node-free installers and updater (AGENTS.md D14).

Run: python3 -B -m unittest discover -s scripts -p install_test.py -v

scripts/install.sh and scripts/update.sh run against fake `git`, `cargo` and
`octipus` programs that log their calls, so no build, network or database is
needed. A real end-to-end install (cargo build, embedded Postgres, /health)
is the scripted run in the 6ab-C handoff; rust/scripts/install-fresh.sh
covers the Docker image.
"""

from pathlib import Path
import os
import re
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent
INSTALL = ROOT / "scripts" / "install.sh"
UPDATE = ROOT / "scripts" / "update.sh"

# `cargo build` drops logging stand-ins for both binaries in the target dir.
CARGO = """#!/bin/sh
printf 'cargo %s\\n' "$*" >> "$CALLS"
[ "${FAIL_STEP:-}" != build ] || exit 1
mkdir -p "$CARGO_TARGET_DIR/release"
for b in octipus octipus-mcp; do
  printf '#!/bin/sh\\nprintf "%s %%s\\\\n" "$*" >> "$CALLS"\\n[ "$1" != "${FAIL_STEP:-}" ] || exit 23\\n' "$b" \\
    > "$CARGO_TARGET_DIR/release/$b"
  chmod +x "$CARGO_TARGET_DIR/release/$b"
done
"""


class Harness(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory(prefix="octipus install ")
        self.addCleanup(scratch.cleanup)
        self.dir = Path(scratch.name)
        self.tools = self.dir / "tools"
        self.tools.mkdir()
        self.calls = self.dir / "calls"
        self.env = {
            "PATH": f"{self.tools}:/usr/bin:/bin",
            "HOME": str(self.dir / "home"),
            "CALLS": str(self.calls),
            "CARGO_TARGET_DIR": str(self.dir / "target"),
            "OCTIPUS_BIN_DIR": str(self.dir / "bin"),
        }
        self.tool("cargo", CARGO)
        # Any Node use would show up as a logged call.
        for name in ("node", "npm", "npx", "tsx"):
            self.tool(name, f'#!/bin/sh\nprintf "{name} %s\\n" "$*" >> "$CALLS"\n')

    def tool(self, name, body):
        path = self.tools / name
        path.write_text(body)
        path.chmod(0o755)

    def run_script(self, args, **env):
        return subprocess.run(
            ["bash", *args], env={**self.env, **env}, cwd=self.dir,
            text=True, capture_output=True, timeout=30, check=False,
        )

    def lines(self):
        return self.calls.read_text().splitlines() if self.calls.exists() else []

    def assert_no_node(self):
        self.assertEqual([c for c in self.lines() if c.split()[0] in ("node", "npm", "npx", "tsx")], [])


class InstallShTests(Harness):
    def setUp(self):
        super().setUp()
        # An existing clean checkout: git calls are logged no-ops.
        self.app = self.dir / "app"
        (self.app / ".git").mkdir(parents=True)
        (self.app / "rust").mkdir()
        (self.app / "bin").mkdir()
        octi = self.app / "bin" / "octi"
        octi.write_text('#!/bin/sh\nprintf "octi %s\\n" "$*" >> "$CALLS"\n')
        octi.chmod(0o755)
        self.tool("git", '#!/bin/sh\nprintf "git %s\\n" "$*" >> "$CALLS"\n')
        self.env.update(OCTIPUS_INSTALL_DIR=str(self.app), OCTIPUS_SETUP_ADMIN_USER="admin",
                        OCTIPUS_SETUP_ADMIN_PASS="fixture-pass")

    def test_builds_rust_binaries_links_them_and_runs_setup(self):
        r = self.run_script([str(INSTALL), "--non-interactive"])
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        calls = self.lines()
        self.assertIn("cargo build --release --locked --bin octipus --bin octipus-mcp", calls)
        self.assertIn("octipus setup --non-interactive", calls)
        for b in ("octipus", "octipus-mcp"):
            self.assertTrue(os.access(self.dir / "bin" / b, os.X_OK), b)
        self.assertEqual(os.readlink(self.dir / "bin" / "octi"), str(self.app / "bin" / "octi"))
        self.assert_no_node()

    def test_admin_credentials_reach_setup_only(self):
        # Git and Cargo (and their hooks/build scripts) must not inherit them.
        leak = '[ -z "${OCTIPUS_SETUP_ADMIN_PASS:-}${OCTIPUS_SETUP_ADMIN_USER:-}" ] || printf "leak %s\\n" "$0" >> "$CALLS"\n'
        self.tool("git", '#!/bin/sh\nprintf "git %s\\n" "$*" >> "$CALLS"\n' + leak)
        self.tool("cargo", CARGO.replace("#!/bin/sh\n", "#!/bin/sh\n" + leak, 1)
                  .replace('"$*" >> "$CALLS"\\n[', '"$* $OCTIPUS_SETUP_ADMIN_USER:$OCTIPUS_SETUP_ADMIN_PASS" >> "$CALLS"\\n[', 1))
        r = self.run_script([str(INSTALL), "--non-interactive"])
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        calls = self.lines()
        self.assertFalse([c for c in calls if c.startswith("leak")], calls)
        self.assertIn("octipus setup --non-interactive admin:fixture-pass", calls)

    def test_build_failure_stops_before_setup(self):
        r = self.run_script([str(INSTALL), "--non-interactive"], FAIL_STEP="build")
        self.assertNotEqual(r.returncode, 0)
        self.assertFalse(any(c.startswith("octipus ") for c in self.lines()))

    def test_setup_failure_fails_the_install(self):
        r = self.run_script([str(INSTALL), "--non-interactive"], FAIL_STEP="setup")
        self.assertEqual(r.returncode, 23, r.stdout + r.stderr)

    def test_missing_cargo_fails_first(self):
        (self.tools / "cargo").unlink()
        if Path("/usr/bin/cargo").exists() or Path("/bin/cargo").exists():
            self.skipTest("a system cargo is on PATH")
        r = self.run_script([str(INSTALL), "--non-interactive"])
        self.assertEqual(r.returncode, 1)
        self.assertIn("rustup.rs", r.stderr)
        self.assertEqual(self.lines(), [])

    def test_non_interactive_needs_the_admin_account(self):
        r = self.run_script([str(INSTALL), "--non-interactive"], OCTIPUS_SETUP_ADMIN_USER="",
                            OCTIPUS_SETUP_ADMIN_PASS="")
        self.assertEqual(r.returncode, 1)
        self.assertIn("OCTIPUS_SETUP_ADMIN_USER", r.stderr)
        self.assertEqual(self.lines(), ["cargo --version"])

    def test_skip_setup_on_existing_env_migrates_and_seeds(self):
        (self.app / ".env").write_text("STORAGE_MODE=embedded\n")
        r = self.run_script([str(INSTALL), "--skip-setup"])
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        calls = [c for c in self.lines() if c.startswith("octipus ")]
        self.assertEqual(calls, ["octipus migrate", "octipus seed"])

    def test_quick_uses_embedded_storage_and_starts(self):
        (self.app / ".env").write_text("STORAGE_MODE=embedded\n")
        r = self.run_script([str(INSTALL), "--quick"], CI="1")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        calls = self.lines()
        self.assertIn("octipus setup --non-interactive", calls)
        self.assertEqual(calls[-1], "octi start")
        self.assert_no_node()

    def test_installs_the_prebuilt_web_dist(self):
        dist = self.dir / "web-build" / "dist"
        dist.mkdir(parents=True)
        (dist / "index.html").write_text("<html></html>")
        subprocess.run(["tar", "-czf", str(self.dir / "web.tar.gz"), "-C", str(dist.parent), "dist"], check=True)
        r = self.run_script([str(INSTALL), "--skip-setup"], OCTIPUS_WEB_DIST=str(self.dir / "web.tar.gz"))
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertEqual((self.app / "web" / "dist" / "index.html").read_text(), "<html></html>")
        self.assertFalse((self.app / "web" / "dist.new").exists())

    def test_web_dist_without_index_is_refused(self):
        (self.dir / "empty").mkdir()
        r = self.run_script([str(INSTALL), "--skip-setup"], OCTIPUS_WEB_DIST=str(self.dir / "empty"))
        self.assertEqual(r.returncode, 1)
        self.assertIn("no index.html", r.stderr)


class UpdateShTests(Harness):
    def checkout(self, dirty=False):
        root = self.dir / "app"
        (root / "scripts").mkdir(parents=True)
        (root / "rust").mkdir()
        (root / "scripts" / "update.sh").write_text(UPDATE.read_text())
        (root / "rust" / ".keep").write_text("")
        git = lambda *a: subprocess.run(["git", "-C", str(root), *a], check=True, capture_output=True, text=True,
                                        env={**os.environ, "GIT_CONFIG_GLOBAL": "/dev/null"}).stdout.strip()
        git("init", "-q", "-b", "main")
        git("add", ".")
        git("-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qm", "initial")
        git("remote", "add", "origin", str(root))
        git("fetch", "-q", "origin")
        git("branch", "-q", "--set-upstream-to=origin/main")
        if dirty:
            (root / "scripts" / "update.sh").write_text("# local edit\n" + UPDATE.read_text())
        return root, git

    def test_dry_run_changes_nothing_and_a_dirty_checkout_is_refused(self):
        root, git = self.checkout(dirty=True)
        before = git("status", "--porcelain")
        r = self.run_script([str(root / "scripts" / "update.sh"), "--dry-run"])
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("pull --ff-only", r.stdout)
        self.assertIn("cargo build --release --locked --bin octipus --bin octipus-mcp", r.stdout)
        self.assertIn("octipus migrate", r.stdout)
        self.assertIn("Preview only", r.stdout)
        self.assertEqual(self.lines(), [])
        self.assertEqual(git("status", "--porcelain"), before)
        r = self.run_script([str(root / "scripts" / "update.sh")])
        self.assertEqual(r.returncode, 1)
        self.assertIn("local changes", r.stderr)

    def test_update_rebuilds_then_migrates_and_seeds(self):
        root, _ = self.checkout()
        (self.dir / "bin").mkdir()
        (self.dir / "bin" / "octipus").write_text("old")
        r = self.run_script([str(root / "scripts" / "update.sh")])
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertEqual(self.lines(), [
            "cargo build --release --locked --bin octipus --bin octipus-mcp",
            "octipus migrate",
            "octipus seed",
        ])
        self.assertNotEqual((self.dir / "bin" / "octipus").read_text(), "old")
        self.assertFalse((self.dir / "bin" / "octipus-mcp").exists())
        self.assertIn("octi start", r.stdout)

    def test_failed_migration_fails_the_update(self):
        root, _ = self.checkout()
        r = self.run_script([str(root / "scripts" / "update.sh")], FAIL_STEP="migrate")
        self.assertEqual(r.returncode, 1)
        self.assertIn("update stopped", r.stderr)
        self.assertNotIn("octipus seed", self.lines())

    def test_not_a_checkout(self):
        (self.dir / "snap" / "scripts").mkdir(parents=True)
        (self.dir / "snap" / "scripts" / "update.sh").write_text(UPDATE.read_text())
        r = self.run_script([str(self.dir / "snap" / "scripts" / "update.sh"), "--dry-run"])
        self.assertEqual(r.returncode, 1)
        self.assertIn("original installer", r.stderr)


class NoNodeTests(unittest.TestCase):
    """D14: the installers, the updater and the launcher's backend paths call no Node."""

    NODE = re.compile(r"(^|[\s\"'(;&|])(node|nodejs|npm|npx|tsx|bun)(\.cmd|\.exe)?(\s|$)", re.M)

    def node_lines(self, path, upto=None):
        text = path.read_text()
        if upto:
            text = text[: text.index(upto)]
        comment = "::" if path.suffix == ".cmd" else "#"
        return [l for l in text.splitlines()
                if self.NODE.search(l) and not l.strip().startswith((comment, "echo", "Write-"))]

    def test_installers_and_updaters(self):
        for name in ("install.sh", "install.ps1", "update.sh", "update.ps1"):
            self.assertEqual(self.node_lines(ROOT / "scripts" / name), [], name)

    def test_windows_launcher_backend_section(self):
        launcher = ROOT / "bin" / "octi.cmd"
        self.assertEqual(self.node_lines(launcher, upto=":: ─── Optional clients"), [])

    def test_unix_launcher_update(self):
        self.assertIn('update) exec bash "$PROJECT_DIR/scripts/update.sh"', (ROOT / "bin" / "octi").read_text())


if __name__ == "__main__":
    unittest.main()
