//! The people the PFS portal's user management grants GitStation, before
//! they ever sign in (ADR-0021 amendment 2026-12-02): one
//! [`MembersSync::run_once`] reads every page of
//! `GET {auth.directory.members_url}/api/v1/apps/{app_code}/members?page=N&pageSize=100`
//! of the PFS identity-api with the gitstation client's client-credentials
//! token, validates every item ([`parse_page`]) and only then hands the
//! whole list to `forge_db::identities::directory::provision`, which links
//! or creates the users by the sign-in's own rules. Any failed page writes
//! nothing; nothing is ever disabled or deleted.
//!
//! The identity-api's contract (its `ok()` envelope):
//! `{success: true, data: {items: [{sub, username, displayName,
//! email|null, staffId|null, enabled}]}, error: null, meta: {total, page,
//! pageSize}}`; pages start at 1.
//!
//! Failures, all `FG-AUTH-0032 DirectorySyncFailed` with `reason` (the
//! worker logs them, once per streak): `token` (with `detail` from
//! `FG-INT-0024`), `connect` / `connect_timeout` / `timeout` / `redirect` /
//! `request`, `status` (with `status`; 401 / 403 also forget the token),
//! `deadline` (the whole run took longer than its bound),
//! `invalid_body` (with `detail`, and `field` / `index` for an item —
//! never a value). Every one carries the `page`.
//!
//! Transport: forge-integ's registry transport (rustls with
//! `auth.directory.ca_file`'s roots only, no proxy, no redirect,
//! `auth.directory.timeout_ms` per page, at most 8 MiB read).

use std::collections::HashSet;
use std::sync::Arc;

use forge_core::portal::ServiceTokenSource;
use forge_core::RequestId;
use forge_db::change::{Actor, ChangeContext};
use forge_db::identities::directory::{self, DirectoryPerson, Provisioned};
use forge_db::identities::LinkPolicy;
use forge_db::Db;
use forge_errors::{ErrorCode, ForgeError};
use serde_json::{Map, Value};

use crate::org_master::{Fetched, MasterTransport, MAX_BODY_BYTES};

/// The size of a page asked for.
pub const PAGE_SIZE: u32 = 100;
/// The most people one run accepts (a larger `meta.total` is
/// `invalid_body detail=too_many`).
pub const MAX_MEMBERS: usize = 20_000;
/// The most pages one run reads.
pub const MAX_PAGES: u32 = 1 + (MAX_MEMBERS as u32) / 10;
const MAX_SUBJECT_CHARS: usize = 255;
const MAX_NAME_CHARS: usize = 1_000;
const MAX_EMAIL_CHARS: usize = 320;
const MAX_STAFF_ID_CHARS: usize = 64;

/// Why a page breaks the contract: a fixed detail, the field and the
/// item's index — never a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Invalid {
    pub detail: &'static str,
    pub field: Option<&'static str>,
    pub index: Option<usize>,
}

impl Invalid {
    fn of(detail: &'static str) -> Self {
        Self {
            detail,
            field: None,
            index: None,
        }
    }
}

/// One page as read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub people: Vec<DirectoryPerson>,
    /// `meta.total`.
    pub total: usize,
    /// `meta.pageSize`.
    pub page_size: usize,
}

fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{00AD}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

struct Item<'a> {
    map: &'a Map<String, Value>,
    index: usize,
}

impl Item<'_> {
    fn bad(&self, field: &'static str) -> Invalid {
        Invalid {
            detail: "field",
            field: Some(field),
            index: Some(self.index),
        }
    }

    /// A string of at most `max` characters without hidden characters;
    /// `nonempty` refuses `""`.
    fn text(&self, field: &'static str, max: usize, nonempty: bool) -> Result<String, Invalid> {
        match self.map.get(field) {
            Some(Value::String(s))
                if (!nonempty || !s.trim().is_empty())
                    && s.chars().count() <= max
                    && !s.chars().any(hidden) =>
            {
                Ok(s.clone()) // clone: the person owns it
            }
            _ => Err(self.bad(field)),
        }
    }

    /// Absent, `null` or `""` is `None`; otherwise as [`Item::text`].
    fn optional(&self, field: &'static str, max: usize) -> Result<Option<String>, Invalid> {
        match self.map.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
            Some(_) => self.text(field, max, true).map(Some),
        }
    }
}

