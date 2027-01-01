//! Backing up to a local directory and restoring from it.

use std::time::Duration;

use db_backup::{Backups, Error, Retention};
use rusqlite::Connection;
use storage::{LocalDriver, Storage};

#[tokio::test]
async fn restores_what_was_backed_up() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("app.db");
    let connection = Connection::open(&database).unwrap();
    connection
        .query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
        .unwrap();
    connection
        .execute_batch("CREATE TABLE notes (body TEXT); INSERT INTO notes VALUES ('kept');")
        .unwrap();

    let remote = directory.path().join("remote");
    std::fs::create_dir_all(remote.join("bucket")).unwrap();
    let storage = Storage::new(LocalDriver::new(remote.try_into().unwrap()));
    let backups = Backups::new(
        storage,
        "bucket",
        "app",
        Duration::from_secs(60),
        Retention::default(),
    );

    // The writer still has the database open.
    let name = backups.create(&database).await.unwrap();
    assert_eq!(backups.list().await.unwrap(), std::slice::from_ref(&name));

    let refused = directory.path().join("refused.db");
    let error = backups
        .restore(&name, &refused, |_| Err::<(), _>("not wanted".into()))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Unusable(_)));
    assert!(!refused.exists());

    let restored = directory.path().join("restored.db");
    let body: String = backups
        .restore(&name, &restored, |db| {
            Ok(db.query_row("SELECT body FROM notes", [], |row| row.get(0))?)
        })
        .await
        .unwrap();
    assert_eq!(body, "kept");

    let error = backups
        .restore(&name, &restored, |_| Ok(()))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::InTheWay(_)));
}
