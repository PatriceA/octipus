# Restarting and diagnosing Octipus

Use this runbook to diagnose startup failures and restart a self-hosted Octipus backend from its host.

1. Run `octipus status` to check the backend process.
2. Run `octipus logs` to inspect startup output. Check storage and model configuration using the [troubleshooting guide](TROUBLESHOOTING.md).
3. Run `octipus restart` after correcting the startup problem. A restart initiated from an Octipus session hands off to a detached process so the restart can continue after that session ends.
4. Run `octipus status` again and check `/api/health` on your instance.

The native launcher starts the `octipus serve` process directly. The `octipus recovery` command still prints legacy supervisor instructions. For container deployments, use the [Docker troubleshooting steps](DOCKER.md).

**Last updated 2026-12-21.** Checked against the Rust source. Examples were reviewed in code without running a live instance.
