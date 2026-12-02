use serde_json::{json, Value};

use crate::ids::{NamespaceId, UserId};
use crate::{AuditDetails, Role, UserKind};

const PII_KEYS: &[&str] = &[
    "email",
    "employee_number",
    "external_id",
    "display_name",
    "username",
    "name",
    "ip",
    "source_ip",
    "user_agent",
    "actor_label",
];

fn keys(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                out.push(k.to_ascii_lowercase());
                keys(v, out);
            }
        }
        Value::Array(items) => items.iter().for_each(|v| keys(v, out)),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

#[test]
fn audit_details_have_no_pii_fields() {
    let created = AuditDetails::UserCreated {
        kind: UserKind::Human,
        namespace_id: NamespaceId::new(5),
        is_admin: false,
    };
    let disabled = AuditDetails::UserDisabled {
        kind: UserKind::ServiceAccount,
        revoked_tokens: 3,
        revoked_sessions: 2,
        forced: true,
        ownerless_groups: 2,
        ownerless_projects: 1,
        left_without_admin: false,
    };
    // D3 MR2: the recovery path writes ids and flags only.
    let bootstrapped = AuditDetails::AdminBootstrapped {
        created: true,
        namespace_id: Some(NamespaceId::new(8)),
    };
    let promoted = AuditDetails::AdminBootstrapped {
        created: false,
        namespace_id: None,
    };
    // The exact shape (a Null or an empty object would pass a key scan).
    assert_eq!(
        created.to_value(),
        json!({"kind": "human", "namespace_id": 5, "is_admin": false})
    );
    assert_eq!(
        disabled.to_value(),
        json!({
            "kind": "service_account",
            "revoked_tokens": 3,
            "revoked_sessions": 2,
            "forced": true,
            "ownerless_groups": 2,
            "ownerless_projects": 1,
            "left_without_admin": false,
        })
    );
    assert_eq!(
        bootstrapped.to_value(),
        json!({"created": true, "namespace_id": 8})
    );
    assert_eq!(
        promoted.to_value(),
        json!({"created": false, "namespace_id": null})
    );
    assert_eq!(bootstrapped.action(), "user.admin_bootstrapped");
    assert_eq!(created.action(), "user.created");
    assert_eq!(disabled.action(), "user.disabled");
    // D2: groups and their members (ADR-0016 §9: group.*, member.*).
    let group = AuditDetails::GroupCreated {
        namespace_id: NamespaceId::new(7),
        parent_namespace_id: Some(NamespaceId::new(3)),
        owner: UserId::new(11),
    };
    let added = AuditDetails::MemberAdded {
        user: UserId::new(12),
        role: Role::Developer,
    };
    let changed = AuditDetails::MemberRoleChanged {
        user: UserId::new(12),
        from: Role::Developer,
        to: Role::Maintainer,
    };
    let removed = AuditDetails::MemberRemoved {
        user: UserId::new(12),
        role: Role::Maintainer,
    };
    assert_eq!(
        group.to_value(),
        json!({"namespace_id": 7, "parent_namespace_id": 3, "owner_id": 11})
    );
    assert_eq!(
        AuditDetails::GroupCreated {
            namespace_id: NamespaceId::new(7),
            parent_namespace_id: None,
            owner: UserId::new(11),
        }
        .to_value(),
        json!({"namespace_id": 7, "parent_namespace_id": null, "owner_id": 11})
    );
    assert_eq!(
        added.to_value(),
        json!({"user_id": 12, "role": "developer"})
    );
    assert_eq!(
        changed.to_value(),
        json!({"user_id": 12, "from": "developer", "to": "maintainer"})
    );
    assert_eq!(
        removed.to_value(),
        json!({"user_id": 12, "role": "maintainer"})
    );
    assert_eq!(group.action(), "group.created");
    assert_eq!(added.action(), "member.added");
    assert_eq!(changed.action(), "member.role_changed");
    assert_eq!(removed.action(), "member.removed");
    for details in [
        created,
        disabled,
        bootstrapped,
        promoted,
        group,
        added,
        changed,
        removed,
    ] {
        let mut found = Vec::new();
        keys(&details.to_value(), &mut found);
        for pii in PII_KEYS {
            assert!(!found.iter().any(|k| k == pii), "{pii} in {details:?}");
        }
    }
}