fn count(meta: &Map<String, Value>, key: &str) -> Result<usize, Invalid> {
    meta.get(key)
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| Invalid::of("envelope"))
}

/// One 200 body, every field validated. `page` is the page asked for: the
/// answer must name it (`page_mismatch`).
pub fn parse_page(body: &[u8], page: u32) -> Result<Page, Invalid> {
    if body.len() > MAX_BODY_BYTES {
        return Err(Invalid::of("too_many"));
    }
    let doc: Value = serde_json::from_slice(body).map_err(|_| Invalid::of("envelope"))?;
    if doc.get("success") != Some(&Value::Bool(true)) {
        return Err(Invalid::of("envelope"));
    }
    let Some(Value::Array(items)) = doc.get("data").and_then(|d| d.get("items")) else {
        return Err(Invalid::of("envelope"));
    };
    let Some(Value::Object(meta)) = doc.get("meta") else {
        return Err(Invalid::of("envelope"));
    };
    let total = count(meta, "total")?;
    let page_size = count(meta, "pageSize")?;
    if count(meta, "page")? != page as usize {
        return Err(Invalid::of("page_mismatch"));
    }
    if total > MAX_MEMBERS || items.len() > MAX_MEMBERS {
        return Err(Invalid::of("too_many"));
    }
    if page_size == 0 || items.len() > page_size {
        return Err(Invalid::of("envelope"));
    }
    let mut people = Vec::with_capacity(items.len());
    let mut seen = HashSet::new();
    for (index, value) in items.iter().enumerate() {
        let map = value.as_object().ok_or(Invalid {
            detail: "item",
            field: None,
            index: Some(index),
        })?;
        let item = Item { map, index };
        let person = DirectoryPerson {
            subject: item.text("sub", MAX_SUBJECT_CHARS, true)?,
            username: item.text("username", MAX_SUBJECT_CHARS, true)?,
            display_name: item.text("displayName", MAX_NAME_CHARS, false)?,
            email: item.optional("email", MAX_EMAIL_CHARS)?,
            staff_id: item.optional("staffId", MAX_STAFF_ID_CHARS)?,
            enabled: map
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| item.bad("enabled"))?,
        };
        if !seen.insert(person.subject.clone()) {
            // clone: the set and the person both keep it
            return Err(Invalid {
                detail: "duplicate",
                field: Some("sub"),
                index: Some(index),
            });
        }
        people.push(person);
    }
    Ok(Page {
        people,
        total,
        page_size,
    })
}

/// The run's failure (`FG-AUTH-0032`) at `page`.
fn failed(reason: &'static str, page: u32) -> ForgeError {
    ForgeError::new(ErrorCode::DirectorySyncFailed)
        .with_context("event", "forge.auth.directory_sync_failed")
        .with_context("reason", reason)
        .with_context("page", page)
}

fn invalid(why: Invalid, page: u32) -> ForgeError {
    let mut e = failed("invalid_body", page).with_context("detail", why.detail);
    if let Some(field) = why.field {
        e = e.with_context("field", field);
    }
    if let Some(index) = why.index {
        e = e.with_context("index", index);
    }
    e
}

/// The worker task's work (ADR-0021 amendment 2026-12-02).
pub struct MembersSync {
    db: Db,
    /// `{members_url}/api/v1/apps/{app_code}/members` (no query).
    list_url: String,
    issuer: String,
    policy: LinkPolicy,
    deadline: std::time::Duration,
    tokens: Arc<dyn ServiceTokenSource>,
    transport: Arc<dyn MasterTransport>,
}

impl std::fmt::Debug for MembersSync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MembersSync")
            .field("list_url", &self.list_url)
            .finish_non_exhaustive()
    }
}

