//! The builder without a project and a person's agent models (plan 16
//! §10.2, §11.3 P2, ADR-0032 Amendment 2026-12-07 P2).
//!
//! - A model's *source* is what the builder screen holds: a base
//!   (`{"base": "slug@version", "overrides": {slot: require|null},
//!   "additions": [require…]}`, resolved with forge-agent's
//!   [`forge_agent::resolve_base`] against the published stable versions)
//!   or an explicit pinned selection (`{"selection": [{"slug",
//!   "version"}…]}`). [`ModelSource::parse`] checks its shape.
//! - [`Marketplace::build_model`] compiles a pinned selection for no
//!   project (`forge_agent::NO_PROJECT`: the lock names none) with the same
//!   verification as a project's build — every part's digest, signature,
//!   tier and the registered keys — and [`ModelBuild::zip`] is its
//!   deterministic ZIP (`forge_agent::export_zip`).
//! - A saved version keeps the source, the pinned selection and the lock
//!   digest (`forge_db::agent_models`); its ZIP and its apply rebuild the
//!   same pinned selection (the same bytes while the versions stay
//!   published). Apply is the project builder's own Dry-Run and merge
//!   request on that selection ([`Marketplace::plan_build`]).

use std::collections::BTreeMap;

use forge_agent::{
    compile, export_zip, resolve_base, BaseBuild, BaseSource, BaseSpec, CompileInput, Compiled,
    Kind, Slot, SourcePart, Tier, MAX_BASE_SLOTS, MAX_SELECTED_PARTS, NO_PROJECT,
};
use forge_auth::{Action, AgentModelCtx, Authorized, InstanceCtx};
use forge_core::UserId;
use forge_db::agent_builder as builds;
use forge_db::agent_models::{self as db, NewModelVersion};
use forge_errors::{ErrorCode, ForgeError};

use crate::builder::{check_selection, server_ring, unresolved};
use crate::{
    bounded, caller, change_context, problems_error, require, Marketplace, MarketplaceRequest,
    PlannedPart, Selected,
};

pub use forge_db::agent_models::{StoredModel, StoredModelVersion};

/// Most characters of one `require` (`slug@range`) or slot name.
const MAX_REQUIRE: usize = 200;

/// The builder's input (module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelSource {
    Base {
        /// `slug@version` of a published base.
        base: String,
        overrides: BTreeMap<String, Option<String>>,
        additions: Vec<String>,
    },
    Pinned(Vec<(String, String)>),
}

fn source_invalid(reason: &'static str) -> ForgeError {
    ForgeError::new(ErrorCode::SelectionUnresolved).with_context("reason", reason)
}

fn short_text(v: &serde_json::Value) -> Option<&str> {
    v.as_str()
        .filter(|s| !s.is_empty() && s.chars().count() <= MAX_REQUIRE)
        .filter(|s| !s.chars().any(char::is_control))
}

impl ModelSource {
    /// Check the shape of a source (`FG-AGENT-0008 reason=source_invalid`
    /// and friends); the parts themselves are resolved by the build.
    pub fn parse(v: &serde_json::Value) -> Result<Self, ForgeError> {
        let Some(o) = v.as_object() else {
            return Err(source_invalid("source_invalid"));
        };
        if o.keys()
            .any(|k| !matches!(k.as_str(), "base" | "overrides" | "additions" | "selection"))
        {
            return Err(source_invalid("source_invalid"));
        }
        match (o.get("base"), o.get("selection")) {
            (Some(base), None) => {
                let base = short_text(base).ok_or_else(|| source_invalid("base_invalid"))?;
                let mut overrides = BTreeMap::new();
                if let Some(ov) = o.get("overrides") {
                    let ov = ov
                        .as_object()
                        .filter(|m| m.len() <= MAX_BASE_SLOTS)
                        .ok_or_else(|| source_invalid("overrides_invalid"))?;
                    for (slot, choice) in ov {
                        if slot.is_empty() || slot.chars().count() > MAX_REQUIRE {
                            return Err(source_invalid("overrides_invalid"));
                        }
                        let choice = if choice.is_null() {
                            None
                        } else {
                            Some(
                                short_text(choice)
                                    .ok_or_else(|| source_invalid("overrides_invalid"))?
                                    .to_owned(),
                            )
                        };
                        overrides.insert(slot.clone(), choice); // clone: the source owns it
                    }
                }
                let mut additions = Vec::new();
                if let Some(add) = o.get("additions") {
                    let add = add
                        .as_array()
                        .filter(|a| a.len() <= MAX_SELECTED_PARTS)
                        .ok_or_else(|| source_invalid("additions_invalid"))?;
                    for a in add {
                        additions.push(
                            short_text(a)
                                .ok_or_else(|| source_invalid("additions_invalid"))?
                                .to_owned(),
                        );
                    }
                }
                Ok(Self::Base {
                    base: base.to_owned(),
                    overrides,
                    additions,
                })
            }
            (None, Some(sel)) => {
                if o.contains_key("overrides") || o.contains_key("additions") {
                    return Err(source_invalid("source_invalid"));
                }
                let sel = sel
                    .as_array()
                    .filter(|a| !a.is_empty() && a.len() <= MAX_SELECTED_PARTS)
                    .ok_or_else(|| source_invalid("selection_invalid"))?;
                let mut pinned = Vec::with_capacity(sel.len());
                for s in sel {
                    let pair = s.as_object().filter(|m| m.len() == 2).and_then(|m| {
                        Some((short_text(m.get("slug")?)?, short_text(m.get("version")?)?))
                    });
                    let Some((slug, version)) = pair else {
                        return Err(source_invalid("selection_invalid"));
                    };
                    pinned.push((slug.to_owned(), version.to_owned()));
                }
                Ok(Self::Pinned(pinned))
            }
            _ => Err(source_invalid("source_invalid")),
        }
    }
}

