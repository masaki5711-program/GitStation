//! The content translation's records (plan 23, ADR-0043; migration
//! 20270120120000): `forge.translation_jobs` (what to translate — a
//! reference to the source and the hash of the text seen, never the text)
//! and `forge.content_translations` (translated chunks, shared by every
//! text that contains the same chunk).
//!
//! - **Requests** ([`enqueue`]): one job per (subject, field, target). A
//!   new source hash resets the job to `pending`; the same hash keeps it,
//!   except that an on-demand request moves a pending backfill job ahead
//!   (`origin = on_demand`). A field that needs no translation is stored
//!   as `skipped` (it marks the field as seen for the backfill).
//! - **The worker**: [`due`] — pending jobs whose time came, on-demand
//!   before backfill, oldest first; [`cached`] / [`store`] the chunks;
//!   [`finish`] (done, with its chunks, which become used now), [`retry`]
//!   (attempts + 1 and the next time, or `failed` after
//!   [`MAX_ATTEMPTS`]), [`rebase`] (the source changed under the job: the
//!   new hash, from scratch), [`drop_job`] (the source is gone).
//! - **The backfill** ([`backfill_merge_requests`]): merge requests open or
//!   updated within the window that have no job yet, or changed after
//!   their newest job.
//! - **The reader** ([`chunk_rows`], [`jobs_of`]): the newest translation
//!   of each chunk for the prompt version (any model), and the jobs of a
//!   subject.
//! - **Retention** ([`sweep`], plan 23 Q6): cache rows no done job uses,
//!   unused for [`RETENTION_DAYS`], and `stale` / `failed` jobs as old.
//! - **`forge doctor`** ([`health`]): the backlog and its oldest wait.
//! - **Wiki pages and documents** ([`docs`], plan 23 phase 2): their source
//!   is the knowledge search's document row at the default branch's tip.

use std::collections::HashMap;

use forge_core::llm::translate::{self, Lang};
use forge_core::llm::InputClass;
use forge_core::{MergeRequestId, ProjectId, UserId};
use forge_errors::ForgeError;

use super::stored_invalid;
use crate::{query_error, read_query_error, Db};

/// A job is given up after this many failed attempts.
pub const MAX_ATTEMPTS: i16 = 5;
/// Unused cache rows and dead jobs are kept this long (plan 23 Q6).
pub const RETENTION_DAYS: i32 = 30;
/// The most rows one sweep deletes from each table.
pub const SWEEP_BATCH: i64 = 1_000;
/// The most jobs one [`due`] returns.
pub const MAX_DUE: i64 = 20;

/// What a job translates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubjectKind {
    MergeRequest,
    /// A wiki page: the subject is the wiki project, the field names the
    /// page (`page:<path>`).
    WikiPage,
    /// A plan 13 document of a project that is not a wiki (plan 23 phase
    /// 2): the subject is the project, the field `doc:<id>#<section>`.
    Document,
}

impl SubjectKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MergeRequest => "merge_request",
            Self::WikiPage => "wiki_page",
            Self::Document => "document",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "merge_request" => Some(Self::MergeRequest),
            "wiki_page" => Some(Self::WikiPage),
            "document" => Some(Self::Document),
            _ => None,
        }
    }
}

/// Why a job exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Origin {
    /// A person opened the page and asked (`POST …/translations/requests`).
    OnDemand,
    Backfill,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OnDemand => "on_demand",
            Self::Backfill => "backfill",
        }
    }
}

/// A job's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JobState {
    Pending,
    Done,
    Failed,
    Skipped,
    Stale,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Stale => "stale",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [
            Self::Pending,
            Self::Done,
            Self::Failed,
            Self::Skipped,
            Self::Stale,
        ]
        .into_iter()
        .find(|s| s.as_str() == text)
    }
}

/// A job to request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewJob {
    pub subject_kind: SubjectKind,
    pub subject_id: i64,
    pub project: ProjectId,
    pub field: String,
    pub source_sha256: String,
    pub target: Lang,
    pub origin: Origin,
    pub input_class: InputClass,
    /// `true`: the field needs no translation (stored as `skipped`).
    pub skipped: bool,
    pub requested_by: Option<UserId>,
}

/// Request a job (module docs). `true` when a row was written or changed.
pub async fn enqueue(db: &Db, j: &NewJob) -> Result<bool, ForgeError> {
    const QUERY: &str = "llm.translate_enqueue";
    db.within(QUERY, enqueue_on(db.write_pool(), j)).await
}

