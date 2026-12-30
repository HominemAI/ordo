//! **A space moves onto a tree a direct run made** (`forward-gaps` ask 5;
//! `plan-schema-evolution.md` B9).
//!
//! `ordo evolve --run` gives every row of the deployment's own database its
//! place, and the version before goes on serving there until the activation,
//! the rollout's step or the pin. Its writes change a row's parent and leave
//! the row's path, and the path of every row below it, where they were. A
//! subtree delete by the new version would then take rows that had left.
//!
//! So every pin that takes a space from a version that writes the entity
//! flat to one that reads it as a tree goes through [`hold`]: the writes of
//! the database wait, the places are worked out again, the pin moves, the
//! fence rises, and the writes are released ([`HeldPlaces::release`]). The
//! hold, its bound (`backfill.switch_hold_max`) and the walk are the ones a
//! move's switch takes ([`crate::dual_writes::hold_and_catch_up`]).
//!
//! **An entity that gains `acl`** (A6) is the same: a row the version before
//! writes after the run, or after a rollback, has no access row. The same
//! hold gives each such row to who made it ([`crate::creator_grants`]). The
//! first read of the command logs may be long, so it is made before the
//! writes are held.
//!
//! A move with dual writes has its own switch and does not come here.

use std::collections::{BTreeMap, BTreeSet};

use ordo_exec::{sql_lit, Pool, TxConn};
use ordo_schema::Entity;

use crate::backfill::{BackfillRefusal, SWITCH_HOLD_MAX_SETTING};
use crate::dual_writes::{
    hold_and_catch_up, raise_fences, reopen, shared_spaces, verify, walk, NotHeld,
};
use crate::evolve::{EvolveRefusal, StepContext};
use crate::schema_apply::{acls_new_in, trees_flat_in, BackfillStep};
use crate::versions::{VersionRefusal, Versions};

/// Which spaces a pin change moves.
#[derive(Clone, Copy)]
pub(crate) enum Moving<'a> {
    /// Every space on the deployment's own database: an activation.
    Shared,
    /// The deployment's own space.
    Own,
    /// One tenant.
    Tenant(&'a str),
}

/// The writes of one database held, every place there current. Dropping it
/// releases the writes with no pin moved.
pub(crate) struct HeldPlaces {
    held: TxConn,
    target: Pool,
    to: String,
    /// The spaces that move, for their fences.
    spaces: BTreeSet<String>,
    step: String,
    fills: Vec<(BackfillStep, Entity)>,
    ctx: StepContext,
    space: Option<String>,
}

/// The spaces `moving` names that are not on `to` yet, `(space, version)`.
/// The own space with no pin of its own is on the active version and has no
/// name here.
async fn spaces_of(
    v: &Versions<'_>,
    to: &str,
    moving: Moving<'_>,
) -> Result<Vec<(String, String)>, EvolveRefusal> {
    let own = match v.own_pin().await? {
        Some((space, version, _)) => Some((space, version)),
        None => v.active_version().await?.map(|a| (String::new(), a)),
    };
    let mut out = match moving {
        Moving::Own => own.into_iter().collect(),
        Moving::Tenant(space) => match v.pin_of(space).await?.and_then(|p| p.version) {
            Some(version) => vec![(space.to_string(), version)],
            None => Vec::new(),
        },
        Moving::Shared => {
            // A tenant in a move with dual writes keeps its pin.
            let in_a_move: BTreeSet<String> = match v.dual_moves().await {
                Ok(m) => m.into_iter().map(|m| m.space).collect(),
                Err(e) if e.is_missing_table() => BTreeSet::new(),
                Err(e) => return Err(e.into()),
            };
            let mut all = shared_spaces(v.pool()).await?;
            all.retain(|(s, _)| !in_a_move.contains(s));
            all.extend(own.filter(|(s, _)| s.is_empty()));
            all
        }
    };
    out.retain(|(_, version)| version != to);
    Ok(out)
}

/// The trees of `to` each of `from` writes flat, and the entities with
/// `acl` in `to` alone, by version. Empty for most
/// versions, and read from the stored source first: one with no `tree` or
/// `acl` in it compiles nothing.
async fn flat_before(
    v: &Versions<'_>,
    to: &str,
    from: &BTreeSet<String>,
) -> Result<BTreeMap<String, Vec<(BackfillStep, Entity)>>, EvolveRefusal> {
    let mut out = BTreeMap::new();
    let says_tree = v
        .pool()
        .rows(&format!(
            "SELECT 1 FROM \"$artifacts\" WHERE \"version\" = {} \
             AND (strpos(\"source\", 'tree') > 0 OR strpos(\"source\", 'acl') > 0)",
            sql_lit(to)
        ))
        .await?;
    if from.is_empty() || says_tree.is_empty() {
        return Ok(out);
    }
    let Some(y) = v.get(to).await? else {
        return Ok(out);
    };
    let y = crate::evolve::compiled(&y)?;
    for version in from {
        let Some(x) = v.get(version).await? else {
            continue;
        };
        let x = crate::evolve::compiled(&x)?;
        let mut trees = trees_flat_in(&x.schema, &y.schema);
        let (acls, on): (Vec<_>, Vec<_>) = acls_new_in(&x.schema, &y.schema).into_iter().unzip();
        let acls = crate::evolve::with_origins(v.pool(), &x, acls).await?;
        trees.extend(acls.into_iter().zip(on));
        if !trees.is_empty() {
            out.insert(version.clone(), trees);
        }
    }
    Ok(out)
}

