//! One suite of listing and deleting behaviour, run against every driver which needs no
//! network access. The behaviour is documented on the `Driver` trait.

use camino::{Utf8Path, Utf8PathBuf};
use storage::{Driver, LocalDriver, MemoryStorage, StorageErrorKind};

/// Store `body` at `name` in `bucket`.
async fn put<D: Driver>(driver: &D, bucket: &str, name: &str, body: &[u8]) {
    let mut reader = tokio::io::BufReader::new(body);
    driver
        .upload(bucket, Utf8Path::new(name), &mut reader)
        .await
        .unwrap();
}

/// The sorted names listed in `bucket` under `prefix`.
async fn list<D: Driver>(driver: &D, bucket: &str, prefix: Option<&str>) -> Vec<String> {
    let mut names = driver
        .list(bucket, prefix.map(Utf8Path::new))
        .await
        .unwrap();
    names.sort();
    names
}

/// Prefixes match whole path components, not strings.
async fn prefixes_match_whole_components<D: Driver>(driver: &D, bucket: &str) {
    put(driver, bucket, "foo", b"1").await;
    put(driver, bucket, "foobar", b"2").await;
    put(driver, bucket, "dir/a", b"3").await;

    assert_eq!(list(driver, bucket, None).await, ["dir/a", "foo", "foobar"]);
    assert_eq!(
        list(driver, bucket, Some("")).await,
        ["dir/a", "foo", "foobar"]
    );

    assert_eq!(list(driver, bucket, Some("foo")).await, ["foo"]);
    assert_eq!(list(driver, bucket, Some("foo/")).await, ["foo"]);
    assert_eq!(list(driver, bucket, Some("fo")).await, Vec::<String>::new());
    assert_eq!(list(driver, bucket, Some("f")).await, Vec::<String>::new());

    assert_eq!(list(driver, bucket, Some("dir")).await, ["dir/a"]);
    assert_eq!(list(driver, bucket, Some("dir/")).await, ["dir/a"]);
    assert_eq!(list(driver, bucket, Some("dir/a")).await, ["dir/a"]);

    // Below a file, and absent, there is nothing to list.
    assert_eq!(
        list(driver, bucket, Some("dir/a/b")).await,
        Vec::<String>::new()
    );
    assert_eq!(
        list(driver, bucket, Some("missing")).await,
        Vec::<String>::new()
    );
    assert_eq!(
        list(driver, bucket, Some("foo/x")).await,
        Vec::<String>::new()
    );
}

/// Deleting something which is not a file succeeds, and changes nothing.
async fn deleting_missing_file_is_ok<D: Driver>(driver: &D, bucket: &str) {
    put(driver, bucket, "foo", b"1").await;
    put(driver, bucket, "dir/a", b"2").await;

    driver
        .delete(bucket, Utf8Path::new("missing"))
        .await
        .unwrap();
    driver
        .delete(bucket, Utf8Path::new("dir/missing"))
        .await
        .unwrap();
    driver.delete(bucket, Utf8Path::new("dir")).await.unwrap();
    driver
        .delete(bucket, Utf8Path::new("dir/a/b"))
        .await
        .unwrap();
    assert_eq!(list(driver, bucket, None).await, ["dir/a", "foo"]);

    driver.delete(bucket, Utf8Path::new("foo")).await.unwrap();
    driver.delete(bucket, Utf8Path::new("foo")).await.unwrap();
    assert_eq!(list(driver, bucket, None).await, ["dir/a"]);
    assert_eq!(
        list(driver, bucket, Some("foo")).await,
        Vec::<String>::new()
    );
}

/// A missing bucket is an error for listing and deleting, and is not created by either.
async fn missing_bucket_is_not_found<D: Driver>(driver: &D, bucket: &str) {
    let error = driver.list(bucket, None).await.unwrap_err();
    assert_eq!(error.kind(), StorageErrorKind::NotFound);

    let error = driver
        .list(bucket, Some(Utf8Path::new("foo")))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), StorageErrorKind::NotFound);

    let error = driver
        .delete(bucket, Utf8Path::new("foo"))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), StorageErrorKind::NotFound);

    assert!(driver.list(bucket, None).await.is_err());
}

/// Run every case against `driver`. Each case uses its own bucket.
async fn run_suite<D: Driver>(driver: &D) {
    prefixes_match_whole_components(driver, "prefixes").await;
    deleting_missing_file_is_ok(driver, "deleting").await;
    missing_bucket_is_not_found(driver, "missing").await;
}

#[tokio::test]
async fn memory_driver_conforms() {
    run_suite(&MemoryStorage::new()).await;
}

#[tokio::test]
async fn local_driver_conforms() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = Utf8PathBuf::from_path_buf(tmp.path().join("root")).unwrap();
    run_suite(&LocalDriver::new(root)).await;
}