/// A build for no project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelBuild {
    /// The pinned selection it was built from.
    pub selection: Vec<Selected>,
    pub compiled: Compiled,
    pub parts: Vec<PlannedPart>,
}

impl ModelBuild {
    /// The selection as stored (`[{slug, version, selected_by, reason}]`).
    pub fn selection_json(&self) -> serde_json::Value {
        selection_json(&self.selection)
    }

    /// The build pins a community (unreviewed) part (its lock says so; a
    /// lock that does not parse counts as one: the save then re-reads the
    /// policy under its lock).
    pub fn has_community(&self) -> bool {
        forge_agent::Lock::parse(&self.compiled.lock).map_or(true, |l| {
            l.parts
                .iter()
                .any(|p| p.tier.as_deref() == Some(forge_agent::Tier::Community.as_str()))
        })
    }

    /// The deterministic ZIP of the build (`forge_agent::export_zip`).
    pub fn zip(&self) -> Result<Vec<u8>, ForgeError> {
        export_zip(&self.compiled).map_err(|p| problems_error(&[p]))
    }
}

fn selection_json(selection: &[Selected]) -> serde_json::Value {
    serde_json::Value::Array(
        selection
            .iter()
            .map(|s| {
                serde_json::json!({
                    "slug": s.slug, "version": s.version,
                    "selected_by": s.selected_by, "reason": s.reason,
                })
            })
            .collect(),
    )
}

/// A stored selection back to the builder's (a row the server wrote; a
/// shape it never writes is `FG-SYS-0001`).
pub fn stored_selection(v: &serde_json::Value) -> Result<Vec<Selected>, ForgeError> {
    let bad =
        || ForgeError::new(ErrorCode::Internal).with_context("reason", "stored_selection_invalid");
    let arr = v.as_array().ok_or_else(bad)?;
    arr.iter()
        .map(|s| {
            let text = |k: &str| s.get(k).and_then(serde_json::Value::as_str);
            Ok(Selected {
                slug: text("slug").ok_or_else(bad)?.to_owned(),
                version: text("version").ok_or_else(bad)?.to_owned(),
                selected_by: text("selected_by").ok_or_else(bad)?.to_owned(),
                reason: text("reason").map(str::to_owned),
            })
        })
        .collect()
}