/// Whether a space moving from `from` to `to` starts to read a tree whose
/// rows `from` wrote flat.
pub(crate) async fn starts_a_tree(
    v: &Versions<'_>,
    from: &str,
    to: &str,
) -> Result<bool, VersionRefusal> {
    if from == to {
        return Ok(false);
    }
    Ok(!flat_before(v, to, &BTreeSet::from([from.to_string()]))
        .await?
        .is_empty())
}

/// The first version some space of the deployment is on that writes one of
/// `to`'s trees flat.
pub(crate) async fn written_flat(
    v: &Versions<'_>,
    to: &str,
) -> Result<Option<String>, VersionRefusal> {
    let mut on: BTreeSet<String> = v.all_pins().await?.0.into_iter().map(|p| p.1).collect();
    on.extend(v.active_version().await?);
    on.remove(to);
    Ok(flat_before(v, to, &on).await?.into_keys().next())
}

/// **Hold the writes and place every row**, before the pin of `moving`
/// goes to `to`. `None` when no space there comes from a version that
/// writes one of `to`'s trees flat, which is nearly always, and nothing is
/// held.
pub(crate) async fn hold(
    v: &Versions<'_>,
    to: &str,
    moving: Moving<'_>,
) -> Result<Option<HeldPlaces>, VersionRefusal> {
    Ok(hold_in(v, to, moving).await?)
}

async fn hold_in(
    v: &Versions<'_>,
    to: &str,
    moving: Moving<'_>,
) -> Result<Option<HeldPlaces>, EvolveRefusal> {
    let mut spaces = spaces_of(v, to, moving).await?;
    let from: BTreeSet<String> = spaces.iter().map(|(_, version)| version.clone()).collect();
    let flat = flat_before(v, to, &from).await?;
    spaces.retain(|(_, version)| flat.contains_key(version));
    let Some((_, serving)) = spaces.first().cloned() else {
        return Ok(None);
    };
    let refused = |database: &str, class, why, transient| EvolveRefusal::Run {
        database: database.to_string(),
        from: serving.clone(),
        to: to.to_string(),
        class,
        why,
        transient,
    };
    let target = match moving {
        Moving::Tenant(space) => tenant_pool(v, space, &refused).await?,
        Moving::Shared | Moving::Own => v.pool().clone(),
    };
    let mut fills: BTreeMap<(String, &str), (BackfillStep, Entity)> = BTreeMap::new();
    for (bf, e) in flat.into_values().flatten() {
        // A database that has not taken the step holds no place to keep:
        // the load gate speaks about it.
        let there = match bf.creator() {
            Some(g) => holds_column(&target, &g.access.link, "id").await?,
            None => holds_column(&target, &e.name, "$path").await?,
        };
        if there {
            fills.insert((e.name.clone(), bf.code), (bf, e));
        }
    }
    let fills: Vec<(BackfillStep, Entity)> = fills.into_values().collect();
    if fills.is_empty() {
        return Ok(None);
    }
    let (database, space) = match moving {
        Moving::Tenant(s) => (s.to_string(), Some(s.to_string())),
        Moving::Own => (
            "default".to_string(),
            Some(spaces[0].0.clone()).filter(|s| !s.is_empty()),
        ),
        Moving::Shared => ("default".to_string(), None),
    };
    let ctx = StepContext {
        settings: crate::backfill::stored_settings(v.pool())
            .await
            .map_err(|e| refused(&database, e.class(), e.to_string(), e.transient()))?,
        ..Default::default()
    };
    let step = format!("places:{to}");
    let fail = |e: BackfillRefusal| {
        let why = match &e {
            BackfillRefusal::TreeBroken { entity, lines, fix } => format!(
                "rows of `{entity}` reach no root, so it is not a tree: {}. No pin moved and \
                 `{serving}` still serves. To go on, {fix}. Then make the same change again",
                lines.join("; ")
            ),
            other => format!("{other}. No pin moved and `{serving}` still serves"),
        };
        refused(&database, e.class(), why, e.transient())
    };
    // A second activation of `to` finds the first one's walk closed.
    reopen(&target, &step, to, &fills, &ctx, space.as_deref())
        .await
        .map_err(fail)?;
    // Each command log read, and most rows given out, with nothing held.
    let creators: Vec<_> = fills
        .iter()
        .filter(|(bf, _)| bf.creator().is_some())
        .cloned()
        .collect();
    walk(&target, &step, to, &creators, &ctx, space.as_deref())
        .await
        .map_err(fail)?;
    let (held, _) = hold_and_catch_up(&target, &step, to, &fills, &ctx, space.as_deref())
        .await
        .map_err(|e| match e {
            NotHeld::Exceeded(max) => refused(
                &database,
                "switch_hold_exceeded",
                format!(
                    "`{serving}` wrote rows of {} after the step ran, so they are brought up to \
                     `{to}` again with every write there held. That took more than {}s, the most \
                     `{SWITCH_HOLD_MAX_SETTING}` allows. The writes were released, no pin moved \
                     and `{serving}` still serves. Make the same change again when the database \
                     is less busy, or raise the bound (`ordo versions set \
                     {SWITCH_HOLD_MAX_SETTING} 30s --reason \"...\"`)",
                    names(&fills),
                    max.as_secs(),
                ),
                true,
            ),
            NotHeld::Bound(e) => refused(&database, "invalid_param", e.to_string(), false),
            NotHeld::Fill(e) => fail(e),
            NotHeld::Store(e) => refused(
                &database,
                "store_failed",
                format!("holding the writes to place the rows: {e}"),
                true,
            ),
        })?;
    Ok(Some(HeldPlaces {
        held,
        target,
        to: to.to_string(),
        spaces: spaces.into_iter().map(|(s, _)| s).collect(),
        step,
        fills,
        ctx,
        space,
    }))
}

