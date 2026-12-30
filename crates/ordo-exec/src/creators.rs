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
//! # What counts as taking access away
//!
//! Every access row deleted or given to another member, whoever or whatever
//! did it: a person, a routine, a function a trigger woke, the system. Only
//! a backfill's own delete does not count (it takes back what it gave), nor
//! one that goes with its row. A row split off another counts what was
//! taken on the whole.
//!
//! Entries are verified against each other as they are read
//! ([`verify_stored_from`]): an altered entry, or one a newer Ordo wrote,
//! stops the read rather than decide who may open a row. The check starts at
//! the first entry stored and no signature is read: it finds an entry
//! altered, not a tail cut off or a log written over whole. `ordo verify`
//! holds the log against its signed checkpoints.

use std::collections::{BTreeMap, BTreeSet};

use ordo_commandlog::{
    read_group, verify_stored_from, Actor, ChainHash, CommandGroup, CommandKind, Image, SpaceId,
    StoredGroup, Value, BACKFILL_COMPONENT, REVERT_PREFIX, VERIFY_BATCH,
};

use crate::chain_agreement::Db;
use crate::commandlog::rows_from;
use crate::import::IMPORT_PREFIX;
use crate::PoolError;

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
    /// Each access entity those names derive.
    links: BTreeMap<String, Link>,
    /// The next entry to read, and the hash it must follow.
    at: Option<(u64, ChainHash)>,
    /// `(entity, row)`: the person, or `None` when nobody made it.
    made: BTreeMap<(String, String), Option<String>>,
    /// Rows made and not deleted since.
    live: BTreeSet<(String, String)>,
    /// Whose access to which row was taken away, by anything but a
    /// backfill, and not given back.
    taken: BTreeSet<Held>,
}

/// An access entity's ref to the row, and the row's [`Origin::key`].
#[derive(Debug)]
struct Link {
    back: String,
    key: Option<String>,
}

/// One member's access to one row: the key of the origin the row's id is
/// one of, the id there, the member. Names with no key share their ids.
type Held = (Option<String>, String, String);

impl Link {
    /// The access an access row's image gives.
    fn held(&self, image: &Option<Image>) -> Option<Held> {
        let id = |f: &str| match image.as_ref()?.get(f)? {
            Value::Id(v) | Value::Text(v) => Some(v.clone()),
            _ => None,
        };
        Some((self.key.clone(), id(&self.back)?, id("member")?))
    }
}

/// The backfill worker's own act: `system:backfill`, or with its step.
fn by_backfill(actor: &Actor) -> bool {
    matches!(actor, Actor::System(c) if c
        .strip_prefix(BACKFILL_COMPONENT)
        .is_some_and(|step| step.is_empty() || step.starts_with(':')))
}

