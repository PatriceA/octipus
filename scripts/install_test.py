"""Tests of the Node-free installers and updater (AGENTS.md D14).

Run: python3 -B -m unittest discover -s scripts -p install_test.py -v

scripts/install.sh and scripts/update.sh run against fake `git`, `cargo` and
`octipus` programs that log their calls, and the download path against a
local fake release (file://), so no build, network or database is needed. A real end-to-end install (cargo build, embedded Postgres, /health)
is the scripted run in the 6ab-C handoff; rust/scripts/install-fresh.sh
covers the Docker image.
"""

from pathlib import Path
import json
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

    def live_backend(self):
        """A running backend (Node or Rust) as bin/octi tracks it: ~/.octipus/backend.pid."""
        proc = subprocess.Popen(["sleep", "60"])
        self.addCleanup(proc.wait)
        self.addCleanup(proc.kill)
        state = self.dir / "home" / ".octipus"
        state.mkdir(parents=True, exist_ok=True)
        (state / "backend.pid").write_text(str(proc.pid))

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

    def test_no_setup_secret_reaches_build_or_backend_children(self):
        # API key and database URL too, and the backend's migrate/seed/serve.
        leak = 'env | grep -q "^OCTIPUS_SETUP_" && printf "leak %s %s\\n" "$(basename "$0")" "$1" >> "$CALLS"\n'
        fake = self.dir / "fake-bin"
        fake.write_text('#!/bin/sh\n' + leak + 'printf "%s %s\\n" "$(basename "$0")" "$*" >> "$CALLS"\n')
        fake.chmod(0o755)
        self.tool("git", '#!/bin/sh\n' + leak + 'printf "git %s\\n" "$*" >> "$CALLS"\n')
        self.tool("cargo", '#!/bin/sh\n' + leak + 'printf "cargo %s\\n" "$*" >> "$CALLS"\n'
                  'mkdir -p "$CARGO_TARGET_DIR/release"\n'
                  f'for b in octipus octipus-mcp; do cp "{fake}" "$CARGO_TARGET_DIR/release/$b"; done\n')
        (self.app / "bin" / "octi").write_text(fake.read_text())
        (self.app / ".env").write_text("STORAGE_MODE=embedded\n")
        r = self.run_script([str(INSTALL), "--non-interactive", "--start"], OCTIPUS_SETUP_API_KEY="sk-fixture",
                            OCTIPUS_SETUP_DATABASE_URL="postgresql://u:secret@h/db")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        leaks = [c for c in self.lines() if c.startswith("leak")]
        self.assertEqual(leaks, ["leak octipus setup"], self.lines())

    def test_running_backend_is_stopped_before_migrating_and_restarted(self):
        (self.app / ".env").write_text("STORAGE_MODE=embedded\n")
        self.live_backend()
        r = self.run_script([str(INSTALL), "--skip-setup"])
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        calls = [c for c in self.lines() if c.startswith(("octipus ", "octi "))]
        self.assertEqual(calls, ["octipus stop", "octipus migrate", "octipus seed", "octi start"])

    def test_quick_refuses_embedded_storage_off_linux_x86_64(self):
        self.tool("uname", '#!/bin/sh\ncase "$1" in -s) echo Darwin ;; -m) echo arm64 ;; esac\n')
        r = self.run_script([str(INSTALL), "--quick"], CI="1")
        self.assertEqual(r.returncode, 1)
        self.assertIn("Linux x86_64 only", r.stderr)
        self.assertEqual(self.lines(), [])
        (self.app / ".env").write_text("STORAGE_MODE=external\n")
        r = self.run_script([str(INSTALL), "--quick"], CI="1", OCTIPUS_SETUP_STORAGE="external")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("octipus setup --non-interactive", self.lines())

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


