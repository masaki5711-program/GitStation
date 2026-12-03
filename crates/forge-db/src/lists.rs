//! Keyset page scans for the API lists (M1 phase 8b MR7b): forge-db's
//! [`forge_core::ProjectPageLoader`] and [`forge_core::GroupPageLoader`],
//! implemented on [`Db`].
//!
//! **One statement per page, whatever the rows.** [`project_page`] runs
//! [`PROJECT_PAGE_SQL`] and [`group_page`] runs [`GROUP_PAGE_SQL`] exactly
//! once on the read pool under [`Db::within`]. The statement returns every
//! project (group) with an id above `$1`, in id order, at most `$4` — the
//! visible and the invisible alike. **Nothing here filters by visibility**
//! (plan option L1): each row carries the viewer's raw authorization inputs
//! (visibility, pending deletion, the effective role over the parent
//! chain) and forge-web decides it with `authorize()`.
//!
//! Each row is the single-object loader's row: the role comes from the role
//! loaders' chain (`roles::chain_cte!` shape, `roles::chain_role_columns!`,
//! `roles::fold_chain`), anchored at every scanned namespace at once, and a
//! project row is read by [`crate::resolve::interpret_project`] — the same
//! columns as `PROJECT_ACCESS_SQL`, so a listed project and
//! `GET /api/v1/projects/{id}` cannot disagree.

use forge_core::namespace_resolver::LookupFuture;
use forge_core::{
    GroupId, GroupListing, GroupSight, NamespaceId, NamespacePath, ProjectId, ProjectRecord,
    UserId, Visibility,
};

use forge_errors::{ErrorCode, ForgeError};

use crate::resolve::{
    bounded, interpret_project, invalid, parse_rule, ChainRoles, ProjectAccessRow,
};
use crate::roles::{
    chain_private_agg, chain_private_column, chain_role_columns, viewer_above_cte, CAP,
};
use crate::{read_query_error, Db};

/// The largest page a caller may scan in one statement (forge-web asks for
/// its scan budget plus one).
pub const MAX_PAGE_ROWS: u32 = 10_000;

/// The scan of one page of `$table` (`forge.projects` / `forge.groups`)
/// whose namespaces are of `$kind`: `page` (the ids above `$1`, in order,
/// at most `$4`), the parent chain of every scanned namespace capped at
/// `$3` steps (`anchor` = the scanned id), the viewer's (`$2`) role at
/// each step, and `agg` (one row per anchor: steps, roles, the path rebuilt
/// from the segments, top first). The caller's `SELECT` joins the rest.
macro_rules! page_scan {
    ($table:literal, $kind:literal) => {
        page_scan!(
            @page [
                "page AS (SELECT id FROM ",
                $table,
                " WHERE id > $1 ORDER BY id LIMIT $4), "
            ],
            $kind
        )
    };
    (@page [$($page:tt)*], $kind:literal) => {
        concat!(
            "WITH RECURSIVE ",
            $($page)*,
            "chain (anchor, id, parent_id, kind, owner_id, segment, step, anchor_kind) AS ( \
                 SELECT pg.id, n.id, n.parent_id, n.kind, n.owner_id, n.segment, 1, n.kind \
                 FROM page pg JOIN forge.namespaces n ON n.kind = '",
            $kind,
            "' AND n.owner_id = pg.id \
                 UNION ALL \
                 SELECT c.anchor, n.id, n.parent_id, n.kind, n.owner_id, n.segment, c.step + 1, \
                   c.anchor_kind \
                 FROM forge.namespaces n JOIN chain c ON n.id = c.parent_id \
                 WHERE c.step < $3), \
               steps AS (SELECT c.anchor, c.segment, c.parent_id AS up, ",
            chain_role_columns!(),
            ", ",
            chain_private_column!(),
            " FROM chain c), \
               agg AS (SELECT anchor, array_agg(step ORDER BY step) AS steps, \
                 array_agg(truncated ORDER BY step) AS truncs, \
                 array_agg(role ORDER BY step) AS roles, ",
            chain_private_agg!(),
            ", string_agg(segment, '/' ORDER BY step DESC) AS rebuilt, \
                 coalesce(bool_or(truncated), false) AS truncated, \
                 coalesce(bool_or(up IS NULL), false) AS reaches_top \
                 FROM steps GROUP BY anchor) "
        )
    };
}

