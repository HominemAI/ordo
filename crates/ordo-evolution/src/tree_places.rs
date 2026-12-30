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
//! move's switch takes ([`crate::held_fills::hold_and_catch_up`]).
//!
//! **An entity that gains `acl`** (A6) is the same: a row the version before
//! writes after the run, or after a rollback, has no access row. The same
//! hold gives each such row to who made it ([`crate::creator_grants`]). The
//! first read of the command logs may be long, so it is made before the
//! writes are held.
//!
//! **Back over a field a later version made optional** (B6) is the same
//! hold with no walk: the version the space leaves may write a row with no
//! value until its writes wait, so the rows are asked under the hold
//! ([`crate::schema_apply::no_value_in`]) and the pin moves behind it.
//!
//! A move with dual writes has its own switch and does not come here. Both
//! its versions are held to the rule through the soak, so a revert there
//! finds a value in every row.

use std::collections::{BTreeMap, BTreeSet};

use ordo_api::{ErrorCode, ExecError};
use ordo_exec::registry::{self, Artifact};
use ordo_exec::route::PoolResolver;
use ordo_exec::{sql_lit, Pool, PoolError, TxConn};
use ordo_fault::FaultClass;
use ordo_schema::Entity;

use crate::backfill::{BackfillRefusal, SWITCH_HOLD_MAX_SETTING};
use crate::creator_lineage::{acls_new_in, with_origins};
use crate::held_fills::{
    catch_up, hold_and_catch_up, raise_fences, reopen, verify, CatchUp, NotHeld,
};
use crate::schema_apply::{
    no_value_in, required_of, requires_what_is_optional, trees_flat_in, BackfillStep, Program,
};
use crate::step_context::StepContext;

/// Why a space was not taken onto a tree. No pin moved.
#[derive(Debug)]
pub enum PlacesRefusal {
    /// The rows could not be placed with the writes held.
    Refused {
        database: String,
        from: String,
        to: String,
        class: &'static str,
        why: String,
        transient: bool,
    },
    /// A stored version's source does not compile under this release.
    Uncompilable {
        version: String,
        why: String,
    },
    /// Where the tenant goes changed while the hold was taken.
    TargetChanged,
    /// The database, or a stored version that does not read.
    Store(PoolError),
    Registry(registry::RegistryRefusal),
}

impl From<PoolError> for PlacesRefusal {
    fn from(e: PoolError) -> PlacesRefusal {
        PlacesRefusal::Store(e)
    }
}

impl From<registry::RegistryRefusal> for PlacesRefusal {
    fn from(e: registry::RegistryRefusal) -> PlacesRefusal {
        PlacesRefusal::Registry(e)
    }
}

impl PlacesRefusal {
    /// Asking again unchanged may succeed.
    pub fn transient(&self) -> bool {
        match self {
            PlacesRefusal::Refused { transient, .. } => *transient,
            PlacesRefusal::TargetChanged | PlacesRefusal::Store(_) => true,
            PlacesRefusal::Uncompilable { .. } | PlacesRefusal::Registry(_) => false,
        }
    }

    /// The door's answer.
    pub fn to_exec_error(&self, what: &str) -> ExecError {
        let message = format!("{what}: {self}");
        if self.transient() {
            ExecError::of_fault(FaultClass::Retryable, ErrorCode::SpaceUnavailable, message)
        } else {
            ExecError::new(ErrorCode::ApplyRefused, message)
        }
    }
}

