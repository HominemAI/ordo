//! **Who made each row of an entity, read from a space's command log.**
//!
//! The command log is the only record of who made a row: the row holds no
//! author. A step that adds `acl` to an entity with rows reads it here
//! (owner, `forward-gaps` ask 4: *"creator from the command log"*).
//!
//! # What counts as making a row
//!
//! - The `create` entry of the row, attributed to a person
//!   ([`Actor::person`](ordo_commandlog::Actor::person)): the caller, or the
//!   person an agent called for.
//! - An import's entry names the caller who brought the rows in, not who
//!   made them, so it names no person here.
//! - An undo that puts a deleted row back leaves its creator as it was.
//! - A row no stored entry makes is unknown: the log was pruned below it.
//!   A checkpoint keeps a hash and a position, never an actor, so nothing
//!   that is left can say.
//!
//! Entries are verified against each other as they are read
//! ([`verify_stored_from`]): an altered entry, or one a newer Ordo wrote,
//! stops the read rather than decide who may open a row.

use std::collections::{BTreeMap, BTreeSet};

use ordo_commandlog::{
    read_group, verify_stored_from, ChainHash, CommandGroup, CommandKind, SpaceId, StoredGroup,
    Value, REVERT_PREFIX, VERIFY_BATCH,
};

use crate::commandlog::PgStore;
use crate::import::IMPORT_PREFIX;
use crate::{Pool, PoolError};

/// One entity a row's creation may be logged under: the entity itself, a
/// name it had before, or the entity its rows were split from.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Origin {
    pub entity: String,
    /// For rows made from another entity's: their id is `<key>_<id there>`
    /// (`overlay::part_id_sql`). `None`: one id under both names.
    pub key: Option<String>,
}

impl Origin {
    pub fn named(entity: &str) -> Origin {
        Origin {
            entity: entity.to_string(),
            key: None,
        }
    }

    /// The id row `id` has in this entity, when it can be one of its rows.
    fn id_of<'a>(&self, id: &'a str) -> Option<&'a str> {
        match &self.key {
            None => Some(id),
            Some(k) => id.strip_prefix(k.as_str())?.strip_prefix('_'),
        }
    }
}

/// What the log says of a row's creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Maker<'a> {
    Person(&'a str),
    /// A system, a routine, a source or an import made it.
    NoPerson,
    /// No stored entry makes it.
    NotLogged,
}

/// Why a space's log could not say.
#[derive(Debug)]
pub enum LogUnread {
    /// It does not verify, or a newer Ordo wrote an entry. Names the space
    /// and the entry, never what it holds.
    Broken(String),
    Store(PoolError),
}

/// The creators of one space's rows, and which of them lost their access
/// to a row since, read up to an entry of its log.
#[derive(Debug)]
pub struct Creators {
    space: SpaceId,
    origins: Vec<Origin>,
    /// Each access entity those names derive, with its ref to the row.
    links: BTreeMap<String, String>,
    /// The next entry to read, and the hash it must follow.
    at: Option<(u64, ChainHash)>,
    /// `(entity, row)`: the person, or `None` when nobody made it.
    made: BTreeMap<(String, String), Option<String>>,
    /// Rows made and not deleted since.
    live: BTreeSet<(String, String)>,
    /// `(row, member)` whose access row was deleted by anyone but a
    /// backfill, and not given back.
    taken: BTreeSet<(String, String)>,
}

impl Creators {
    /// `origins`: the entity first, then what its rows came from.
    pub fn of(space: &str, origins: &[Origin]) -> Creators {
        Creators {
            space: SpaceId(space.to_string()),
            origins: origins.to_vec(),
            links: origins
                .iter()
                .filter(|o| o.key.is_none())
                .map(|o| ordo_schema::acl_link_names(&o.entity))
                .collect(),
            at: None,
            made: BTreeMap::new(),
            live: BTreeSet::new(),
            taken: BTreeSet::new(),
        }
    }

    /// Read the log on from where the last read ended, to its end now. A
    /// row and its entry commit together, so a caller that has seen a row
    /// finds its entry here when there is one.
    pub async fn read_on(&mut self, pool: &Pool) -> Result<(), LogUnread> {
        let store = PgStore::new(pool.clone(), tokio::runtime::Handle::current());
        loop {
            let from = self.at.map_or(0, |(i, _)| i);
            let page = match store.try_rows(&self.space, from, VERIFY_BATCH).await {
                Ok(p) => p,
                // Nothing was ever written there through Ordo.
                Err(e) if e.is_missing_table() => return Ok(()),
                Err(e) => return Err(LogUnread::Store(e)),
            };
            let Some((first, row)) = page.first() else {
                return Ok(());
            };
            // The first entry stored: a prune may have removed those below.
            let (index, anchor) = self.at.unwrap_or((*first, row.prev));
            let rows: Vec<_> = page.into_iter().map(|(_, r)| r).collect();
            let intact = verify_stored_from(&self.space, &rows, anchor, index as usize)
                .map_err(|t| LogUnread::Broken(t.to_string()))?;
            if let Some((i, _)) = intact.newer.first() {
                return Err(LogUnread::Broken(format!(
                    "space `{}`: a newer Ordo wrote the entry at index {i}, which this one \
                     cannot read",
                    self.space
                )));
            }
            for r in &rows {
                if let Ok(StoredGroup::Known(g)) = read_group(&r.body) {
                    self.take(&g);
                }
            }
            self.at = Some((index + rows.len() as u64, intact.head));
        }
    }

