//! Wiki pages and plan 13 documents (plan 23 phase 2, ADR-0043 Amendment
//! 2026-12-18). Their source is the knowledge search's document row
//! (`forge.search_entries`, `source_kind = 'document'`): the default
//! branch's tip, the text after the front matter, classified at the tip by
//! the rule every agent-reachable read uses (`confidential` when marked,
//! when its type cannot be read, or when the read hit a bound — fail
//! closed). Nothing here reads git, and nothing reads another revision.
//!
//! - **Subjects**: a page of a wiki project is [`SubjectKind::WikiPage`]
//!   (field `page:<path>`, the whole page); a document of any other
//!   project is [`SubjectKind::Document`] (field `doc:<id>#<n>`, the `n`th
//!   section of [`translate::doc_sections`]). The subject id is the
//!   project's.
//! - **A person's translation wins**: no job is written for a language that
//!   has a `<id>.<lang>.md` beside the original, and the worker drops one
//!   whose language gained it ([`job_text`] answers "gone").
//! - **Too large**: a body over [`MAX_DOC_CHARS`] characters, or one the
//!   index cut, is stored `skipped` (the reader says `too_large`; never a
//!   silent gap).
//! - **The backfill** ([`backfill_documents`] then [`mark_seen`]): document
//!   rows indexed after the time the backfill last saw them
//!   (`forge.translation_sources`), oldest first, at most the per-run cap —
//!   an edit at the tip is indexed again and so enqueued again (a new
//!   source hash resets its jobs: the old translation goes stale).

use forge_core::llm::translate::{self, Lang, Plan};
use forge_core::llm::InputClass;
use forge_core::{ProjectId, UserId};
use forge_errors::ForgeError;

use super::{enqueue, request_jobs, Job, NewJob, Origin, Requested, SubjectKind, MAX_DUE};
use crate::{query_error, read_query_error, Db};

/// The largest body (characters) translated; a larger one is `skipped`.
pub const MAX_DOC_CHARS: usize = 60_000;
/// The longest path a wiki page's field can carry (`page:<path>` ≤ 600).
pub const MAX_PATH_CHARS: usize = 590;

/// A document's source as the index holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// The file's path at the tip.
    pub path: String,
    /// The text after the front matter.
    pub body: String,
    /// The class at the tip (an unknown mark is confidential).
    pub class: InputClass,
    /// Over [`MAX_DOC_CHARS`] or cut by the index: not translated.
    pub too_large: bool,
}

/// One field of a source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    /// `page:<path>` or `doc:<id>#<n>`.
    pub field: String,
    /// The section's level-2 heading (documents; `None` before the first).
    pub heading: Option<String>,
    pub text: String,
}

fn class_of(raw: &str) -> InputClass {
    InputClass::parse(raw).unwrap_or(InputClass::Confidential)
}

/// The id of an original document's file `<dir>/<id>.md` (`None`: a
/// translation `<id>.<lang>.md`, or not a `.md`).
pub fn original_id(path: &str) -> Option<&str> {
    let name = path.rsplit('/').next()?;
    let stem = name.strip_suffix(".md")?;
    if stem.is_empty() {
        return None;
    }
    if let Some((_, lang)) = stem.rsplit_once('.') {
        if Lang::parse(lang).is_some() {
            return None;
        }
    }
    Some(stem)
}

/// Whether `id` is a document id a route may look up (letters, digits,
/// `-`, `_`, `.`; at most 128).
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The field of a wiki page.
pub fn wiki_field(path: &str) -> String {
    format!("page:{path}")
}

/// The field of a document's `n`th section.
pub fn doc_field(id: &str, n: usize) -> String {
    format!("doc:{id}#{n}")
}

/// `doc:<id>#<n>` → (id, n).
pub fn parse_doc_field(field: &str) -> Option<(&str, usize)> {
    let (id, n) = field.strip_prefix("doc:")?.rsplit_once('#')?;
    Some((id, n.parse().ok()?))
}

/// The fields of `src` as `kind` (module docs).
pub fn fields(kind: SubjectKind, src: &Source) -> Vec<Field> {
    match kind {
        SubjectKind::WikiPage => vec![Field {
            field: wiki_field(&src.path),
            heading: None,
            // Trimmed like a document's section: the blank line after the
            // front matter is not part of the text (nor of its hash).
            text: src.body.trim().to_owned(),
        }],
        SubjectKind::Document => {
            let Some(id) = original_id(&src.path) else {
                return Vec::new();
            };
            translate::doc_sections(&src.body)
                .into_iter()
                .enumerate()
                .map(|(n, s)| Field {
                    field: doc_field(id, n),
                    heading: s.heading,
                    text: s.text,
                })
                .collect()
        }
        SubjectKind::MergeRequest => Vec::new(),
    }
}

