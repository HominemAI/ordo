//! **The names a step's renames carry across** (owner, 2026-12-22: internal
//! references are updated when a change is applied).
//!
//! Something stored outside the program can name its ops, entities and
//! fields: a guest share stores the ops it opens and pins the entities and
//! fields they reach. A [`NameMap`] says what each of those names is called
//! on the other side of one step, in either direction, so a store can be
//! rewritten forward at a switch and back at a revert.
//!
//! Only renames are carried: an entity `(prev: x)`, its `acl` link and the
//! link's back-ref, and a field `prev(x)` of the same type. A split, a
//! merge, a move or a cast is not a rename, and a name it touches is left as
//! it is, so whatever stored it is refused as before rather than guessed.

use std::collections::{BTreeMap, BTreeSet};

use crate::Schema;

/// The names one step renames, from the side a store was written on to the
/// side it is read on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NameMap {
    /// Old entity name to new.
    entities: BTreeMap<String, String>,
    /// `(old entity, old field)` to the new field.
    fields: BTreeMap<(String, String), String>,
    /// Old field name to new, for a guard walk's text: only a field name
    /// one entity alone declares, renamed to a name no entity declares.
    walk_fields: BTreeMap<String, String>,
    /// Old entity names that are also some field's name, so a walk's
    /// identifier cannot be told apart: left as they are.
    ambiguous: BTreeSet<String>,
}

impl NameMap {
    /// The renames between the program a store was written under (`from`)
    /// and the one it is read under (`to`). Forward when `to` declares the
    /// `prev` marks; backward, for a revert, when `from` does. Empty when
    /// neither renames anything.
    pub fn between(from: &Schema, to: &Schema) -> NameMap {
        let forward = super::renames(Some(from), to);
        if !forward.entities.is_empty() || !forward.fields.is_empty() {
            return NameMap::of(&forward, from, to, false);
        }
        let back = super::renames(Some(to), from);
        NameMap::of(&back, from, to, true)
    }

    /// `r` is the renames from `older` to `newer`; `inverse` reads it from
    /// `newer` back to `older`. `from` and `to` are the store's sides.
    fn of(r: &super::Renames, from: &Schema, to: &Schema, inverse: bool) -> NameMap {
        // Every pair as (older, newer): entity names, then fields keyed by
        // the older entity.
        let mut entities: Vec<(String, String)> = r
            .entities
            .iter()
            .map(|(a, b)| (a.clone(), b.clone()))
            .collect();
        let mut fields: Vec<((String, String), String)> = Vec::new();
        for ((new_entity, old_field), new_field) in &r.fields {
            let old_entity = r.entity_from(new_entity).unwrap_or(new_entity).to_string();
            fields.push(((old_entity, old_field.clone()), new_field.clone()));
        }
        // An `acl` link renamed with its root takes its back-ref with it.
        let newer = if inverse { from } else { to };
        for (old_link, new_link) in &entities {
            if let Some(e) = newer.native(new_link) {
                if let Some((new_col, old_col)) = crate::acl_link_renamed_column(e, old_link) {
                    fields.push(((old_link.clone(), old_col), new_col));
                }
            }
        }
        let mut map = NameMap::default();
        if inverse {
            let back_entity = |old: &str| -> String {
                entities
                    .iter()
                    .find(|(o, _)| o == old)
                    .map(|(_, n)| n.clone())
                    .unwrap_or_else(|| old.to_string())
            };
            for ((old_entity, old_field), new_field) in &fields {
                map.fields.insert(
                    (back_entity(old_entity), new_field.clone()),
                    old_field.clone(),
                );
            }
            entities = entities.into_iter().map(|(a, b)| (b, a)).collect();
        } else {
            map.fields.extend(fields);
        }
        map.entities.extend(entities);
        map.walks(from, to);
        map
    }

    /// Which field names a walk's text may have rewritten, and which
    /// entity names it may not: a name that could be either is left alone.
    fn walks(&mut self, from: &Schema, to: &Schema) {
        let declared = |s: &Schema, name: &str| {
            s.entities
                .iter()
                .filter(|e| e.fields.iter().any(|f| f.name == name))
                .count()
        };
        let mut seen: BTreeMap<&String, usize> = BTreeMap::new();
        for (_, old) in self.fields.keys() {
            *seen.entry(old).or_default() += 1;
        }
        for ((_, old), new) in &self.fields {
            if seen.get(old) == Some(&1) && declared(from, old) == 1 && declared(to, new) == 1 {
                self.walk_fields.insert(old.clone(), new.clone());
            }
        }
        for old in self.entities.keys() {
            if declared(from, old) > 0 {
                self.ambiguous.insert(old.clone());
            }
        }
    }

    /// Does this step rename anything?
    pub fn is_empty(&self) -> bool {
        self.entities.is_empty() && self.fields.is_empty()
    }

