//! Projects and their instructions.

use ratatoskr_identifiers::WireTimestamp;
use serde::Serialize;
use uuid::Uuid;

use super::{
    Key, Library, LibraryError, Page, TEXT_PAGE_BYTES, TextPage, instant, micros, named_row,
    offset_of, page_of, short, text_page, wire,
};
use crate::pg_instant::pg_instant_sql;

macro_rules! project_columns {
    () => {
        concat!(
            "p.id, left(p.title, 1001) AS title, left(p.description, 1001) AS description, ",
            pg_instant_sql!("p.created_at"),
            " AS first_seen, ",
            micros!("p.created_at"),
            " AS place"
        )
    };
}

/// One project in a listing.
#[derive(Debug, Serialize)]
pub struct Project {
    /// The identity with which the published facts name the project.
    pub source_id: Uuid,
    /// The name of the project.
    pub title: Option<String>,
    /// The start of the description.
    pub description: Option<String>,
    /// When the archive first saw the project. The listing follows this time.
    pub first_seen_at: Option<WireTimestamp>,
}

/// One project on its own.
#[derive(Debug)]
pub struct ProjectDetail {
    /// The fields of the listing.
    pub project: Project,
    /// How many conversations of the project the archive holds.
    pub conversation_count: i64,
    /// The instructions, or a page of them.
    pub instructions: Option<TextPage>,
}

named_row! {
    struct ProjectRow {
        id: Uuid,
        title: Option<String>,
        description: Option<String>,
        first_seen: String,
        place: i64,
    }
}

impl ProjectRow {
    const fn key(&self) -> Key {
        Key {
            position: self.place,
            id: self.id,
        }
    }

    fn into_project(self) -> Project {
        Project {
            source_id: self.id,
            title: short(self.title),
            description: short(self.description),
            first_seen_at: wire(Some(&self.first_seen)),
        }
    }
}

named_row! {
    struct InstructionsRow {
        version: Option<String>,
        content: Option<String>,
        more: Option<bool>,
        conversation_count: i64,
    }
}

impl Library<'_> {
    /// Projects of the account, the newest in the archive first.
    ///
    /// # Errors
    ///
    /// Returns [`LibraryError`] when the database fails.
    pub async fn projects(
        &self,
        after: Option<Key>,
        limit: u8,
    ) -> Result<Page<Project>, LibraryError> {
        let rows: Vec<ProjectRow> = sqlx::query_as(concat!(
            "SELECT ",
            project_columns!(),
            " FROM chatgpt_archive.projects p
             WHERE p.account_id = $1
               AND (p.created_at, p.id) < (COALESCE(",
            instant!("$2"),
            ", 'infinity'), $3)
             ORDER BY p.created_at DESC, p.id DESC LIMIT $4"
        ))
        .bind(self.account)
        .bind(after.map(|key| key.position))
        .bind(after.map_or(Uuid::nil(), |key| key.id))
        .bind(i64::from(limit) + 1)
        .fetch_all(self.pool)
        .await?;
        Ok(page_of(
            rows,
            limit,
            ProjectRow::key,
            ProjectRow::into_project,
        ))
    }

    /// One project of the account, with its instructions from the place that `after` names.
    ///
    /// # Errors
    ///
    /// Returns [`LibraryError`] when the database fails, or when the project changed since the
    /// cursor was made.
    pub async fn project(
        &self,
        source_id: Uuid,
        after: Option<Key>,
    ) -> Result<Option<ProjectDetail>, LibraryError> {
        let start = offset_of(after)?;
        let row: Option<ProjectRow> = sqlx::query_as(concat!(
            "SELECT ",
            project_columns!(),
            " FROM chatgpt_archive.projects p WHERE p.account_id = $1 AND p.id = $2"
        ))
        .bind(self.account)
        .bind(source_id)
        .fetch_optional(self.pool)
        .await?;
        let detail: Option<InstructionsRow> = sqlx::query_as(
            "SELECT left(p.content_digest, 32) AS version,
                    substr(p.instructions, $3 + 1, $4) AS content,
                    length(p.instructions)::bigint > $3::bigint + $4 AS more,
                    (SELECT count(*) FROM chatgpt_archive.conversations c
                     WHERE c.project_id = p.id) AS conversation_count
             FROM chatgpt_archive.projects p WHERE p.account_id = $1 AND p.id = $2",
        )
        .bind(self.account)
        .bind(source_id)
        .bind(start)
        .bind(i32::try_from(TEXT_PAGE_BYTES).unwrap_or(i32::MAX))
        .fetch_optional(self.pool)
        .await?;
        let (Some(row), Some(detail)) = (row, detail) else {
            return Ok(None);
        };
        // The start of the content digest names the version of the project.
        let version = detail
            .version
            .and_then(|digest| Uuid::try_parse(&digest).ok())
            .unwrap_or_default();
        if after.is_some_and(|key| key.id != version) {
            return Err(LibraryError::StaleCursor);
        }
        Ok(Some(ProjectDetail {
            project: row.into_project(),
            conversation_count: detail.conversation_count,
            instructions: detail.content.map(|content| {
                text_page(
                    &content,
                    detail.more == Some(true),
                    i64::from(start),
                    version,
                    TEXT_PAGE_BYTES,
                )
            }),
        }))
    }
}