#[test]
fn token_audit_details_have_their_exact_shape_and_no_secret() {
    let created = AuditDetails::TokenCreated {
        token_id: 9,
        user: UserId::new(4),
        public_id: "0123456789abcdef".to_owned(),
        scopes: vec![crate::Scope::ReadApi, crate::Scope::WriteRepository],
        expires_at: "2027-01-28T00:00:00Z".to_owned(),
        is_agent: true,
        issued_by: None,
    };
    let revoked = AuditDetails::TokenRevoked {
        token_id: 9,
        user: UserId::new(4),
        public_id: "0123456789abcdef".to_owned(),
    };
    assert_eq!(
        created.to_value(),
        json!({
            "token_id": 9,
            "user_id": 4,
            "public_id": "0123456789abcdef",
            "scopes": ["read_api", "write_repository"],
            "expires_at": "2027-01-28T00:00:00Z",
            "is_agent": true,
        })
    );
    assert_eq!(
        revoked.to_value(),
        json!({"token_id": 9, "user_id": 4, "public_id": "0123456789abcdef"})
    );
    assert_eq!(created.action(), "token.created");
    assert_eq!(revoked.action(), "token.revoked");
    for value in [created.to_value(), revoked.to_value()] {
        let mut found = Vec::new();
        keys(&value, &mut found);
        for k in &found {
            assert!(
                !k.contains("secret") && !k.contains("hash") && !PII_KEYS.contains(&k.as_str()),
                "{k}"
            );
        }
    }
}

/// M3 S0: a token an administrator issued for a service account names the
/// issuer; the service account rows carry ids and field names only (never
/// the purpose text) and publish no event.
#[test]
fn service_account_audit_details_have_their_exact_shape() {
    use crate::ids::NamespaceId;
    use crate::ServiceAccountField;
    let issued = AuditDetails::TokenCreated {
        token_id: 9,
        user: UserId::new(4),
        public_id: "0123456789abcdef".to_owned(),
        scopes: vec![crate::Scope::ReadApi],
        expires_at: "2027-01-28T00:00:00Z".to_owned(),
        is_agent: false,
        issued_by: Some(UserId::new(1)),
    };
    assert_eq!(issued.to_value()["issued_by_user_id"], json!(1));
    let created = AuditDetails::ServiceAccountCreated {
        namespace_id: NamespaceId::new(5),
        owner: UserId::new(2),
        purpose_chars: 12,
    };
    assert_eq!(
        created.to_value(),
        json!({"namespace_id": 5, "owner_id": 2, "purpose_chars": 12})
    );
    let updated = AuditDetails::ServiceAccountUpdated {
        owner_from: UserId::new(2),
        owner_to: UserId::new(3),
        fields: vec![ServiceAccountField::Owner, ServiceAccountField::Purpose],
    };
    assert_eq!(
        updated.to_value(),
        json!({"owner_from": 2, "owner_to": 3, "fields": ["owner", "purpose"]})
    );
    assert_eq!(created.action(), "service_account.created");
    assert_eq!(updated.action(), "service_account.updated");
    assert_eq!(created.event_type(), None);
    assert_eq!(updated.event_type(), None);
}

#[test]
fn project_created_has_ids_and_visibility_only_and_publishes_its_event() {
    use crate::ids::{ProjectId, RepoId};
    use crate::{EventType, Visibility};
    let created = AuditDetails::ProjectCreated {
        project_id: ProjectId::new(21),
        namespace_id: NamespaceId::new(8),
        parent_namespace_id: NamespaceId::new(3),
        repository_id: RepoId::new(34),
        visibility: Visibility::Private,
        owner: UserId::new(5),
    };
    assert_eq!(
        created.to_value(),
        json!({
            "project_id": 21,
            "namespace_id": 8,
            "parent_namespace_id": 3,
            "repository_id": 34,
            "visibility": "private",
            "owner_id": 5,
        })
    );
    assert_eq!(created.action(), "project.created");
    // The one D4 integration event; its name is the audit action.
    assert_eq!(created.event_type(), Some(EventType::ProjectCreated));
    assert_eq!(
        created.event_type().map(EventType::as_str),
        Some(created.action())
    );
    let mut found = Vec::new();
    keys(&created.to_value(), &mut found);
    for pii in PII_KEYS {
        assert!(!found.iter().any(|k| k == pii), "{pii}");
    }
}