/// The columns of `PROJECT_ACCESS_SQL` for every row of `page` (with
/// `agg`, from [`page_scan!`]), in id order.
macro_rules! project_page_select {
    () => {
        "SELECT p.id AS project_id, p.visibility, p.deleted_at IS NOT NULL AS pending_deletion, \
           a.steps, a.truncs, a.roles, a.chain_private, \
           n.id AS namespace_id, n.full_path, \
           (NOT a.truncated AND a.reaches_top AND a.rebuilt = n.full_path) AS confirmed, \
           p.display_name, p.description, p.created_by, r.id AS repository_id, r.state AS repository_state, \
           (SELECT w.project_id FROM forge.project_wikis w JOIN forge.projects o ON o.id = w.project_id AND o.deleted_at IS NULL WHERE w.wiki_project_id = p.id) AS wiki_of, \
           to_char(p.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS created_at \
         FROM page pg JOIN forge.projects p ON p.id = pg.id \
         LEFT JOIN agg a ON a.anchor = p.id \
         LEFT JOIN forge.namespaces n ON n.kind = 'project' AND n.owner_id = p.id \
         LEFT JOIN forge.repositories r ON r.project_id = p.id \
         ORDER BY p.id"
    };
}

/// `$1` the last id of the previous page (0 = from the start), `$2` the
/// viewer, `$3` the chain cap, `$4` the most rows: the columns of
/// `PROJECT_ACCESS_SQL`, one row per scanned project, in id order.
pub(crate) const PROJECT_PAGE_SQL: &str = concat!(
    page_scan!("forge.projects", "project"),
    project_page_select!()
);

/// As [`PROJECT_PAGE_SQL`], scanning only the projects `$5` created
/// (`projects.created_by = $5`, plan 15 MR5 `?created_by=me`): the page
/// walks the partial index `projects_created_by (created_by, id)` in id
/// order instead of every project. It narrows the scan only: every row is
/// still decided with `authorize()` in forge-web.
pub(crate) const PROJECT_CREATED_PAGE_SQL: &str = concat!(
    page_scan!(
        @page ["page AS (SELECT id FROM forge.projects \
                 WHERE created_by = $5 AND id > $1 ORDER BY id LIMIT $4), "],
        "project"
    ),
    project_page_select!()
);

/// The repository search (M3 X3, `GET /api/v1/repositories?q=`): `$1` the
/// `LIKE` pattern (lowercase, escaped with `\`), `$2` the viewer, `$3` the
/// chain cap, `$4` the most rows, `$5` the last path of the previous page
/// (`''`: from the start; paths are unique). The live projects whose full path or
/// display name contains the text (ASCII case folded), by path; the
/// columns of [`PROJECT_PAGE_SQL`]. Nothing here filters by visibility:
/// forge-web decides every row with `authorize()`.
pub(crate) const PROJECT_SEARCH_SQL: &str = concat!(
    page_scan!(
        @page ["page AS (SELECT p.id FROM forge.projects p \
                 JOIN forge.namespaces n ON n.kind = 'project' AND n.owner_id = p.id \
                 WHERE p.deleted_at IS NULL AND n.full_path > $5 \
                   AND (lower(n.full_path) LIKE $1 ESCAPE '\\' \
                        OR lower(p.display_name) LIKE $1 ESCAPE '\\') \
                 ORDER BY n.full_path, p.id LIMIT $4), "],
        "project"
    ),
    "SELECT p.id AS project_id, p.visibility, p.deleted_at IS NOT NULL AS pending_deletion, \
       a.steps, a.truncs, a.roles, a.chain_private, \
       n.id AS namespace_id, n.full_path, \
       (NOT a.truncated AND a.reaches_top AND a.rebuilt = n.full_path) AS confirmed, \
       p.display_name, p.description, p.created_by, r.id AS repository_id, r.state AS repository_state, \
       (SELECT w.project_id FROM forge.project_wikis w JOIN forge.projects o ON o.id = w.project_id AND o.deleted_at IS NULL WHERE w.wiki_project_id = p.id) AS wiki_of, \
       to_char(p.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS created_at \
     FROM page pg JOIN forge.projects p ON p.id = pg.id \
     LEFT JOIN agg a ON a.anchor = p.id \
     LEFT JOIN forge.namespaces n ON n.kind = 'project' AND n.owner_id = p.id \
     LEFT JOIN forge.repositories r ON r.project_id = p.id \
     ORDER BY n.full_path, p.id"
);

