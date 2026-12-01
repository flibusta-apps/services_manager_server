use crate::config::CONFIG;

use sqlx::{
    migrate::{Migrate, MigrateError, Migrator},
    postgres::{PgConnectOptions, PgPoolOptions},
    Connection, PgConnection, PgPool,
};
use subtle::ConstantTimeEq;
use tracing::info;

const ENCRYPTED_COLUMNS_VERSION: i64 = 20260806120000;
const DROP_PLAINTEXT_VERSION: i64 = 20260806130000;

fn migrator_through(migrator: &Migrator, version: i64) -> Migrator {
    Migrator {
        migrations: migrator
            .iter()
            .filter(|migration| migration.version <= version)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        // Later applied versions are checked by the full migrator below.
        ignore_missing: true,
        locking: false,
        ..Migrator::DEFAULT
    }
}

pub async fn run_migrations(pool: &PgPool) {
    info!("Running database migrations...");
    try_run_migrations(pool)
        .await
        .expect("Failed to run database migrations");
    info!("Database migrations completed successfully");
}

async fn try_run_migrations(pool: &PgPool) -> Result<(), MigrateError> {
    let mut conn = pool.acquire().await?;
    // Don't return a session to the pool with a lock held on error/cancellation.
    conn.close_on_drop();
    // Hold SQLx's own migration lock across all stages.
    // Otherwise concurrent startups could drop `token` while another is reading it.
    conn.lock().await?;
    let mut migrator = sqlx::migrate!("./migrations");
    migrator.set_locking(false);
    migrator_through(&migrator, ENCRYPTED_COLUMNS_VERSION)
        .run(&mut *conn)
        .await?;
    // Runtime queries are intentional: the legacy column is absent from the
    // current schema/offline cache, and must never be queried after finalization.
    let has_plaintext: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
         WHERE table_schema = current_schema() AND table_name = 'services' AND column_name = 'token')",
    )
    .fetch_one(&mut *conn)
    .await?;
    if has_plaintext {
        let mut tx = conn.begin().await?;
        // Keep the verified rows unchanged until the legacy column is gone.
        // Take the lock needed for DROP COLUMN up front, avoiding a lock upgrade.
        sqlx::query("LOCK TABLE services IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await?;
        backfill_token_encryption(&mut tx).await?;
        verify_token_encryption(&mut tx).await?;
        migrator_through(&migrator, DROP_PLAINTEXT_VERSION)
            .run(&mut *tx)
            .await?;
        tx.commit().await?;
    }
    migrator.run(&mut *conn).await?;
    conn.unlock().await?;
    Ok(())
}

async fn backfill_token_encryption(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    info!("Checking for legacy plaintext tokens to encrypt...");
    let rows: Vec<(i32, String)> = sqlx::query_as(
        "SELECT id, token FROM services WHERE token IS NOT NULL AND \
         (token_ciphertext IS NULL OR token_nonce IS NULL OR token_hmac IS NULL)",
    )
    .fetch_all(&mut *conn)
    .await?;
    info!(
        "Backfilling encrypted token columns for {} service(s)",
        rows.len()
    );
    for (id, token) in rows {
        let encrypted = crate::crypto::encrypt_token(&token);
        let hmac = crate::crypto::hmac_token(&token);
        sqlx::query(
            "UPDATE services SET token_ciphertext = $1, token_nonce = $2, token_hmac = $3 WHERE id = $4",
        )
        .bind(encrypted.ciphertext)
        .bind(encrypted.nonce)
        .bind(hmac)
        .bind(id)
        .execute(&mut *conn)
        .await?;
    }
    info!("Token encryption backfill complete");
    Ok(())
}

async fn verify_token_encryption(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    #[derive(sqlx::FromRow)]
    struct TokenRow {
        id: i32,
        token: Option<String>,
        token_ciphertext: Option<Vec<u8>>,
        token_nonce: Option<Vec<u8>>,
        token_hmac: Option<Vec<u8>>,
    }

    let rows = sqlx::query_as::<_, TokenRow>(
        "SELECT id, token, token_ciphertext, token_nonce, token_hmac FROM services",
    )
    .fetch_all(conn)
    .await?;
    for row in rows {
        let fail = |reason| {
            sqlx::Error::Protocol(format!(
                "cannot drop legacy token column: service id={}: {reason}",
                row.id
            ))
        };
        let (Some(ciphertext), Some(nonce), Some(hmac)) =
            (row.token_ciphertext, row.token_nonce, row.token_hmac)
        else {
            return Err(fail("missing encrypted token fields"));
        };
        let token = crate::crypto::decrypt_token(&ciphertext, &nonce)
            .map_err(|_| fail("encrypted token could not be decrypted"))?;
        if !bool::from(crate::crypto::hmac_token(&token).ct_eq(&hmac)) {
            return Err(fail("token HMAC mismatch"));
        }
        // Transitional writers may have inserted encrypted-only rows.
        if row.token.is_some_and(|legacy| legacy != token) {
            return Err(fail("decrypted token does not match legacy plaintext"));
        }
    }
    Ok(())
}

