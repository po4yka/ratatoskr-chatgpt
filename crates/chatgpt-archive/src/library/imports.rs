//! Imports and what they found.

use std::collections::BTreeMap;

use ratatoskr_identifiers::WireTimestamp;
use serde::Serialize;
use uuid::Uuid;

use super::{Key, Library, LibraryError, Page, instant, micros, named_row, page_of, wire};
use crate::pg_instant::pg_instant_sql;

macro_rules! import_columns {
    () => {
        concat!(
            "SELECT r.id, e.ai_archive_id, e.acquisition_mode, r.state, e.byte_length, ",
            pg_instant_sql!("e.received_at"),
            " AS received, ",
            micros!("e.received_at"),
            " AS place, ",
            pg_instant_sql!("r.finished_at"),
            " AS finished, c.status, c.counts, c.gaps
             FROM chatgpt_archive.exports e
             JOIN chatgpt_archive.import_runs r ON r.export_id = e.id
             LEFT JOIN chatgpt_archive.completeness_reports c ON c.import_run_id = r.id "
        )
    };
}

/// One import of one archive.
#[derive(Debug, Serialize)]
pub struct Import {
    /// The identity of the import.
    pub import_id: Uuid,
    /// The identity with which the published facts name the archive.
    pub archive_id: Uuid,
    /// How the archive was obtained.
    pub acquisition: String,
    /// `pending` until the import ended, then how it ended.
    pub state: String,
    /// When the archive arrived. The listing follows this time.
    pub received_at: Option<WireTimestamp>,
    /// When the import ended.
    pub finished_at: Option<WireTimestamp>,
    /// The size of the archive.
    pub size_bytes: i64,
    /// What the import found. Absent until it ended with a result.
    pub completeness: Option<Completeness>,
}

/// The completeness report of one import.
#[derive(Debug, Serialize)]
pub struct Completeness {
    /// How much of the archive was read.
    pub status: String,
    /// The counts of the report, by name.
    pub counts: BTreeMap<String, u64>,
    /// Codes of what is missing or was not understood.
    pub warnings: Vec<String>,
}

named_row! {
    struct ImportRow {
        id: Uuid,
        ai_archive_id: Uuid,
        acquisition_mode: String,
        state: String,
        byte_length: i64,
        received: String,
        place: i64,
        finished: Option<String>,
        status: Option<String>,
        counts: Option<serde_json::Value>,
        gaps: Option<serde_json::Value>,
    }
}

/// The kind of each gap of a report.
fn gap_kinds(gaps: Option<&serde_json::Value>) -> Vec<String> {
    gaps.and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|gap| gap.get("gap_kind")?.as_str())
        .map(str::to_owned)
        .collect()
}

impl ImportRow {
    const fn key(&self) -> Key {
        Key {
            position: self.place,
            id: self.id,
        }
    }

    fn into_import(self) -> Import {
        let completeness = self.status.map(|status| Completeness {
            status,
            counts: self
                .counts
                .as_ref()
                .and_then(serde_json::Value::as_object)
                .into_iter()
                .flatten()
                .filter_map(|(name, count)| Some((name.clone(), count.as_u64()?)))
                .collect(),
            warnings: gap_kinds(self.gaps.as_ref()),
        });
        Import {
            import_id: self.id,
            archive_id: self.ai_archive_id,
            acquisition: self.acquisition_mode,
            // An import is one transaction, so nobody sees the steps between.
            state: match self.state.as_str() {
                "completed" | "partial" | "failed" | "quarantined" | "cancelled" => self.state,
                _ => "pending".to_owned(),
            },
            received_at: wire(Some(&self.received)),
            finished_at: wire(self.finished.as_deref()),
            size_bytes: self.byte_length,
            completeness,
        }
    }
}

impl Library<'_> {
    /// Imports of the account, the archive that arrived last first.
    ///
    /// # Errors
    ///
    /// Returns [`LibraryError`] when the database fails.
    pub async fn imports(
        &self,
        after: Option<Key>,
        limit: u8,
    ) -> Result<Page<Import>, LibraryError> {
        let rows: Vec<ImportRow> = sqlx::query_as(concat!(
            import_columns!(),
            "WHERE e.account_id = $1 AND e.received_at <= COALESCE(",
            instant!("$2"),
            ", 'infinity')
               AND (e.received_at, r.id) < (COALESCE(",
            instant!("$2"),
            ", 'infinity'), $3)
             ORDER BY e.received_at DESC, r.id DESC LIMIT $4"
        ))
        .bind(self.account)
        .bind(after.map(|key| key.position))
        .bind(after.map_or(Uuid::nil(), |key| key.id))
        .bind(i64::from(limit) + 1)
        .fetch_all(self.pool)
        .await?;
        Ok(page_of(rows, limit, ImportRow::key, ImportRow::into_import))
    }

    /// One import of the account.
    ///
    /// # Errors
    ///
    /// Returns [`LibraryError`] when the database fails.
    pub async fn import(&self, import_id: Uuid) -> Result<Option<Import>, LibraryError> {
        let row: Option<ImportRow> = sqlx::query_as(concat!(
            import_columns!(),
            "WHERE e.account_id = $1 AND r.id = $2"
        ))
        .bind(self.account)
        .bind(import_id)
        .fetch_optional(self.pool)
        .await?;
        Ok(row.map(ImportRow::into_import))
    }
}
