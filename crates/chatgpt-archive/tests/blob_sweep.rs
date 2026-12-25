//! The daily pass over the blob store erases what no row names (`docs/specs/blob-storage.md`).
#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "integration-test scaffolding: a failed setup step must fail the test loudly"
)]

mod chatgpt_export;
mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chatgpt_export::{bytes, conversation, message, text};
use common::archive_of;
use common::sending::Sender;
use ratatoskr_chatgpt_archive::blob_sweep::{BlobSweeper, REFERENCES, SweepAges, SweepReport};
use ratatoskr_chatgpt_archive::privacy_deletion::PrivacyDeletionScope;
use serde_json::json;
use sha2::Digest as _;
use uuid::Uuid;

const DAY: Duration = Duration::from_hours(24);

fn root(sender: &Sender) -> &Path {
    sender.fixture.root.path()
}

fn path_of(sender: &Sender, digest: &str) -> PathBuf {
    let (folder, name) = digest.split_at(2);
    root(sender).join("sha256").join(folder).join(name)
}

/// The digest of every object in the store.
fn blobs(sender: &Sender) -> BTreeSet<String> {
    let folders = std::fs::read_dir(root(sender).join("sha256")).expect("the objects");
    folders
        .map(|folder| folder.expect("a folder").path())
        .filter(|folder| folder.is_dir())
        .flat_map(|folder| {
            let prefix = folder.file_name().expect("a name").to_owned();
            std::fs::read_dir(&folder)
                .expect("a folder of objects")
                .map(move |entry| {
                    let name = entry.expect("an object").file_name();
                    format!("{}{}", prefix.to_string_lossy(), name.to_string_lossy())
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Makes a file look as if it was written `age` ago.
fn age(path: &Path, age: Duration) {
    let now = SystemTime::now(); // wall-clock: the file system gives every new file this time
    std::fs::File::open(path)
        .and_then(|file| file.set_modified(now - age))
        .expect("the file gets its age");
}

fn age_all(sender: &Sender) {
    for digest in blobs(sender) {
        age(&path_of(sender, &digest), DAY * 2);
    }
}

fn written(sender: &Sender, digest: &str) -> Option<SystemTime> {
    std::fs::metadata(path_of(sender, digest))
        .and_then(|metadata| metadata.modified())
        .ok()
}

/// Stores bytes that no row names, as a process leaves them that ends before it erases them.
async fn leave(sender: &Sender, content: &[u8]) -> String {
    let chunk = bytes::Bytes::copy_from_slice(content);
    let stream = futures_util::stream::iter([Ok::<_, std::io::Error>(chunk)]);
    let blob = sender.blobs().store("text/plain", stream).await;
    blob.expect("the bytes are stored").digest.hex.to_string()
}

async fn leave_archive(sender: &Sender) -> String {
    leave(sender, &export("not received")).await
}

fn export(content: &str) -> Vec<u8> {
    let talk = conversation(
        "c-1",
        &[("m-1", None, message("m-1", "user", &text(content)))],
    );
    archive_of(&[("conversations.json", &bytes(&json!([talk])))])
}

fn sweeper(sender: &Sender) -> BlobSweeper {
    BlobSweeper::new(sender.pool().clone(), sender.blobs().clone())
}

const AGES: SweepAges = SweepAges {
    raw_archive: Duration::from_hours(30 * 24),
    other: DAY,
};

/// The next pass of the same database.
async fn next_sweep(sender: &Sender) -> SweepReport {
    sweeper(sender).sweep(AGES).await.expect("the pass ends")
}

/// A pass whose predecessor began `days` ago, over a database that is older than every file.
async fn sweep_after(sender: &Sender, days: i32) -> SweepReport {
    sqlx::query(
        "UPDATE chatgpt_archive.database_origin
         SET created_at = now() - interval '1 year', last_sweep_at = now() - make_interval(days => $1)",
    )
    .bind(days)
    .execute(sender.pool())
    .await
    .expect("the last pass gets its time");
    next_sweep(sender).await
}

async fn sweep(sender: &Sender) -> SweepReport {
    sweep_after(sender, 1).await
}

#[tokio::test]
async fn an_old_blob_without_a_row_goes_and_every_other_one_stays() {
    let sender = Sender::new().await;
    sender.import(&export("kept text")).await;
    age_all(&sender);
    let named = blobs(&sender);
    let old = leave(&sender, b"old").await;
    age(&path_of(&sender, &old), DAY * 2);
    let young = leave(&sender, b"young").await;

    assert_eq!(sweep(&sender).await.erased, 1);
    let expected: BTreeSet<String> = named.into_iter().chain([young]).collect();
    assert_eq!(blobs(&sender), expected);
    assert_eq!(sweep(&sender).await.erased, 0);
    sender.finish().await;
}

#[tokio::test]
async fn the_evidence_of_a_deletion_stays() {
    let sender = Sender::new().await;
    let archive = export("deleted text");
    sender.import(&archive).await;
    let (_, ai_archive_id, account) = sender.export_of(&archive).await;
    let scope = PrivacyDeletionScope::Archive { ai_archive_id };
    let report = sender.fixture.delete(account, scope).await;
    let forgotten = leave(&sender, b"what an earlier erasure did not reach").await;
    age_all(&sender);

    assert_eq!(sweep(&sender).await.erased, 1);
    let left = blobs(&sender);
    assert!(!left.contains(&forgotten));
    let evidence = report.evidence_ref.digest.hex.to_string();
    assert_eq!(left, BTreeSet::from([evidence]));
    sender.finish().await;
}

#[tokio::test]
async fn bytes_that_are_stored_again_count_as_new() {
    let sender = Sender::new().await;
    let digest = leave(&sender, b"again").await;
    age(&path_of(&sender, &digest), DAY * 2);
    assert_eq!(leave(&sender, b"again").await, digest);

    assert_eq!(sweep(&sender).await.erased, 0);
    assert!(blobs(&sender).contains(&digest));
    sender.finish().await;
}

#[tokio::test]
async fn an_old_file_that_gets_a_row_while_the_pass_waits_stays() {
    let sender = Sender::new().await;
    sender.import(&export("text")).await;
    let digest = leave(&sender, b"late row").await;
    age(&path_of(&sender, &digest), DAY * 2);
    // An import holds the gate and has not committed the row that names the blob.
    let mut import = sender.pool().begin().await.expect("a transaction begins");
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended('blob-erasure', 0))")
        .execute(&mut *import)
        .await
        .expect("the gate is shared");
    sqlx::query("UPDATE chatgpt_archive.content_parts SET blob_ref = $1")
        .bind(json!({"digest": {"algorithm": "sha256", "hex": digest}}))
        .execute(&mut *import)
        .await
        .expect("the part names the blob");
    let (report, present) = tokio::join!(sweep(&sender), async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let present = blobs(&sender).contains(&digest);
        import.commit().await.expect("the import commits");
        present
    });

    assert!(present, "nothing goes while the import runs");
    assert_eq!(report.erased, 0);
    assert!(blobs(&sender).contains(&digest));
    sender.finish().await;
}

#[tokio::test]
async fn a_file_that_is_not_ours_stays_and_is_counted() {
    let sender = Sender::new().await;
    let digest = hex::encode(sha2::Sha256::digest(b"foreign"));
    let folder = root(&sender).join("sha256");
    let foreign = [
        folder.join("notes.txt"),
        folder.join("ab").join("short"),
        folder.join("ab").join("C".repeat(62)),
        folder.join("zz").join(digest.split_at(2).1),
    ];
    for path in &foreign {
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("the folder");
        std::fs::write(path, b"foreign").expect("the file");
        age(path, DAY * 40);
    }
    let report = sweep(&sender).await;

    // The folder `zz` counts once.
    assert_eq!((report.erased, report.unrecognized), (0, 4));
    assert!(foreign.iter().all(|path| path.exists()));
    sender.finish().await;
}

#[tokio::test]
async fn a_damaged_blob_does_not_stop_the_pass() {
    let sender = Sender::new().await;
    let damaged = leave(&sender, b"damaged").await;
    let other = leave(&sender, b"other").await;
    std::fs::write(path_of(&sender, &damaged), b"changed").expect("the file is changed");
    age_all(&sender);
    let report = sweep(&sender).await;

    assert_eq!((report.erased, report.failed), (1, 1));
    let left = blobs(&sender);
    assert!(left.contains(&damaged) && !left.contains(&other));
    sender.finish().await;
}

#[tokio::test]
async fn a_file_from_before_the_database_stays() {
    let sender = Sender::new().await;
    let digest = leave(&sender, b"an archive of an earlier database").await;
    age(&path_of(&sender, &digest), DAY * 400);
    let report = sweep(&sender).await;

    assert_eq!((report.erased, report.older_than_database), (0, 1));
    assert!(blobs(&sender).contains(&digest));
    sender.finish().await;
}

#[tokio::test]
async fn a_raw_archive_without_a_row_stays_for_a_month_and_is_counted() {
    let sender = Sender::new().await;
    let digest = leave_archive(&sender).await;
    age(&path_of(&sender, &digest), DAY * 29);
    let month = sweep(&sender).await;
    assert_eq!((month.erased, month.raw_archives_kept), (0, 1));
    assert!(blobs(&sender).contains(&digest));

    age(&path_of(&sender, &digest), DAY * 31);
    let later = sweep(&sender).await;
    assert_eq!((later.erased, later.raw_archives_kept), (1, 0));
    assert!(!blobs(&sender).contains(&digest));
    sender.finish().await;
}

#[tokio::test]
async fn the_month_of_a_raw_archive_begins_when_this_database_first_sees_it() {
    let sender = Sender::new().await;
    let digest = leave_archive(&sender).await;
    age(&path_of(&sender, &digest), DAY * 40);
    // The restored backup is 45 days old, so it does not know the archive.
    let restored = sweep_after(&sender, 45).await;
    assert_eq!((restored.erased, restored.raw_archives_kept), (0, 1));
    let first = written(&sender, &digest).expect("the archive is still there");
    assert!(first.elapsed().is_ok_and(|age| age < DAY));

    // Two days go by for the file and for the time of the pass, which are the same.
    let two_days_ago = first - DAY * 2;
    std::fs::File::open(path_of(&sender, &digest))
        .and_then(|file| file.set_modified(two_days_ago))
        .expect("the file gets its age");
    sqlx::query(
        "UPDATE chatgpt_archive.database_origin SET last_sweep_at = last_sweep_at - interval '2 days'",
    )
    .execute(sender.pool())
    .await
    .expect("the last pass gets its time");
    assert_eq!(next_sweep(&sender).await.raw_archives_kept, 1);
    assert_eq!(
        written(&sender, &digest),
        Some(two_days_ago),
        "the month goes on"
    );

    age(&path_of(&sender, &digest), DAY * 40);
    assert_eq!(next_sweep(&sender).await.erased, 1);
    sender.finish().await;
}

#[tokio::test]
async fn an_empty_store_does_not_count_as_a_pass() {
    let sender = Sender::new().await;
    // The device of the store is not mounted.
    next_sweep(&sender).await;
    let passes = "SELECT count(last_sweep_at) FROM chatgpt_archive.database_origin";
    assert_eq!(sender.count(passes).await, 0);
    leave(&sender, b"a blob").await;
    next_sweep(&sender).await;
    assert_eq!(sender.count(passes).await, 1);
    sender.finish().await;
}

#[tokio::test]
async fn the_file_of_a_write_that_ended_goes_and_a_running_one_stays() {
    let sender = Sender::new().await;
    let staging = root(&sender).join("staging");
    std::fs::create_dir_all(&staging).expect("the staging folder");
    let file = |name: String, hours: u64| {
        let path = staging.join(name);
        std::fs::write(&path, b"a part of a write").expect("the file");
        age(&path, Duration::from_hours(hours));
        path
    };
    let ended = ["ratatoskr-chatgpt-", "wrapped-"]
        .map(|prefix| file(format!("{prefix}{}.part", Uuid::now_v7()), 25));
    let probe = file(format!("probe-{}", Uuid::now_v7()), 25);
    let running = file(format!("ratatoskr-chatgpt-{}.part", Uuid::now_v7()), 23);
    let foreign = file("notes.txt".to_owned(), 25);
    let report = sweep(&sender).await;

    assert!(!ended.iter().any(|path| path.exists()) && !probe.exists());
    assert!(running.exists() && foreign.exists());
    assert_eq!((report.erased_staging, report.unrecognized), (3, 1));
    sender.finish().await;
}

#[tokio::test]
async fn the_file_of_a_receipt_goes_only_when_no_run_waits_for_it() {
    let sender = Sender::new().await;
    let archive = export("text");
    sender.import(&archive).await;
    let staging = tempfile::tempdir().expect("the staging folder of the receipt");
    let run: Uuid = sqlx::query_scalar("SELECT id FROM chatgpt_archive.import_runs")
        .fetch_one(sender.pool())
        .await
        .expect("the run");
    let file = |name: String, hours: u64| {
        let path = staging.path().join(name);
        std::fs::write(&path, &archive).expect("the file");
        age(&path, Duration::from_hours(hours));
        path
    };
    let waiting = file(format!("{run}.part"), 25);
    let unknown = file(format!("{}.part", Uuid::now_v7()), 25);
    let young = file(format!("{}.part", Uuid::now_v7()), 23);
    sqlx::query("UPDATE chatgpt_archive.import_runs SET state = 'hashed'")
        .execute(sender.pool())
        .await
        .expect("the run waits for its file");
    let sweeper = sweeper(&sender).with_receipt_staging(staging.path().to_path_buf());
    let report = sweeper.sweep(AGES).await.expect("the pass ends");
    assert!(waiting.exists() && young.exists() && !unknown.exists());
    assert_eq!(report.erased_staging, 1);

    sqlx::query("UPDATE chatgpt_archive.import_runs SET state = 'completed'")
        .execute(sender.pool())
        .await
        .expect("the run is finished");
    let report = sweeper.sweep(AGES).await.expect("the pass ends");
    assert!(!waiting.exists());
    assert_eq!(report.erased_staging, 1);
    sender.finish().await;
}

#[tokio::test]
async fn the_reference_check_reads_every_column_that_names_a_blob() {
    let sender = Sender::new().await;
    let columns: Vec<(String, String)> = sqlx::query_as(
        "SELECT table_name::text, column_name::text FROM information_schema.columns
         WHERE table_schema = 'chatgpt_archive' AND data_type = 'jsonb'
           AND column_name LIKE '%\\_ref' ORDER BY table_name, column_name",
    )
    .fetch_all(sender.pool())
    .await
    .expect("the columns");
    sender.finish().await;

    let unread: Vec<String> = columns
        .iter()
        .filter(|(table, column)| {
            let read = format!("{column} #>> '{{digest,hex}}' AS hex FROM chatgpt_archive.{table}");
            !REFERENCES.contains(&read)
        })
        .map(|(table, column)| format!("{table}.{column}"))
        .collect();
    assert!(columns.len() > 5, "{columns:?}");
    assert_eq!(
        unread,
        ["privacy_deletion_items.blob_ref"],
        "an item names what a deletion erases, and no other column may be left out"
    );
}
