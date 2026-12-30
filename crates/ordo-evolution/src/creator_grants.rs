//! **The rows an entity already has when it gains `acl`** (A6; owner,
//! `forward-gaps` ask 4: *"creator from the command log"*; and
//! `evolution-the-4-schema-changes-still` ask 1: nobody but the tenant's
//! owners where the log names no creator, or one who has left).
//!
//! What a step gives each row, decided here and written by the backfill
//! worker (`crate::backfill`):
//!
//! - the person who made it holds the access a create grants
//!   ([`CreatorAccess`], the create's own code), when they are a member of
//!   the tenant now ([`members_sql`], the create's own rule);
//! - any other row gets no access row. The tenant's owners reach it (DL
//!   §acl, bootstrap rule 6), and it is listed with why, never with a name.
//!
//! The pre-check counts the same decisions ([`count`]) and writes nothing.

use std::collections::{BTreeMap, BTreeSet};

use ordo_exec::chain_agreement::Db;
use ordo_exec::creators::{Creators, LogUnread, Maker, Origin};
use ordo_exec::{sql_lit, Pool, PoolError};
use ordo_schema::ddl::q;
use ordo_write::creator_access::{members_sql, CreatorAccess};
use serde_json::{json, Value};

const SPACE: &str = ordo_schema::ddl::SPACE_COLUMN;

/// Rows the pre-check reads at once.
const PAGE: usize = 5_000;

/// Why a row's creator got no access row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OwnersOnly {
    NotInLog,
    NoPerson,
    NotAMember,
    TakenAway,
}

impl OwnersOnly {
    pub fn class(self) -> &'static str {
        match self {
            OwnersOnly::NotInLog => "not_in_log",
            OwnersOnly::NoPerson => "no_person",
            OwnersOnly::NotAMember => "not_a_member",
            OwnersOnly::TakenAway => "taken_away",
        }
    }

    /// The row's part of a sentence that starts "it was", for a list. Never
    /// says who.
    pub fn words(self) -> &'static str {
        match self {
            OwnersOnly::NotInLog => "made before the first entry the log still holds",
            OwnersOnly::NoPerson => "made by an import, a routine or the system",
            OwnersOnly::NotAMember => "made by someone who is not a member",
            OwnersOnly::TakenAway => "taken away from who made it since",
        }
    }
}

/// The access a step gives an entity's rows, and the names their creation
/// may be logged under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatorGrants {
    pub entity: String,
    pub access: CreatorAccess,
    /// What the rows came from, the entity itself left out: read from the
    /// deployment's stored plans when a step runs, never part of a plan.
    pub origins: Vec<Origin>,
}

impl CreatorGrants {
    /// A log reader for one space's rows of the entity.
    pub fn creators(&self, space: &str) -> Creators {
        let mut all = vec![Origin::named(&self.entity)];
        all.extend(self.origins.iter().cloned());
        Creators::of(space, &all)
    }

    /// The id of the access row a step grants on row `id`: one per row, so
    /// a walk run again finds it, and a rollback takes back no other.
    pub fn id_of(&self, id: &str) -> String {
        format!("{}_creator_{id}", self.access.key)
    }

    /// The same id in SQL, over the row's id `id`.
    fn id_sql(&self, id: &str) -> String {
        format!(
            "({} || {id})",
            sql_lit(&format!("{}_creator_", self.access.key))
        )
    }

    /// What a row's content hash reads: the member and level of the access
    /// row the step granted on it, or null.
    pub fn granted_sql(&self) -> String {
        format!(
            "(SELECT a.\"member\" || ':' || a.\"level\" FROM {l} a WHERE a.{sp} = {t}.{sp} \
             AND a.{b} = {t}.\"id\" AND a.\"id\" = {id})",
            l = q(&self.access.link),
            sp = q(SPACE),
            t = q(&self.entity),
            b = q(&self.access.back),
            id = self.id_sql(&format!("{}.\"id\"", q(&self.entity))),
        )
    }

    /// **Take back what the step granted**, on the rows of `at` (a
    /// condition over the access table `a`): only an access row with the
    /// step's own id that nobody has written since. A level a person
    /// changed bumped its `rev`, and a grant a person made has an id of its
    /// own, so both stay. Answers each as `(space, id, row, member)`.
    pub fn take_back_sql(&self, at: &str) -> String {
        format!(
            "DELETE FROM {l} a WHERE {at} AND a.\"rev\" = 1 AND a.\"id\" = {id} \
             AND a.\"level\" = {level} \
             RETURNING a.{sp}::text, a.\"id\"::text, a.{b}::text, a.\"member\"::text",
            l = q(&self.access.link),
            id = self.id_sql(&format!("a.{}", q(&self.access.back))),
            level = sql_lit(&self.access.level),
            sp = q(SPACE),
            b = q(&self.access.back),
        )
    }

    /// How many access rows the step's own grants hold in `space`, or in
    /// every space.
    pub fn count_sql(&self, space: Option<&str>) -> String {
        format!(
            "SELECT count(*) FROM {l} a WHERE a.\"id\" = {id}{mine}",
            l = q(&self.access.link),
            id = self.id_sql(&format!("a.{}", q(&self.access.back))),
            mine = space
                .map(|s| format!(" AND a.{} = {}", q(SPACE), sql_lit(s)))
                .unwrap_or_default(),
        )
    }

