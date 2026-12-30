//! The write protocol, and the compiled program it runs over.
//!
//! What a served write is made of, with no database client in it:
//!
//! - [`Fixture`]: one compiled program (its schema, op registry and DDL),
//!   the key provider it seals under and the space it is bound to.
//! - [`write`]: the protocol for one op call. Guards, preconditions,
//!   locks, images, mutations and the command group, issued through
//!   [`write::WriteDb`].
//! - [`membership`], [`access_profile`] and [`routine`]: the same protocol
//!   for group commands, access profile commands and a routine's body.
//!
//! The database is the caller's. `ordo-exec` implements [`write::WriteDb`]
//! over an open transaction, which is how a deployment runs. The
//! conformance harness (`ordo-conformance`) implements it over `psql`.
//!
//! `ordo-wasm` compiles this crate for `wasm32-unknown-unknown`, so nothing
//! here opens a socket, a file or a process.

use ordo_plan::{plan, Plan};
use ordo_schema::{ddl_for, Schema};
use ordo_sema::{bind, Registry};
use ordo_syntax::parse_program;

pub mod access_profile;
pub mod creator_access;
mod each_list;
pub mod membership;
pub mod routine;
pub mod write;
mod write_fail;
pub use membership::{GrantPath, GroupCommand};
use write::sql_str;
pub use write::{is_minted_id_sql, minted_id_sql, WriteLog};

/// The compiled fixture: schema graph, DDL, and op registry.
pub struct Fixture {
    pub schema: Schema,
    pub registry: Registry,
    pub ddl: String,
    /// Key custody, INJECTED rather than constructed at call sites. This
    /// is the seam F0's done-when asks for: swapping a real provider in is
    /// a field assignment, and nothing downstream can reach a key without
    /// going through it.
    pub keys: std::sync::Arc<dyn ordo_crypto::KeyProvider>,
    /// The space every statement this fixture plans is confined to, and the
    /// space its custody derives keys under. There is no default anywhere
    /// below this: `plan` takes a space, the seed stamps one, and the
    /// write path scopes by one.
    space: ordo_crypto::SpaceId,
    seed: &'static str,
    /// **An import restoring a bundle** (`Fixture::run_restore_on`): no
    /// acl bootstrap row is minted for the caller, because the bundle
    /// carries every access row. False everywhere else.
    restoring: bool,
}

/// The space the fixture's custody lives in by default.
pub fn fixture_space() -> ordo_crypto::SpaceId {
    ordo_crypto::SpaceId(FIXTURE_SPACE.into())
}

/// The conformance corpus's space. The fixture's DATA is single-space —
/// the corpus's wants are stated for one tenant — but the schema is not,
/// and `tests/spaces.rs` seeds a twin to prove it.
pub const FIXTURE_SPACE: &str = "conformance";

impl Fixture {
    /// This fixture with a different schema and everything else shared.
    ///
    /// Exists for the door's rule-6 view (`write.rs`), which runs one call
    /// against a schema whose acl link entities carry no guards. The registry
    /// and the DDL are unchanged on purpose: the ops are the same ops and the
    /// tables are the same tables — only what a guard consults differs, and
    /// only for that call.
    pub(crate) fn with_schema(&self, schema: ordo_schema::Schema) -> Fixture {
        Fixture {
            schema,
            registry: self.registry.clone(),
            ddl: self.ddl.clone(),
            keys: self.keys.clone(),
            space: self.space.clone(),
            seed: self.seed,
            restoring: self.restoring,
        }
    }

    /// A fixture over source text a suite composes, seeded from an existing
    /// seed file.
    ///
    /// `Registry::extend_from` already lets a suite register extra OPS
    /// against the shipped fixture, which is how the guards corpus adds
    /// §3.4's library without moving the numbers other suites assert about
    /// `market.ordo`. An extra ENTITY has no such door: the schema, and
    /// therefore the DDL, come from one source text. This is that door,
    /// and it exists for the same reason — a suite that needs a shape the
    /// shipped fixture does not have should not have to change the shipped
    /// fixture and every golden derived from it.
    ///
    /// The seed stays `&'static`: it is stored and re-rendered per space.
    /// An entity the seed knows nothing about simply starts empty, which
    /// is what a create test wants.
    pub fn from_source(src: &str, seed: &'static str) -> Result<Fixture, String> {
        Fixture::compile_source(src, seed)
    }

