//! The deep merge of the JSON files several parts write together
//! (`.claude/settings.json`, `.mcp.json`; plan 16 A7, ADR-0032 Amendment
//! A7): keys united, arrays concatenated without exact duplicates, two
//! different scalars a `merge_conflict`. Used by the builder and by every
//! verifier of a lock.

use forge_errors::ErrorCode;
use serde_json::{Map, Value};

use crate::Problem;

/// The largest source text of a merged file (bytes).
pub const MAX_MERGE_SOURCE: usize = 64 * 1024;
/// How deep a merged JSON value nests at most.
const MAX_MERGE_DEPTH: usize = 32;

fn unresolved(reason: &'static str, subject: impl Into<String>) -> Problem {
    Problem::new(ErrorCode::SelectionUnresolved, reason, Some(subject.into()))
}

/// Deep-merge the JSON objects `sources` (`(slug, text)`, in slug order)
/// written to `path` (module docs): pretty JSON with a final
/// newline.
pub fn merge_json(path: &str, sources: &[(&str, &[u8])]) -> Result<Vec<u8>, Problem> {
    let mut acc = Value::Object(Map::new());
    for (slug, text) in sources {
        if text.len() > MAX_MERGE_SOURCE {
            return Err(unresolved(
                "merge_source_invalid",
                format!("{path} ({slug})"),
            ));
        }
        let value: Value = serde_json::from_slice(text)
            .map_err(|_| unresolved("merge_source_invalid", format!("{path} ({slug})")))?;
        if !value.is_object() {
            return Err(unresolved(
                "merge_source_invalid",
                format!("{path} ({slug})"),
            ));
        }
        merge_into(&mut acc, value, path, "", 0)?;
    }
    let mut out = serde_json::to_vec_pretty(&acc)
        .map_err(|_| unresolved("merge_source_invalid", path.to_owned()))?;
    out.push(b'\n');
    Ok(out)
}

fn merge_into(
    acc: &mut Value,
    next: Value,
    path: &str,
    at: &str,
    depth: usize,
) -> Result<(), Problem> {
    if depth > MAX_MERGE_DEPTH {
        return Err(unresolved("merge_source_invalid", format!("{path} {at}")));
    }
    match (acc, next) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                let here = format!("{at}/{k}");
                match a.get_mut(&k) {
                    Some(existing) => merge_into(existing, v, path, &here, depth + 1)?,
                    None => {
                        a.insert(k, v);
                    }
                }
            }
            Ok(())
        }
        (Value::Array(a), Value::Array(b)) => {
            for v in b {
                if !a.contains(&v) {
                    a.push(v);
                }
            }
            Ok(())
        }
        (a, b) if *a == b => Ok(()),
        _ => Err(unresolved(
            "merge_conflict",
            format!("{path} {}", if at.is_empty() { "/" } else { at }),
        )),
    }
}