    /// An entity's name on the other side.
    pub fn entity(&self, name: &str) -> String {
        self.entities
            .get(name)
            .cloned()
            .unwrap_or_else(|| name.to_string())
    }

    /// The entities renamed, `(old, new)`.
    pub fn entities(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entities.iter().map(|(a, b)| (a.as_str(), b.as_str()))
    }

    /// A field of `entity` (its name on the store's side) on the other side.
    pub fn field(&self, entity: &str, field: &str) -> String {
        self.fields
            .get(&(entity.to_string(), field.to_string()))
            .cloned()
            .unwrap_or_else(|| field.to_string())
    }

    /// An op's name on the other side. Only derived ops carry an entity's
    /// name: `std.<entity>.<verb>`, and the `acl` link's `grant`, `revoke`
    /// and `set...Level`. An op the app developer wrote keeps its name.
    pub fn op(&self, op: &str) -> String {
        if let Some(rest) = op.strip_prefix("std.") {
            if let Some((entity, verb)) = rest.split_once('.') {
                if let Some(to) = self.entities.get(entity) {
                    return format!("std.{to}.{verb}");
                }
            }
        }
        for (from, to) in &self.entities {
            let (old, new) = (crate::derived_op_names(from), crate::derived_op_names(to));
            if let Some(i) = old.iter().position(|o| o == op) {
                return new[i].clone();
            }
        }
        op.to_string()
    }

    /// A guard walk's text with each renamed identifier rewritten. `$`
    /// names are parameters and are left alone; so is a name that could be
    /// an entity or a field, so a walk that needs it no longer matches and
    /// is refused rather than read as another.
    pub fn walk(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut word = String::new();
        let flush = |word: &mut String, out: &mut String| {
            if word.is_empty() {
                return;
            }
            let swapped = if word.starts_with('$') || self.ambiguous.contains(word.as_str()) {
                None
            } else {
                self.entities
                    .get(word.as_str())
                    .or_else(|| self.walk_fields.get(word.as_str()))
            };
            out.push_str(swapped.map(String::as_str).unwrap_or(word));
            word.clear();
        };
        for c in text.chars() {
            if c.is_ascii_alphanumeric() || c == '_' || c == '$' {
                word.push(c);
            } else {
                flush(&mut word, &mut out);
                out.push(c);
            }
        }
        flush(&mut word, &mut out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema(src: &str) -> Schema {
        let program = ordo_syntax::parse_program(src).expect("parses");
        crate::build(&program).expect("builds")
    }

    const X: &str =
        "domain work @ 1.0.0\n\nentity projects {\n  name: text\n  acl (read, admin)\n}\n\n\
                     entity tasks {\n  project -> projects owned\n  title: text?\n}\n";
    const Y: &str =
        "domain work @ 1.1.0\n\nentity workstreams (prev: projects) {\n  name: text\n  \
                     acl (read, admin)\n}\n\nentity tasks {\n  project -> workstreams owned\n  \
                     heading: text? prev(title)\n}\n";

    /// A regression looks like a derived op, a link or its back-ref left
    /// under the old name, or a revert that does not give the old names back.
    #[test]
    fn an_acl_entity_and_a_field_rename_both_ways() {
        let (x, y) = (schema(X), schema(Y));
        let f = NameMap::between(&x, &y);
        assert_eq!(f.entity("projects"), "workstreams");
        assert_eq!(f.entity("projectsAccess"), "workstreamsAccess");
        assert_eq!(f.entity("tasks"), "tasks");
        assert_eq!(f.op("std.projects.get"), "std.workstreams.get");
        assert_eq!(f.op("grantProjectsAccess"), "grantWorkstreamsAccess");
        assert_eq!(f.op("setProjectsAccessLevel"), "setWorkstreamsAccessLevel");
        assert_eq!(f.op("allRoots"), "allRoots");
        assert_eq!(f.field("tasks", "title"), "heading");
        assert_eq!(f.field("projectsAccess", "project"), "workstream");
        assert_eq!(f.field("tasks", "project"), "project");
        assert_eq!(
            f.walk("project.projectsAccess(member == $caller) or title"),
            "project.workstreamsAccess(member == $caller) or heading"
        );
        let b = NameMap::between(&y, &x);
        assert_eq!(b.entity("workstreams"), "projects");
        assert_eq!(
            b.op("std.workstreamsAccess.list"),
            "std.projectsAccess.list"
        );
        assert_eq!(b.field("workstreamsAccess", "workstream"), "project");
        assert_eq!(b.field("tasks", "heading"), "title");
        assert_eq!(
            b.walk("project.workstreamsAccess(member == $caller)"),
            "project.projectsAccess(member == $caller)"
        );
        assert!(NameMap::between(&x, &x).is_empty());
    }
}