type SourceRow = (String, String, String, bool);

fn source(r: SourceRow) -> Source {
    let too_large = r.3 || r.1.chars().count() > MAX_DOC_CHARS;
    Source {
        path: r.0,
        body: r.1,
        class: class_of(&r.2),
        too_large,
    }
}

const SOURCE_COLUMNS: &str = "e.source_key, e.body_text, e.classification, e.truncated";
const LIVE: &str = "JOIN forge.projects p ON p.id = e.project_id AND p.deleted_at IS NULL";

/// The document at `path` of `project`'s tip (`None`: not indexed, or the
/// project is gone).
pub async fn source_at(
    db: &Db,
    project: ProjectId,
    path: &str,
) -> Result<Option<Source>, ForgeError> {
    const QUERY: &str = "llm.translate_doc_source";
    let row: Option<SourceRow> = db
        .within(QUERY, async {
            sqlx::query_as(&format!(
                "SELECT {SOURCE_COLUMNS} FROM forge.search_entries e {LIVE} \
                 WHERE e.source_kind = 'document' AND e.project_id = $1 AND e.source_key = $2"
            ))
            .bind(project.get())
            .bind(path)
            .fetch_optional(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    Ok(row.map(source))
}

/// The original document `id` of `project`'s tip (`<dir>/<id>.md`, the
/// first by path as the document index keeps it).
pub async fn source_of_id(
    db: &Db,
    project: ProjectId,
    id: &str,
) -> Result<Option<Source>, ForgeError> {
    const QUERY: &str = "llm.translate_doc_source_of_id";
    if !valid_id(id) {
        return Ok(None);
    }
    let file = format!("{id}.md");
    let row: Option<SourceRow> = db
        .within(QUERY, async {
            sqlx::query_as(&format!(
                "SELECT {SOURCE_COLUMNS} FROM forge.search_entries e {LIVE} \
                 WHERE e.source_kind = 'document' AND e.project_id = $1 \
                   AND (e.source_key = $2 \
                        OR right(e.source_key, char_length($2) + 1) = '/' || $2) \
                 ORDER BY e.source_key LIMIT 1"
            ))
            .bind(project.get())
            .bind(&file)
            .fetch_optional(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    Ok(row.map(source))
}

/// The languages a person translated `id` into (`<id>.<lang>.md` at the
/// tip): those win over a machine translation.
pub async fn human_languages(
    db: &Db,
    project: ProjectId,
    id: &str,
) -> Result<Vec<Lang>, ForgeError> {
    const QUERY: &str = "llm.translate_doc_human";
    if !valid_id(id) {
        return Ok(Vec::new());
    }
    let names: Vec<String> = Lang::ALL
        .iter()
        .map(|l| format!("{id}.{}.md", l.as_str()))
        .collect();
    let found: Vec<String> = db
        .within(QUERY, async {
            sqlx::query_scalar(
                "SELECT DISTINCT regexp_replace(e.source_key, '^.*/', '') \
                 FROM forge.search_entries e \
                 WHERE e.source_kind = 'document' AND e.project_id = $1 \
                   AND regexp_replace(e.source_key, '^.*/', '') = ANY($2)",
            )
            .bind(project.get())
            .bind(&names)
            .fetch_all(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    Ok(Lang::ALL
        .into_iter()
        .filter(|l| found.contains(&format!("{id}.{}.md", l.as_str())))
        .collect())
}

/// Whether `project` is a wiki (the wiki side of a link).
pub async fn is_wiki(db: &Db, project: ProjectId) -> Result<bool, ForgeError> {
    const QUERY: &str = "llm.translate_is_wiki";
    db.within(QUERY, async {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM forge.project_wikis WHERE wiki_project_id = $1)",
        )
        .bind(project.get())
        .fetch_one(db.pool().executor())
        .await
        .map_err(|e| read_query_error(QUERY, e))
    })
    .await
}

/// The default-branch commit whose documents the index holds (`None`:
/// never indexed completely).
pub async fn indexed_commit(db: &Db, project: ProjectId) -> Result<Option<String>, ForgeError> {
    const QUERY: &str = "llm.translate_indexed_commit";
    let sha: Option<Option<String>> = db
        .within(QUERY, async {
            sqlx::query_scalar(
                "SELECT indexed_sha FROM forge.search_index_state WHERE project_id = $1",
            )
            .bind(project.get())
            .fetch_optional(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    Ok(sha.flatten())
}

/// The id of `src` as `kind` names it (`None`: a wiki page has none, a
/// translation file is not an original).
fn id_of(kind: SubjectKind, src: &Source) -> Option<&str> {
    match kind {
        SubjectKind::Document | SubjectKind::WikiPage => original_id(&src.path),
        SubjectKind::MergeRequest => None,
    }
}

/// The jobs of `src`'s fields for `languages` (none for a language a
/// person translated).
#[allow(clippy::too_many_arguments)] // one source's jobs, named
fn source_jobs(
    kind: SubjectKind,
    project: ProjectId,
    src: &Source,
    languages: &[Lang],
    human: &[Lang],
    origin: Origin,
    requested_by: Option<UserId>,
) -> Vec<NewJob> {
    let mut out = Vec::new();
    for f in fields(kind, src) {
        let hash = translate::sha256_hex(&f.text);
        for target in languages.iter().filter(|l| !human.contains(l)) {
            let skipped =
                src.too_large || !matches!(translate::plan(&f.text, *target), Plan::Translate(_));
            out.push(NewJob {
                subject_kind: kind,
                subject_id: project.get(),
                project,
                field: f.field.clone(),      // clone: one job per language
                source_sha256: hash.clone(), // clone: as above
                target: *target,
                origin,
                input_class: src.class,
                skipped,
                requested_by,
            });
        }
    }
    out
}

/// Enqueue every field of the document at `path` (the backfill); the jobs
/// written or changed.
pub async fn enqueue_source(
    db: &Db,
    kind: SubjectKind,
    project: ProjectId,
    path: &str,
    languages: &[Lang],
) -> Result<usize, ForgeError> {
    let Some(src) = source_at(db, project, path).await? else {
        return Ok(0);
    };
    let human = match id_of(kind, &src) {
        Some(id) => human_languages(db, project, id).await?,
        None if kind == SubjectKind::Document => return Ok(0),
        None => Vec::new(),
    };
    let mut written = 0;
    for job in source_jobs(
        kind,
        project,
        &src,
        languages,
        &human,
        Origin::Backfill,
        None,
    ) {
        if enqueue(db, &job).await? {
            written += 1;
        }
    }
    Ok(written)
}

/// A person's request for one wiki page or document (module docs of the
/// parent: one transaction, the per-person allowance).
pub async fn request_source(
    db: &Db,
    kind: SubjectKind,
    project: ProjectId,
    src: &Source,
    languages: &[Lang],
    user: UserId,
    max_per_minute: i64,
) -> Result<Requested, ForgeError> {
    let human = match id_of(kind, src) {
        Some(id) => human_languages(db, project, id).await?,
        None => Vec::new(),
    };
    let jobs = source_jobs(
        kind,
        project,
        src,
        languages,
        &human,
        Origin::OnDemand,
        Some(user),
    );
    request_jobs(db, &jobs, user, max_per_minute).await
}

/// The jobs of `fields` of a subject for `target` (the reader's view).
pub async fn jobs_of_fields(
    db: &Db,
    kind: SubjectKind,
    subject_id: i64,
    target: Lang,
    fields: &[String],
) -> Result<Vec<Job>, ForgeError> {
    const QUERY: &str = "llm.translate_jobs_of_fields";
    if fields.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<super::JobRow> = db
        .within(QUERY, async {
            sqlx::query_as(&format!(
                "SELECT {} FROM forge.translation_jobs \
                 WHERE subject_kind = $1 AND subject_id = $2 AND target_lang = $3 \
                   AND field = ANY($4) ORDER BY id",
                super::JOB_COLUMNS
            ))
            .bind(kind.as_str())
            .bind(subject_id)
            .bind(target.as_str())
            .bind(fields)
            .fetch_all(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    rows.into_iter().map(super::job).collect()
}

/// The text and class of a wiki or document job's field now (the worker;
/// `None`: gone — the page or section is no longer at the tip, or a
/// person's translation into the job's language now wins). A source too
/// large to translate answers an empty text (the worker then marks the job
/// `skipped`).
pub async fn job_text(db: &Db, job: &Job) -> Result<Option<(String, InputClass)>, ForgeError> {
    let (src, wanted) = match job.subject_kind {
        SubjectKind::WikiPage => {
            let Some(path) = job.field.strip_prefix("page:") else {
                return Ok(None);
            };
            let Some(src) = source_at(db, job.project, path).await? else {
                return Ok(None);
            };
            (src, job.field.clone()) // clone: compared below
        }
        SubjectKind::Document => {
            let Some((id, _)) = parse_doc_field(&job.field) else {
                return Ok(None);
            };
            let Some(src) = source_of_id(db, job.project, id).await? else {
                return Ok(None);
            };
            (src, job.field.clone()) // clone: as above
        }
        SubjectKind::MergeRequest => return Ok(None),
    };
    if let Some(id) = id_of(job.subject_kind, &src) {
        if human_languages(db, job.project, id)
            .await?
            .contains(&job.target)
        {
            return Ok(None);
        }
    }
    if src.too_large {
        return Ok(Some((String::new(), src.class)));
    }
    Ok(fields(job.subject_kind, &src)
        .into_iter()
        .find(|f| f.field == wanted)
        .map(|f| (f.text, src.class)))
}

/// A document row the backfill enqueues.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillDoc {
    pub kind: SubjectKind,
    pub project: ProjectId,
    pub path: String,
    /// The row's `indexed_at` seen (UTC, microseconds).
    pub indexed_at: String,
}

/// Original document rows of live projects indexed after the backfill
/// last saw them, oldest first, at most `limit` (≤ [`MAX_DUE`]).
pub async fn backfill_documents(db: &Db, limit: i64) -> Result<Vec<BackfillDoc>, ForgeError> {
    const QUERY: &str = "llm.translate_backfill_docs";
    let rows: Vec<(i64, String, bool, String)> = db
        .within(QUERY, async {
            sqlx::query_as(
                "SELECT e.project_id, e.source_key, w.wiki_project_id IS NOT NULL, \
                   to_char(e.indexed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') \
                 FROM forge.search_entries e \
                   JOIN forge.projects p ON p.id = e.project_id AND p.deleted_at IS NULL \
                   LEFT JOIN forge.project_wikis w ON w.wiki_project_id = e.project_id \
                   LEFT JOIN forge.translation_sources s ON s.project_id = e.project_id \
                     AND s.source_key = e.source_key \
                     AND s.subject_kind = CASE WHEN w.wiki_project_id IS NULL \
                                               THEN 'document' ELSE 'wiki_page' END \
                 WHERE e.source_kind = 'document' \
                   AND e.source_key ~ '\\.md$' AND e.source_key !~ '\\.(ja|en|id)\\.md$' \
                   AND char_length(e.source_key) <= $2 \
                   AND (s.seen_indexed_at IS NULL OR e.indexed_at > s.seen_indexed_at) \
                 ORDER BY e.indexed_at, e.id LIMIT $1",
            )
            .bind(limit.clamp(1, MAX_DUE))
            .bind(i32::try_from(MAX_PATH_CHARS).unwrap_or(590))
            .fetch_all(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    Ok(rows
        .into_iter()
        .map(|(project, path, wiki, indexed_at)| BackfillDoc {
            kind: if wiki {
                SubjectKind::WikiPage
            } else {
                SubjectKind::Document
            },
            project: ProjectId::new(project),
            path,
            indexed_at,
        })
        .collect())
}

/// The backfill enqueued `doc` as it was indexed then.
pub async fn mark_seen(db: &Db, doc: &BackfillDoc) -> Result<(), ForgeError> {
    const QUERY: &str = "llm.translate_mark_seen";
    db.within(QUERY, async {
        sqlx::query(
            "INSERT INTO forge.translation_sources (subject_kind, project_id, source_key, \
               seen_indexed_at) VALUES ($1, $2, $3, $4::timestamptz) \
             ON CONFLICT ON CONSTRAINT translation_sources_one DO UPDATE SET \
               seen_indexed_at = EXCLUDED.seen_indexed_at, updated_at = now()",
        )
        .bind(doc.kind.as_str())
        .bind(doc.project.get())
        .bind(&doc.path)
        .bind(&doc.indexed_at)
        .execute(db.write_pool())
        .await
        .map_err(|e| query_error(QUERY, e))
    })
    .await
    .map(drop)
}

#[cfg(test)]
#[path = "translate_docs_tests.rs"]
mod tests;