impl Creators {
    /// `origins`: the entity first, then what its rows came from.
    pub fn of(space: &str, origins: &[Origin]) -> Creators {
        Creators {
            space: SpaceId(space.to_string()),
            origins: origins.to_vec(),
            links: origins
                .iter()
                .map(|o| {
                    let (link, back) = ordo_schema::acl_link_names(&o.entity);
                    let key = o.key.clone();
                    (link, Link { back, key })
                })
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
    ///
    /// A caller inside a transaction passes it, so it asks the pool for no
    /// second connection while it holds one.
    pub async fn read_on(&mut self, db: Db<'_>) -> Result<(), LogUnread> {
        // Asked first there: a statement that fails ends the transaction.
        if let Db::Tx(tx) = db {
            match tx.table_exists("$commandlog").await {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(e) => return Err(LogUnread::Store(e)),
            }
        }
        loop {
            let from = self.at.map_or(0, |(i, _)| i);
            let page = match rows_from(db, &self.space, from, VERIFY_BATCH).await {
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
        let counts = !by_backfill(&g.actor);
        // The rows this group deletes: their access goes with them.
        let gone: BTreeSet<(Option<String>, String)> = g
            .commands
            .iter()
            .filter(|c| c.kind == CommandKind::Delete)
            .flat_map(|c| self.keys_of(&c.entity).map(|k| (k, c.row_id.clone())))
            .collect();
        for c in &g.commands {
            if let Some(link) = self.links.get(&c.entity) {
                // A create holds no `before` and a delete no `after`; a
                // change of member or row holds both.
                let (was, is) = (link.held(&c.before), link.held(&c.after));
                if was == is {
                    continue;
                }
                if let Some(was) =
                    was.filter(|w| counts && !gone.contains(&(w.0.clone(), w.1.clone())))
                {
                    self.taken.insert(was);
                }
                if let Some(is) = is {
                    self.taken.remove(&is);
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
                    if self.live.insert(at.clone()) {
                        // A new row by a deleted one's id: nothing was
                        // taken from it yet.
                        let keys: Vec<_> = self.keys_of(&c.entity).collect();
                        self.taken
                            .retain(|(k, id, _)| *id != c.row_id || !keys.contains(k));
                    } else if self.made.get(&at).is_some_and(|p| p.as_deref() != person) {
                        person = None;
                    }
                    self.made.insert(at, person.map(String::from));
                }
            }
        }
    }

    /// The key of each origin logged as `entity`.
    fn keys_of<'a>(&'a self, entity: &'a str) -> impl Iterator<Item = Option<String>> + 'a {
        self.origins
            .iter()
            .filter(move |o| o.entity == entity)
            .map(|o| o.key.clone())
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

    /// Whether `member`'s access to row `id` was taken away, on the row or
    /// on the one it was split from.
    pub fn taken_from(&self, id: &str, member: &str) -> bool {
        self.origins.iter().any(|o| {
            o.id_of(id).is_some_and(|there| {
                self.taken
                    .contains(&(o.key.clone(), there.to_string(), member.to_string()))
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ordo_commandlog::{Command, CommandId, CorrelationId, Timestamp};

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

    /// Access taken away counts whatever took it, on the whole as on the
    /// part, until it is given back. A backfill's own delete, and one that
    /// goes with its row, do not.
    #[test]
    fn what_counts_as_access_taken_away() {
        let part = Origin {
            entity: "person".into(),
            key: Some("adr".into()),
        };
        let mut c = Creators::of("s", &[Origin::named("address"), part]);
        let access = |entity: &str, row: &str, was: Option<&str>, is: Option<&str>| {
            let (link, back) = ordo_schema::acl_link_names(entity);
            let image = |m: &str| -> Image {
                [
                    (back.clone(), Value::Id(row.into())),
                    ("member".to_string(), Value::Id(m.into())),
                ]
                .into_iter()
                .collect()
            };
            let mut g = group("g", "ada", &link, "x", CommandKind::Converge);
            g.commands[0].kind = match (was, is) {
                (None, _) => CommandKind::Create,
                (_, None) => CommandKind::Delete,
                _ => CommandKind::Converge,
            };
            g.commands[0].before = was.map(image);
            g.commands[0].after = is.map(image);
            g
        };
        let by = |mut g: CommandGroup, actor: Actor| {
            g.actor = actor;
            g
        };
        let system = |c: &str| Actor::System(c.into());
        let bob = Some("bob");
        c.take(&by(
            access("address", "a1", bob, None),
            Actor::Routine("tidy".into()),
        ));
        c.take(&by(access("address", "a2", bob, None), system("cleanup")));
        c.take(&by(
            access("address", "a3", bob, None),
            system("backfill:st1"),
        ));
        c.take(&by(
            access("address", "a4", bob, None),
            system("backfiller"),
        ));
        c.take(&access("address", "a5", bob, Some("ada")));
        c.take(&access("person", "p1", bob, None));
        // Given back.
        c.take(&access("address", "a6", bob, None));
        c.take(&access("address", "a6", None, bob));
        // Gone with its row, then put back by an undo.
        let mut both = access("address", "a7", bob, None);
        both.commands
            .extend(group("g", "ada", "address", "a7", CommandKind::Delete).commands);
        c.take(&both);
        // Taken, and the id made again.
        c.take(&access("address", "a8", bob, None));
        c.take(&group("g", "bob", "address", "a8", CommandKind::Create));
        let taken: Vec<&str> = [
            "a1", "a2", "a3", "a4", "a5", "a6", "a7", "a8", "adr_p1", "p1",
        ]
        .into_iter()
        .filter(|id| c.taken_from(id, "bob"))
        .collect();
        assert_eq!(taken, ["a1", "a2", "a4", "a5", "adr_p1"]);
        assert!(!c.taken_from("a5", "ada"));
    }
}