class DownloadInstallTests(Harness):
    """The default path: a release archive (scripts/package-release.sh) from a local fake release."""

    def setUp(self):
        super().setUp()
        self.app = self.dir / "app"
        self.release = self.dir / "release"
        built = self.dir / "built"
        built.mkdir()
        for b in ("octipus", "octipus-mcp"):
            (built / b).write_text(f'#!/bin/sh\nprintf "{b} %s\\n" "$*" >> "$CALLS"\n')
            (built / b).chmod(0o755)
        web = self.dir / "web-dist"
        web.mkdir()
        (web / "index.html").write_text("<html>release</html>")
        subprocess.run([str(ROOT / "scripts" / "package-release.sh"), "x86_64-unknown-linux-gnu", str(built),
                        str(web), str(self.release), "v9.9.9"], check=True, capture_output=True)
        self.tool("uname", '#!/bin/sh\ncase "$1" in -s) echo Linux ;; -m) echo x86_64 ;; esac\n')
        # Neither Git nor Cargo may be used on this path.
        (self.tools / "cargo").unlink()
        self.tool("git", '#!/bin/sh\nprintf "git %s\\n" "$*" >> "$CALLS"\nexit 1\n')
        self.env.update(OCTIPUS_INSTALL_DIR=str(self.app), OCTIPUS_RELEASE_URL=self.release.as_uri(),
                        OCTIPUS_SETUP_ADMIN_USER="admin", OCTIPUS_SETUP_ADMIN_PASS="fixture-pass")

    def http(self, root):
        import functools, http.server, threading
        class Quiet(http.server.SimpleHTTPRequestHandler):
            log_message = lambda *a: None
        handler = functools.partial(Quiet, directory=str(root))
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return f"http://127.0.0.1:{server.server_address[1]}"

    def source_tools(self):
        self.tool("cargo", CARGO)
        self.tool("git", '#!/bin/bash\nprintf "git %s\\n" "$*" >> "$CALLS"\n'
                  '[ "$1" != clone ] || mkdir -p "${@: -1}/.git" "${@: -1}/rust"\n')

    def test_installs_the_archive_without_git_or_cargo(self):
        r = self.run_script([str(INSTALL), "--non-interactive"])
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertEqual(self.lines(), ["octipus setup --non-interactive"])
        for b in ("octipus", "octipus-mcp"):
            self.assertTrue(os.access(self.dir / "bin" / b, os.X_OK), b)
            self.assertFalse((self.app / "bin" / b).exists(), b)
        self.assertEqual(os.readlink(self.dir / "bin" / "octi"), str(self.app / "bin" / "octi"))
        self.assertEqual((self.app / "web" / "dist" / "index.html").read_text(), "<html>release</html>")
        self.assertTrue((self.app / "rust/crates/octipus-db/migrations/meta/_journal.json").is_file())
        self.assertTrue((self.app / "personas" / "octipus.yaml").is_file())
        self.assertEqual((self.app / "VERSION").read_text().strip(), "v9.9.9")
        # octipus_root(): the nearest package.json named "octipus" above the cwd.
        pkg = json.loads((self.app / "package.json").read_text())
        self.assertEqual((pkg["name"], pkg["version"]), ("octipus", "9.9.9"))
        self.assertEqual([p.name for p in self.dir.iterdir() if ".new." in p.name], [])
        self.assert_no_node()

    def test_reinstall_replaces_shipped_trees_and_keeps_env(self):
        self.assertEqual(self.run_script([str(INSTALL), "--skip-setup"]).returncode, 0)
        (self.app / ".env").write_text("MASTER_KEY=keep\n")
        (self.app / "docs" / "stale.md").write_text("old")
        r = self.run_script([str(INSTALL), "--skip-setup"])
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertFalse((self.app / "docs" / "stale.md").exists())
        self.assertEqual((self.app / ".env").read_text(), "MASTER_KEY=keep\n")
        self.assertEqual([p.name for p in self.app.iterdir() if p.name.endswith(".old")], [])

    def test_checksum_mismatch_installs_nothing(self):
        sha = self.release / "octipus-x86_64-unknown-linux-gnu.tar.gz.sha256"
        sha.write_text("0" * 64 + "  octipus-x86_64-unknown-linux-gnu.tar.gz\n")
        r = self.run_script([str(INSTALL), "--non-interactive"])
        self.assertEqual(r.returncode, 1)
        self.assertIn("Checksum mismatch", r.stderr)
        self.assertFalse(self.app.exists())
        self.assertEqual(self.lines(), [])

    def test_missing_checksum_file_is_an_error_not_a_fallback(self):
        (self.release / "octipus-x86_64-unknown-linux-gnu.tar.gz.sha256").unlink()
        r = self.run_script([str(INSTALL), "--non-interactive"])
        self.assertEqual(r.returncode, 1)
        self.assertIn("no readable", r.stderr)
        self.assertFalse(self.app.exists())

    def test_network_failure_is_an_error_not_a_fallback(self):
        self.source_tools()
        r = self.run_script([str(INSTALL), "--non-interactive"], OCTIPUS_RELEASE_URL="http://127.0.0.1:1")
        self.assertEqual(r.returncode, 1)
        self.assertIn("failed (curl exit 7", r.stderr)
        self.assertIn("curl: (7)", r.stderr)
        self.assertEqual(self.lines(), [])

    def test_http_404_builds_from_source(self):
        self.source_tools()
        empty = self.dir / "no-assets"
        empty.mkdir()
        r = self.run_script([str(INSTALL), "--non-interactive"], OCTIPUS_RELEASE_URL=self.http(empty))
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("building from source", r.stdout)
        self.assertNotIn("curl:", r.stderr)
        self.assertIn("cargo build --release --locked --bin octipus --bin octipus-mcp", self.lines())

    def test_interrupted_first_install_is_finished_by_the_next_run(self):
        # Killed mid-swap: the marker and a few trees, no VERSION or bin/octi yet.
        (self.app / "docs.old").mkdir(parents=True)
        (self.app / "web" / "dist").mkdir(parents=True)
        (self.app / ".octipus-release").write_text("")
        r = self.run_script([str(INSTALL), "--skip-setup"], OCTIPUS_INSTALL_DIR=f"{self.app}/")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertTrue((self.app / "bin" / "octi").is_file())
        self.assertEqual((self.app / "VERSION").read_text().strip(), "v9.9.9")
        self.assertEqual([p.name for p in self.app.iterdir() if ".old" in p.name or ".new." in p.name], [])

    def test_no_archive_for_a_release_install_refuses_to_clone(self):
        self.assertEqual(self.run_script([str(INSTALL), "--skip-setup"]).returncode, 0)
        self.source_tools()
        for args, env in ((["--skip-setup"], {"OCTIPUS_RELEASE_URL": (self.dir / "none").as_uri()}),
                          (["--skip-setup", "--from-source"], {})):
            r = self.run_script([str(INSTALL), *args], **env)
            self.assertEqual(r.returncode, 1, args)
            self.assertIn("is a release installation", r.stderr)
        self.assertFalse([c for c in self.lines() if c.startswith(("git", "cargo build"))], self.lines())
        self.assertTrue((self.app / "bin" / "octi").is_file())

    def test_foreign_non_empty_directory_is_left_alone(self):
        self.app.mkdir()
        (self.app / "docs").mkdir()
        (self.app / "docs" / "mine.md").write_text("mine")
        r = self.run_script([str(INSTALL), "--skip-setup"])
        self.assertEqual(r.returncode, 1)
        self.assertIn("not an Octipus installation", r.stderr)
        self.assertEqual((self.app / "docs" / "mine.md").read_text(), "mine")

    def test_octi_update_reruns_the_installer(self):
        r = self.run_script([str(INSTALL), "--skip-setup"])
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        (self.app / ".env").write_text("STORAGE_MODE=embedded\n")
        r = self.run_script([str(self.app / "scripts" / "update.sh")])
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertEqual(self.lines(), ["octipus migrate", "octipus seed"])
        self.assertTrue((self.app / "scripts" / "install.sh").is_file())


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

    def test_upgrade_from_a_running_node_install(self):
        # Node era: octi linked to the built dist/octi, the backend running
        # under its supervisor (backend.pid), no octipus copies on PATH.
        root, _ = self.checkout()
        (self.dir / "bin").mkdir()
        os.symlink(root / "dist" / "octi", self.dir / "bin" / "octi")
        self.live_backend()
        r = self.run_script([str(root / "scripts" / "update.sh")])
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertEqual(self.lines(), [
            "cargo build --release --locked --bin octipus --bin octipus-mcp",
            "octipus stop",
            "octipus migrate",
            "octipus seed",
            "octipus start",
        ])
        self.assertEqual(os.readlink(self.dir / "bin" / "octi"), str(root / "bin" / "octi"))
        self.assert_no_node()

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


