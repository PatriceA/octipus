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
// ponytail: postgres-js treats `connect_timeout: 0` as "no timeout"; sqlx needs
// a finite duration, so 0 maps to one day.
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
/// `DB_IDLE_TIMEOUT=0` keeps idle connections forever and
/// `DB_CONNECTION_TIMEOUT=0` waits without limit, as with postgres-js.
///
/// # Errors
/// [`PoolError`] when the URL is invalid or no connection can be opened.
pub async fn connect(url: &Secret, config: &DatabaseConfig) -> Result<PgPool, PoolError> {
    let options = PgConnectOptions::from_str(url.expose()).map_err(PoolError::InvalidUrl)?;
    pool_options(config)
        .connect_with(options)
        .await
        .map_err(PoolError::Connect)
}

fn pool_options(config: &DatabaseConfig) -> PgPoolOptions {
    PgPoolOptions::new()
        .max_connections(config.pool_size)
        .idle_timeout(non_zero(config.idle_timeout))
        .max_lifetime(MAX_LIFETIME)
        .acquire_timeout(non_zero(config.connection_timeout).unwrap_or(NO_TIMEOUT))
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
        assert_eq!(o.get_acquire_timeout(), Duration::from_secs(10));
    }

    #[test]
    fn zero_timeouts_mean_unlimited() {
        let o = pool_options(&config(0, 0));
        assert_eq!(o.get_idle_timeout(), None);
        assert_eq!(o.get_acquire_timeout(), NO_TIMEOUT);
    }

    #[tokio::test]
    async fn invalid_url_error_does_not_echo_the_password() {
        let url = Secret::new("postgres://u:test-only-pw@host:notaport/db");
        let err = connect(&url, &config(0, 1)).await.unwrap_err();
        assert!(matches!(err, PoolError::InvalidUrl(_)), "{err:?}");
        assert!(!format!("{err} {err:?}").contains("test-only-pw"));
    }
}