    pub fn to_json(&self) -> Value {
        let a = &self.access;
        let mut j = json!({
            "link": a.link, "back": a.back, "key": a.key, "level": a.level,
        });
        // Present only once a step runs, so a plan's digest does not depend
        // on what else the deployment has stored.
        if !self.origins.is_empty() {
            j["origins"] = self
                .origins
                .iter()
                .map(|o| json!({ "entity": o.entity, "key": o.key }))
                .collect();
        }
        j
    }

    pub fn from_json(entity: &str, v: &Value) -> Option<CreatorGrants> {
        let s = |k: &str| v[k].as_str().map(String::from);
        Some(CreatorGrants {
            entity: entity.to_string(),
            access: CreatorAccess {
                link: s("link")?,
                back: s("back")?,
                key: s("key")?,
                level: s("level")?,
            },
            origins: v["origins"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|o| {
                    Some(Origin {
                        entity: o["entity"].as_str()?.to_string(),
                        key: o["key"].as_str().map(String::from),
                    })
                })
                .collect::<Option<Vec<_>>>()?,
        })
    }
}

/// The query for which of the people who made `ids` are members now, or
/// `None` when nobody is named.
pub fn makers_sql(creators: &Creators, space: &str, ids: &[String]) -> Option<String> {
    let people: BTreeSet<&str> = ids
        .iter()
        .filter_map(|id| match creators.maker_of(id) {
            Maker::Person(p) => Some(p),
            Maker::NoPerson | Maker::NotLogged => None,
        })
        .collect();
    let people: Vec<&str> = people.into_iter().collect();
    (!people.is_empty()).then(|| members_sql(space, &people))
}

/// Who row `id` goes to, given which of the makers are `members` now.
pub fn decide<'a>(
    creators: &'a Creators,
    members: &BTreeSet<String>,
    id: &str,
) -> Result<&'a str, OwnersOnly> {
    match creators.maker_of(id) {
        Maker::NotLogged => Err(OwnersOnly::NotInLog),
        Maker::NoPerson => Err(OwnersOnly::NoPerson),
        Maker::Person(p) if !members.contains(p) => Err(OwnersOnly::NotAMember),
        Maker::Person(p) if creators.taken_from(id, p) => Err(OwnersOnly::TakenAway),
        Maker::Person(p) => Ok(p),
    }
}

/// The first column of each row, as a set.
pub fn ids(rows: &[ordo_exec::TextRow]) -> BTreeSet<String> {
    rows.iter()
        .filter_map(|r| r.first().cloned().flatten())
        .collect()
}

/// What the pre-check says below its counts: "who made it" is all the step
/// asks, so it undoes an app's own way of closing a row to its maker.
pub const MAKERS_REGAIN: &str =
    "A person who made a row gets the top level on it even when the app no longer shows it to \
     them: a row reassigned to somebody else, or one a guard hides. Take the `acl` away from \
     those rows after the move";

/// What a step would give one space's rows. Counts only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpaceCount {
    pub space: String,
    pub granted: usize,
    pub owners_only: BTreeMap<OwnersOnly, usize>,
}

impl SpaceCount {
    /// The counts as a person reads them. Names nobody.
    pub fn line(&self, entity: &str) -> String {
        let left: usize = self.owners_only.values().sum();
        let mut s = format!(
            "space `{}`: {} `{entity}` row(s), {} to the person who made them, {left} to the \
             tenant's owners only",
            self.space,
            self.granted + left,
            self.granted,
        );
        if left > 0 {
            s.push_str(&format!(
                " ({})",
                self.owners_only
                    .iter()
                    .map(|(why, n)| format!("{n} {}", why.words()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        s
    }
}

/// **What the step would give each space's rows** on this database, or why
/// a space's log could not say. Reads; writes nothing.
pub async fn count(
    pool: &Pool,
    grants: &CreatorGrants,
) -> Result<Vec<Result<SpaceCount, String>>, PoolError> {
    let sp = q(SPACE);
    let t = q(&grants.entity);
    let spaces = pool
        .rows(&format!("SELECT DISTINCT {sp} FROM {t} ORDER BY 1"))
        .await?;
    let mut out = Vec::new();
    for space in ids(&spaces) {
        let mut creators = grants.creators(&space);
        let mut n = SpaceCount {
            space: space.clone(),
            ..SpaceCount::default()
        };
        let mut after = String::new();
        let mut broken = None;
        loop {
            let page: Vec<String> = pool
                .rows(&format!(
                    "SELECT \"id\" FROM {t} WHERE {sp} = {} AND \"id\" > {} ORDER BY \"id\" \
                     LIMIT {PAGE}",
                    sql_lit(&space),
                    sql_lit(&after)
                ))
                .await?
                .into_iter()
                .filter_map(|r| r.into_iter().next().flatten())
                .collect();
            let Some(last) = page.last() else { break };
            after = last.clone();
            match creators.read_on(Db::Pool(pool)).await {
                Ok(()) => {}
                Err(LogUnread::Broken(why)) => {
                    broken = Some(why);
                    break;
                }
                Err(LogUnread::Store(e)) => return Err(e),
            }
            let members = match makers_sql(&creators, &space, &page) {
                Some(sql) => ids(&pool.rows(&sql).await?),
                None => BTreeSet::new(),
            };
            for id in &page {
                match decide(&creators, &members, id) {
                    Ok(_) => n.granted += 1,
                    Err(why) => *n.owners_only.entry(why).or_default() += 1,
                }
            }
        }
        out.push(match broken {
            Some(why) => Err(why),
            None => Ok(n),
        });
    }
    Ok(out)
}