/// [`enqueue`] on an executor (a pool or a transaction).
async fn enqueue_on<'c, E: sqlx::PgExecutor<'c>>(ex: E, j: &NewJob) -> Result<bool, ForgeError> {
    const QUERY: &str = "llm.translate_enqueue";
    let state = if j.skipped {
        JobState::Skipped
    } else {
        JobState::Pending
    };
    let done = {
        {
            sqlx::query(
                "INSERT INTO forge.translation_jobs AS t (subject_kind, subject_id, project_id, \
                   field, source_sha256, target_lang, origin, state, input_class, requested_by, \
                   requested_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, \
                   CASE WHEN $7 = 'on_demand' THEN now() END) \
                 ON CONFLICT ON CONSTRAINT translation_jobs_one DO UPDATE SET \
                   requested_at = CASE WHEN EXCLUDED.origin = 'on_demand' THEN now() \
                                       ELSE t.requested_at END, \
                   model = CASE WHEN t.source_sha256 = EXCLUDED.source_sha256 \
                                THEN t.model ELSE NULL END, \
                   source_sha256 = EXCLUDED.source_sha256, \
                   origin = CASE WHEN t.source_sha256 = EXCLUDED.source_sha256 \
                                 THEN 'on_demand' ELSE EXCLUDED.origin END, \
                   state = CASE WHEN t.source_sha256 = EXCLUDED.source_sha256 \
                                THEN t.state ELSE EXCLUDED.state END, \
                   attempts = CASE WHEN t.source_sha256 = EXCLUDED.source_sha256 \
                                   THEN t.attempts ELSE 0 END, \
                   next_attempt_at = CASE WHEN t.source_sha256 = EXCLUDED.source_sha256 \
                                          THEN t.next_attempt_at ELSE now() END, \
                   chunk_sha256s = CASE WHEN t.source_sha256 = EXCLUDED.source_sha256 \
                                        THEN t.chunk_sha256s ELSE '{}' END, \
                   last_error = CASE WHEN t.source_sha256 = EXCLUDED.source_sha256 \
                                     THEN t.last_error ELSE NULL END, \
                   input_class = CASE WHEN t.source_sha256 = EXCLUDED.source_sha256 \
                                      THEN t.input_class ELSE EXCLUDED.input_class END, \
                   requested_by = coalesce(EXCLUDED.requested_by, t.requested_by), \
                   updated_at = now() \
                 WHERE t.source_sha256 <> EXCLUDED.source_sha256 \
                    OR (EXCLUDED.origin = 'on_demand' AND t.origin = 'backfill' \
                        AND t.state = 'pending')",
            )
            .bind(j.subject_kind.as_str())
            .bind(j.subject_id)
            .bind(j.project.get())
            .bind(&j.field)
            .bind(&j.source_sha256)
            .bind(j.target.as_str())
            .bind(j.origin.as_str())
            .bind(state.as_str())
            .bind(j.input_class.as_str())
            .bind(j.requested_by.map(UserId::get))
            .execute(ex)
            .await
            .map_err(|e| query_error(QUERY, e))
        }
    }?;
    Ok(done.rows_affected() == 1)
}

/// A job as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub id: i64,
    pub subject_kind: SubjectKind,
    pub subject_id: i64,
    pub project: ProjectId,
    pub field: String,
    pub source_sha256: String,
    pub target: Lang,
    pub on_demand: bool,
    pub state: JobState,
    pub attempts: i16,
    pub input_class: InputClass,
    pub last_error: Option<String>,
    /// `name:tag` of the model that finished it (`done` only).
    pub model: Option<String>,
    /// When it last changed, UTC (a `done` job: when it was finished).
    pub updated_at: String,
}

type JobRow = (
    i64,
    String,
    i64,
    i64,
    String,
    String,
    String,
    String,
    String,
    i16,
    String,
    Option<String>,
    Option<String>,
    String,
);

const JOB_COLUMNS: &str = "id, subject_kind, subject_id, project_id, field, source_sha256, \
     target_lang, origin, state, attempts, input_class, last_error, model, \
     to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')";