/// The projects of the ids `$1` (a `bigint[]`; duplicates and missing ids
/// are dropped), with the viewer's (`$2`) access facts over a chain capped
/// at `$3` steps: the columns of [`PROJECT_PAGE_SQL`], newest project
/// first. One statement for many projects (plan 15 MR 8: the activity
/// list's involved projects, review MEDIUM "N+1").
pub(crate) const PROJECT_IDS_SQL: &str = concat!(
    page_scan!(
        @page ["page AS (SELECT DISTINCT x AS id FROM unnest($1::bigint[]) AS x), "],
        "project"
    ),
    "SELECT p.id AS project_id, p.visibility, p.deleted_at IS NOT NULL AS pending_deletion,        a.steps, a.truncs, a.roles, a.chain_private,        n.id AS namespace_id, n.full_path,        (NOT a.truncated AND a.reaches_top AND a.rebuilt = n.full_path) AS confirmed,        p.display_name, p.description, p.created_by, r.id AS repository_id, r.state AS repository_state,        (SELECT w.project_id FROM forge.project_wikis w JOIN forge.projects o ON o.id = w.project_id AND o.deleted_at IS NULL WHERE w.wiki_project_id = p.id) AS wiki_of,        to_char(p.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS created_at      FROM page pg JOIN forge.projects p ON p.id = pg.id      LEFT JOIN agg a ON a.anchor = p.id      LEFT JOIN forge.namespaces n ON n.kind = 'project' AND n.owner_id = p.id      LEFT JOIN forge.repositories r ON r.project_id = p.id      ORDER BY p.id DESC"
);

/// The most ids [`project_records`] reads in one statement.
pub const MAX_RECORD_IDS: usize = 2_000;

/// The projects of `ids` that exist, newest first, each with `viewer`'s
/// access facts — visible or not (the caller decides each with
/// `authorize()`): one [`PROJECT_IDS_SQL`] round trip on the read pool,
/// each row read as `resolve::load_project` reads its row. More than
/// [`MAX_RECORD_IDS`] ids is a programming error (`FG-SYS-0001
/// reason=too_many_project_ids`).
pub async fn project_records(
    db: &Db,
    ids: &[ProjectId],
    viewer: UserId,
) -> Result<Vec<ProjectRecord>, ForgeError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    if ids.len() > MAX_RECORD_IDS {
        return Err(ForgeError::new(ErrorCode::Internal)
            .with_context("reason", "too_many_project_ids")
            .with_context("ids", ids.len()));
    }
    let raw: Vec<i64> = ids.iter().map(|p| p.get()).collect();
    let rows: Vec<ProjectAccessRow> = db
        .within("projects.by_ids", async {
            sqlx::query_as(PROJECT_IDS_SQL)
                .bind(raw)
                .bind(viewer.get())
                .bind(CAP)
                .fetch_all(db.pool().executor())
                .await
                .map_err(|e| read_query_error("projects.by_ids", e))
        })
        .await?;
    records(rows, viewer)
}

/// The longest search text (characters).
pub const MAX_SEARCH_CHARS: usize = 100;

/// The `LIKE` pattern of `q`: lowercase (ASCII), `%`, `_` and `\` escaped.
fn like_pattern(q: &str) -> String {
    let mut out = String::with_capacity(q.len() + 2);
    out.push('%');
    for c in q.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c.to_ascii_lowercase());
    }
    out.push('%');
    out
}

/// The repository search's candidates for `viewer` (M3 X3): at most
/// `max_rows` live projects after path `after` (a page: the caller scans
/// on until enough are allowed) whose path or name contains `q`, by path, each
/// with `viewer`'s access facts (read as [`project_page`] reads its rows).
/// `q` must be 1..=[`MAX_SEARCH_CHARS`] characters without control
/// characters (`FG-WEB-0006 param=q` otherwise). One statement on the read
/// pool under [`Db::within`].
pub async fn project_search(
    db: &Db,
    viewer: UserId,
    q: &str,
    after: Option<&str>,
    max_rows: u32,
) -> Result<Vec<ProjectRecord>, ForgeError> {
    let chars = q.chars().count();
    if chars == 0 || chars > MAX_SEARCH_CHARS || q.chars().any(char::is_control) {
        return Err(ForgeError::new(ErrorCode::RequestInvalid)
            .with_context("reason", "param_invalid")
            .with_context("param", "q")
            .with_context("rule", "length_or_control"));
    }
    let limit = rows_param(max_rows)?;
    let pattern = like_pattern(q);
    let rows: Vec<ProjectAccessRow> = db
        .within("projects.search", async {
            sqlx::query_as(PROJECT_SEARCH_SQL)
                .bind(&pattern)
                .bind(viewer.get())
                .bind(CAP)
                .bind(limit)
                .bind(after.unwrap_or(""))
                .fetch_all(db.pool().executor())
                .await
                .map_err(|e| read_query_error("projects.search", e))
        })
        .await?;
    records(rows, viewer)
}