    fn compile_source(src: &str, seed: &'static str) -> Result<Fixture, String> {
        let program =
            parse_program(src).map_err(|e| format!("{}: {} at {}", e.code, e.message, e.span))?;
        // The edition gate (`plan-versions.md` §2.6): an edition outside
        // its load window, or one this release does not know, is refused
        // here, so a load, an apply and `ordo dev` refuse it alike.
        ordo_plan::edition::Editions::this_release()
            .gate(src, &program)
            .map_err(|e| format!("{}: {} at {}", e.code, e.message, e.span))?;
        let keys = ordo_schema::KeyTable::in_force().map_err(|e| format!("keys: {e}"))?;
        let schema =
            ordo_schema::build_with_keys(&program, &keys).map_err(|e| format!("schema: {e}"))?;
        let ddl = ddl_for(&schema).map_err(|e| format!("ddl: {e}"))?;
        let mut registry = Registry::from_program(&program);
        // `acl` derives its admin ops the way it derives its link entity —
        // from the declaration, not from the fixture. They pass the same
        // registration gate as everything else.
        registry.extend_from(&ordo_schema::acl_admin_ops(&schema));
        // The std library, derived from the same schema by the same
        // mechanism, and gated by the same call below.
        registry.extend_from(&ordo_schema::std_ops(&schema));
        ordo_plan::cost::check_registration(&schema, &registry)
            .map_err(|e| format!("register: {e}"))?;
        Ok(Fixture {
            schema,
            registry,
            ddl,
            keys: std::sync::Arc::new(ordo_crypto::TestProvider::with_space(FIXTURE_SPACE)),
            space: fixture_space(),
            seed,
            restoring: false,
        })
    }

    /// The same compiled fixture, reading and writing a DIFFERENT space.
    ///
    /// One schema, one registry, one key provider (which derives per space
    /// already), and a different tenancy value. This is what makes the
    /// isolation suite an honest test rather than a second fixture that
    /// might differ in some other way: the ONLY difference between the two
    /// fixtures is the space, so anything one sees and the other does not
    /// is the space doing its job.
    pub fn in_space(&self, space: &str) -> Fixture {
        Fixture {
            schema: self.schema.clone(),
            registry: self.registry.clone(),
            ddl: self.ddl.clone(),
            keys: self.keys.clone(),
            space: ordo_crypto::SpaceId(space.to_string()),
            seed: self.seed,
            restoring: self.restoring,
        }
    }

    /// The space this fixture is bound to.
    pub fn space(&self) -> &ordo_crypto::SpaceId {
        &self.space
    }

    /// The planner's view of it. Every statement the harness plans folds
    /// this in as a literal — the harness executes SQL through `psql`, so
    /// there is nothing to bind a slot with, and the space is known at
    /// plan time exactly as the door knows it at request time.
    pub fn plan_space(&self) -> ordo_plan::Space {
        ordo_plan::Space::Bound(self.space.0.clone())
    }

    /// Stage 1 — parse a case body and bind it. Exposed so tests can assert
    /// on properties of the IR (such as the ordering guarantee) rather than
    /// by regexing SQL, per §2.4's rule about compile assertions.
    pub fn bind_case(&self, source: &str) -> Result<ordo_sema::Query, String> {
        let pipeline = ordo_syntax::parse_pipeline(source)
            .map_err(|e| format!("{}: {} at {}", e.code, e.message, e.span))?;
        bind(
            &self.schema,
            &self.registry,
            &pipeline,
            ordo_sema::Clock::CORPUS,
        )
        .map_err(|e| format!("bind: {e}"))
    }

    /// Stage 1+2 — parse a case body and compile it against the fixture.
    pub fn compile(&self, source: &str) -> Result<Plan, String> {
        let mut q = self.bind_case(source)?;
        self.resolve_blind(&mut q, &[])?;
        plan(&q, &self.plan_space()).map_err(|e| format!("plan: {e}"))
    }

    /// Resolve blind-index digest sites — the step the executor owns,
    /// after the access check and behind a key release.
    pub fn resolve_blind(
        &self,
        q: &mut ordo_sema::Query,
        params: &[(String, String)],
    ) -> Result<(), String> {
        ordo_plan::blind::resolve(q, self.keys.as_ref(), &self.space, params)
            .map_err(|e| e.to_string())
    }