fn job(r: JobRow) -> Result<Job, ForgeError> {
    let bad = |what: &'static str| stored_invalid(what);
    Ok(Job {
        id: r.0,
        subject_kind: SubjectKind::parse(&r.1).ok_or_else(|| bad("subject_kind"))?,
        subject_id: r.2,
        project: ProjectId::new(r.3),
        field: r.4,
        source_sha256: r.5,
        target: Lang::parse(&r.6).ok_or_else(|| bad("target_lang"))?,
        on_demand: r.7 == "on_demand",
        state: JobState::parse(&r.8).ok_or_else(|| bad("state"))?,
        attempts: r.9,
        input_class: InputClass::parse(&r.10).ok_or_else(|| bad("input_class"))?,
        last_error: r.11,
        model: r.12,
        updated_at: r.13,
    })
}

/// Pending jobs whose time came, on-demand first, then oldest (at most
/// `limit` ≤ [`MAX_DUE`]); jobs of deleted projects are not returned.
pub async fn due(db: &Db, limit: i64) -> Result<Vec<Job>, ForgeError> {
    const QUERY: &str = "llm.translate_due";
    let rows: Vec<JobRow> = db
        .within(QUERY, async {
            sqlx::query_as(&format!(
                "SELECT {JOB_COLUMNS} FROM forge.translation_jobs j \
                 WHERE j.state = 'pending' AND j.next_attempt_at <= now() \
                   AND EXISTS (SELECT 1 FROM forge.projects p \
                               WHERE p.id = j.project_id AND p.deleted_at IS NULL) \
                 ORDER BY (j.origin = 'on_demand') DESC, j.updated_at, j.id LIMIT $1"
            ))
            .bind(limit.clamp(1, MAX_DUE))
            .fetch_all(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    rows.into_iter().map(job).collect()
}

/// The jobs of one subject for `target` (the reader's view).
pub async fn jobs_of(
    db: &Db,
    kind: SubjectKind,
    subject_id: i64,
    target: Lang,
) -> Result<Vec<Job>, ForgeError> {
    const QUERY: &str = "llm.translate_jobs_of";
    let rows: Vec<JobRow> = db
        .within(QUERY, async {
            sqlx::query_as(&format!(
                "SELECT {JOB_COLUMNS} FROM forge.translation_jobs \
                 WHERE subject_kind = $1 AND subject_id = $2 AND target_lang = $3 \
                 ORDER BY id"
            ))
            .bind(kind.as_str())
            .bind(subject_id)
            .bind(target.as_str())
            .fetch_all(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    rows.into_iter().map(job).collect()
}

/// A translated chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkRow {
    pub chunk_sha256: String,
    pub source: Lang,
    pub body: String,
    pub prompt_version: i32,
    pub model: String,
    pub input_class: InputClass,
    /// UTC, RFC 3339.
    pub created_at: String,
}

type ChunkTuple = (String, String, String, i32, String, String, String);

fn chunk_row(r: ChunkTuple) -> Result<ChunkRow, ForgeError> {
    let bad = |what: &'static str| stored_invalid(what);
    Ok(ChunkRow {
        chunk_sha256: r.0,
        source: Lang::parse(&r.1).ok_or_else(|| bad("source_lang"))?,
        body: r.2,
        prompt_version: r.3,
        model: r.4,
        input_class: InputClass::parse(&r.5).ok_or_else(|| bad("input_class"))?,
        created_at: r.6,
    })
}

/// The newest translation of each of `chunks` into `target` made with
/// `prompt_version` — by `digest` when given (the worker: only the
/// configured model's counts), by any model otherwise (the reader).
pub async fn cached(
    db: &Db,
    chunks: &[String],
    target: Lang,
    prompt_version: i32,
    digest: Option<&str>,
) -> Result<HashMap<String, ChunkRow>, ForgeError> {
    const QUERY: &str = "llm.translate_cached";
    if chunks.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<ChunkTuple> = db
        .within(QUERY, async {
            sqlx::query_as(
                "SELECT DISTINCT ON (chunk_sha256) chunk_sha256, source_lang, body, \
                   prompt_version, model, input_class, \
                   to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                 FROM forge.content_translations \
                 WHERE chunk_sha256 = ANY($1) AND target_lang = $2 AND prompt_version = $3 \
                   AND ($4::text IS NULL OR model_digest = $4) \
                 ORDER BY chunk_sha256, id DESC",
            )
            .bind(chunks)
            .bind(target.as_str())
            .bind(prompt_version)
            .bind(digest)
            .fetch_all(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    rows.into_iter()
        .map(|r| chunk_row(r).map(|c| (c.chunk_sha256.clone(), c))) // clone: the map's key
        .collect()
}

/// The reader's lookup ([`cached`] by any model).
pub async fn chunk_rows(
    db: &Db,
    chunks: &[String],
    target: Lang,
    prompt_version: i32,
) -> Result<HashMap<String, ChunkRow>, ForgeError> {
    cached(db, chunks, target, prompt_version, None).await
}

/// One translated chunk to keep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTranslation {
    pub chunk_sha256: String,
    pub source: Lang,
    pub target: Lang,
    pub prompt_version: i32,
    pub model: String,
    pub model_digest: String,
    pub body: String,
    pub input_class: InputClass,
    pub llm_request_id: Option<i64>,
}

/// Keep `t` (an equal row already there wins: `false`; a more confidential
/// source raises the stored class).
pub async fn store(db: &Db, t: &NewTranslation) -> Result<bool, ForgeError> {
    const QUERY: &str = "llm.translate_store";
    let done = db
        .within(QUERY, async {
            sqlx::query(
                "INSERT INTO forge.content_translations AS c (chunk_sha256, source_lang, \
                   target_lang, prompt_version, model, model_digest, body, input_class, \
                   llm_request_id) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
                 ON CONFLICT ON CONSTRAINT content_translations_one DO UPDATE \
                   SET input_class = 'confidential' \
                   WHERE EXCLUDED.input_class = 'confidential' \
                     AND c.input_class <> 'confidential'",
            )
            .bind(&t.chunk_sha256)
            .bind(t.source.as_str())
            .bind(t.target.as_str())
            .bind(t.prompt_version)
            .bind(&t.model)
            .bind(&t.model_digest)
            .bind(&t.body)
            .bind(t.input_class.as_str())
            .bind(t.llm_request_id)
            .execute(db.write_pool())
            .await
            .map_err(|e| query_error(QUERY, e))
        })
        .await?;
    Ok(done.rows_affected() == 1)
}

/// The job is done with `chunks` (its cache rows count as used now), made
/// from a source of `class` by `model`.
pub async fn finish(
    db: &Db,
    job_id: i64,
    chunks: &[String],
    class: InputClass,
    model: &str,
) -> Result<(), ForgeError> {
    const QUERY: &str = "llm.translate_finish";
    db.within(QUERY, async {
        let mut tx = db
            .write_pool()
            .begin()
            .await
            .map_err(|e| query_error(QUERY, e))?;
        sqlx::query(
            "UPDATE forge.translation_jobs SET state = 'done', chunk_sha256s = $2, \
               last_error = NULL, input_class = $3, model = $4, updated_at = now() \
             WHERE id = $1",
        )
        .bind(job_id)
        .bind(chunks)
        .bind(class.as_str())
        .bind(model)
        .execute(&mut *tx)
        .await
        .map_err(|e| query_error(QUERY, e))?;
        sqlx::query(
            "UPDATE forge.content_translations SET last_used_at = now() \
             WHERE chunk_sha256 = ANY($1)",
        )
        .bind(chunks)
        .execute(&mut *tx)
        .await
        .map_err(|e| query_error(QUERY, e))?;
        tx.commit().await.map_err(|e| query_error(QUERY, e))
    })
    .await
}

/// A failed attempt (`code` of the failure): again after `backoff_secs`,
/// or `failed` once [`MAX_ATTEMPTS`] are used. `true` when given up.
pub async fn retry(
    db: &Db,
    job_id: i64,
    code: &str,
    backoff_secs: i64,
) -> Result<bool, ForgeError> {
    const QUERY: &str = "llm.translate_retry";
    let state: Option<(String,)> = db
        .within(QUERY, async {
            sqlx::query_as(
                "UPDATE forge.translation_jobs SET attempts = attempts + 1, last_error = $2, \
                   state = CASE WHEN attempts + 1 >= $3 THEN 'failed' ELSE 'pending' END, \
                   next_attempt_at = now() + make_interval(secs => $4), updated_at = now() \
                 WHERE id = $1 RETURNING state",
            )
            .bind(job_id)
            .bind(code)
            .bind(MAX_ATTEMPTS)
            .bind(backoff_secs as f64)
            .fetch_optional(db.write_pool())
            .await
            .map_err(|e| query_error(QUERY, e))
        })
        .await?;
    Ok(state.is_some_and(|(s,)| s == "failed"))
}

/// Give a job up now (`code`): an answer the checks refuse for a chunk
/// that cannot be split smaller is not asked again.
pub async fn fail_now(db: &Db, job_id: i64, code: &str) -> Result<(), ForgeError> {
    const QUERY: &str = "llm.translate_fail_now";
    db.within(QUERY, async {
        sqlx::query(
            "UPDATE forge.translation_jobs SET state = 'failed', attempts = attempts + 1, \
               last_error = $2, updated_at = now() WHERE id = $1",
        )
        .bind(job_id)
        .bind(code)
        .execute(db.write_pool())
        .await
        .map_err(|e| query_error(QUERY, e))
    })
    .await
    .map(drop)
}

/// The source changed under the job: the new hash, from scratch (`false`:
/// another job already holds it — the caller drops this one).
pub async fn rebase(db: &Db, job_id: i64, source_sha256: &str) -> Result<(), ForgeError> {
    const QUERY: &str = "llm.translate_rebase";
    db.within(QUERY, async {
        sqlx::query(
            "UPDATE forge.translation_jobs SET source_sha256 = $2, attempts = 0, \
               chunk_sha256s = '{}', last_error = NULL, next_attempt_at = now(), \
               updated_at = now() WHERE id = $1",
        )
        .bind(job_id)
        .bind(source_sha256)
        .execute(db.write_pool())
        .await
        .map_err(|e| query_error(QUERY, e))
    })
    .await
    .map(drop)
}

/// Mark a job `skipped` (the source now needs no translation) or `stale`
/// (the source is gone).
pub async fn set_state(db: &Db, job_id: i64, state: JobState) -> Result<(), ForgeError> {
    const QUERY: &str = "llm.translate_set_state";
    db.within(QUERY, async {
        sqlx::query(
            "UPDATE forge.translation_jobs SET state = $2, updated_at = now() WHERE id = $1",
        )
        .bind(job_id)
        .bind(state.as_str())
        .execute(db.write_pool())
        .await
        .map_err(|e| query_error(QUERY, e))
    })
    .await
    .map(drop)
}

/// The source is gone (the job becomes `stale`; the sweep removes it).
pub async fn drop_job(db: &Db, job_id: i64) -> Result<(), ForgeError> {
    set_state(db, job_id, JobState::Stale).await
}

/// A merge request the backfill should look at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillMr {
    pub mr: MergeRequestId,
    pub project: ProjectId,
}

/// Merge requests of live projects, open or updated within `days`, with no
/// job yet or changed after their newest job (newest first, at most
/// `limit`).
pub async fn backfill_merge_requests(
    db: &Db,
    days: i32,
    limit: i64,
) -> Result<Vec<BackfillMr>, ForgeError> {
    const QUERY: &str = "llm.translate_backfill_mrs";
    let rows: Vec<(i64, i64)> = db
        .within(QUERY, async {
            sqlx::query_as(
                "SELECT m.id, m.project_id FROM forge.merge_requests m \
                   JOIN forge.projects p ON p.id = m.project_id AND p.deleted_at IS NULL \
                 WHERE (m.state = 'open' OR m.updated_at > now() - make_interval(days => $1)) \
                   AND m.updated_at > coalesce( \
                     (SELECT max(j.updated_at) FROM forge.translation_jobs j \
                      WHERE j.subject_kind = 'merge_request' AND j.subject_id = m.id), \
                     '-infinity'::timestamptz) \
                 ORDER BY m.updated_at DESC, m.id DESC LIMIT $2",
            )
            .bind(days)
            .bind(limit.clamp(1, MAX_DUE))
            .fetch_all(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    Ok(rows
        .into_iter()
        .map(|(mr, project)| BackfillMr {
            mr: MergeRequestId::new(mr),
            project: ProjectId::new(project),
        })
        .collect())
}

/// The texts of a merge request the translation reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MrTexts {
    pub project: ProjectId,
    pub iid: i64,
    /// The head (`None`: no commit pushed yet).
    pub head_sha: Option<String>,
    pub title: String,
    pub description: String,
    /// (note id, body), oldest first.
    pub notes: Vec<(i64, String)>,
}

impl MrTexts {
    /// (field, text): `title`, `description`, `note:<id>` in order.
    pub fn fields(&self) -> Vec<(String, &str)> {
        let mut out = vec![
            ("title".to_owned(), self.title.as_str()),
            ("description".to_owned(), self.description.as_str()),
        ];
        for (id, body) in &self.notes {
            out.push((format!("note:{id}"), body.as_str()));
        }
        out
    }
}

/// The jobs `user` asked for in the last minute (by `requested_at`).
pub async fn requests_last_minute(db: &Db, user: UserId) -> Result<i64, ForgeError> {
    const QUERY: &str = "llm.translate_requests_last_minute";
    db.within(QUERY, async {
        sqlx::query_scalar(REQUESTS_LAST_MINUTE)
            .bind(user.get())
            .fetch_one(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
    })
    .await
}

const REQUESTS_LAST_MINUTE: &str = "SELECT count(*) FROM forge.translation_jobs \
     WHERE requested_by = $1 AND requested_at > now() - interval '1 minute'";

/// What a person's request did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Requested {
    /// Jobs written or moved ahead.
    pub written: usize,
    /// The allowance ran out before every field was asked.
    pub limited: bool,
}

/// A person's request for a merge request's fields in `languages`: at most
/// `max_per_minute` jobs of theirs in the last minute, counted and written
/// in one transaction under a per-person advisory lock (two requests at
/// once cannot both use the same allowance). Nothing is written once the
/// allowance is used (`limited`).
pub async fn request_merge_request(
    db: &Db,
    mr: MergeRequestId,
    languages: &[Lang],
    user: UserId,
    max_per_minute: i64,
) -> Result<Requested, ForgeError> {
    let Some(texts) = mr_texts(db, mr).await? else {
        return Ok(Requested {
            written: 0,
            limited: false,
        });
    };
    let jobs = mr_jobs(&texts, mr, languages, Origin::OnDemand, Some(user));
    request_jobs(db, &jobs, user, max_per_minute).await
}

/// Write a person's `jobs` within their allowance ([`request_merge_request`]).
async fn request_jobs(
    db: &Db,
    jobs: &[NewJob],
    user: UserId,
    max_per_minute: i64,
) -> Result<Requested, ForgeError> {
    const QUERY: &str = "llm.translate_request";
    db.within(QUERY, async {
        let mut tx = db
            .write_pool()
            .begin()
            .await
            .map_err(|e| query_error(QUERY, e))?;
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('forge.translate_request:' || $1::text, 0))",
        )
        .bind(user.get())
        .execute(&mut *tx)
        .await
        .map_err(|e| query_error(QUERY, e))?;
        let used: i64 = sqlx::query_scalar(REQUESTS_LAST_MINUTE)
            .bind(user.get())
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| query_error(QUERY, e))?;
        let mut left = usize::try_from((max_per_minute - used).max(0)).unwrap_or(0);
        let mut out = Requested {
            written: 0,
            limited: false,
        };
        for job in jobs {
            if left == 0 {
                out.limited = true;
                break;
            }
            if enqueue_on(&mut *tx, job).await? {
                out.written += 1;
                left -= 1;
            }
        }
        tx.commit().await.map_err(|e| query_error(QUERY, e))?;
        Ok(out)
    })
    .await
}

/// The most notes read for one merge request.
pub const MAX_NOTES: i64 = 500;

/// A merge request's title, description and notes (`None`: no such merge
/// request in a live project).
pub async fn mr_texts(db: &Db, mr: MergeRequestId) -> Result<Option<MrTexts>, ForgeError> {
    const QUERY: &str = "llm.translate_mr_texts";
    let head: Option<(i64, String, String, i64, Option<String>)> = db
        .within(QUERY, async {
            sqlx::query_as(
                "SELECT m.project_id, m.title, m.description, m.iid, m.head_sha \
                 FROM forge.merge_requests m \
                   JOIN forge.projects p ON p.id = m.project_id AND p.deleted_at IS NULL \
                 WHERE m.id = $1",
            )
            .bind(mr.get())
            .fetch_optional(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    let Some((project, title, description, iid, head_sha)) = head else {
        return Ok(None);
    };
    let notes: Vec<(i64, String)> = db
        .within(QUERY, async {
            sqlx::query_as(
                "SELECT id, body FROM forge.merge_request_notes WHERE merge_request_id = $1 \
                 ORDER BY id LIMIT $2",
            )
            .bind(mr.get())
            .bind(MAX_NOTES)
            .fetch_all(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    Ok(Some(MrTexts {
        project: ProjectId::new(project),
        iid,
        head_sha,
        title,
        description,
        notes,
    }))
}

/// Enqueue every field of a merge request for `languages` (a field that
/// needs no translation into a language is stored as `skipped`).
pub async fn enqueue_merge_request(
    db: &Db,
    mr: MergeRequestId,
    languages: &[Lang],
    origin: Origin,
    requested_by: Option<UserId>,
) -> Result<usize, ForgeError> {
    let Some(texts) = mr_texts(db, mr).await? else {
        return Ok(0);
    };
    let mut written = 0;
    for job in mr_jobs(&texts, mr, languages, origin, requested_by) {
        if enqueue(db, &job).await? {
            written += 1;
        }
    }
    Ok(written)
}

/// The jobs of a merge request's fields (the worker learns the class).
fn mr_jobs(
    texts: &MrTexts,
    mr: MergeRequestId,
    languages: &[Lang],
    origin: Origin,
    requested_by: Option<UserId>,
) -> Vec<NewJob> {
    let mut out = Vec::new();
    for (field, text) in texts.fields() {
        let hash = translate::sha256_hex(text);
        for target in languages {
            let skipped = !matches!(
                translate::plan(text, *target),
                translate::Plan::Translate(_)
            );
            out.push(NewJob {
                subject_kind: SubjectKind::MergeRequest,
                subject_id: mr.get(),
                project: texts.project,
                field: field.clone(),        // clone: one job per language
                source_sha256: hash.clone(), // clone: as above
                target: *target,
                origin,
                input_class: InputClass::Internal,
                skipped,
                requested_by,
            });
        }
    }
    out
}

/// What one sweep removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Swept {
    pub translations: u64,
    pub jobs: u64,
}

/// Retention (module docs).
pub async fn sweep(db: &Db) -> Result<Swept, ForgeError> {
    const QUERY: &str = "llm.translate_sweep";
    // Jobs first (every state older than the retention: a done or skipped
    // job of an old text keeps nothing alive), then the chunks they used.
    let jobs = db
        .within(QUERY, async {
            sqlx::query(
                "DELETE FROM forge.translation_jobs WHERE id IN ( \
                   SELECT id FROM forge.translation_jobs \
                   WHERE state IN ('stale', 'failed', 'done', 'skipped') \
                     AND updated_at < now() - make_interval(days => $1) LIMIT $2)",
            )
            .bind(RETENTION_DAYS)
            .bind(SWEEP_BATCH)
            .execute(db.write_pool())
            .await
            .map_err(|e| query_error(QUERY, e))
        })
        .await?
        .rows_affected();
    let translations = db
        .within(QUERY, async {
            sqlx::query(
                "DELETE FROM forge.content_translations WHERE id IN ( \
                   SELECT c.id FROM forge.content_translations c \
                   WHERE c.last_used_at < now() - make_interval(days => $1) \
                     AND NOT EXISTS (SELECT 1 FROM forge.translation_jobs j \
                                     WHERE j.state = 'done' \
                                       AND j.chunk_sha256s @> ARRAY[c.chunk_sha256]) \
                   LIMIT $2)",
            )
            .bind(RETENTION_DAYS)
            .bind(SWEEP_BATCH)
            .execute(db.write_pool())
            .await
            .map_err(|e| query_error(QUERY, e))
        })
        .await?
        .rows_affected();
    // Plan 23 phase 2: the backfill marks of documents no longer at a tip.
    db.within(QUERY, async {
        sqlx::query(
            "DELETE FROM forge.translation_sources s WHERE (s.subject_kind, s.project_id, \
               s.source_key) IN (SELECT t.subject_kind, t.project_id, t.source_key \
               FROM forge.translation_sources t WHERE NOT EXISTS ( \
                 SELECT 1 FROM forge.search_entries e WHERE e.source_kind = 'document' \
                   AND e.project_id = t.project_id AND e.source_key = t.source_key) \
               LIMIT $1)",
        )
        .bind(SWEEP_BATCH)
        .execute(db.write_pool())
        .await
        .map_err(|e| query_error(QUERY, e))
    })
    .await?;
    Ok(Swept { translations, jobs })
}

/// The backlog (`forge doctor`'s `llm.translate`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Health {
    pub pending: i64,
    pub on_demand: i64,
    pub failed: i64,
    /// Seconds the oldest pending job has waited.
    pub oldest_wait_s: Option<i64>,
    pub translations: i64,
    /// Pending jobs per subject kind (merge requests, wiki pages,
    /// documents).
    pub pending_mr: i64,
    pub pending_wiki: i64,
    pub pending_documents: i64,
}

pub async fn health(db: &Db) -> Result<Health, ForgeError> {
    const QUERY: &str = "llm.translate_health";
    #[allow(clippy::type_complexity)] // one row of counts, named below
    let row: (i64, i64, i64, Option<f64>, i64, i64, i64, i64) = db
        .within(QUERY, async {
            sqlx::query_as(
                "SELECT count(*) FILTER (WHERE state = 'pending'), \
                   count(*) FILTER (WHERE state = 'pending' AND origin = 'on_demand'), \
                   count(*) FILTER (WHERE state = 'failed'), \
                   extract(epoch FROM now() - min(created_at) FILTER (WHERE state = 'pending'))::float8, \
                   (SELECT count(*) FROM forge.content_translations), \
                   count(*) FILTER (WHERE state = 'pending' AND subject_kind = 'merge_request'), \
                   count(*) FILTER (WHERE state = 'pending' AND subject_kind = 'wiki_page'), \
                   count(*) FILTER (WHERE state = 'pending' AND subject_kind = 'document') \
                 FROM forge.translation_jobs",
            )
            .fetch_one(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    Ok(Health {
        pending: row.0,
        on_demand: row.1,
        failed: row.2,
        oldest_wait_s: row.3.map(|s| s as i64),
        translations: row.4,
        pending_mr: row.5,
        pending_wiki: row.6,
        pending_documents: row.7,
    })
}

/// Keep the worker's last hold reason (`forge doctor`).
pub async fn note_hold(db: &Db, reason: &str) -> Result<(), ForgeError> {
    const QUERY: &str = "llm.translate_note_hold";
    db.within(QUERY, async {
        sqlx::query(
            "INSERT INTO forge.translation_state (id, last_hold) VALUES (1, $1) \
             ON CONFLICT (id) DO UPDATE SET last_hold = EXCLUDED.last_hold, last_hold_at = now()",
        )
        .bind(reason)
        .execute(db.write_pool())
        .await
        .map_err(|e| query_error(QUERY, e))
    })
    .await
    .map(drop)
}

/// The worker's last hold reason and its age in seconds (`None`: never).
pub async fn last_hold(db: &Db) -> Result<Option<(String, i64)>, ForgeError> {
    const QUERY: &str = "llm.translate_last_hold";
    let row: Option<(String, f64)> = db
        .within(QUERY, async {
            sqlx::query_as(
                "SELECT last_hold, extract(epoch FROM now() - last_hold_at)::float8 \
                 FROM forge.translation_state WHERE id = 1",
            )
            .fetch_optional(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    Ok(row.map(|(r, s)| (r, s as i64)))
}

/// The GPU time translation calls used since local midnight of
/// `time_zone` (the day's budget survives a restart).
pub async fn gpu_seconds_today(
    db: &Db,
    time_zone: &str,
) -> Result<std::time::Duration, ForgeError> {
    const QUERY: &str = "llm.translate_gpu_today";
    let secs: Option<f64> = db
        .within(QUERY, async {
            sqlx::query_scalar(
                "SELECT extract(epoch FROM sum(finished_at - started_at))::float8 \
                 FROM forge.llm_requests \
                 WHERE purpose = 'translate' AND started_at IS NOT NULL \
                   AND finished_at IS NOT NULL \
                   AND started_at >= (date_trunc('day', now() AT TIME ZONE $1) AT TIME ZONE $1)",
            )
            .bind(time_zone)
            .fetch_one(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    Ok(std::time::Duration::from_secs_f64(
        secs.unwrap_or(0.0).max(0.0),
    ))
}

/// The local clock of `time_zone` (an IANA name checked by the database):
/// (minutes after midnight, day number).
pub async fn local_clock(db: &Db, time_zone: &str) -> Result<(u16, i64), ForgeError> {
    const QUERY: &str = "llm.translate_local_clock";
    let (minute, day): (i32, i32) = db
        .within(QUERY, async {
            sqlx::query_as(
                "SELECT (extract(hour FROM now() AT TIME ZONE $1) * 60 \
                         + extract(minute FROM now() AT TIME ZONE $1))::int4, \
                        ((now() AT TIME ZONE $1)::date - DATE '2000-01-01')::int4",
            )
            .bind(time_zone)
            .fetch_one(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    Ok((
        u16::try_from(minute.clamp(0, 1439)).unwrap_or(0),
        i64::from(day),
    ))
}

#[path = "translate_docs.rs"]
pub mod docs;

#[cfg(test)]
#[path = "translate_tests.rs"]
mod tests;