/// A base's own fields from its stored manifest (`manifest_json`); a base
/// published before they were stored is `FG-AGENT-0008
/// reason=base_spec_missing` (it must be published again).
fn stored_base_spec(m: &serde_json::Value, label: &str) -> Result<BaseSpec, ForgeError> {
    let missing = || unresolved("base_spec_missing", label);
    let strings = |k: &str| -> Option<Vec<String>> {
        m.get(k)?
            .as_array()?
            .iter()
            .map(|s| s.as_str().map(str::to_owned))
            .collect()
    };
    let adapter = m
        .get("adapter")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(missing)?
        .to_owned();
    let parts = strings("parts").ok_or_else(missing)?;
    let slots = m
        .get("slots")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(missing)?
        .iter()
        .map(|s| {
            Some(Slot {
                name: s.get("name")?.as_str()?.to_owned(),
                kind: Kind::parse(s.get("kind")?.as_str()?)?,
                default: match s.get("default").filter(|d| !d.is_null()) {
                    None => None,
                    Some(d) => Some(d.as_str()?.to_owned()),
                },
                optional: s.get("optional")?.as_bool()?,
            })
        })
        .collect::<Option<Vec<Slot>>>()
        .ok_or_else(missing)?;
    Ok(BaseSpec {
        adapter,
        parts,
        slots,
    })
}

/// A version row as a source part without its files (what
/// `resolve_base` chooses among; the files are read for the chosen ones).
fn listed(v: &forge_db::agent_marketplace::StoredVersion) -> Option<SourcePart> {
    Some(SourcePart {
        slug: v.slug.clone(),       // clone: the part owns it
        kind: v.kind.clone(),       // clone: as above
        version: v.version.clone(), // clone: as above
        requires: Vec::new(),
        capabilities: Vec::new(),
        digest: v.digest.clone(),       // clone: as above
        key_id: v.key_id.clone(),       // clone: as above
        signature: v.signature.clone(), // clone: as above
        files: Vec::new(),
        selected_by: String::new(),
        reason: None,
        tier: Tier::parse(&v.tier)?,
    })
}

/// What a saved model or version is (the route's answer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedModel {
    pub model_id: i64,
    pub version: i32,
    pub lock_digest: String,
}

/// A model name: 1..=100 characters, no control character, no leading or
/// trailing space.
pub fn valid_model_name(name: &str) -> bool {
    db::valid_name(name)
}

impl Marketplace {
    /// The pinned selection of `source` (module docs). Errors: the base
    /// (`FG-AGENT-0008 base_not_found` / `not_a_base` /
    /// `base_spec_missing`, `FG-AGENT-0006` revoked), its signature
    /// (`FG-AGENT-0002` / `-0003`), a slot or range that does not resolve
    /// (`FG-AGENT-0008`), the database.
    pub async fn resolve_model(&self, source: &ModelSource) -> Result<Vec<Selected>, ForgeError> {
        match source {
            ModelSource::Pinned(pinned) => {
                let selection: Vec<Selected> = pinned
                    .iter()
                    .map(|(slug, version)| Selected {
                        slug: slug.clone(),       // clone: the selection owns it
                        version: version.clone(), // clone: as above
                        selected_by: "user".to_owned(),
                        reason: None,
                    })
                    .collect();
                check_selection(&selection)?;
                Ok(selection)
            }
            ModelSource::Base {
                base,
                overrides,
                additions,
            } => {
                let Some((slug, version)) = base.rsplit_once('@') else {
                    return Err(unresolved("base_not_found", base));
                };
                let Some(row) =
                    forge_db::agent_marketplace::version(&self.db, slug, version).await?
                else {
                    return Err(unresolved("base_not_found", base));
                };
                if row.kind != Kind::Base.as_str() {
                    return Err(unresolved("not_a_base", base));
                }
                if row.state != "published" {
                    return Err(ForgeError::new(ErrorCode::PartVersionRevoked)
                        .with_context("reason", "revoked")
                        .with_context("slug", row.slug.clone()) // clone: the error owns it
                        .with_context("version", row.version.clone())); // clone: as above
                }
                let tier = Tier::parse(&row.tier).ok_or_else(|| {
                    ForgeError::new(ErrorCode::Internal)
                        .with_context("reason", "stored_tier_invalid")
                })?;
                // Plan 16 §11.5 P4: a community base while forbidden.
                if tier == Tier::Community {
                    self.refuse_while_community_forbidden("base", base).await?;
                }
                let source = BaseSource {
                    slug: row.slug.clone(),       // clone: the base owns it
                    version: row.version.clone(), // clone: as above
                    spec: stored_base_spec(&row.manifest, base)?,
                    digest: row.digest.clone(),       // clone: as above
                    key_id: row.key_id.clone(),       // clone: as above
                    signature: row.signature.clone(), // clone: as above
                    tier,
                };
                let available: Vec<SourcePart> = builds::stable_versions(&self.db)
                    .await?
                    .iter()
                    .filter_map(listed)
                    .collect();
                let ring = server_ring(&self.db).await?;
                let resolved = resolve_base(&BaseBuild {
                    project_id: NO_PROJECT,
                    base: &source,
                    overrides,
                    additions,
                    available: &available,
                    custom: &[],
                    keys: &ring,
                })
                .map_err(|p| problems_error(&p))?;
                let selection: Vec<Selected> = resolved
                    .into_iter()
                    .map(|p| Selected {
                        slug: p.slug,
                        version: p.version,
                        selected_by: p.selected_by,
                        reason: p.reason,
                    })
                    .collect();
                check_selection(&selection)?;
                Ok(selection)
            }
        }
    }