// ── D4 MR3b: repository provisioning ──
#[test]
fn repository_created_and_reprovision_requested_have_ids_only() {
    use crate::ids::{ProjectId, RepoId};
    use crate::EventType;
    let created = AuditDetails::RepositoryCreated {
        project_id: ProjectId::new(21),
        repository_id: RepoId::new(34),
    };
    assert_eq!(
        created.to_value(),
        json!({"project_id": 21, "repository_id": 34})
    );
    assert_eq!(created.action(), "repository.created");
    assert_eq!(created.event_type(), Some(EventType::RepositoryCreated));
    assert_eq!(
        created.event_type().map(EventType::as_str),
        Some(created.action())
    );
    let requested = AuditDetails::RepositoryReprovisionRequested {
        repository_id: RepoId::new(34),
        job_id: 9,
        after_succeeded_job: None,
    };
    assert_eq!(
        requested.to_value(),
        json!({"repository_id": 34, "job_id": 9, "holder_job_id": null, "holder_state": "none"})
    );
    let after = AuditDetails::RepositoryReprovisionRequested {
        repository_id: RepoId::new(34),
        job_id: 10,
        after_succeeded_job: Some(9),
    };
    assert_eq!(
        after.to_value(),
        json!({"repository_id": 34, "job_id": 10, "holder_job_id": 9, "holder_state": "succeeded"})
    );
    assert_eq!(requested.action(), "repository.reprovision_requested");
    // An operator's recovery step: audit-only, no event.
    assert_eq!(requested.event_type(), None);
    for details in [created, requested] {
        let mut found = Vec::new();
        keys(&details.to_value(), &mut found);
        for pii in PII_KEYS {
            assert!(!found.iter().any(|k| k == pii), "{pii}");
        }
    }
}
// ── end D4 MR3b ──

#[test]
fn project_member_details_have_the_group_shapes_and_publish_maintainer_events() {
    use crate::{EventType, VisibilityClass};
    let user = UserId::new(12);
    let cases = [
        (
            AuditDetails::ProjectMemberAdded {
                user,
                role: Role::Developer,
            },
            AuditDetails::MemberAdded {
                user,
                role: Role::Developer,
            },
            EventType::MemberAdded,
            json!({"user_id": 12, "role": "developer"}),
        ),
        (
            AuditDetails::ProjectMemberRoleChanged {
                user,
                from: Role::Developer,
                to: Role::Owner,
            },
            AuditDetails::MemberRoleChanged {
                user,
                from: Role::Developer,
                to: Role::Owner,
            },
            EventType::MemberRoleChanged,
            json!({"user_id": 12, "from": "developer", "to": "owner"}),
        ),
        (
            AuditDetails::ProjectMemberRemoved {
                user,
                role: Role::Owner,
            },
            AuditDetails::MemberRemoved {
                user,
                role: Role::Owner,
            },
            EventType::MemberRemoved,
            json!({"user_id": 12, "role": "owner"}),
        ),
    ];
    for (project, group, event, shape) in cases {
        // One action string and one JSON shape for both kinds of member.
        assert_eq!(project.action(), group.action());
        assert_eq!(project.to_value(), shape);
        assert_eq!(group.to_value(), shape);
        // A project's member change is an event of the maintainer class
        // (ADR-0016 §5); a group's stays audit-only (Q8).
        assert_eq!(project.event_type(), Some(event));
        assert_eq!(event.as_str(), project.action());
        assert_eq!(event.visibility_class(), VisibilityClass::Maintainer);
        assert_eq!(group.event_type(), None, "{group:?}");
        let mut found = Vec::new();
        keys(&project.to_value(), &mut found);
        for pii in PII_KEYS {
            assert!(!found.iter().any(|k| k == pii), "{pii}");
        }
    }
}

