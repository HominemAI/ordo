//! **Stored grants follow a rename** (owner, 2026-12-22: internal
//! references are updated when a change is applied; board task
//! `renames-a-guest-share-stops-working`. Owner, 2026-12-24: an approval
//! follows "when only the name changed").
//!
//! A capability grant stores, per op, the op's name and its pin: the
//! entities and fields the op reached and the guard walks that bounded its
//! rows, under the version the tenant served when it was consented. Every
//! grant is one: a guest share (`shr_`, a window or a link), and an
//! approval a person gave an agent or an integration (the grant a
//! delegation's consent mints beside it). A step that renames an entity
//! (`prev`), its `acl` link with it, or a field (`prev`) gives the derived
//! ops and the pins new names, and a grant left under the old ones is
//! refused.
//!
//! [`follow`] restates each live grant of a tenant in the names of the
//! version the tenant serves now: the op through
//! [`ordo_schema::prev::NameMap::op`], the pin through [`translate`], and
//! the pin stamped with that version. A delegation's request row keeps the
//! list of ops the person approved (`granted_ops`); it follows with its
//! grant. It is keyed on the two versions, not on the path that moved the
//! tenant, so one function serves every path:
//!
//! - the switch of a move with dual writes, before the grants the new
//!   version refuses are recorded killed ([`crate::grant_kills`]), so a
//!   grant is judged under the names it will be read by;
//! - every node, for each tenant whose pin it saw move (`ordo apply`, a
//!   stored step activated, a rollout, a revert, `ordo versions pin`);
//! - opening a window and closing one, so a node that missed the pin's
//!   nudge still reads current names.
//!
//! A token already in a caller's hands (an agent's, or a guest's window)
//! carries the names it was minted with. The door reads it through the
//! same [`translate`] ([`restater`], `ordo_identity::AccessEngine::restated`).
//! The map comes from the versions the node serves, or, for a version it
//! has not read, from the stored versions ([`load_map`]), which the door
//! reads before it decides. So a token reads the same on every replica and
//! after a restart.
//!
//! A revert is the same call the other way: the map between the two
//! versions is read backward ([`ordo_schema::prev::NameMap::between`]), so
//! the names go back to what the person consented to.
//!
//! **Only the name changes.** The pin's consented manifest hash and its
//! reach are kept. The hash is over the op's manifest, which names the
//! entities and fields, so across a rename it never matches, and the door
//! compares the restated pin with the new op as a redeploy is compared
//! (`ordo_identity::compare`): the same entities, fields read and written,
//! guards, `$caller` restriction, tree walks and `unguarded` mark pass; any
//! more of them is an expansion, and the grant is dead until the person
//! consents again. A narrowing applies, as at any redeploy.
//!
//! Not carried: a split, a merge, a move or a cast (not a rename); a grant
//! or a token whose version is no longer stored (pruned), refused as
//! `versions_disagree`, which names the fix; and the op list of a
//! delegation request not yet approved, which names no version.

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

/// **The renames between two stored versions, read from their sources**
/// in the control database's version registry, the same record a revert
/// reads to go back. Every node can read it, so the answer does not depend
/// on what a node served since it started. Remembered once read. `None` is
/// a version no longer stored (pruned) or one that does not compile here:
/// a grant pinned under it cannot be restated and is refused as before. A
/// store that did not answer keeps its class (busy or broken) and is not
/// remembered, so the next call asks again.
pub async fn load_map(
    control: &Pool,
    from: &str,
    to: &str,
) -> Result<Option<Arc<NameMap>>, ordo_fault::StoreFault> {
    let key = (from.to_string(), to.to_string());
    if let Some(m) = maps().lock().ok().and_then(|m| m.get(&key).cloned()) {
        return Ok(m);
    }
    let schema = |source: String| {
        ordo_conformance::Fixture::from_source(&source, "")
            .ok()
            .map(|f| f.schema)
    };
    let v = crate::versions::Versions::on(control);
    let read = match (
        v.get(from).await.map_err(ordo_fault::StoreFault::from)?,
        v.get(to).await.map_err(ordo_fault::StoreFault::from)?,
    ) {
        (Some(a), Some(b)) => match (schema(a.source), schema(b.source)) {
            (Some(x), Some(y)) => Some(Arc::new(NameMap::between(&x, &y))),
            _ => None,
        },
        _ => None,
    };
    remember(key, read.clone());
    Ok(read)
}

/// [`load_map`], for a caller that treats a store that did not answer as
/// no map.
pub async fn map_between(control: &Pool, from: &str, to: &str) -> Option<Arc<NameMap>> {
    load_map(control, from, to).await.ok().flatten()
}

/// Forget every map this node read, as a restart does. For tests that
/// stand up a fresh node in the same process.
#[doc(hidden)]
pub fn forget_maps() {
    if let Ok(mut m) = maps().lock() {
        m.clear();
    }
}

fn remember(key: (String, String), map: Option<Arc<NameMap>>) {
    if let Ok(mut m) = maps().lock() {
        // Bounded: a node serves a few versions at once.
        if m.len() > 256 {
            m.clear();
        }
        m.insert(key, map);
    }
}

fn known(from: &str, to: &str) -> Option<Arc<NameMap>> {
    let key = (from.to_string(), to.to_string());
    maps().lock().ok()?.get(&key).cloned().flatten()
}

