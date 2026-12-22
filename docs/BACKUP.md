# Backups

Octipus backs itself up every day: the database, which holds the vault, and
the workspace files. Use this guide to verify backup archives and recover
data.

## What is in a backup

A backup is a directory `backup.path/<id>/`, for example
`~/.octipus/backups/20261023T020000Z/`:

| File | What |
|---|---|
| `database.dump` | A custom-format PostgreSQL dump in both storage modes. Install compatible `pg_dump` and `pg_restore` on the server. The Docker image includes PostgreSQL 18 client tools. |
| `files-1.tar.gz`, `files-2.tar.gz` | One archive per directory, each holding that directory's contents: the workspace root (documents, space files, plugin packages), and the documents directory when it lies outside the root. The backup directory and the embedded database directory are left out; the database is in its own file. Off with `backup.includeFiles: false`. |
| `manifest.json` | What the backup holds: when it was made and why, the Octipus version, the storage mode, each file's size and SHA-256, the number of vault rows, and the outcome of the check. |

The **vault** is in the database: every secret encrypted under the master key.
The master key is **never** written into a backup. Without it the vault in a
backup cannot be read, so keep it apart and safe:
- `MASTER_KEY` in `.env`;
- `.env.compose` for Docker.

Backups hold business data in the clear (documents, mail, records). Their files
are readable by the Octipus user only (mode 0600, directories 0700). Copy them
off the machine (a NAS, an encrypted off-site store) with the tools you
already use.

## The check

Verification checks every file's checksum, lists the file archives with
`tar`, and reads the database archive with `pg_restore --list`. The dump
must contain the vault table. The master key is checked against the live
vault while the backup is written.

A backup that fails its check is removed and does not count. Checking a backup
again later (`verify`) records the outcome beside the first check and never
undoes it. A key rotated since, or a missing tool, does not make an older good
backup look bad and get it removed.

## Schedule and retention

| Key | Default | Purpose |
|---|---|---|
| `backup.enabled` | `true` | Run the daily backup. Env: `BACKUP_ENABLED`. |
| `backup.path` | `~/.octipus/backups` | Where backups go. Put it on another disk. Env: `BACKUP_PATH`. |
| `backup.hour` | `2` | The hour (server time) the backup runs. Env: `BACKUP_HOUR`. |
| `backup.keep` | `7` | Good backups kept. Env: `BACKUP_KEEP`. |
| `backup.includeFiles` | `true` | Include the workspace files. Env: `BACKUP_INCLUDE_FILES`. |

- **One scheduled backup per day**, at `hour`:00 server time. If the server was
  down at that time, it runs on the next tick. Manual backups do not stand in
  for it. A failed scheduled run counts for its day: the admins were told, and
  the next day tries again.
- After a good backup, only the newest `keep` good backups stay. Older ones go,
  and so do leftovers of runs that never finished. A run of failures never
  removes the last good backup.
- **A failed backup tells every admin** (a `backup_failed` notification) and is
  recorded in `backup.path/last-run.json`.

## Admin API

| Method and path | What |
|---|---|
| `GET /api/backups` | The settings, whether a backup is running, the last run, and every backup with its manifest |
| `POST /api/backups/run` | Start a backup now (202); its outcome shows in `lastRun` |
| `POST /api/backups/:id/verify` | Check a backup again |

## Command line

```bash
octipus backup
octipus backup list
octipus backup verify 20261023T020000Z
```

Use a backup ID from `octipus backup list` in place of the example ID. To
recover only files into an empty recovery directory:

```bash
octipus backup restore 20261023T020000Z --files --to /tmp/octipus-restore
```

Stop the server before a database restore. `octipus backup restore <id>
--database --force` replaces tables in the configured PostgreSQL database
using `pg_restore --clean --if-exists --no-owner`. Restored vault data
requires the original master key.

For a legacy PGlite backup, restore into a PGlite data directory with the
matching Node release, then migrate it with `octipus import-pglite`.
See [Upgrading](INSTALLATION.md#upgrading-from-the-node-backend).

**Last updated 2026-12-21.** Checked the backup CLI and implementation. Backup and restore were not run.