#[test]
fn protected_ref_details_have_their_exact_shape_and_publish_maintainer_events() {
    use crate::ids::ProtectedRefId;
    use crate::{EventType, VisibilityClass};
    let rule = ProtectedRefId::new(4);
    let created = AuditDetails::ProtectedRefCreated {
        rule,
        pattern: "refs/heads/release/*".to_owned(),
        push_min_role: Role::Maintainer,
    };
    let updated = AuditDetails::ProtectedRefUpdated {
        rule,
        pattern: "refs/heads/release/*".to_owned(),
        from: Role::Maintainer,
        to: Role::Owner,
    };
    let deleted = AuditDetails::ProtectedRefDeleted {
        rule,
        pattern: "refs/heads/release/*".to_owned(),
        push_min_role: "owner".to_owned(),
        stored_invalid: false,
    };
    assert_eq!(
        created.to_value(),
        json!({"protected_ref_id": 4, "pattern": "refs/heads/release/*", "push_min_role": "maintainer"})
    );
    assert_eq!(
        updated.to_value(),
        json!({"protected_ref_id": 4, "pattern": "refs/heads/release/*", "from": "maintainer", "to": "owner"})
    );
    assert_eq!(
        deleted.to_value(),
        json!({"protected_ref_id": 4, "pattern": "refs/heads/release/*", "push_min_role": "owner", "stored_invalid": false})
    );
    for (details, action, event) in [
        (
            &created,
            "protected_ref.created",
            EventType::ProtectedRefCreated,
        ),
        (
            &updated,
            "protected_ref.updated",
            EventType::ProtectedRefUpdated,
        ),
        (
            &deleted,
            "protected_ref.deleted",
            EventType::ProtectedRefDeleted,
        ),
    ] {
        assert_eq!(details.action(), action);
        assert_eq!(details.event_type(), Some(event));
        assert_eq!(event.as_str(), action);
        assert_eq!(event.visibility_class(), VisibilityClass::Maintainer);
        let mut found = Vec::new();
        keys(&details.to_value(), &mut found);
        for pii in PII_KEYS {
            assert!(!found.iter().any(|k| k == pii), "{pii}");
        }
    }
}

// ── M1 phase 8b MR7a: project / group updates and the visibility change ──
#[test]
fn update_details_name_fields_only_and_the_visibility_change_is_a_maintainer_event() {
    use crate::audit_details::ChangedField;
    use crate::ids::{GroupId, ProjectId};
    use crate::{EventType, Visibility, VisibilityClass};
    let project = AuditDetails::ProjectUpdated {
        project_id: ProjectId::new(21),
        fields: vec![ChangedField::DisplayName, ChangedField::Description],
    };
    let group = AuditDetails::GroupUpdated {
        group_id: GroupId::new(4),
        fields: vec![ChangedField::Description],
    };
    let visibility = AuditDetails::ProjectVisibilityChanged {
        project_id: ProjectId::new(21),
        from: Visibility::Private,
        to: Visibility::Internal,
    };
    // Which fields changed, never their values (display names are free text).
    assert_eq!(
        project.to_value(),
        json!({"project_id": 21, "fields": ["display_name", "description"]})
    );
    assert_eq!(
        group.to_value(),
        json!({"group_id": 4, "fields": ["description"]})
    );
    assert_eq!(
        visibility.to_value(),
        json!({"project_id": 21, "from": "private", "to": "internal"})
    );
    assert_eq!(project.action(), "project.updated");
    assert_eq!(group.action(), "group.updated");
    assert_eq!(visibility.action(), "project.visibility_changed");
    // project.updated / group.updated are audit-only in M1 (phase 8b plan).
    assert_eq!(project.event_type(), None);
    assert_eq!(group.event_type(), None);
    // Plan 15 MR 3: a group's visibility change is audit-only.
    let group_visibility = AuditDetails::GroupVisibilityChanged {
        group_id: GroupId::new(4),
        from: Visibility::Internal,
        to: Visibility::Private,
        affected_projects: 3,
    };
    assert_eq!(group_visibility.action(), "group.visibility_changed");
    assert_eq!(group_visibility.event_type(), None);
    assert_eq!(
        group_visibility.to_value(),
        json!({"group_id": 4, "from": "internal", "to": "private", "affected_projects": 3})
    );
    assert_eq!(
        visibility.event_type(),
        Some(EventType::ProjectVisibilityChanged)
    );
    assert_eq!(
        EventType::ProjectVisibilityChanged.as_str(),
        visibility.action()
    );
    assert_eq!(
        EventType::ProjectVisibilityChanged.visibility_class(),
        VisibilityClass::Maintainer
    );
    assert_eq!(visibility.event_payload(), visibility.to_value());
    for details in [&project, &group, &visibility] {
        let mut found = Vec::new();
        keys(&details.to_value(), &mut found);
        for pii in PII_KEYS {
            assert!(!found.iter().any(|k| k == pii), "{pii} in {details:?}");
        }
    }
}

