//! The memory of a streamed import, measured as the peak resident set of this process.
//!
//! This file holds one test, because every test of a file shares the process that is measured.
//! `CHATGPT_ARCHIVE_TEST_EXPORT_MIB` and `CHATGPT_ARCHIVE_TEST_CONVERSATION_MIB` repeat the
//! measurement at another size, for example 452 and 65 with `--release`.
#![cfg(target_os = "linux")]
#![allow(
    clippy::expect_used,
    reason = "integration-test scaffolding: a failed setup step must fail the test loudly"
)]

mod common;

use std::io::Write as _;
use std::sync::Arc;

use common::imports::{ACCOUNT, Fixture};
use ratatoskr_chatgpt_archive::{ArchiveLimits, InitialImportWorker, ParserRegistry};

const MIB: usize = 1024 * 1024;
const MESSAGE_BYTES: usize = 32 * 1024;

#[allow(
    clippy::disallowed_methods,
    reason = "the size of a measurement is no configuration of the service"
)]
fn size(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// The peak resident set since the last [`reset_peak`], in bytes.
fn peak() -> usize {
    std::fs::read_to_string("/proc/self/status")
        .expect("the kernel reports this process")
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|value| value.trim().strip_suffix("kB"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .expect("the peak is a number")
        * 1024
}

fn reset_peak() {
    std::fs::write("/proc/self/clear_refs", "5").expect("the kernel resets the peak");
}

/// Writes one conversation of about `bytes` bytes.
fn conversation(out: &mut impl std::io::Write, number: usize, bytes: usize) {
    write!(
        out,
        "{{\"id\":\"c-{number}\",\"title\":\"n\",\"mapping\":{{"
    )
    .expect("the entry writes");
    for index in 0..bytes.div_ceil(MESSAGE_BYTES) {
        let mut text = String::with_capacity(MESSAGE_BYTES + 64);
        let mut word = number * 1_000_003 + index;
        while text.len() < MESSAGE_BYTES {
            word = word.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            text.push_str(&(word >> 40).to_string());
            text.push(' ');
        }
        let (comma, parent) = match index.checked_sub(1) {
            Some(parent) => (",", format!("\"m-{parent}\"")),
            None => ("", "null".to_owned()),
        };
        write!(
            out,
            "{comma}\"m-{index}\":{{\"id\":\"m-{index}\",\"parent\":{parent},\"message\":{{\
             \"id\":\"m-{index}\",\"author\":{{\"role\":\"user\"}},\"content\":{{\
             \"content_type\":\"text\",\"parts\":[\"{text}\"]}}}}}}"
        )
        .expect("the entry writes");
    }
    out.write_all(b"}}").expect("the entry writes");
}

fn export(total: usize, largest: usize) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    writer
        .start_file(
            "conversations-000.json",
            zip::write::SimpleFileOptions::default().compression_level(Some(1)),
        )
        .expect("the entry starts");
    writer.write_all(b"[").expect("the entry writes");
    conversation(&mut writer, 0, largest);
    let small = MIB.min(largest);
    for number in 1..=total.saturating_sub(largest).div_ceil(small) {
        writer.write_all(b",").expect("the entry writes");
        conversation(&mut writer, number, small);
    }
    writer.write_all(b"]").expect("the entry writes");
    writer.finish().expect("the archive closes").into_inner()
}

#[tokio::test]
async fn the_peak_follows_the_largest_conversation_and_not_the_export() {
    let total = size("CHATGPT_ARCHIVE_TEST_EXPORT_MIB", 32) * MIB;
    let largest = size("CHATGPT_ARCHIVE_TEST_CONVERSATION_MIB", 1) * MIB;
    let fixture = Fixture::new().await;
    common::receive_export(
        fixture.database.pool(),
        &fixture.blobs,
        ACCOUNT,
        export(total, largest),
    )
    .await;
    let worker = InitialImportWorker::new(
        fixture.database.pool().clone(),
        fixture.blobs.clone(),
        Arc::new(ParserRegistry::runtime().expect("the runtime registry is valid")),
        ArchiveLimits {
            max_entries: 100,
            max_compressed_bytes: 1024 * 1024 * 1024,
            max_entry_bytes: 1024 * 1024 * 1024,
            max_decompressed_bytes: 1024 * 1024 * 1024,
            max_compression_ratio: 100,
            max_record_bytes: 100 * 1024 * 1024,
        },
    )
    .with_platform_users(vec![(uuid::Uuid::now_v7(), ACCOUNT.to_owned())]);
    reset_peak();
    let before = peak();
    let started = std::time::Instant::now();
    let imported = worker.process_pending_once().await;
    let grown = peak().saturating_sub(before);
    let elapsed = started.elapsed();
    let (state, stored): (String, i64) = sqlx::query_as(
        "SELECT (SELECT state FROM chatgpt_archive.import_runs),
                (SELECT count(*) FROM chatgpt_archive.conversations)",
    )
    .fetch_one(fixture.database.pool())
    .await
    .expect("the import is readable");
    fixture.database.discard().await;

    let summary = format!(
        "export {} MiB, largest conversation {} MiB, {stored} conversations: the peak grew by {} \
         MiB in {elapsed:.1?}",
        total / MIB,
        largest / MIB,
        grown / MIB
    );
    let _written = writeln!(std::io::stderr(), "{summary}");
    assert!(matches!(imported, Ok(1)), "{imported:?}");
    assert_eq!(state, "completed", "{summary}");
    assert!(grown < 6 * largest + 22 * MIB, "{summary}");
}
