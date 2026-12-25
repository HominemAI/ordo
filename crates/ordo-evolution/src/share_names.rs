//! **A guest share's names follow a rename** (owner, 2026-12-22: internal
//! references are updated when a change is applied; board task
//! `renames-a-guest-share-stops-working`).
//!
//! A share grant (`shr_`, a window or a link) stores, per op, the op's name
//! and its pin: the entities and fields the op reached and the guard walks
//! that bounded its rows, under the version the tenant served when the
//! guest accepted. A step that renames an entity (`prev`), its `acl` link
//! with it, or a field (`prev`) gives the derived ops and the pins new
//! names, and a share left under the old ones is refused.
//!
//! [`follow`] restates each live share grant of a tenant in the names of
//! the version the tenant serves now: the op through
//! [`ordo_schema::prev::NameMap::op`], the pin through [`translate`], and
//! the pin stamped with that version. It is keyed on the two versions, not
//! on the path that moved the tenant, so one function serves every path:
//!
//! - the switch of a move with dual writes, before the grants the new
//!   version refuses are recorded killed ([`crate::grant_kills`]), so a
//!   share is judged under the names it will be read by;
//! - every node, for each tenant whose pin it saw move (`ordo apply`, a
//!   stored step activated, a rollout, a revert, `ordo versions pin`);
//! - opening a window and closing one, so a node that missed the pin's
//!   nudge still reads current names.
//!
//! A revert is the same call the other way: the map between the two
//! versions is read backward ([`ordo_schema::prev::NameMap::between`]), so
//! the names go back to what the guest consented to. The pin's consented
//! manifest hash is kept, so the door compares it with the new version's
//! op as a redeploy is compared: the same columns and rows pass, more of
//! either refuses.
//!
//! Not carried: a split, a merge, a move or a cast (not a rename); a share
//! whose version is not stored here; and a window token already in a
//! guest's hands, which carries the old names until the guest opens the
//! window again.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};

use ordo_exec::{sql_lit, Pool};
use ordo_identity::grants::SHARE_GRANT_PREFIX;
use ordo_identity::{GuardPin, OpPin};
use ordo_schema::prev::NameMap;

/// One op's pin in the names of the other side of a step, stamped with
/// `version`, the version whose names it now uses. Entities stay sorted,
/// as a pin's are.
pub fn translate(map: &NameMap, pin: &OpPin, version: &str) -> OpPin {
    let mut out = pin.clone();
    for e in &mut out.entities {
        let old = e.entity.clone();
        let field = |f: &String| map.field(&old, f);
        e.entity = map.entity(&old);
        e.read = e.read.iter().map(field).collect();
        e.written = e.written.iter().map(field).collect();
        e.sealed = e.sealed.iter().map(field).collect();
        e.release = e
            .release
            .iter()
            .map(|(f, v)| (map.field(&old, f), v.clone()))
            .collect();
        for g in [&mut e.read_guard, &mut e.write_guard] {
            if let GuardPin::Walk(w) = g {
                *w = map.walk(w);
            }
        }
    }
    out.entities.sort_by(|a, b| a.entity.cmp(&b.entity));
    out.version = Some(version.to_string());
    out
}

/// A grant's pins, each op under its name on the other side.
pub fn translate_all(
    map: &NameMap,
    pins: &BTreeMap<String, OpPin>,
    version: &str,
) -> BTreeMap<String, OpPin> {
    pins.iter()
        .map(|(op, pin)| (map.op(op), translate(map, pin, version)))
        .collect()
}

/// The maps already read, by `(from, to)`. A stored version's source never
/// changes, so a map is read once per node. `None` is a version that is not
/// stored or does not compile here.
type Maps = Mutex<HashMap<(String, String), Option<Arc<NameMap>>>>;

fn maps() -> &'static Maps {
    static MAPS: OnceLock<Maps> = OnceLock::new();
    MAPS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The renames between two stored versions, read from their sources.
pub async fn map_between(control: &Pool, from: &str, to: &str) -> Option<Arc<NameMap>> {
    let key = (from.to_string(), to.to_string());
    if let Some(m) = maps().lock().ok().and_then(|m| m.get(&key).cloned()) {
        return m;
    }
    let schema = |source: String| {
        ordo_conformance::Fixture::from_source(&source, "")
            .ok()
            .map(|f| f.schema)
    };
    let v = crate::versions::Versions::on(control);
    let read = match (v.get(from).await, v.get(to).await) {
        (Ok(Some(a)), Ok(Some(b))) => match (schema(a.source), schema(b.source)) {
            (Some(x), Some(y)) => Some(Arc::new(NameMap::between(&x, &y))),
            _ => None,
        },
        // A store that did not answer is not remembered: the next call asks
        // again.
        (Err(_), _) | (_, Err(_)) => return None,
        _ => None,
    };
    if let Ok(mut m) = maps().lock() {
        // Bounded: a node serves a few versions at once.
        if m.len() > 256 {
            m.clear();
        }
        m.insert(key, read.clone());
    }
    read
}