/// D5 MR2: the move details are ids, counts and grouped role changes —
/// never a path or a name. D5 MR5: the moved resource's own row publishes
/// its move event (role changes left out of the payload); a moved
/// ancestor's per-project rows and tombstone releases stay audit-only.
#[test]
fn move_details_carry_ids_counts_and_grouped_role_changes_only() {
    use crate::ids::{GroupId, ProjectId, TombstoneId};
    use crate::move_details::SHOWN_ROLE_CHANGES;
    use crate::{EventType, MoveSummary, RoleChange, TombstoneKind};
    let summary = |changes: usize| MoveSummary {
        namespace_id: NamespaceId::new(4),
        from_parent: Some(NamespaceId::new(2)),
        to_parent: None,
        renamed: true,
        nodes: 3,
        projects: 1,
        reclaimed_tombstones: 0,
        role_changes: (0..changes)
            .map(|n| RoleChange {
                user: UserId::new(i64::try_from(n).expect("n") + 10),
                from: (n % 2 == 0).then_some(Role::Developer),
                to: None,
            })
            .collect(),
        role_changes_truncated: false,
    };
    let moved = AuditDetails::GroupMoved {
        group_id: GroupId::new(9),
        summary: summary(3),
    };
    assert_eq!(
        moved.to_value(),
        json!({
            "group_id": 9, "namespace_id": 4, "from_parent_id": 2, "to_parent_id": null,
            "renamed": true, "nodes": 3, "projects": 1, "reclaimed_tombstones": 0,
            "role_changes": {"developer>none": [10, 12], "none>none": [11]},
            "role_changes_count": 3, "role_changes_truncated": false,
        })
    );
    let many = AuditDetails::UserRenamed {
        user_id: UserId::new(1),
        summary: summary(SHOWN_ROLE_CHANGES + 5),
    }
    .to_value();
    assert_eq!(many["role_changes_truncated"], true);
    assert_eq!(many["role_changes_count"], SHOWN_ROLE_CHANGES + 5);
    let with = AuditDetails::ProjectMovedWithAncestor {
        project_id: ProjectId::new(5),
        namespace_id: NamespaceId::new(6),
        moved_namespace_id: NamespaceId::new(4),
    };
    let released = AuditDetails::TombstoneReleased {
        tombstone_id: TombstoneId::new(8),
        kind: TombstoneKind::Moved,
        namespace_id: None,
        reclaim: true,
    };
    assert_eq!(
        released.to_value(),
        json!({"tombstone_id": 8, "kind": "moved", "namespace_id": null, "reclaim": true})
    );
    let project = AuditDetails::ProjectMoved {
        project_id: ProjectId::new(5),
        summary: summary(0),
    };
    assert_eq!(project.action(), "project.moved");
    assert_eq!(with.action(), "project.moved");
    assert_eq!(moved.action(), "group.moved");
    assert_eq!(released.action(), "namespace_tombstone.released");
    assert_eq!(
        with.event_type(),
        None,
        "a moved ancestor's per-project row"
    );
    assert_eq!(released.event_type(), None, "audit-only");
    assert_eq!(project.event_type(), Some(EventType::ProjectMoved));
    assert_eq!(moved.event_type(), Some(EventType::GroupMoved));
    let renamed = AuditDetails::UserRenamed {
        user_id: UserId::new(1),
        summary: summary(2),
    };
    assert_eq!(renamed.event_type(), Some(EventType::UserRenamed));
    assert_eq!(
        moved.event_payload(),
        json!({
            "group_id": 9, "namespace_id": 4, "from_parent_id": 2, "to_parent_id": null,
            "renamed": true, "nodes": 3, "projects": 1, "reclaimed_tombstones": 0,
        }),
        "no role changes in the event"
    );
    for details in [&moved, &project, &renamed] {
        assert_eq!(
            details.event_type().map(EventType::as_str),
            Some(details.action())
        );
        let payload = details.event_payload();
        assert!(payload.get("role_changes").is_none(), "{details:?}");
    }
    for details in [moved, with, released, project, renamed] {
        let mut found = Vec::new();
        keys(&details.to_value(), &mut found);
        keys(&details.event_payload(), &mut found);
        for pii in PII_KEYS.iter().chain(&["path", "full_path", "segment"]) {
            assert!(!found.iter().any(|k| k == pii), "{pii} in {details:?}");
        }
    }
}

