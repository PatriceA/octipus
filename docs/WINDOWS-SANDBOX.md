# Running Octipus on a Windows host

Use [WSL2 or Docker](INSTALLATION.md) to run the Rust backend on Windows. The installer entry point `scripts/install.ps1` prints both options.

Run the Linux installation commands inside WSL2, or follow the [Docker deployment guide](DOCKER.md). Plugin execution uses the sandbox supported by the environment that runs the backend. See [Plugin packages](PLUGIN-PACKAGES.md) for runtime and sandbox requirements.

## SSH agents

A Windows named pipe needs a bridge to appear as a Unix socket in WSL2.
If you already use a bridge for Windows OpenSSH or 1Password, export its
Unix socket as `SSH_AUTH_SOCK`. Octipus preserves a working socket.

If a terminal loses that variable or leaves a broken relay, `octi start`
and `octi restart` check for an existing [wsl2-ssh-agent](https://github.com/mame/wsl2-ssh-agent)
bridge at `$XDG_RUNTIME_DIR/wsl2-ssh-agent.sock` and `~/.ssh/wsl2-ssh-agent.sock`.
Windows keys stay on the Windows side. Octipus does not install a bridge
or change the Windows SSH service. To use the Windows agent, first set up
the bridge in WSL2 and verify that `ssh-add -l` lists the expected identities
in that shell. See [agent selection](CLI-AGENTS.md) for the full fallback order.

Docker users can [share a Unix socket](DOCKER.md#sharing-an-ssh-agent)
when the Docker daemon can mount it.