/// A token's pins in the names of version `to`, each read from the version
/// it was pinned under through `map_of`. `None` when no pin is renamed.
fn restate_with(
    pins: &BTreeMap<String, OpPin>,
    to: &str,
    map_of: impl Fn(&str) -> Option<Arc<NameMap>>,
) -> Option<BTreeMap<String, OpPin>> {
    let mut changed = false;
    let mut out = BTreeMap::new();
    for (op, pin) in pins {
        let map = pin
            .version
            .as_deref()
            .filter(|v| *v != to)
            .and_then(&map_of)
            .filter(|m| !m.is_empty());
        match map {
            Some(map) => {
                changed = true;
                out.insert(map.op(op), translate(&map, pin, to));
            }
            None => {
                out.insert(op.clone(), pin.clone());
            }
        }
    }
    // Two ops that land on one name are not a rename a grant can carry.
    (changed && out.len() == pins.len()).then_some(out)
}

/// **What the door reads a token through** (`ordo_identity::RestatePins`):
/// the renames between every 2 of `versions`, the versions a node serves
/// with their schemas, read once here. Each is also remembered beside the
/// maps [`follow`] reads, so a token pinned under a version this node
/// served earlier is still read after that version is unloaded.
pub fn restater(versions: &[(String, &ordo_schema::Schema)]) -> ordo_identity::RestatePins {
    let mut served: HashMap<(String, String), Arc<NameMap>> = HashMap::new();
    for (a, x) in versions {
        for (b, y) in versions {
            if a == b {
                continue;
            }
            let map = Arc::new(NameMap::between(x, y));
            remember((a.clone(), b.clone()), Some(map.clone()));
            served.insert((a.clone(), b.clone()), map);
        }
    }
    Arc::new(move |pins, to| {
        restate_with(pins, to, |from| {
            served
                .get(&(from.to_string(), to.to_string()))
                .cloned()
                .or_else(|| known(from, to))
        })
    })
}

/// **Restate every live grant of each `(tenant, version)` in that
/// version's names**: guest shares and the approvals people gave agents and
/// integrations alike. Returns how many grant rows were rewritten. A row
/// already in that version's names, or under no recorded version, or across
/// a step that renames nothing, is left as it is. Each row is rewritten
/// only if it still reads as it was read, so 2 nodes doing this at once
/// rewrite it once. A registry not made yet holds none.
///
/// The op list a delegation's request row keeps for its grant follows in
/// the same pass. Each rewrite is said on the node's log, naming the grant,
/// both op names and both versions.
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
             WHERE \"$space\" IN ({list}) \
               AND \"revoked_at\" IS NULL AND \"expires\" > {at}"
        ))
        .await
    {
        Ok(r) => r,
        Err(e) if e.is_missing_table() => return Ok(0),
        Err(e) => return Err(ordo_exec::store_fault_in("the grant registry", e)),
    };
    let mut rewritten = 0;
    // Each approval's request row, once per grant, with the map its pins
    // were read across.
    let mut requests: BTreeMap<(String, String), Arc<NameMap>> = BTreeMap::new();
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
        let Some(map) = load_map(control, from, to).await? else {
            continue;
        };
        if map.is_empty() {
            continue;
        }
        let new_op = map.op(&op);
        let new_pin = translate(&map, &pin, to);
        // A grant the rename does not reach is left byte for byte.
        let same = OpPin {
            version: pin.version.clone(),
            ..new_pin.clone()
        };
        if new_op == op && same == pin {
            continue;
        }
        if !grant.starts_with(SHARE_GRANT_PREFIX) {
            requests
                .entry((space.clone(), grant.clone()))
                .or_insert_with(|| map.clone());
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
        if !done.is_empty() {
            eprintln!(
                "grants: tenant {space}: grant {grant} follows `{op}` to `{new_op}` \
                 ({from} to {to})"
            );
        }
        rewritten += done.len();
    }
    for ((space, grant), map) in requests {
        follow_request(control, &space, &grant, &map).await?;
    }
    Ok(rewritten)
}

/// The ops a delegation's request row lists as approved, in the names
/// `map` gives them. Rewritten only if it still reads as it was read. A
/// grant no request names, or a table not made yet, is left alone.
async fn follow_request(
    control: &Pool,
    space: &str,
    grant: &str,
    map: &NameMap,
) -> Result<(), ordo_fault::StoreFault> {
    let fault = |e| ordo_exec::store_fault_in("the delegation requests", e);
    let rows = match control
        .rows(&format!(
            "SELECT \"granted_ops\" FROM \"$delegation_request\" \
             WHERE \"$space\" = {} AND \"grant_id\" = {} AND \"granted_ops\" IS NOT NULL",
            sql_lit(space),
            sql_lit(grant)
        ))
        .await
    {
        Ok(r) => r,
        Err(e) if e.is_missing_table() => return Ok(()),
        Err(e) => return Err(fault(e)),
    };
    for old in rows
        .into_iter()
        .filter_map(|r| r.into_iter().next().flatten())
    {
        // Kept as the ceremony keeps it: sorted and comma-joined.
        let ops: std::collections::BTreeSet<String> = old
            .split(',')
            .map(str::trim)
            .filter(|o| !o.is_empty())
            .map(|o| map.op(o))
            .collect();
        let new = ops.into_iter().collect::<Vec<_>>().join(",");
        if new == old {
            continue;
        }
        control
            .rows(&format!(
                "UPDATE \"$delegation_request\" SET \"granted_ops\" = {} \
                 WHERE \"$space\" = {} AND \"grant_id\" = {} AND \"granted_ops\" = {}",
                sql_lit(&new),
                sql_lit(space),
                sql_lit(grant),
                sql_lit(&old)
            ))
            .await
            .map_err(fault)?;
    }
    Ok(())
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