    /// Build `selection` for no project (module docs), within one bound
    /// (`FG-WEB-0002 operation=agent_model_build`).
    pub async fn build_model(&self, selection: &[Selected]) -> Result<ModelBuild, ForgeError> {
        bounded("agent_model_build", async {
            let (parts, rows) = self.sources(selection).await?;
            let ring = server_ring(&self.db).await?;
            let compiled = compile(&CompileInput {
                project_id: NO_PROJECT,
                parts: &parts,
                custom: &[],
                keys: &ring,
            })
            .map_err(|p| problems_error(&p))?;
            let planned = rows
                .iter()
                .map(|v| PlannedPart {
                    slug: v.slug.clone(),                 // clone: the plan owns it
                    kind: v.kind.clone(),                 // clone: as above
                    version: v.version.clone(),           // clone: as above
                    channel: v.channel.clone(),           // clone: as above
                    capabilities: v.capabilities.clone(), // clone: as above
                })
                .collect();
            Ok(ModelBuild {
                selection: selection.to_vec(),
                compiled,
                parts: planned,
            })
        })
        .await
    }

    /// Resolve and build `source` (the builder's preview and ZIP).
    pub async fn preview_model(&self, source: &ModelSource) -> Result<ModelBuild, ForgeError> {
        let selection = bounded("agent_model_resolve", self.resolve_model(source)).await?;
        self.build_model(&selection).await
    }

    /// The model `id` as decided on: its owner (`None`: no such model).
    pub async fn load_model(&self, id: i64) -> Result<Option<AgentModelCtx>, ForgeError> {
        Ok(db::owner_of(&self.db, id)
            .await?
            .map(|owner| AgentModelCtx::new(id, owner)))
    }

    /// The decided model with its newest version (`None`: gone meanwhile).
    pub async fn model(
        &self,
        proof: &Authorized<AgentModelCtx>,
    ) -> Result<Option<StoredModel>, ForgeError> {
        db::model(&self.db, proof.ctx().owner(), *proof.id()).await
    }

    /// `owner`'s models (archived ones with `archived`).
    pub async fn models(
        &self,
        owner: UserId,
        archived: bool,
    ) -> Result<Vec<StoredModel>, ForgeError> {
        db::list(&self.db, owner, archived).await
    }

    /// The versions of the decided model, newest first.
    pub async fn model_versions(
        &self,
        proof: &Authorized<AgentModelCtx>,
    ) -> Result<Vec<StoredModelVersion>, ForgeError> {
        db::versions(&self.db, proof.ctx().owner(), *proof.id()).await
    }

    /// Version `version` of the decided model.
    pub async fn model_version(
        &self,
        proof: &Authorized<AgentModelCtx>,
        version: i32,
    ) -> Result<Option<StoredModelVersion>, ForgeError> {
        db::version(&self.db, proof.ctx().owner(), *proof.id(), version).await
    }

    /// A new model `name` of the caller with `source` as its first version
    /// (`AgentModelSave` on the instance).
    pub async fn create_model(
        &self,
        request: &MarketplaceRequest,
        proof: &Authorized<InstanceCtx>,
        name: &str,
        source: &serde_json::Value,
    ) -> Result<SavedModel, ForgeError> {
        require(proof.action(), Action::AgentModelSave)?;
        let user = caller(proof.principal(), Action::AgentModelSave)?;
        if !valid_model_name(name) {
            return Err(source_invalid("name_invalid"));
        }
        let built = self.preview_model(&ModelSource::parse(source)?).await?;
        let selection = built.selection_json();
        let ctx = change_context(request, proof.principal(), user);
        let id = db::create(
            &self.db,
            &ctx,
            user,
            name,
            &NewModelVersion {
                source,
                selection: &selection,
                lock_digest: &built.compiled.lock_digest,
                community: built.has_community(),
            },
        )
        .await?;
        Ok(SavedModel {
            model_id: id,
            version: 1,
            lock_digest: built.compiled.lock_digest,
        })
    }