    /// The seed file with its two per-space placeholders resolved.
    ///
    /// - `@SPACE@` — the tenancy value stamped on every row.
    /// - `@BIDX(entity,field,value)@` — the blind-index digest of `value`
    ///   (empty = the reserved null sentinel) under THIS SPACE's index key.
    ///
    /// The digests are placeholders rather than hex because they are
    /// **per-space by construction**: `BIK = KDF(SMK(space), …)`, so the
    /// same email digests differently in two spaces and a seed file with
    /// literal bytes could only ever be right for one of them. Computing
    /// them here also retires the standing instruction to "regenerate
    /// rather than hand-edit" — there is nothing left in the file to edit
    /// wrongly.
    pub fn rendered_seed(&self) -> Result<String, String> {
        let mut out = String::new();
        let mut rest = self.seed;
        while let Some(i) = rest.find("@BIDX(") {
            out.push_str(&rest[..i]);
            let tail = &rest[i + "@BIDX(".len()..];
            let close = tail
                .find(")@")
                .ok_or("seed: an unterminated @BIDX( placeholder")?;
            let args: Vec<&str> = tail[..close].split(',').collect();
            let [entity, field, value] = args.as_slice() else {
                return Err(format!(
                    "seed: @BIDX takes entity,field,value — got `{}`",
                    &tail[..close]
                ));
            };
            let v = if value.is_empty() {
                ordo_crypto::BlindValue::Null
            } else {
                ordo_crypto::BlindValue::Text(value)
            };
            let digest = self
                .keys
                .blind_index(&self.space, entity, field, v)
                .map_err(|e| format!("seed: blind index: {e}"))?;
            out.push_str(&format!("'\\x{}'::bytea", ordo_crypto::hex(&digest)));
            rest = &tail[close + 2..];
        }
        out.push_str(rest);
        Ok(out.replace("@SPACE@", &sql_str(&self.space.0)))
    }
}

/// Open the plan's sealed outputs in place.
///
/// The harness must do this for the same reason the executor does: a
/// host-class plan hands back envelopes, and rendering an envelope as if
/// it were the value is exactly the failure the old blanket refusal
/// existed to prevent. Serving `\x01dd91…` in a `memo` column would look
/// like data and be ciphertext.
impl Fixture {
    pub fn open_host_values(
        &self,
        rows: &mut [Vec<Option<String>>],
        plan: &Plan,
    ) -> Result<(), String> {
        if plan.host_open.is_empty() {
            return Ok(());
        }
        for (name, entity, field) in &plan.host_open {
            let Some(i) = plan.outputs.iter().position(|(o, _)| o == name) else {
                continue;
            };
            for row in rows.iter_mut() {
                let Some(cell) = row.get_mut(i) else { continue };
                let Some(text) = cell.as_deref() else {
                    continue;
                };
                let hex = text.strip_prefix("\\x").unwrap_or(text);
                let bytes: Vec<u8> = (0..hex.len())
                    .step_by(2)
                    .filter_map(|k| u8::from_str_radix(hex.get(k..k + 2)?, 16).ok())
                    .collect();
                // The planner packs the id of the row the envelope was read
                // from beside it, and the envelope opens only at that row.
                let Some((id, envelope)) = ordo_plan::split_anchored(&bytes) else {
                    return Err(format!(
                        "sealed_open_failed: `{entity}.{field}` arrived without the row it was \
                         read from"
                    ));
                };
                if envelope.is_empty() {
                    *cell = Some(String::new());
                    continue;
                }
                // Opening is a key release too, and a READ one — the narrow
                // lease that can open and cannot seal.
                let lease = self
                    .keys
                    .release(&self.space, ordo_crypto::Purpose::Read, "read")
                    .map_err(|e| format!("key release: {e}"))?;
                let plain = self
                    .keys
                    .open_at(
                        &lease,
                        entity,
                        field,
                        ordo_crypto::Anchor::Row(id),
                        envelope,
                    )
                    .map_err(|_| format!("sealed_open_failed: `{entity}.{field}` did not open"))?;
                *cell = Some(String::from_utf8_lossy(&plain).into_owned());
            }
        }
        Ok(())
    }
}
