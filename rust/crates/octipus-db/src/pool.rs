//! The shared Postgres pool, configured like Node's postgres-js client in
//! `src/db/postgres.ts` (`initExternal`).

use std::str::FromStr;
use std::time::Duration;

use octipus_core::Secret;
use octipus_core::config::DatabaseConfig;
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

/// Node recycles every pooled socket after 30 minutes (`max_lifetime`).
const MAX_LIFETIME: Duration = Duration::from_mins(30);
// ponytail: sqlx needs a finite acquire timeout; "wait without limit" (how
// postgres-js queues queries) maps to one day.
const NO_TIMEOUT: Duration = Duration::from_hours(24);

/// The pool could not be created.
#[derive(Debug, thiserror::Error)]
pub enum PoolError {
    /// `DATABASE_URL` is not a valid Postgres URL. The URL itself is not
    /// included: it carries the password.
    #[error("DATABASE_URL is not a valid Postgres connection URL: {0}")]
    InvalidUrl(#[source] sqlx::Error),
    /// The first connection failed (host unreachable, authentication, timeout).
    #[error("cannot connect to Postgres: {0}")]
    Connect(#[source] sqlx::Error),
}

/// Open a pool of `pool_size` connections and verify one connection.
///
/// Timeouts follow postgres-js, not sqlx defaults: a caller waits for a free
/// pooled connection without limit (postgres-js queues queries), while
/// `DB_CONNECTION_TIMEOUT` bounds establishing the first connection.
/// `DB_IDLE_TIMEOUT=0` keeps idle connections forever and
/// `DB_CONNECTION_TIMEOUT=0` connects without limit, as with postgres-js.
///
/// # Errors
/// [`PoolError`] when the URL is invalid or no connection can be opened
/// (`Connect(PoolTimedOut)` after `DB_CONNECTION_TIMEOUT`).
pub async fn connect(url: &Secret, config: &DatabaseConfig) -> Result<PgPool, PoolError> {
    let options = PgConnectOptions::from_str(url.expose()).map_err(PoolError::InvalidUrl)?;
    let pool = pool_options(config).connect_lazy_with(options);
    let first = pool.acquire();
    let first = match non_zero(config.connection_timeout) {
        Some(limit) => tokio::time::timeout(limit, first)
            .await
            .unwrap_or(Err(sqlx::Error::PoolTimedOut)),
        None => first.await,
    };
    match first {
        Ok(conn) => {
            drop(conn); // back to the pool as the first idle connection
            Ok(pool)
        }
        Err(err) => {
            pool.close().await;
            Err(PoolError::Connect(err))
        }
    }
}

// ponytail: sqlx 0.9 has a single deadline for "wait for a slot" and "open a
// connection", so connections opened later (Phase 2 repositories) are bounded
// only by the OS TCP timeout, and a refusing server is retried with backoff
// instead of failing fast like postgres-js. Upgrade path: a per-connect timeout
// once sqlx exposes one, or a timeout-bounded wrapper around `acquire` in
// octipus-db when the first runtime caller lands.
fn pool_options(config: &DatabaseConfig) -> PgPoolOptions {
    PgPoolOptions::new()
        .max_connections(config.pool_size)
        .idle_timeout(non_zero(config.idle_timeout))
        .max_lifetime(MAX_LIFETIME)
        .acquire_timeout(NO_TIMEOUT)
}

fn non_zero(d: Duration) -> Option<Duration> {
    (!d.is_zero()).then_some(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(idle_ms: u64, connect_ms: u64) -> DatabaseConfig {
        DatabaseConfig {
            url: None,
            data_dir: String::new(),
            pool_size: 7,
            idle_timeout: Duration::from_millis(idle_ms),
            connection_timeout: Duration::from_millis(connect_ms),
        }
    }

    #[test]
    fn options_follow_node_pool_settings() {
        let o = pool_options(&config(30_000, 10_000));
        assert_eq!(o.get_max_connections(), 7);
        assert_eq!(o.get_idle_timeout(), Some(Duration::from_secs(30)));
        assert_eq!(o.get_max_lifetime(), Some(MAX_LIFETIME));
        // DB_CONNECTION_TIMEOUT does not limit waiting for a pooled slot.
        assert_eq!(o.get_acquire_timeout(), NO_TIMEOUT);
    }

    #[test]
    fn zero_timeouts_mean_unlimited() {
        let o = pool_options(&config(0, 0));
        assert_eq!(o.get_idle_timeout(), None);
        assert_eq!(o.get_acquire_timeout(), NO_TIMEOUT);
    }

    #[tokio::test]
    async fn connection_timeout_bounds_a_stalled_handshake() {
        // Accepts TCP but never answers the startup message.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hold = tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                open.push(socket);
            }
        });
        let url = Secret::new(format!(
            "postgres://u:p@127.0.0.1:{port}/db?sslmode=disable"
        ));
        let started = std::time::Instant::now();
        let err = connect(&url, &config(0, 300)).await.unwrap_err();
        assert!(
            matches!(err, PoolError::Connect(sqlx::Error::PoolTimedOut)),
            "{err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        hold.abort();
    }

    #[tokio::test]
    async fn invalid_url_error_does_not_echo_the_password() {
        let url = Secret::new("postgres://u:test-only-pw@host:notaport/db");
        let err = connect(&url, &config(0, 1)).await.unwrap_err();
        assert!(matches!(err, PoolError::InvalidUrl(_)), "{err:?}");
        assert!(!format!("{err} {err:?}").contains("test-only-pw"));
    }
}