pub async fn get_pg_pool() -> PgPool {
    let connect_options = PgConnectOptions::new()
        .host(&CONFIG.postgres_host)
        .port(CONFIG.postgres_port)
        .username(&CONFIG.postgres_user)
        .password(&CONFIG.postgres_password)
        .database(&CONFIG.postgres_db)
        .application_name(&CONFIG.application_name)
        .options([("statement_timeout", "10000"), ("lock_timeout", "5000")]);

    info!(
        "Connecting to Postgres as {} (max_connections={}, acquire_timeout={}s, max_lifetime={}s)",
        CONFIG.application_name,
        CONFIG.postgres_pool_max_connections,
        CONFIG.postgres_pool_acquire_timeout_sec,
        CONFIG.postgres_pool_max_lifetime_sec
    );

    PgPoolOptions::new()
        .max_connections(CONFIG.postgres_pool_max_connections)
        .acquire_timeout(std::time::Duration::from_secs(
            CONFIG.postgres_pool_acquire_timeout_sec,
        ))
        .max_lifetime(std::time::Duration::from_secs(
            CONFIG.postgres_pool_max_lifetime_sec,
        ))
        .connect_with(connect_options)
        .await
        .expect("Failed to connect to Postgres — check POSTGRES_HOST/PORT/USER/PASSWORD/DB")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn init_test_crypto() {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| {
            // Only these DB tests use the env-backed singleton. Initialize it
            // once before any of them can access CONFIG or TOKEN_CRYPTO.
            for (name, value) in [
                ("API_KEY", "integration-test-api-key"),
                (
                    "TOKEN_ENC_KEY",
                    "CQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQk=",
                ),
                ("POSTGRES_USER", "postgres"),
                ("POSTGRES_PASSWORD", "unused"),
                ("POSTGRES_HOST", "localhost"),
                ("POSTGRES_PORT", "5432"),
                ("POSTGRES_DB", "unused"),
            ] {
                std::env::set_var(name, value);
            }
            crate::crypto::init();
        });
    }

    const TOKENS: [&str; 2] = [
        "123456789:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "987654321:BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB",
    ];

    async fn assert_latest_schema(pool: &PgPool) {
        let applied: Vec<(i64, Vec<u8>, bool)> = sqlx::query_as(
            "SELECT version, checksum, success FROM _sqlx_migrations ORDER BY version",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        let expected: Vec<_> = sqlx::migrate!("./migrations")
            .iter()
            .map(|migration| (migration.version, migration.checksum.to_vec(), true))
            .collect();
        assert_eq!(applied, expected);

        let columns: Vec<(String, String)> = sqlx::query_as(
            "SELECT column_name, is_nullable FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name = 'services'",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        assert!(!columns.iter().any(|(name, _)| name == "token"));
        for name in ["token_ciphertext", "token_nonce", "token_hmac"] {
            assert!(columns
                .iter()
                .any(|(column, nullable)| column == name && nullable == "NO"));
        }
    }

    async fn assert_upgraded_tokens(pool: &PgPool) {
        assert_latest_schema(pool).await;
        let rows: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> = sqlx::query_as(
            "SELECT token_ciphertext, token_nonce, token_hmac FROM services ORDER BY id",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), TOKENS.len());
        for ((ciphertext, nonce, hmac), token) in rows.iter().zip(TOKENS) {
            assert_eq!(
                crate::crypto::decrypt_token(ciphertext, nonce).unwrap(),
                token
            );
            assert_eq!(*hmac, crate::crypto::hmac_token(token));
        }
    }

    async fn upgrade_legacy_fixture(pool: &PgPool, partial: bool) {
        init_test_crypto();
        let full = sqlx::migrate!("./migrations");
        let legacy = Migrator {
            migrations: full
                .iter()
                .filter(|migration| migration.version < ENCRYPTED_COLUMNS_VERSION)
                .cloned()
                .collect::<Vec<_>>()
                .into(),
            ..Migrator::DEFAULT
        };
        legacy.run(pool).await.unwrap();
        for (index, token) in TOKENS.iter().enumerate() {
            sqlx::query(
                "INSERT INTO services (token, \"user\", status, created_time, cache, username) \
                 VALUES ($1, $2, $3, now(), 'buffer', 'test_bot')",
            )
            .bind(token)
            .bind(index as i64)
            .bind(["pending", "blocked"][index])
            .execute(pool)
            .await
            .unwrap();
        }
        if partial {
            // The transitional schema permits partial encrypted state. Leave
            // row one fully plaintext and give row two only its ciphertext.
            migrator_through(&full, ENCRYPTED_COLUMNS_VERSION)
                .run(pool)
                .await
                .unwrap();
            let encrypted = crate::crypto::encrypt_token(TOKENS[1]);
            sqlx::query("UPDATE services SET token_ciphertext = $1 WHERE token = $2")
                .bind(encrypted.ciphertext)
                .bind(TOKENS[1])
                .execute(pool)
                .await
                .unwrap();
        }
        run_migrations(pool).await;
        assert_upgraded_tokens(pool).await;
        let values: Vec<(String, String)> =
            sqlx::query_as("SELECT status, cache FROM services ORDER BY id")
                .fetch_all(pool)
                .await
                .unwrap();
        assert_eq!(
            values,
            [
                ("pending".into(), "cache".into()),
                ("blocked".into(), "cache".into())
            ]
        );
    }

    #[sqlx::test(migrations = false)]
    async fn plaintext_schema_upgrades_to_latest(pool: PgPool) {
        upgrade_legacy_fixture(&pool, false).await;
    }

    #[sqlx::test(migrations = false)]
    async fn partially_encrypted_schema_upgrades_to_latest(pool: PgPool) {
        upgrade_legacy_fixture(&pool, true).await;
    }

    #[sqlx::test(migrations = false)]
    async fn wrong_key_for_fully_encrypted_row_preserves_plaintext(pool: PgPool) {
        init_test_crypto();
        let migrator = sqlx::migrate!("./migrations");
        migrator_through(&migrator, ENCRYPTED_COLUMNS_VERSION)
            .run(&pool)
            .await
            .unwrap();
        let encrypted = crate::crypto::encrypt_token_with_other_key(TOKENS[0]);
        sqlx::query(
            "INSERT INTO services (token, token_ciphertext, token_nonce, token_hmac, \"user\", status, created_time, cache, username) \
             VALUES ($1, $2, $3, $4, 1, 'approved', now(), 'cache', 'test_bot')",
        )
        .bind(TOKENS[0])
        .bind(encrypted.ciphertext)
        .bind(encrypted.nonce)
        .bind(crate::crypto::hmac_token(TOKENS[0]))
        .execute(&pool)
        .await
        .unwrap();

        let error = try_run_migrations(&pool).await.unwrap_err();
        assert!(error
            .to_string()
            .contains("encrypted token could not be decrypted"));
        let plaintext: String = sqlx::query_scalar("SELECT token FROM services")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(plaintext, TOKENS[0]);
        let drop_applied: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = $1)")
                .bind(DROP_PLAINTEXT_VERSION)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(!drop_applied);
    }

    #[sqlx::test(migrations = false)]
    async fn upgrades_schema_with_historical_checks_already_applied(pool: PgPool) {
        let mut historical = sqlx::migrate!("./migrations");
        historical.migrations = historical
            .iter()
            .filter(|migration| migration.version != 20260806145000)
            .cloned()
            .collect::<Vec<_>>()
            .into();
        historical.run(&pool).await.unwrap();

        run_migrations(&pool).await;
        assert_latest_schema(&pool).await;
        let statuses: Vec<String> = sqlx::query_scalar(
            "INSERT INTO services (token_ciphertext, token_nonce, token_hmac, \"user\", status, cache, username) \
             VALUES ('a', 'b', 'c', 1, 'pending', 'cache', 'pending_bot'), \
                    ('d', 'e', 'f', 1, 'blocked', 'cache', 'blocked_bot') RETURNING status",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(statuses, ["pending", "blocked"]);
    }

    #[sqlx::test(migrations = false)]
    async fn latest_schema_migrations_are_noop(pool: PgPool) {
        upgrade_legacy_fixture(&pool, false).await;
        // Includes ciphertext/nonces and migration execution timestamps, so
        // re-encryption or reapplication cannot masquerade as a no-op.
        let snapshot = || async {
            sqlx::query_as::<_, (String, String)>(
                "SELECT (SELECT jsonb_agg(to_jsonb(s) ORDER BY id)::text FROM services s), \
                 (SELECT jsonb_agg(to_jsonb(m) ORDER BY version)::text FROM _sqlx_migrations m)",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        let before = snapshot().await;
        run_migrations(&pool).await;
        assert_eq!(snapshot().await, before);
        assert_upgraded_tokens(&pool).await;
    }

    #[test]
    fn backfill_stage_stops_before_guard_and_preserves_checksums() {
        let full = sqlx::migrate!("./migrations");
        let stage = migrator_through(&full, ENCRYPTED_COLUMNS_VERSION);
        assert_eq!(
            stage.iter().last().unwrap().version,
            ENCRYPTED_COLUMNS_VERSION
        );
        assert!(!stage.version_exists(20260806130000));
        assert!(!stage.locking);
        for migration in stage.iter() {
            let original = full
                .iter()
                .find(|m| m.version == migration.version)
                .unwrap();
            assert_eq!(migration.checksum, original.checksum);
        }
    }
}