/// D5 MR3: deletion and restore details are ids and UTC timestamps (no
/// path, no name), an integration event whose payload is the audit JSON.
#[test]
fn project_deletion_details_are_ids_and_times_and_an_integration_event() {
    use crate::ids::ProjectId;
    use crate::{EventType, VisibilityClass};
    let deleted = AuditDetails::ProjectDeleted {
        project_id: ProjectId::new(21),
        deleted_at: "2026-11-01T09:00:00Z".to_owned(),
        purge_after: "2026-11-08T09:00:00Z".to_owned(),
        deleted_by: Some(UserId::new(7)),
    };
    let restored = AuditDetails::ProjectRestored {
        project_id: ProjectId::new(21),
        deleted_at: "2026-11-01T09:00:00Z".to_owned(),
        purge_after: "2026-11-08T09:00:00Z".to_owned(),
        deleted_by: None,
    };
    assert_eq!(
        deleted.to_value(),
        json!({"project_id": 21, "deleted_at": "2026-11-01T09:00:00Z",
               "purge_after": "2026-11-08T09:00:00Z", "deleted_by": 7})
    );
    assert_eq!(restored.to_value()["deleted_by"], json!(null));
    for (details, event, action) in [
        (&deleted, EventType::ProjectDeleted, "project.deleted"),
        (&restored, EventType::ProjectRestored, "project.restored"),
    ] {
        assert_eq!(details.action(), action);
        assert_eq!(details.event_type(), Some(event));
        assert_eq!(event.as_str(), action);
        assert_eq!(event.visibility_class(), VisibilityClass::Integration);
        assert_eq!(details.event_payload(), details.to_value());
        let mut found = Vec::new();
        keys(&details.to_value(), &mut found);
        for pii in PII_KEYS {
            assert!(!found.iter().any(|k| k == pii), "{pii} in {details:?}");
        }
    }
}

/// D5 MR4: the purge's details are ids, counts and UTC timestamps (no path,
/// no name); the start is audit-only, the end an admin-class event whose
/// payload is the audit JSON.
#[test]
fn purge_details_are_ids_and_counts_and_an_admin_event() {
    use crate::ids::{NamespaceId, ProjectId, RepoId, TombstoneId};
    use crate::{EventType, RepositoryState, VisibilityClass};
    let started = AuditDetails::RepositoryPurgeStarted {
        project_id: ProjectId::new(21),
        repository_id: RepoId::new(5),
        from: RepositoryState::Ready,
    };
    assert_eq!(started.action(), "repository.purge_started");
    assert_eq!(started.event_type(), None);
    assert_eq!(
        started.to_value(),
        json!({"project_id": 21, "repository_id": 5, "from": "ready"})
    );
    let purged = AuditDetails::ProjectPurged {
        project_id: ProjectId::new(21),
        repository_id: RepoId::new(5),
        namespace_id: NamespaceId::new(40),
        deleted_at: "2026-11-01T09:00:00Z".to_owned(),
        purge_after: "2026-11-08T09:00:00Z".to_owned(),
        deleted_by: Some(UserId::new(7)),
        tombstone_id: TombstoneId::new(3),
        redirects_ended: 2,
        members_removed: 1,
        protected_refs_removed: 0,
        merge_requests_removed: 4,
        storage_removed: true,
    };
    assert_eq!(purged.action(), "project.purged");
    assert_eq!(purged.event_type(), Some(EventType::ProjectPurged));
    assert_eq!(
        EventType::ProjectPurged.visibility_class(),
        VisibilityClass::Admin
    );
    assert_eq!(
        purged.to_value(),
        json!({"project_id": 21, "repository_id": 5, "namespace_id": 40,
               "deleted_at": "2026-11-01T09:00:00Z", "purge_after": "2026-11-08T09:00:00Z",
               "deleted_by": 7, "tombstone_id": 3, "redirects_ended": 2,
               "members_removed": 1, "protected_refs_removed": 0, "merge_requests_removed": 4,
               "storage_removed": true})
    );
    assert_eq!(purged.event_payload(), purged.to_value());
    for details in [&started, &purged] {
        let mut found = Vec::new();
        keys(&details.to_value(), &mut found);
        for pii in PII_KEYS.iter().chain(&["path", "full_path", "segment"]) {
            assert!(!found.iter().any(|k| k == pii), "{pii} in {details:?}");
        }
    }
}

