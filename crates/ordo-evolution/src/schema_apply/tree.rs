use super::assessed::Probe;
use super::choices::FillMapping;
use super::statement::Refused;
use super::steps::BackfillStep;
use super::SAMPLE;
use ordo_exec::Pool;
use ordo_schema::ddl::q;
use ordo_schema::diff::Change;
use ordo_schema::{Entity, FieldTy, LiveShape};
use ordo_write::write::TREE_DEPTH_CAP;

// ── an entity becomes a tree (B9) ───────────────────────────────────────

/// The column a tree's path is kept in, and its `depth` beside it
/// (`ordo_schema::ddl::physical_columns`).
const PATH: &str = "$path";
const DEPTH: &str = "depth";

/// The parent ref of a tree entity.
pub(super) fn parent_of(e: &Entity) -> Option<&ordo_schema::Field> {
    e.declared()
        .find(|f| matches!(f.ty, FieldTy::Ref { tree: true, .. }))
}

/// **Each row's place in its tree, worked out from the parent ref**
/// (`forward-gaps` ask 5): from the row up to its root, as the write path
/// builds a path (`ordo_write`): `<root>/.../<row>/`, a root at depth 0,
/// at most [`TREE_DEPTH_CAP`] levels down. It reads no stored path, so the
/// order rows are filled in does not matter.
pub struct TreePlaces<'a> {
    pub entity: &'a str,
    /// The parent ref's column.
    pub parent: &'a str,
}

impl TreePlaces<'_> {
    /// `up`: one row per step from each row `at` selects to its root. The
    /// climb ends at a root, at the row itself (it is in a cycle), at a
    /// parent that is not there, or one level past the cap.
    fn climb(&self, at: &str) -> String {
        format!(
            "WITH RECURSIVE up(\"$space\", \"id\", \"at\", \"next\", \"path\", \"n\") AS (\
             SELECT \"$space\", \"id\", \"id\", {p}, \"id\" || '/', 0 FROM {t} WHERE {at} \
             UNION ALL \
             SELECT u.\"$space\", u.\"id\", x.\"id\", x.{p}, x.\"id\" || '/' || u.\"path\", \
             u.\"n\" + 1 FROM up u JOIN {t} x ON x.\"$space\" = u.\"$space\" \
             AND x.\"id\" = u.\"next\" \
             WHERE u.\"next\" <> u.\"id\" AND u.\"n\" <= {TREE_DEPTH_CAP})",
            p = q(self.parent),
            t = q(self.entity),
        )
    }

    /// The step of a climb that reached a root in time.
    fn rooted() -> String {
        format!("\"next\" IS NULL AND \"n\" <= {TREE_DEPTH_CAP}")
    }

    /// The place of each row `at` selects that reaches a root:
    /// `("$space", "id", "path", "n")`. The backfill worker writes them.
    pub fn places_sql(&self, at: &str) -> String {
        format!(
            "{} SELECT \"$space\", \"id\", \"path\", \"n\" FROM up WHERE {}",
            self.climb(at),
            Self::rooted(),
        )
    }

    /// The first row of `at` whose stored path or depth is not its place.
    pub fn misplaced_sql(&self, at: &str) -> String {
        format!(
            "{} SELECT t.\"$space\", t.\"id\"::text FROM {t} t JOIN up u \
             ON t.\"$space\" = u.\"$space\" AND t.\"id\" = u.\"id\" AND u.\"next\" IS NULL \
             WHERE t.{path} IS DISTINCT FROM u.\"path\" OR t.{depth} IS DISTINCT FROM u.\"n\" \
             ORDER BY 1, 2 LIMIT 1",
            self.climb(at),
            t = q(self.entity),
            path = q(PATH),
            depth = q(DEPTH),
        )
    }

    /// The rows of `at` that reach no root, up to [`SAMPLE`], and why.
    pub fn broken_sql(&self, at: &str) -> String {
        format!(
            "{} SELECT \"$space\", \"id\"::text, \
             coalesce(bool_or(\"next\" = \"id\"), false), \
             count(DISTINCT \"at\") < count(*), \
             max(\"n\") > {TREE_DEPTH_CAP}, \
             (array_agg(\"next\" ORDER BY \"n\" DESC))[1], \
             count(*) OVER () \
             FROM up GROUP BY \"$space\", \"id\" HAVING NOT bool_or({}) \
             ORDER BY \"$space\", \"id\" LIMIT {SAMPLE}",
            self.climb(at),
            Self::rooted(),
        )
    }

    /// What [`TreePlaces::broken_sql`] found: how many rows, and a line
    /// for each one read, `space/id` and what is wrong with it.
    pub fn broken_lines(&self, rows: &[ordo_exec::TextRow]) -> (usize, Vec<String>) {
        let g = |r: &ordo_exec::TextRow, i: usize| r.get(i).cloned().flatten().unwrap_or_default();
        let yes = |r: &ordo_exec::TextRow, i: usize| g(r, i) == "t";
        let total = rows
            .first()
            .and_then(|r| g(r, 6).parse().ok())
            .unwrap_or(rows.len());
        let mut lines: Vec<String> = rows
            .iter()
            .map(|r| {
                let why = if yes(r, 2) {
                    "it is in a cycle: its parents lead back to it".to_string()
                } else if yes(r, 3) {
                    "its parents lead into a cycle".to_string()
                } else if yes(r, 4) {
                    format!("it is more than {TREE_DEPTH_CAP} levels below its root")
                } else {
                    format!("its parents end at `{}`, which is not there", g(r, 5))
                };
                format!("{}/{}: {why}", g(r, 0), g(r, 1))
            })
            .collect();
        if total > lines.len() {
            lines.push(format!("... and {} more", total - lines.len()));
        }
        (total, lines)
    }

    /// What the developer does about them, in Ordo's terms.
    pub fn fix(&self) -> String {
        format!(
            "set `{p}` on the listed `{e}` rows through the app's own ops: with no `{p}` a row is \
             a root, and any other `{p}` must lead to a root within {TREE_DEPTH_CAP} levels",
            p = self.parent,
            e = self.entity
        )
    }

    /// **The rows that are not a tree**, asked before the step (ask 5).
    pub async fn probe(&self, pool: &Pool) -> Result<Probe, ordo_exec::PoolError> {
        let what = format!("rows of `{}` that reach no root", self.entity);
        let rows = pool.rows(&self.broken_sql("TRUE")).await?;
        if rows.is_empty() {
            return Ok(Probe::Clean(format!(
                "{what}: none, so every row takes its place from `{}`",
                self.parent
            )));
        }
        let (total, lines) = self.broken_lines(&rows);
        Ok(Probe::Dirty {
            what: format!("{what} by `{}`: {total} row(s)", self.parent),
            lines,
        })
    }
}