/// The rows of a project scan read as `resolve::load_project` reads its
/// row.
fn records(rows: Vec<ProjectAccessRow>, viewer: UserId) -> Result<Vec<ProjectRecord>, ForgeError> {
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        // The scan joins projects: every row has its id.
        let id = row.project_id().ok_or_else(|| {
            ForgeError::new(ErrorCode::Internal).with_context("reason", "page_row_without_id")
        })?;
        let project = ProjectId::new(id);
        match interpret_project(row, project, Some(viewer))? {
            Some(record) => records.push(record),
            None => {
                return Err(ForgeError::new(ErrorCode::Internal)
                    .with_context("reason", "page_row_without_project")
                    .with_context("project_id", id))
            }
        }
    }
    Ok(records)
}

/// As [`PROJECT_PAGE_SQL`], for groups: the group's row, its namespace and
/// the viewer's chain, its stored visibility and (plan 15 MR 3) whether the
/// viewer holds a role strictly below it (`roles::viewer_above_cte!`: the
/// viewer's memberships walked upwards once per statement, not per row).
pub(crate) const GROUP_PAGE_SQL: &str = concat!(
    page_scan!("forge.groups", "group"),
    ", ",
    viewer_above_cte!(),
    " SELECT g.id AS group_id, a.steps, a.truncs, a.roles, a.chain_private, \
       n.id AS namespace_id, n.full_path, \
       (NOT a.truncated AND a.reaches_top AND a.rebuilt = n.full_path) AS confirmed, \
       g.display_name, g.description, g.visibility AS own_visibility, \
       EXISTS (SELECT 1 FROM above ab WHERE ab.parent_id = n.id) AS has_visible_descendant, \
       to_char(g.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS created_at \
     FROM page pg JOIN forge.groups g ON g.id = pg.id \
     LEFT JOIN agg a ON a.anchor = g.id \
     LEFT JOIN forge.namespaces n ON n.kind = 'group' AND n.owner_id = g.id \
     ORDER BY g.id"
);

/// One row of [`GROUP_PAGE_SQL`].
#[derive(Debug, sqlx::FromRow)]
struct GroupPageRow {
    group_id: i64,
    #[sqlx(flatten)]
    chain: ChainRoles,
    namespace_id: Option<i64>,
    full_path: Option<String>,
    confirmed: Option<bool>,
    display_name: String,
    description: String,
    created_at: String,
    own_visibility: String,
    has_visible_descendant: bool,
}

/// `$1`: the position after which the page starts (ids are positive).
fn after_param(after: Option<i64>) -> i64 {
    after.unwrap_or(0)
}

/// `max_rows` as `$4`: 1 ..= [`MAX_PAGE_ROWS`], else a programming error
/// (`FG-SYS-0001 reason=page_size_out_of_range`).
fn rows_param(max_rows: u32) -> Result<i64, ForgeError> {
    if max_rows == 0 || max_rows > MAX_PAGE_ROWS {
        return Err(ForgeError::new(ErrorCode::Internal)
            .with_context("reason", "page_size_out_of_range")
            .with_context("max_rows", max_rows));
    }
    Ok(i64::from(max_rows))
}

