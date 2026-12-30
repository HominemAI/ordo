use super::fail::{store_in, SchemaFail};
use super::naming::{deployed_artifact, recompile};
use super::program::Program;
use super::recording::{record, Record};
use ordo_exec::migrate;
use ordo_exec::Pool;
use ordo_schema::diff::Change;
use ordo_schema::Schema;

// ── the live shape, with what each value set holds ──────────────────────

/// The live shape of `pool`'s schema ([`migrate::live_shape`]), with the
/// values each value-set constraint holds (`LiveTable::enums`), so an
/// `acl` level added or removed is seen against the database and not only
/// against the serving version's declaration: a set already moved by a
/// stored step reads as moved.
///
/// Read here rather than in `migrate::live_shape`, which another change
/// holds open; it belongs there, beside the constraint names it reads.
pub async fn live_shape_with_enums(
    pool: &Pool,
) -> Result<ordo_schema::LiveShape, ordo_exec::PoolError> {
    let mut live = migrate::live_shape(pool, pool.schema()).await?;
    let rows = pool
        .rows(&format!(
            "SELECT t.relname, c.conname, pg_get_constraintdef(c.oid) FROM pg_constraint c \
             JOIN pg_class t ON t.oid = c.conrelid \
             JOIN pg_namespace n ON n.oid = t.relnamespace \
             WHERE n.nspname = {} AND c.contype = 'c' AND c.conname LIKE '%$enum'",
            ordo_exec::sql_lit(pool.schema())
        ))
        .await?;
    for r in rows {
        let g = |i: usize| r.get(i).cloned().flatten();
        let (Some(table), Some(name), Some(def)) = (g(0), g(1), g(2)) else {
            continue;
        };
        live.enum_values(&table, &name, quoted_values(&def));
    }
    Ok(live)
}

/// The quoted literals of a constraint's definition, in order:
/// `CHECK ((level = ANY (ARRAY['read'::text, 'write'::text])))` gives
/// `read`, `write`. A doubled quote is one quote.
fn quoted_values(def: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = def.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\'' {
            continue;
        }
        let mut v = String::new();
        while let Some(c) = chars.next() {
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    v.push('\'');
                    continue;
                }
                break;
            }
            v.push(c);
        }
        out.push(v);
    }
    out
}

// ── the target's state ──────────────────────────────────────────────────

/// What the live database holds of a program's schema, against what the
/// registry says is serving.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaState {
    /// None of the program's entity tables exist and nothing is serving:
    /// a first apply creates the schema.
    Empty,
    /// The registry names a serving version and none of its tables exist.
    /// Not an empty target: creating over it would leave a registry that
    /// describes a database that never existed.
    Ghost { serving: String },
    /// The live schema holds everything this program asserts. `pending`
    /// counts the changes that remain and sequence artifact-first (drops),
    /// which the gate tolerates and increment 5 contracts.
    Matches { pending: usize },
    /// The live schema lacks something this program asserts; the gate
    /// would refuse an artifact of it. The blocking changes.
    Behind(Vec<Change>),
}

/// Read the state. Read-only. A failed read keeps the pool's class and
/// error (`ordo_exec::store_fault_in`).
pub async fn schema_state(
    pool: &Pool,
    schema: &Schema,
) -> Result<SchemaState, ordo_fault::StoreFault> {
    let live = live_shape_with_enums(pool)
        .await
        .map_err(|e| ordo_exec::store_fault_in("reading the live schema", e))?;
    let deployed = deployed_artifact(pool).await;
    let present = schema
        .entities
        .iter()
        .filter(|e| live.table(&e.name).is_some())
        .count();
    if present == 0 {
        return Ok(match deployed {
            Some(a) => SchemaState::Ghost { serving: a.version },
            None => SchemaState::Empty,
        });
    }
    let prior = deployed.as_ref().and_then(recompile);
    let changes = ordo_schema::diff(&live, prior.as_ref(), schema);
    let (blocking, pending): (Vec<Change>, Vec<Change>) =
        changes.into_iter().partition(Change::gate_blocking);
    Ok(if blocking.is_empty() {
        SchemaState::Matches {
            pending: pending.len(),
        }
    } else {
        SchemaState::Behind(blocking)
    })
}

/// [`schema_state`] for a version the registry stores. A field a **later**
/// version made optional (B6) is not something the database lacks for
/// `version`, while every row there holds a value: the host holds that
/// version's writes to it (`$held`). With a row that holds none, the change
/// is named, as for any version that requires the field
/// ([`super::still_missing`]).
pub async fn state_of(
    pool: &Pool,
    registry: &Pool,
    version: &str,
    spaces: Option<&[String]>,
    schema: &Schema,
) -> Result<SchemaState, ordo_fault::StoreFault> {
    Ok(match schema_state(pool, schema).await? {
        SchemaState::Behind(changes) => {
            let left = super::still_missing(pool, registry, version, spaces, changes).await?;
            if left.is_empty() {
                SchemaState::Matches { pending: 0 }
            } else {
                SchemaState::Behind(left)
            }
        }
        other => other,
    })
}

