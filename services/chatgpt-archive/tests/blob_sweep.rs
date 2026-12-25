//! The real process erases a blob that an earlier process left without a row.

#![allow(clippy::expect_used, reason = "test failures report through panics")]

#[path = "common/database.rs"]
mod database;
#[path = "common/service.rs"]
#[allow(
    dead_code,
    reason = "the shared service helper offers more than this test uses"
)]
mod service;

use std::time::{Duration, SystemTime};

use database::DisposableDatabase;
use service::ServiceProcess;

#[tokio::test]
async fn a_new_start_erases_an_old_blob_that_no_row_names() {
    let database = DisposableDatabase::create().await;
    let pool = sqlx::PgPool::connect(&database.url).await.expect("a pool");
    sqlx::raw_sql(include_str!("../../../schema.sql"))
        .execute(&pool)
        .await
        .expect("the schema applies");
    sqlx::query(
        "UPDATE chatgpt_archive.database_origin SET created_at = now() - interval '1 year'",
    )
    .execute(&pool)
    .await
    .expect("the database looks old");
    pool.close().await;
    let storage = tempfile::tempdir().expect("storage");
    let staging = storage.path().join("receipts");
    std::fs::create_dir_all(&staging).expect("the staging folder");
    let blobs = storage.path().join("blobs");
    let store = ratatoskr_chatgpt_archive::BlobStore::new(&blobs).expect("the blob store");
    let now = SystemTime::now(); // wall-clock: the real process compares file times with it
    let mut paths = Vec::new();
    for (content, hours) in [("old", 25), ("young", 23)] {
        let chunk = bytes::Bytes::from_static(content.as_bytes());
        let stream = futures_util::stream::iter([Ok::<_, std::io::Error>(chunk)]);
        let blob = store.store("text/plain", stream).await.expect("a blob");
        paths.push((store.resolve(&blob).expect("the path of the blob"), hours));
    }
    let receipt = staging.join(format!("{}.part", uuid::Uuid::now_v7()));
    std::fs::write(&receipt, b"a copy that a crash left").expect("a file of a receipt");
    paths.push((receipt, 25));
    for (path, hours) in &paths {
        std::fs::File::open(path)
            .and_then(|file| file.set_modified(now - Duration::from_hours(*hours)))
            .expect("the file gets its age");
    }

    let mut process = ServiceProcess::start(
        &blobs,
        &[
            ("RATATOSKR__STORAGE__DATABASE_URL", database.url.clone()),
            (
                "RATATOSKR__STORAGE__RECEIPT_STAGING_ROOT",
                staging.display().to_string(),
            ),
        ],
    )
    .expect("the service starts");
    let mut finished = false;
    for _ in 0..100 {
        finished = process
            .output()
            .iter()
            .any(|line| line.contains("blob sweep finished"));
        if finished {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let left: Vec<bool> = paths.iter().map(|(path, _)| path.exists()).collect();
    assert_eq!(process.stop(), Some(0));
    database.remove().await;

    assert!(finished, "the pass reports its numbers");
    assert_eq!(left, [false, true, false]);
}