class LauncherWebTests(Harness):
    """`octi start web` / `octi open` open the web app the Rust backend serves."""

    def serve(self, with_web):
        import functools, http.server, threading
        root = self.dir / "www"
        (root / "api").mkdir(parents=True)
        (root / "api" / "health").write_text("{}")
        if with_web:
            (root / "index.html").write_text("<!doctype html><html></html>")
        class Handler(http.server.SimpleHTTPRequestHandler):
            log_message = lambda *a: None
            # Like the backend without web/dist: no index, a 404.
            list_directory = lambda self, path: self.send_error(404)
        handler = functools.partial(Handler, directory=str(root))
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return str(server.server_address[1])

    def test_open_uses_the_backend_port_without_node(self):
        port = self.serve(with_web=True)
        r = self.run_script([str(ROOT / "bin" / "octi"), "open"], API_PORT=port, OCTI_NO_BROWSER="1")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn(f"Opening http://localhost:{port}", r.stdout + r.stderr)
        self.assert_no_node()

    def test_open_without_web_dist_points_to_install_not_node(self):
        port = self.serve(with_web=False)
        r = self.run_script([str(ROOT / "bin" / "octi"), "open"], API_PORT=port, OCTI_NO_BROWSER="1")
        self.assertEqual(r.returncode, 1)
        self.assertIn("octi open --dev", r.stdout + r.stderr)
        self.assert_no_node()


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