/// M2 MR3 (ADR-0021 §5): sessions are audited on the user, never published,
/// and their details carry ids, the public id and the reason only.
#[test]
fn session_details_are_audit_only_ids_and_reasons() {
    use crate::audit_details::SessionRevokeReason;
    let created = AuditDetails::SessionCreated {
        session_id: 7,
        user: crate::ids::UserId::new(3),
        public_id: "00000000000000a1".to_owned(),
    };
    let revoked = AuditDetails::SessionRevoked {
        session_id: 7,
        user: crate::ids::UserId::new(3),
        public_id: "00000000000000a1".to_owned(),
        reason: SessionRevokeReason::Logout,
    };
    let all = AuditDetails::SessionsRevoked {
        user: crate::ids::UserId::new(3),
        reason: SessionRevokeReason::Admin,
        revoked_sessions: 2,
    };
    assert_eq!(created.action(), "session.created");
    assert_eq!(revoked.action(), "session.revoked");
    assert_eq!(all.action(), "session.revoked_all");
    for d in [&created, &revoked, &all] {
        assert_eq!(d.event_type(), None, "{}", d.action());
    }
    assert_eq!(
        created.to_value(),
        json!({"session_id": 7, "user_id": 3, "public_id": "00000000000000a1"})
    );
    assert_eq!(
        revoked.to_value(),
        json!({"session_id": 7, "user_id": 3, "public_id": "00000000000000a1", "reason": "logout"})
    );
    assert_eq!(
        all.to_value(),
        json!({"user_id": 3, "reason": "admin", "revoked_sessions": 2})
    );
    let names: Vec<&str> = SessionRevokeReason::ALL
        .iter()
        .map(|r| r.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "logout",
            "backchannel",
            "user_disabled",
            "admin",
            "idp_revoked",
            "restore"
        ]
    );
    for r in SessionRevokeReason::ALL {
        assert_eq!(SessionRevokeReason::parse(r.as_str()), Some(*r));
    }
    assert_eq!(SessionRevokeReason::parse("revoked"), None);
}

/// M2 MR4: the sign-in's audit rows carry the issuer and how, never the
/// subject or a claim (ADR-0021 §4).
#[test]
fn login_details_are_audit_only_and_carry_no_claims() {
    use crate::audit_details::IdentityLinkVia;
    let created = AuditDetails::UserCreatedOnLogin {
        namespace_id: NamespaceId::new(9),
    };
    let linked = AuditDetails::UserIdentityLinked {
        issuer: "http://127.0.0.1:58080/realms/gitstation-dev".to_owned(),
        via: IdentityLinkVia::EmployeeNumber,
    };
    assert_eq!(created.action(), "user.created");
    assert_eq!(linked.action(), "user.identity_linked");
    assert_eq!(
        created.to_value(),
        json!({"kind": "human", "namespace_id": 9, "is_admin": false, "via": "oidc"})
    );
    assert_eq!(
        linked.to_value(),
        json!({"issuer": "http://127.0.0.1:58080/realms/gitstation-dev", "via": "employee_number"})
    );
    for d in [&created, &linked] {
        assert_eq!(d.event_type(), None);
        let mut found = Vec::new();
        keys(&d.to_value(), &mut found);
        for k in &found {
            assert!(!PII_KEYS.contains(&k.as_str()), "{k}");
            assert!(!["sub", "subject"].contains(&k.as_str()), "{k}");
        }
    }
    let names: Vec<&str> = [
        IdentityLinkVia::EmployeeNumber,
        IdentityLinkVia::FirstLogin,
        IdentityLinkVia::Operator,
        IdentityLinkVia::Directory,
    ]
    .iter()
    .map(|v| v.as_str())
    .collect();
    assert_eq!(
        names,
        ["employee_number", "first_login", "operator", "directory"]
    );
    // ADR-0021 amendment 2026-12-02: the synced display name is not stored.
    let synced = AuditDetails::UserDisplayNameSynced;
    assert_eq!(synced.action(), "user.display_name_synced");
    assert_eq!(synced.event_type(), None);
    assert_eq!(synced.to_value(), json!({"source": "directory"}));
    let verified = AuditDetails::UserIdentityVerified {
        issuer: "http://127.0.0.1:58080/realms/iotpf".to_owned(),
        email_updated: true,
    };
    assert_eq!(verified.action(), "user.identity_verified");
    assert_eq!(verified.event_type(), None);
    assert_eq!(
        verified.to_value(),
        json!({"issuer": "http://127.0.0.1:58080/realms/iotpf", "email_updated": true})
    );
}

/// M2 MR6: the session purge's per-user row is audit-only, counts only.
#[test]
fn the_session_purge_row_is_audit_only_with_a_count() {
    let purged = AuditDetails::SessionsPurged {
        user: crate::ids::UserId::new(4),
        purged_sessions: 3,
    };
    assert_eq!(purged.action(), "session.purged");
    assert_eq!(purged.event_type(), None);
    assert_eq!(
        purged.to_value(),
        json!({"user_id": 4, "purged_sessions": 3})
    );
}