fn names(fills: &[(BackfillStep, Entity)]) -> String {
    fills
        .iter()
        .map(|(_, e)| format!("`{}`", e.name))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The database `space`'s rows are in. A tenant with a database of its own
/// is reached through the resolver the client was given
/// ([`Versions::reaching`]); with none its writes cannot be held, so its
/// pin does not move.
async fn tenant_pool(
    v: &Versions<'_>,
    space: &str,
    refused: &impl Fn(&str, &'static str, String, bool) -> EvolveRefusal,
) -> Result<Pool, EvolveRefusal> {
    let id = ordo_crypto::SpaceId(space.to_string());
    let attached = match ordo_exec::spacedb::lookup(v.pool(), &id).await {
        Ok(a) => a.is_some(),
        Err(e) if e.is_missing_table() => false,
        Err(e) => return Err(e.into()),
    };
    if !attached {
        return Ok(v.pool().clone());
    }
    let Some(pools) = v.pools else {
        return Err(refused(
            space,
            "tree_places_unheld",
            format!(
                "the version makes a tree of rows the tenant's version still writes flat, or \
                 gives `acl` to rows it writes without, and this command does not reach the \
                 tenant's own database to hold its writes and bring those rows up to it. No pin moved. Move the tenant with `ordo evolve --tenant {space} \
                 --to <version>`, which does"
            ),
            false,
        ));
    };
    pools
        .resolve(&id)
        .await
        .map_err(|e| refused(space, "unreachable", e.to_string(), true))
}

/// Whether the database's `table` holds `column`: the step ran there.
async fn holds_column(target: &Pool, table: &str, column: &str) -> Result<bool, EvolveRefusal> {
    Ok(!target
        .rows(&format!(
            "SELECT 1 FROM information_schema.columns WHERE table_schema = current_schema() \
             AND table_name = {} AND column_name = {}",
            sql_lit(table),
            sql_lit(column)
        ))
        .await?
        .is_empty())
}

impl HeldPlaces {
    /// **The pins moved: raise each space's fence, then release the
    /// writes.** A write that waited under the version before is told the
    /// pin moved, and its node writes it again under the new one. The walk
    /// is then verified and closed, as after a move's switch.
    pub(crate) async fn release(self, v: &Versions<'_>) -> Result<(), VersionRefusal> {
        let (pins, _) = v.all_pins().await?;
        let fences: Vec<(String, i64)> = pins
            .into_iter()
            .filter(|(s, version, _)| *version == self.to && self.spaces.contains(s))
            .map(|(s, _, epoch)| (s, epoch))
            .collect();
        raise_fences(&self.target, &fences).await?;
        self.held.commit().await?;
        // The pins have moved. What is left is the record.
        if let Err(e) = verify(
            &self.target,
            &self.step,
            &self.to,
            &self.fills,
            &self.ctx,
            self.space.as_deref(),
        )
        .await
        {
            eprintln!(
                "the rows of {} were brought up to {} and not verified: {e}",
                names(&self.fills),
                self.to
            );
        }
        Ok(())
    }
}