/// **Restate every live share grant of each `(tenant, version)` in that
/// version's names.** Returns how many grant rows were rewritten. A row
/// already in that version's names, or under no recorded version, or across
/// a step that renames nothing, is left as it is. Each row is rewritten
/// only if it still reads as it was read, so 2 nodes doing this at once
/// rewrite it once. A registry not made yet holds none.
pub async fn follow(
    control: &Pool,
    tenants: &[(String, String)],
    at: u64,
) -> Result<usize, ordo_fault::StoreFault> {
    if tenants.is_empty() {
        return Ok(0);
    }
    let version_of: BTreeMap<&str, &str> = tenants
        .iter()
        .map(|(s, v)| (s.as_str(), v.as_str()))
        .collect();
    let list = version_of
        .keys()
        .map(|s| sql_lit(s))
        .collect::<Vec<_>>()
        .join(", ");
    let rows = match control
        .rows(&format!(
            "SELECT \"$space\", \"grant_id\", \"op\", \"pin\" FROM \"$capabilitygrant\" \
             WHERE \"$space\" IN ({list}) AND starts_with(\"grant_id\", {}) \
               AND \"revoked_at\" IS NULL AND \"expires\" > {at}",
            sql_lit(SHARE_GRANT_PREFIX)
        ))
        .await
    {
        Ok(r) => r,
        Err(e) if e.is_missing_table() => return Ok(0),
        Err(e) => return Err(ordo_exec::store_fault_in("the grant registry", e)),
    };
    let mut rewritten = 0;
    for r in rows {
        let mut it = r.into_iter();
        let (Some(Some(space)), Some(Some(grant)), Some(Some(op)), Some(Some(text))) =
            (it.next(), it.next(), it.next(), it.next())
        else {
            continue;
        };
        let Some(to) = version_of.get(space.as_str()) else {
            continue;
        };
        let Some(pin) = ordo_identity::decode_pins(&text).and_then(|p| p.get(&op).cloned()) else {
            continue;
        };
        let Some(from) = pin.version.as_deref().filter(|v| v != to) else {
            continue;
        };
        let Some(map) = map_between(control, from, to).await else {
            continue;
        };
        if map.is_empty() {
            continue;
        }
        let new_op = map.op(&op);
        let new_pin = translate(&map, &pin, to);
        // A share the rename does not reach is left byte for byte.
        let same = OpPin {
            version: pin.version.clone(),
            ..new_pin.clone()
        };
        if new_op == op && same == pin {
            continue;
        }
        let encoded = ordo_identity::encode_pins(&BTreeMap::from([(new_op.clone(), new_pin)]));
        let done = control
            .rows(&format!(
                "UPDATE \"$capabilitygrant\" g SET \"op\" = {n}, \"pin\" = {p} \
                 WHERE g.\"$space\" = {s} AND g.\"grant_id\" = {id} AND g.\"op\" = {o} \
                   AND g.\"pin\" = {t} \
                   AND ({n} = {o} OR NOT EXISTS (SELECT 1 FROM \"$capabilitygrant\" c \
                     WHERE c.\"$space\" = {s} AND c.\"grant_id\" = {id} AND c.\"op\" = {n})) \
                 RETURNING g.\"op\"",
                n = sql_lit(&new_op),
                p = sql_lit(&encoded),
                s = sql_lit(&space),
                id = sql_lit(&grant),
                o = sql_lit(&op),
                t = sql_lit(&text),
            ))
            .await
            .map_err(|e| ordo_exec::store_fault_in("the grant registry", e))?;
        rewritten += done.len();
    }
    Ok(rewritten)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ordo_identity::principal::ManifestHash;
    use ordo_identity::EntityPin;

    fn schema(src: &str) -> ordo_schema::Schema {
        ordo_conformance::Fixture::from_source(src, "")
            .expect("compiles")
            .schema
    }

    /// A regression looks like a pin left under an old entity, field or
    /// walk, a pin that does not come back whole on a revert, or a hash
    /// changed (the consent).
    #[test]
    fn a_pin_goes_forward_and_comes_back_whole() {
        let x = schema(
            "domain work @ 1.0.0\n\nentity projects {\n  name: text\n  acl (read, admin)\n}\n\n\
             op allRoots unbounded =\n  projects[id, name]\n",
        );
        let y = schema(
            "domain work @ 1.1.0\n\nentity workstreams (prev: projects) {\n  name: text\n  \
             acl (read, admin)\n}\n\nop allRoots unbounded =\n  workstreams[id, name]\n",
        );
        let mut e = EntityPin::new("projects");
        e.read = ["id".to_string(), "name".to_string()].into();
        e.read_guard = GuardPin::Walk("projectsAccess(member == $caller)".into());
        let mut a = EntityPin::new("projectsAccess");
        a.read = ["member".to_string(), "project".to_string()].into();
        let pin = OpPin {
            manifest_hash: ManifestHash([7; 32]),
            unguarded: false,
            entities: vec![e, a],
            version: Some("1.0.0".into()),
            contract: true,
        };
        let forward = translate(&NameMap::between(&x, &y), &pin, "1.1.0");
        let names: Vec<&str> = forward.entities.iter().map(|e| e.entity.as_str()).collect();
        assert_eq!(names, ["workstreams", "workstreamsAccess"]);
        assert_eq!(
            forward.entities[0].read_guard,
            GuardPin::Walk("workstreamsAccess(member == $caller)".into())
        );
        assert!(forward.entities[1].read.contains("workstream"));
        assert_eq!(forward.manifest_hash, pin.manifest_hash);
        assert_eq!(forward.version.as_deref(), Some("1.1.0"));
        let back = translate(&NameMap::between(&y, &x), &forward, "1.0.0");
        assert_eq!(back, pin);
    }
}