/// The check run retention's per-project row is audit-only, counts only.
#[test]
fn the_check_run_retention_row_is_audit_only_with_counts() {
    let expired = AuditDetails::CheckRunsExpired {
        project: crate::ids::ProjectId::new(7),
        runs: 5,
        annotations: 12,
        older_than_days: 180,
    };
    assert_eq!(expired.action(), "check_run.retention");
    assert_eq!(expired.event_type(), None);
    assert_eq!(
        expired.to_value(),
        json!({"project_id": 7, "runs": 5, "annotations": 12, "older_than_days": 180})
    );
}

/// M3 I2: webhook changes carry ids, the origin (never the path, query or
/// user information) and states; only the automatic disable is an event.
#[test]
fn webhook_details_name_the_origin_only_and_disable_is_the_event() {
    use crate::ids::{ProjectId, WebhookDeliveryId, WebhookId};
    use crate::webhook::{DisableReason, WebhookChange, WebhookField};
    use crate::EventType;
    let (webhook, project) = (WebhookId::new(4), ProjectId::new(9));
    let all = [
        WebhookChange::Created {
            webhook,
            project,
            origin: "https://kanflow.internal:443".to_owned(),
            event_types: vec!["*".to_owned()],
            secret_version: 1,
        },
        WebhookChange::Updated {
            webhook,
            project,
            owner_from: crate::ids::UserId::new(5),
            owner: crate::ids::UserId::new(6),
            fields: vec![WebhookField::Url, WebhookField::Enabled],
            origin: "https://kanflow.internal:443".to_owned(),
            enabled: true,
            event_types: vec!["*".to_owned()],
        },
        WebhookChange::Deleted {
            webhook,
            project,
            origin: "https://kanflow.internal:443".to_owned(),
        },
        WebhookChange::SecretRotated {
            webhook,
            project,
            owner_from: crate::ids::UserId::new(6),
            owner: crate::ids::UserId::new(6),
            secret_version: 2,
            previous_valid_until: "2026-11-06T00:00:00Z".to_owned(),
        },
        WebhookChange::Disabled {
            webhook,
            project,
            reason: DisableReason::Failures,
            consecutive_failures: 50,
            failing_since: Some("2026-11-05T00:00:00Z".to_owned()),
        },
        WebhookChange::Redelivered {
            webhook,
            project,
            delivery: WebhookDeliveryId::new(77),
        },
    ];
    for change in all {
        let details = AuditDetails::Webhook(change.clone()); // clone: compared below
        let mut found = Vec::new();
        keys(&details.to_value(), &mut found);
        for k in &found {
            assert!(!PII_KEYS.contains(&k.as_str()), "{k} in {details:?}");
            assert_ne!(k, "url", "{details:?}");
        }
        assert_eq!(details.to_value()["webhook_id"], json!(4));
        assert_eq!(details.action(), change.action());
        let event = details.event_type();
        match change {
            WebhookChange::Disabled { .. } => {
                assert_eq!(event, Some(EventType::WebhookDisabled));
                assert_eq!(details.action(), EventType::WebhookDisabled.as_str());
            }
            WebhookChange::Created { .. }
            | WebhookChange::Updated { .. }
            | WebhookChange::Deleted { .. }
            | WebhookChange::SecretRotated { .. }
            | WebhookChange::Redelivered { .. } => assert_eq!(event, None),
        }
    }
}

/// ADR-0021 amendment 2026-11-24: the administrator flag moved by the
/// identity provider's role, and the CLI's change of who manages it, are
/// audit-only rows on the user (no domain event).
#[test]
fn admin_role_details_are_audit_only() {
    use crate::AdminSource;
    let granted = AuditDetails::UserAdminChanged { to: true };
    assert_eq!(granted.action(), "user.admin_changed");
    assert_eq!(granted.event_type(), None);
    assert_eq!(
        granted.to_value(),
        serde_json::json!({"from": false, "to": true, "source": "oidc_role"})
    );
    let revoked = AuditDetails::UserAdminChanged { to: false };
    assert_eq!(revoked.to_value()["from"], true);
    let switched = AuditDetails::UserAdminSourceChanged {
        from: AdminSource::Cli,
        to: AdminSource::Oidc,
    };
    assert_eq!(switched.action(), "user.admin_source_changed");
    assert_eq!(switched.event_type(), None);
    assert_eq!(
        switched.to_value(),
        serde_json::json!({"from": "cli", "to": "oidc"})
    );
}