/// Where and as whom [`MembersSync`] reads and writes.
#[derive(Debug, Clone, Copy)]
pub struct MembersSource<'a> {
    /// `auth.directory.members_url` (validated: no query).
    pub members_url: &'a str,
    /// `auth.directory.app_code` or `auth.oidc.client_id`
    /// (`[A-Za-z0-9._-]{1,64}`, validated).
    pub app_code: &'a str,
    /// `auth.oidc.issuer`: the identities' issuer.
    pub issuer: &'a str,
    /// The sign-in's link policy (`EmployeeNumberOnly`).
    pub policy: LinkPolicy,
    /// The whole run's bound (the worker passes the interval).
    pub deadline: std::time::Duration,
}

impl MembersSync {
    pub fn new(
        db: &Db,
        source: MembersSource<'_>,
        tokens: Arc<dyn ServiceTokenSource>,
        transport: Arc<dyn MasterTransport>,
    ) -> Self {
        let base = source.members_url.trim_end_matches('/');
        Self {
            db: db.clone(), // clone: a pool handle
            list_url: format!("{base}/api/v1/apps/{}/members", source.app_code),
            issuer: source.issuer.to_owned(),
            policy: source.policy,
            deadline: source.deadline,
            tokens,
            transport,
        }
    }

    async fn fetch(&self, page: u32) -> Result<Page, ForgeError> {
        let token = self.tokens.service_token().await.map_err(|e| {
            let detail = e
                .context()
                .iter()
                .find(|(k, _)| *k == "reason")
                .map_or_else(|| "none".to_owned(), |(_, v)| v.clone()); // clone: logged
            failed("token", page).with_context("detail", detail)
        })?;
        let url = format!("{}?page={page}&pageSize={PAGE_SIZE}", self.list_url);
        match self.transport.get(&url, token.expose()).await {
            Fetched::Body(body) => parse_page(&body, page).map_err(|why| invalid(why, page)),
            Fetched::Status(status) => {
                if matches!(status, 401 | 403) {
                    self.tokens.forget();
                }
                Err(failed("status", page).with_context("status", status))
            }
            Fetched::Failed(reason) => Err(failed(reason, page)),
        }
    }

    /// Every page, in order, de-duplicated by subject (a person who moved
    /// between two pages while they were read counts once). Any failure
    /// returns it and nothing of the list.
    pub async fn fetch_all(&self) -> Result<Vec<DirectoryPerson>, ForgeError> {
        let mut people: Vec<DirectoryPerson> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut page = 1;
        loop {
            if page > MAX_PAGES {
                return Err(invalid(Invalid::of("too_many"), page));
            }
            let got = self.fetch(page).await?;
            let read = got.people.len();
            for person in got.people {
                if seen.insert(person.subject.clone()) {
                    // clone: the set and the list both keep it
                    people.push(person);
                }
            }
            if people.len() > MAX_MEMBERS {
                return Err(invalid(Invalid::of("too_many"), page));
            }
            if read == 0 || read < got.page_size || page as usize * got.page_size >= got.total {
                return Ok(people);
            }
            page += 1;
        }
    }

    /// Read the whole list, then link or create the people (see the module
    /// documentation). A failed read writes nothing and is returned for the
    /// caller to log; the database's own failures keep their codes.
    ///
    /// The whole run (every page and every person) is bounded by the
    /// source's `deadline` (`FG-AUTH-0032 reason=deadline`): a cancelled
    /// run rolls back the change in flight; people already committed stay
    /// and the next run (idempotent) goes on from there. `Ok(None)`: another
    /// worker holds the sync's lock (nothing done).
    pub async fn run_once(
        &self,
        request_id: &RequestId,
    ) -> Result<Option<Provisioned>, ForgeError> {
        let run = async {
            let people = self.fetch_all().await?;
            let ctx = ChangeContext::new(Actor::System, request_id.clone()); // clone: the context owns it
            directory::provision(&self.db, &ctx, &self.issuer, &people, self.policy).await
        };
        match tokio::time::timeout(self.deadline, run).await {
            Ok(done) => done,
            Err(_) => Err(ForgeError::new(ErrorCode::DirectorySyncFailed)
                .with_context("event", "forge.auth.directory_sync_failed")
                .with_context("reason", "deadline")
                .with_context("deadline_ms", self.deadline.as_millis())),
        }
    }
}

#[cfg(test)]
#[path = "portal_members_tests.rs"]
mod tests;