/// Why a database does not hold a stored version ([`holds`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotHeld {
    /// Nothing is stored under the name.
    Unknown(String),
    /// The stored program no longer compiles with this build.
    Uncompilable(String),
    /// The registry names a serving version and none of its tables exist.
    Ghost { serving: String },
    /// None of the version's tables exist.
    Empty,
    /// The database lacks something the version declares.
    Behind(Vec<Change>),
    /// The registry or the database could not be read. Asking again may
    /// succeed. The store's class and cause are kept.
    Unread(ordo_fault::StoreFault),
}

impl std::fmt::Display for NotHeld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotHeld::Unknown(v) => write!(f, "no version is stored as {v}"),
            NotHeld::Uncompilable(e) => {
                write!(
                    f,
                    "the stored program no longer compiles with this build: {e}"
                )
            }
            NotHeld::Ghost { serving } => write!(
                f,
                "the registry says {serving} is serving and none of its tables exist"
            ),
            NotHeld::Empty => write!(f, "none of its tables exist"),
            NotHeld::Behind(changes) => write!(
                f,
                "it lacks {}",
                changes
                    .iter()
                    .map(|c| c.to_string())
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
            NotHeld::Unread(e) => write!(f, "it could not be read: {e}"),
        }
    }
}

/// **The load gate every activation passes**: `version` is stored in
/// `registry`, compiles with this build, and `pool` holds every table and
/// column it declares, so a node could load it. Read-only.
///
/// One function for every route to "active" (AGENTS.md rule 11): the
/// activation of a stored version and a revoke's move
/// (`crate::apply_op`), and a rollout's end (`crate::rollouts`).
pub async fn holds(pool: &Pool, registry: &Pool, version: &str) -> Result<(), NotHeld> {
    let stored = crate::versions::Versions::on(registry)
        .get(version)
        .await
        .map_err(|e| {
            NotHeld::Unread(ordo_fault::StoreFault::caused_by(
                e.class(),
                e.to_string(),
                e,
            ))
        })?
        .ok_or_else(|| NotHeld::Unknown(version.to_string()))?;
    let schema = ordo_write::Fixture::from_source(&stored.source, "")
        .map_err(|e| NotHeld::Uncompilable(e.to_string()))?
        .schema;
    match state_of(pool, registry, version, None, &schema)
        .await
        .map_err(NotHeld::Unread)?
    {
        SchemaState::Matches { .. } => Ok(()),
        SchemaState::Ghost { serving } => Err(NotHeld::Ghost { serving }),
        SchemaState::Empty => Err(NotHeld::Empty),
        SchemaState::Behind(changes) => Err(NotHeld::Behind(changes)),
    }
}

// ── the first apply ─────────────────────────────────────────────────────

/// What a first apply did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Created {
    pub tables: usize,
    /// The `$migrations` row.
    pub migration: i64,
    /// Whether the security event landed, in one line.
    pub event: String,
}

/// Create the whole schema on an empty target: the one DDL path the
/// platform already had for a fresh database
/// (`ordo_exec::spacedb::apply_schema`, which `provision::prepare_target`
/// runs for a space's own database), recorded as a `create` migration.
///
/// The caller has established [`SchemaState::Empty`]; this does not
/// re-check it, because `apply_schema`'s own guard (the presence of
/// `members`) answers a narrower question, and a `false` from it here
/// means the two disagreed, which is reported rather than smoothed over.
pub async fn create_schema(
    pool: &Pool,
    program: &Program,
    actor: &str,
    op: &str,
) -> Result<Created, SchemaFail> {
    let changes = program
        .schema
        .entities
        .iter()
        .map(|e| format!("A1 — new entity `{}`", e.name))
        .collect::<Vec<_>>()
        .join("\n");
    match ordo_exec::spacedb::apply_schema(pool, &program.ddl).await {
        Ok(true) => {}
        Ok(false) => {
            return Err(SchemaFail::Refused(
                "`members` already exists, so the schema was not created; the target is \
                 not empty in the way `apply_schema` measures it"
                    .into(),
            ))
        }
        Err(e) => {
            let _ = record(
                pool,
                &Record {
                    kind: migrate::kind::CREATE,
                    from: None,
                    to: &program.version,
                    actor,
                    op,
                    changes: &changes,
                    ddl: &program.ddl,
                    phase: migrate::phase::FAILED,
                    note: &e.to_string(),
                },
            )
            .await;
            return Err(store_in("creating the schema", e));
        }
    }
    let (migration, event) = record(
        pool,
        &Record {
            kind: migrate::kind::CREATE,
            from: None,
            to: &program.version,
            actor,
            op,
            changes: &changes,
            ddl: &program.ddl,
            phase: migrate::phase::APPLIED,
            note: "",
        },
    )
    .await?;
    Ok(Created {
        tables: program.schema.entities.len(),
        migration,
        event,
    })
}