impl std::fmt::Display for PlacesRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlacesRefusal::Refused {
                database,
                from,
                to,
                class,
                why,
                ..
            } => write!(
                f,
                "{class}: database `{database}` was not taken from `{from}` to `{to}`: {why}"
            ),
            PlacesRefusal::Uncompilable { version, why } => write!(
                f,
                "version_uncompilable: version `{version}`'s stored source does not compile \
                 under this Ordo release: {why}. Run `ordo fix` on its source"
            ),
            PlacesRefusal::TargetChanged => write!(
                f,
                "target_changed: the version the tenant goes to changed while its move began. \
                 Ask again"
            ),
            PlacesRefusal::Store(e) => write!(f, "{e}"),
            PlacesRefusal::Registry(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for PlacesRefusal {}

fn compiled(a: &Artifact) -> Result<Program, PlacesRefusal> {
    Program::from_artifact(a).map_err(|why| PlacesRefusal::Uncompilable {
        version: a.version.clone(),
        why,
    })
}

/// Which spaces a pin change moves.
#[derive(Clone, Copy)]
pub(crate) enum Moving<'a> {
    /// Every space on the deployment's own database: an activation. In
    /// production that is the deployment's own space and the system space,
    /// since every tenant has a database of its own. A space already on the
    /// version is not walked: with none left to move, nothing is held
    /// (`Versions::spaces_off`).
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

/// The trees of `to` each of `from` writes flat, and the entities with
/// `acl` in `to` alone, by version. A later version that lets a field
/// `to` requires hold no value is there too, with nothing to walk. Empty
/// for most versions, and read from the stored source and the ordinals
/// first: going forward to one with no `tree` or `acl` compiles nothing.
async fn flat_before(
    control: &Pool,
    to: &str,
    from: &BTreeSet<String>,
) -> Result<BTreeMap<String, Vec<(BackfillStep, Entity)>>, PlacesRefusal> {
    let mut out = BTreeMap::new();
    let says_tree = control
        .rows(&format!(
            "SELECT 1 FROM \"$artifacts\" WHERE \"version\" = {} \
             AND (strpos(\"source\", 'tree') > 0 OR strpos(\"source\", 'acl') > 0)",
            sql_lit(to)
        ))
        .await?;
    if from.is_empty() {
        return Ok(out);
    }
    let ordinals = registry::ordinals(control).await?;
    let later = |version: &String| match (ordinals.get(to), ordinals.get(version)) {
        (Some(to), Some(on)) => to < on,
        _ => false,
    };
    if says_tree.is_empty() && !from.iter().any(later) {
        return Ok(out);
    }
    let Some(y) = registry::get(control, to).await? else {
        return Ok(out);
    };
    let y = compiled(&y)?;
    for version in from {
        let Some(x) = registry::get(control, version).await? else {
            continue;
        };
        let x = compiled(&x)?;
        let mut trees = trees_flat_in(&x.schema, &y.schema);
        let (acls, on): (Vec<_>, Vec<_>) = acls_new_in(&x.schema, &y.schema).into_iter().unzip();
        let acls = with_origins(control, &x, acls).await?;
        trees.extend(acls.into_iter().zip(on));
        let back = later(version) && requires_what_is_optional(&y.schema, &x.schema);
        if back || !trees.is_empty() {
            out.insert(version.clone(), trees);
        }
    }
    Ok(out)
}

/// Whether a space moving from `from` to `to` has its writes held: `to`
/// reads a tree, or an `acl`, of rows `from` wrote without, or requires a
/// value `from` may leave out.
pub(crate) async fn needs_a_hold(
    control: &Pool,
    from: &str,
    to: &str,
) -> Result<bool, PlacesRefusal> {
    if from == to {
        return Ok(false);
    }
    Ok(
        !flat_before(control, to, &BTreeSet::from([from.to_string()]))
            .await?
            .is_empty(),
    )
}

/// The first version of `on` a space cannot leave for `to` without its
/// writes held ([`needs_a_hold`]).
pub(crate) async fn first_to_hold(
    control: &Pool,
    to: &str,
    on: &BTreeSet<String>,
) -> Result<Option<String>, PlacesRefusal> {
    Ok(flat_before(control, to, on).await?.into_keys().next())
}

/// **Hold the writes and make every row one `to` reads**, before the pin of
/// `moving` goes to it. `None` when no space there comes from a version that
/// needs it ([`needs_a_hold`]), which is nearly always, and nothing is held.
///
/// `spaces` is what `moving` names that is not on `to` yet, each with its
/// version (`Versions::hold_places` reads them). `pools` reaches a tenant's
/// own database.
pub(crate) async fn hold(
    control: &Pool,
    pools: Option<&dyn PoolResolver>,
    to: &str,
    moving: Moving<'_>,
    mut spaces: Vec<(String, String)>,
) -> Result<Option<HeldPlaces>, PlacesRefusal> {
    let from: BTreeSet<String> = spaces.iter().map(|(_, version)| version.clone()).collect();
    let flat = flat_before(control, to, &from).await?;
    spaces.retain(|(_, version)| flat.contains_key(version));
    let Some((_, serving)) = spaces.first().cloned() else {
        return Ok(None);
    };
    let refused = |database: &str, class, why, transient| PlacesRefusal::Refused {
        database: database.to_string(),
        from: serving.clone(),
        to: to.to_string(),
        class,
        why,
        transient,
    };
    let target = match moving {
        Moving::Tenant(space) => tenant_pool(control, pools, space, &refused).await?,
        Moving::Shared | Moving::Own => control.clone(),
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
    let Some(y) = registry::get(control, to).await? else {
        return Ok(None);
    };
    let y = compiled(&y)?;
    let asked = !required_of(&target, &y.schema).await?.is_empty();
    if fills.is_empty() && !asked {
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
        settings: crate::backfill::stored_settings(control)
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
    let first = CatchUp::Before;
    catch_up(&target, &step, to, &creators, &ctx, first, space.as_deref())
        .await
        .map_err(fail)?;
    let (held, _) = hold_and_catch_up(&target, &step, to, &fills, &ctx, space.as_deref())
        .await
        .map_err(|e| match e {
            NotHeld::Exceeded(max) => refused(
                &database,
                "switch_hold_exceeded",
                exceeded(&fills, &serving, to, max),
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
    if asked {
        // Nothing writes there now, so what this reads stays so until the
        // pin has moved. A refusal drops `held` and the writes go on.
        let max = ctx.settings.switch_hold_max;
        let rows = tokio::time::timeout(max, no_value_in(&target, to, &y.schema, space.as_deref()))
            .await
            .map_err(|_| {
                let why = exceeded(&fills, &serving, to, max);
                refused(&database, "switch_hold_exceeded", why, true)
            })?
            .map_err(|e| refused(&database, "store_failed", e.to_string(), true))?;
        if !rows.is_empty() {
            let rows: Vec<String> = rows.iter().map(|r| r.to_string()).collect();
            return Err(refused(
                &database,
                "rows_without_a_value",
                format!(
                    "{}. No pin moved and `{serving}` still serves",
                    rows.join("; ")
                ),
                false,
            ));
        }
    }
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

/// The hold ran out of time, in words.
fn exceeded(
    fills: &[(BackfillStep, Entity)],
    serving: &str,
    to: &str,
    max: std::time::Duration,
) -> String {
    let doing = if fills.is_empty() {
        format!("The rows are asked for a value `{to}` requires with every write there held.")
    } else {
        format!(
            "`{serving}` wrote rows of {} after the step ran, so they are brought up to `{to}` \
             again with every write there held.",
            names(fills)
        )
    };
    format!(
        "{doing} That took more than {}s, the most `{SWITCH_HOLD_MAX_SETTING}` allows. The writes \
         were released, no pin moved and `{serving}` still serves. Make the same change again \
         when the database is less busy, or raise the bound (`ordo versions set \
         {SWITCH_HOLD_MAX_SETTING} 30s --reason \"...\"`)",
        max.as_secs(),
    )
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
/// (`Versions::reaching`); with none its writes cannot be held, so its
/// pin does not move.
async fn tenant_pool(
    control: &Pool,
    pools: Option<&dyn PoolResolver>,
    space: &str,
    refused: &impl Fn(&str, &'static str, String, bool) -> PlacesRefusal,
) -> Result<Pool, PlacesRefusal> {
    let id = ordo_crypto::SpaceId(space.to_string());
    let attached = match ordo_exec::spacedb::lookup(control, &id).await {
        Ok(a) => a.is_some(),
        Err(e) if e.is_missing_table() => false,
        Err(e) => return Err(e.into()),
    };
    if !attached {
        return Ok(control.clone());
    }
    let Some(pools) = pools else {
        return Err(refused(
            space,
            "tree_places_unheld",
            format!(
                "the version makes a tree of rows the tenant's version still writes flat, gives \
                 `acl` to rows it writes without, or requires a value it may leave out, and this \
                 command does not reach the tenant's own database to hold its writes and see to \
                 those rows. No pin moved. Move the tenant with `ordo versions pin {space} \
                 <version>` or `ordo evolve --tenant {space} --to <version>`, which do"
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
async fn holds_column(target: &Pool, table: &str, column: &str) -> Result<bool, PlacesRefusal> {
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
    /// `pins` is every pin as it stands now, with its epoch.
    pub(crate) async fn release(
        self,
        pins: Vec<(String, String, i64)>,
    ) -> Result<(), PlacesRefusal> {
        let fences: Vec<(String, i64)> = pins
            .into_iter()
            .filter(|(s, version, _)| *version == self.to && self.spaces.contains(s))
            .map(|(s, _, epoch)| (s, epoch))
            .collect();
        raise_fences(&self.target, &fences).await?;
        self.held.commit().await?;
        if self.fills.is_empty() {
            return Ok(());
        }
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
