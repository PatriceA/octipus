# Configuration precedence

Two stores, two stages. Knowing which wins when is important.

## TL;DR

- **`.env`** supplies bootstrap fields on every start. Registered runtime settings and secrets migrate to DB/vault on first boot; later environment edits do not replace those stored values. Some process-level controls, including artifact hosting variables, are read directly from the environment.
- **DB `settings` table** is the runtime source of truth. Changed via the
  web UI or `/api/settings` API. Survives restarts.
- **Vault** (encrypted `vault` table) holds secrets. Referenced by name
  from settings.
- **Hot-reload** picks up DB changes without a restart (where the
  consuming module subscribes — most LLM/router settings, not all).

## The boot sequence

```
.env file (and process env)
   │
   │  read by octipus-core
   ▼
Bootstrap config in memory
   STORAGE_MODE, DATABASE_URL,
   MASTER_KEY, JWT_SECRET, SESSION_SECRET,
   API_PORT, API_HOST
   │
   ▼
DB opened (apply migrations before serving)
   │
   ▼
First boot only:
  boot worker ─────► populates DB `settings` from .env
  model bootstrap  ► seeds model_config from BOOTSTRAP_PROVIDER + key
   │
   ▼
Settings service warms cache from DB
   │
   ▼
Runtime settings are read through the settings service.
```

The [bootstrap loader](../rust/crates/octipus-core/src/config.rs) reads the
process environment and the selected env file. The [boot worker](../rust/crates/octipus-api/src/boot_workers.rs)
imports registered runtime settings and bootstraps the model configuration.

## Which keys live where

| Key                       | Store        | Edit via                                  |
| ------------------------- | ------------ | ----------------------------------------- |
| `STORAGE_MODE`            | `.env`       | configure the storage mode before setup           |
| `DATABASE_URL`            | `.env`       | `.env` directly (external mode only)      |
| `DATA_DIR`                | `.env`       | `.env` directly (embedded mode only)      |
| `MASTER_KEY`              | `.env`       | regenerate with care — see warning below  |
| `JWT_SECRET`              | `.env`       | regenerate (invalidates sessions)         |
| `SESSION_SECRET`          | `.env`       | regenerate (invalidates sessions)         |
| `API_PORT` / `API_HOST`   | `.env`       | edit + restart                            |
| `BOOTSTRAP_PROVIDER` etc. | `.env`       | first-boot only; no effect once a model is in DB |
| LLM provider configs      | DB `model_config` | Models page / API                    |
| Channel tokens            | Vault        | Channels page                             |
| Topic → model bindings    | DB `model_config.topic_roles`, `topics_config` | Topics / Models page or API |
| Persona presets           | DB `profiles`, YAML in `personas/` | `/persona ...` slash command |
| Workspace path            | DB `settings` | UI / API                                 |

## "I edited my .env but nothing changed"

That's expected for any field tracked in `settings`. After first boot,
DB wins. Edit those values through Settings or the API. Removing the
`_system.envMigrated` sentinel reruns migration, but does not force an
overwrite: existing non-default settings and existing vault secrets are
preserved.

For bootstrap-only fields (`STORAGE_MODE`, `DATABASE_URL`,
`MASTER_KEY`, …), the .env IS the source of truth — but you must
restart for changes to take effect since they're read at boot time.

`PORT` and `HOST` remain accepted as legacy aliases by the bootstrap loader;
use `API_PORT` and `API_HOST` in new configuration. The launcher also uses
`API_PORT` (falling back to `PORT`) when it discovers the backend port.

## "Why two stores?"

Practical reasons:
1. **Storage mode + DB URL** must be readable BEFORE the DB
   connection is open. They live in `.env`.
2. **Security keys** must be available before the vault is unlocked.
   They live in `.env`.
3. **Everything else** benefits from web UI editability, audit
   trails, and multi-user scoping. Lives in DB.

Use `octi doctor` for available environment and service checks; it is not a complete configuration audit.

## Rotating the master key

Changing `MASTER_KEY` alone makes existing vault ciphertext unreadable. Use
`octipus rotate-master-key` to re-encrypt active vault rows:

1. Back up the database and preserve the old key securely; stop backend writers.
2. Export `OLD_MASTER_KEY`, `NEW_MASTER_KEY` (at least 32 characters each),
   and the deployment's storage variables in the maintenance shell.
3. Run `octipus rotate-master-key --dry-run` to count candidates.
   This dry-run does not prove that each row can be decrypted.
4. Run `octipus rotate-master-key`. Inspect the final `failed` count:
   partial row failures are logged but currently do **not** cause a nonzero exit.
   Resolve them before changing the deployment key. Re-running the same old/new
   pair skips rows already rotated.
5. Set deployment `MASTER_KEY` to the new key, restart, and verify vault reads.

The command rotates active rows only and does not modify deployment environment
files. Keep the backup and old key according to your recovery requirements.

**Last updated 2026-12-21.** Checked bootstrap, settings import and key-rotation code. Key rotation was not run.