/// The backfill that gives each row its path and depth, or why the entity
/// cannot become a tree in this step.
pub(super) fn tree_step(
    c: &Change,
    e: &Entity,
    live: &LiveShape,
    stored: bool,
) -> Result<BackfillStep, Box<Refused>> {
    let refuse = |class: &'static str, why: String| {
        Box::new(Refused {
            change: c.clone(),
            class,
            why,
            run: None,
        })
    };
    let columns = live.table(&e.name).map(|t| &t.columns);
    let held = |column: &str| columns.is_some_and(|c| c.contains_key(column));
    let parent = match parent_of(e) {
        Some(p) if held(&p.column()) => p,
        p => {
            let p = p.map(|p| p.name.as_str()).unwrap_or("parent");
            return Err(refuse(
                "tree_parent_required",
                format!(
                    "`{e}` holds no `{p}` in the version before, so nothing says where each \
                     existing row sits. Add the ref without `tree` first, \
                     `{p} -> {e}?`, in a version of its own. Give each row its `{p}` through \
                     the app's own ops (a row with none is a root). Then add `tree` in the next \
                     version",
                    e = e.name
                ),
            ));
        }
    };
    if !stored {
        return Err(refuse(
            "tree_needs_stored_plan",
            format!(
                "`{e}` becomes a tree. Every row's path and depth are worked out from `{p}` by the \
                 backfill worker, which `ordo apply` does not run. Store the version with `ordo \
                 apply --no-activate`, then run the step with `ordo evolve --from <version> --to \
                 <version> --run`",
                e = e.name,
                p = parent.name
            ),
        ));
    }
    Ok(places_fill(c.code(), e, parent))
}

/// The fill that works out every row's place in `e` from `parent`.
fn places_fill(code: &'static str, e: &Entity, parent: &ordo_schema::Field) -> BackfillStep {
    BackfillStep {
        code,
        entity: e.name.clone(),
        // The field a tree declares and the version before does not: that
        // version's writes empty the path, and the new one's keep it.
        field: DEPTH.to_string(),
        column: PATH.to_string(),
        column_ty: "text".to_string(),
        mapping: FillMapping::Tree {
            parent: parent.column(),
        },
        sql: None,
        fallback_sql: None,
        audit: ordo_commandlog::BackfillAudit::Summarised,
        sealing_from: None,
        indexing_from: None,
        kept_plaintext: None,
    }
}

/// **The fills for each tree of `y` that `x` writes flat**: what `x`
/// writes there keeps no place, so a space moving from `x` to `y` has its
/// places worked out again (`crate::tree_places`). An entity `x` does not
/// hold under this name or the one it was renamed from has no such rows.
pub(crate) fn trees_flat_in(
    x: &ordo_schema::Schema,
    y: &ordo_schema::Schema,
) -> Vec<(BackfillStep, Entity)> {
    let renames = ordo_schema::prev::renames(Some(x), y);
    y.entities
        .iter()
        .filter_map(|e| {
            let parent = parent_of(e)?;
            let was = x.native(renames.entity_from(&e.name).unwrap_or(&e.name))?;
            (!was.is_tree).then(|| (places_fill("B9", e, parent), e.clone()))
        })
        .collect()
}

/// The columns a tree adds, `(name, type)`: open to nulls until each row
/// has its place.
pub(super) fn tree_columns(e: &Entity) -> Vec<(String, String)> {
    let depth = e
        .field(DEPTH)
        .map(ordo_schema::ddl::column_ty)
        .unwrap_or_else(|| "bigint".into());
    vec![(PATH.into(), "text".into()), (DEPTH.into(), depth)]
}