    fn take(&mut self, g: &CommandGroup) {
        let undo = g.correlation.0.starts_with(REVERT_PREFIX);
        let imported = g.correlation.0.starts_with(IMPORT_PREFIX);
        for c in &g.commands {
            if let Some(back) = self.links.get(&c.entity) {
                let image = match c.kind {
                    CommandKind::Delete if g.actor.person().is_some() => &c.before,
                    CommandKind::Create => &c.after,
                    _ => continue,
                };
                let id = |f: &str| match image.as_ref()?.get(f)? {
                    Value::Id(v) | Value::Text(v) => Some(v.clone()),
                    _ => None,
                };
                let Some(pair) = id(back).zip(id("member")) else {
                    continue;
                };
                if c.kind == CommandKind::Delete {
                    self.taken.insert(pair);
                } else {
                    self.taken.remove(&pair);
                }
                continue;
            }
            if !self.origins.iter().any(|o| o.entity == c.entity) {
                continue;
            }
            let at = (c.entity.clone(), c.row_id.clone());
            match c.kind {
                CommandKind::Converge => {}
                CommandKind::Delete => {
                    self.live.remove(&at);
                }
                // Put back by an undo: whoever made it did.
                CommandKind::Create if undo => {
                    self.live.insert(at);
                }
                CommandKind::Create => {
                    let mut person = g.actor.person().filter(|_| !imported);
                    // Made twice with no delete between: the name was given
                    // to another entity since, and which row this is cannot
                    // be told. Nobody is named.
                    if !self.live.insert(at.clone())
                        && self.made.get(&at).is_some_and(|p| p.as_deref() != person)
                    {
                        person = None;
                    }
                    self.made.insert(at, person.map(String::from));
                }
            }
        }
    }

    /// Who made row `id` of the entity.
    pub fn maker_of(&self, id: &str) -> Maker<'_> {
        self.origins
            .iter()
            .find_map(|o| self.made.get(&(o.entity.clone(), o.id_of(id)?.to_string())))
            .map_or(Maker::NotLogged, |p| {
                p.as_deref().map_or(Maker::NoPerson, Maker::Person)
            })
    }

    /// Whether `member`'s access to row `id` was taken away by a person.
    pub fn taken_from(&self, id: &str, member: &str) -> bool {
        self.taken.contains(&(id.to_string(), member.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ordo_commandlog::{Actor, Command, CommandId, CorrelationId, Image, Timestamp};

    fn group(
        correlation: &str,
        who: &str,
        entity: &str,
        id: &str,
        kind: CommandKind,
    ) -> CommandGroup {
        let img = Some(Image::new());
        CommandGroup {
            correlation: CorrelationId(correlation.into()),
            actor: Actor::User(who.into()),
            owner_administration: false,
            restored_unverified: false,
            restore: None,
            backfill: None,
            commands: vec![Command {
                id: CommandId("c".into()),
                space: SpaceId("s".into()),
                entity: entity.into(),
                row_id: id.into(),
                kind,
                before: img.clone().filter(|_| kind != CommandKind::Create),
                after: img.filter(|_| kind != CommandKind::Delete),
                at: Timestamp(0),
            }],
        }
    }

    /// A row is found under each name it had, and one the log cannot tell
    /// apart is nobody's.
    #[test]
    fn who_made_a_row_across_names_undos_and_reuse() {
        let part = Origin {
            entity: "person".into(),
            key: Some("adr".into()),
        };
        let mut c = Creators::of(
            "s",
            &[Origin::named("address"), Origin::named("home"), part],
        );
        use CommandKind::{Create, Delete};
        for (correlation, who, entity, id, kind) in [
            ("g1", "ada", "person", "p1", Create),
            ("g2", "bob", "home", "h1", Create),
            // Deleted and made again by another person: theirs.
            ("g3", "ada", "address", "a1", Create),
            ("g4", "ada", "address", "a1", Delete),
            ("g5", "bob", "address", "a1", Create),
            // Put back by an undo: still who made it.
            ("g6", "ada", "address", "a2", Create),
            ("g7", "bob", "address", "a2", Delete),
            ("rev-g7", "bob", "address", "a2", Create),
            // Made twice with no delete: another entity's row by one name.
            ("g8", "ada", "home", "h2", Create),
            ("g9", "bob", "home", "h2", Create),
            // Brought in by an import, and put back with no creation left.
            ("cg_import_1", "ada", "address", "a3", Create),
            ("rev-g0", "ada", "address", "a4", Create),
        ] {
            c.take(&group(correlation, who, entity, id, kind));
        }
        assert_eq!(c.maker_of("adr_p1"), Maker::Person("ada"));
        assert_eq!(c.maker_of("p1"), Maker::NotLogged);
        assert_eq!(c.maker_of("h1"), Maker::Person("bob"));
        assert_eq!(c.maker_of("a1"), Maker::Person("bob"));
        assert_eq!(c.maker_of("a2"), Maker::Person("ada"));
        assert_eq!(c.maker_of("h2"), Maker::NoPerson);
        assert_eq!(c.maker_of("a3"), Maker::NoPerson);
        assert_eq!(c.maker_of("a4"), Maker::NotLogged);
    }
}
