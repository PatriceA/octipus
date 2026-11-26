#!/bin/sh
# Root phase without the preload (its semaphore would be root-owned and refused to postgres);
# everything that runs as postgres reads the faked clock.
if [ "$(id -u)" = 0 ]; then
  mkdir -p "$PGDATA" && chown postgres "$PGDATA" && chmod 700 "$PGDATA"
  exec gosu postgres env LD_PRELOAD=/usr/lib/x86_64-linux-gnu/faketime/libfaketime.so.1 "$0" "$@"
fi
exec docker-entrypoint.sh "$@"
