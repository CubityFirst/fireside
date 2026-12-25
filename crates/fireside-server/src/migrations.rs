//! The database migrations, built into the server.
//!
//! sqlx's `migrate!` does the same, but its macros compile SQLite, sqlx and tokio a second time to run
//! inside the compiler, in every build. `build.rs` lists the files here instead.

use sqlx::SqlSafeStr as _;
use sqlx::migrate::{Migration, MigrationType, Migrator};

/// Version, description and SQL of each file in `migrations/`.
const FILES: &[(i64, &str, &str)] = include!(concat!(env!("OUT_DIR"), "/migrations.rs"));

/// Every migration, as sqlx reads them from the folder. Servers keep each one's checksum and won't start
/// if it changes.
pub fn all() -> Migrator {
    let migrations = FILES.iter().map(|&(version, description, sql)| {
        // sqlx's way for a migration to say it can't run in a transaction.
        let no_tx = sql.starts_with("-- no-transaction");
        Migration::new(version, description.into(), MigrationType::Simple, sql.into_sql_str(), no_tx)
    });
    Migrator::with_migrations(migrations.collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn they_are_what_sqlx_reads_from_the_folder() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        let theirs = Migrator::new(dir).await.unwrap();
        let ours = all();
        let fields = |m: &Migrator| {
            let of = |m: &Migration| {
                let sql = m.sql.as_str().to_owned();
                (m.version, m.description.to_string(), m.migration_type, sql, m.checksum.to_vec(), m.no_tx)
            };
            m.migrations.iter().map(of).collect::<Vec<_>>()
        };
        assert!(!ours.migrations.is_empty());
        assert_eq!(fields(&ours), fields(&theirs));
        assert_eq!(ours.table_name, theirs.table_name);
        assert_eq!(
            (ours.ignore_missing, ours.locking, ours.no_tx),
            (theirs.ignore_missing, theirs.locking, theirs.no_tx)
        );
    }
}