/// The projects after `after`, in id order, at most `max_rows`, with
/// `viewer`'s access facts — every project, visible or not: one
/// [`PROJECT_PAGE_SQL`] round trip on the read pool, or, with
/// `created_by`, one [`PROJECT_CREATED_PAGE_SQL`] round trip over only the
/// projects that user created. Each row is read as `resolve::load_project`
/// reads its row (the same `FG-DB-0021` reasons).
pub async fn project_page(
    db: &Db,
    after: Option<ProjectId>,
    viewer: UserId,
    created_by: Option<UserId>,
    max_rows: u32,
) -> Result<Vec<ProjectRecord>, ForgeError> {
    let limit = rows_param(max_rows)?;
    let rows: Vec<ProjectAccessRow> = db
        .within("projects.page", async {
            let sql = match created_by {
                None => PROJECT_PAGE_SQL,
                Some(_) => PROJECT_CREATED_PAGE_SQL,
            };
            let query = sqlx::query_as(sql)
                .bind(after_param(after.map(ProjectId::get)))
                .bind(viewer.get())
                .bind(CAP)
                .bind(limit);
            let query = match created_by {
                None => query,
                Some(creator) => query.bind(creator.get()),
            };
            query
                .fetch_all(db.pool().executor())
                .await
                .map_err(|e| read_query_error("projects.page", e))
        })
        .await?;
    records(rows, viewer)
}

/// As [`project_page`], for groups: one [`GROUP_PAGE_SQL`] round trip.
/// `FG-DB-0021` `group_without_namespace` / `group_path_unconfirmed` /
/// `stored_path_invalid`; `FG-DB-0018` for a broken chain.
pub async fn group_page(
    db: &Db,
    after: Option<GroupId>,
    viewer: UserId,
    max_rows: u32,
) -> Result<Vec<GroupListing>, ForgeError> {
    let limit = rows_param(max_rows)?;
    let rows: Vec<GroupPageRow> = db
        .within("groups.page", async {
            sqlx::query_as(GROUP_PAGE_SQL)
                .bind(after_param(after.map(GroupId::get)))
                .bind(viewer.get())
                .bind(CAP)
                .bind(limit)
                .fetch_all(db.pool().executor())
                .await
                .map_err(|e| read_query_error("groups.page", e))
        })
        .await?;
    rows.into_iter()
        .map(|row| interpret_group(row, viewer))
        .collect()
}

/// Read one [`GROUP_PAGE_SQL`] row. Pure (no statement).
fn interpret_group(row: GroupPageRow, viewer: UserId) -> Result<GroupListing, ForgeError> {
    let id = row.group_id;
    let (Some(namespace_id), Some(full_path)) = (row.namespace_id, row.full_path) else {
        return Err(invalid("group_without_namespace").with_context("group_id", id));
    };
    if row.chain.is_empty() {
        return Err(invalid("group_without_namespace").with_context("group_id", id));
    }
    let ceiling = row.chain.ceiling();
    let roles = row.chain.fold("group", id, Some(viewer))?;
    if row.confirmed != Some(true) {
        return Err(invalid("group_path_unconfirmed")
            .with_context("group_id", id)
            .with_context("namespace_id", namespace_id));
    }
    let own_visibility = Visibility::parse(&row.own_visibility).ok_or_else(|| {
        invalid("unknown_visibility")
            .with_context("group_id", id)
            .with_context("raw", bounded(&row.own_visibility))
    })?;
    let path = NamespacePath::parse(&full_path).map_err(|e| {
        invalid("stored_path_invalid")
            .with_context("group_id", id)
            .with_context("namespace_id", namespace_id)
            .with_context("rule", parse_rule(&e))
    })?;
    Ok(GroupListing {
        id: GroupId::new(id),
        viewer_role: roles.native,
        namespace_id: NamespaceId::new(namespace_id),
        path,
        display_name: row.display_name,
        description: row.description,
        created_at: row.created_at,
        own_visibility,
        sight: GroupSight {
            visibility: ceiling,
            descendant: row.has_visible_descendant,
        },
    })
}

/// Project pages for `GET /api/v1/projects`: exactly [`project_page`].
impl forge_core::ProjectPageLoader for Db {
    fn project_page<'a>(
        &'a self,
        after: Option<ProjectId>,
        viewer: UserId,
        created_by: Option<UserId>,
        max_rows: u32,
    ) -> LookupFuture<'a, Vec<ProjectRecord>> {
        Box::pin(project_page(self, after, viewer, created_by, max_rows))
    }
}

/// Group pages for `GET /api/v1/groups`: exactly [`group_page`].
impl forge_core::GroupPageLoader for Db {
    fn group_page<'a>(
        &'a self,
        after: Option<GroupId>,
        viewer: UserId,
        max_rows: u32,
    ) -> LookupFuture<'a, Vec<GroupListing>> {
        Box::pin(group_page(self, after, viewer, max_rows))
    }
}

#[cfg(test)]
#[path = "lists_tests.rs"]
mod tests;