    /// The next version of the proven model when its newest is still
    /// `expected` (`FG-AGENT-0023` otherwise; `AgentModelSave`).
    pub async fn save_model_version(
        &self,
        request: &MarketplaceRequest,
        proof: &Authorized<AgentModelCtx>,
        expected: i32,
        source: &serde_json::Value,
    ) -> Result<SavedModel, ForgeError> {
        require(proof.action(), Action::AgentModelSave)?;
        let user = caller(proof.principal(), Action::AgentModelSave)?;
        let built = self.preview_model(&ModelSource::parse(source)?).await?;
        let selection = built.selection_json();
        let ctx = change_context(request, proof.principal(), user);
        let version = db::save_version(
            &self.db,
            &ctx,
            proof.ctx().owner(),
            *proof.id(),
            expected,
            &NewModelVersion {
                source,
                selection: &selection,
                lock_digest: &built.compiled.lock_digest,
                community: built.has_community(),
            },
        )
        .await?;
        Ok(SavedModel {
            model_id: *proof.id(),
            version,
            lock_digest: built.compiled.lock_digest,
        })
    }

    /// Archive the proven model (`AgentModelArchive`): `false` when it
    /// already was.
    pub async fn archive_model(
        &self,
        request: &MarketplaceRequest,
        proof: &Authorized<AgentModelCtx>,
    ) -> Result<bool, ForgeError> {
        require(proof.action(), Action::AgentModelArchive)?;
        let user = caller(proof.principal(), Action::AgentModelArchive)?;
        let ctx = change_context(request, proof.principal(), user);
        db::archive(&self.db, &ctx, proof.ctx().owner(), *proof.id()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_source_is_a_base_or_a_pinned_selection_never_both() {
        let base = ModelSource::parse(&json!({
            "base": "std-base@1.0.0", "overrides": {"reviewer": null, "tdd": "tdd-guide@^1"},
            "additions": ["extra-hook@^1"],
        }))
        .expect("base");
        assert!(matches!(base, ModelSource::Base { ref overrides, .. } if overrides.len() == 2));
        let pinned = ModelSource::parse(&json!({
            "selection": [{"slug": "claude-code-v2", "version": "1.0.0"}],
        }))
        .expect("pinned");
        assert_eq!(
            pinned,
            ModelSource::Pinned(vec![("claude-code-v2".into(), "1.0.0".into())])
        );
        for bad in [
            json!([]),
            json!({}),
            json!({"base": "b@1.0.0", "selection": []}),
            json!({"selection": [], "additions": []}),
            json!({"selection": []}),
            json!({"selection": [{"slug": "a", "version": "1.0.0", "x": 1}]}),
            json!({"base": ""}),
            json!({"base": "b@1.0.0", "other": 1}),
            json!({"base": "b@1.0.0", "overrides": {"s": 3}}),
            json!({"base": "b@1.0.0", "additions": "x"}),
            json!({"base": "b\n@1.0.0"}),
        ] {
            let err = ModelSource::parse(&bad).expect_err("refused");
            assert_eq!(err.code(), ErrorCode::SelectionUnresolved, "{bad}");
        }
    }

    #[test]
    fn a_stored_base_spec_round_trips_and_an_old_row_is_refused() {
        let m = json!({
            "adapter": "claude-code-v2@^2", "parts": ["rust-reviewer@^1"],
            "slots": [{"name": "reviewer", "kind": "agent", "default": "rust-reviewer",
                       "optional": false}],
        });
        let spec = stored_base_spec(&m, "b@1.0.0").expect("spec");
        assert_eq!(spec.slots[0].kind, Kind::Agent);
        let err = stored_base_spec(&json!({"slug": "b"}), "b@1.0.0").expect_err("old");
        assert!(err.to_string().contains("base_spec_missing"), "{err}");
    }

    #[test]
    fn a_stored_selection_reads_back() {
        let s = vec![Selected {
            slug: "a".into(),
            version: "1.0.0".into(),
            selected_by: "base".into(),
            reason: Some("base b@1.0.0".into()),
        }];
        assert_eq!(stored_selection(&selection_json(&s)).expect("read"), s);
        assert!(stored_selection(&json!([{"slug": "a"}])).is_err());
    }
}
