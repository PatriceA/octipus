# Running Octipus on a Windows host

Use [WSL2 or Docker](INSTALLATION.md) to run the Rust backend on Windows. The installer entry point `scripts/install.ps1` prints both options.

Run the Linux installation commands inside WSL2, or follow the [Docker deployment guide](DOCKER.md). Plugin execution uses the sandbox supported by the environment that runs the backend. See [Plugin packages](PLUGIN-PACKAGES.md) for runtime and sandbox requirements.

**Last updated 2026-12-21.** Checked against the Rust source. Examples were reviewed in code without running a live instance.
