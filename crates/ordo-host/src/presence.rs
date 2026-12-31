//! Where a platform op requires presence: a deployment setting.
//!
//! # The ruling
//!
//! Owner, 2026-09-29, first *"THis is not ours to decide - that is for the
//! developer"* about the membership and admission ops, then *"What is
//! enforced is app design ... not our design"* about all of them. So which
//! platform ops demand a fresh passkey assertion is the app developer's
//! choice, for every one of them, including `std.deployment.apply`,
//! `std.space.create`, `std.space.import`, `std.space.export` and
//! `std.space.delete`. `docs/security-logging-design.md` §2.3 records it.
//!
//! **What stays the platform's.** Step-up is still the one mechanism for
//! "not delegable", presence is still minted only by a verified passkey
//! assertion or, for a person with no passkey, a fresh sign-in spent at
//! `/auth/step-up` (owner, 2026-11-05; `refresh_presence_by_reauth`), and
//! never into a delegated token, and the freshness
//! window is still the engine's. This setting says only *where presence is
//! required*.
//!
//! **A provider's two-step claim** (`plan-auth-federated.md` §8.2, step 10)
//! is the one other thing that satisfies it, and only where the app
//! developer's `ORDO_AUTH_<NAME>_PRESENCE=on` or, for its own data, the
//! tenant's `presenceFrom` say so. A tenant may name any connection (ask 10). [`acceptance`] builds what the engine asks, and
//! [`DEPLOYMENT_ACTS`] are the ops a tenant's choice never reaches.
//!
//! # The shape
//!
//! One environment list, of the ops that **do not** require presence:
//!
//! ```text
//! ORDO_STEP_UP_EXEMPT_OPS=std.space.admit,std.space.setRole,std.space.remove
//! ORDO_STEP_UP_EXEMPT_OPS=std.space.*
//! ```
//!
//! An entry is an exact op name, or a prefix ending `.*`, which names every
//! platform op that begins with it. **Unset or empty is the default:
//! `ORDO_SECURITY_LEVEL` decides which changes ask** ([`crate::security_level`],
//! owner 2026-11-05; standard by default, every change at high).
//! [`REQUIRED_ENV`] is the other direction: ops that ask whatever the level. Chosen over a per-op table of
//! values because the default has to be the safe one and a list of
//! exceptions says exactly what was loosened: reading the variable is
//! reading the departure from the default. A list of exceptions also cannot
//! silently tighten or loosen an op added later: a new platform op requires
//! presence until somebody names it.
//!
//! # Signed in means authenticated
//!
//! Owner, 2026-10-22: *"imagine having to touch your passkey 30 times
//! everytime you refresh the page. If you are signed in = that passkey was
//! your credentials - you are authenticated."* So a platform op that only
//! reads asks for no touch. Read or change is the op's own declaration, its
//! [`ordo_api::OpKind`]: the same field that makes it a `GET`, so a read
//! cannot change state without also being served on the wrong verb. A
//! change keeps the rules above.
//!
//! A strict deployment asks for presence on reads too:
//!
//! ```text
//! ORDO_PRESENCE_ON_READS=on
//! ```
//!
//! A read freed this way is still not delegable. Before this ruling the
//! touch is what kept a capability token off `callersOf` and its kin, so
//! the engine is told so directly (`deployment_engine`'s loop). A read the
//! app developer names in [`ENV`] is delegable, as it always was.
//!
//! # Version moves, and systems
//!
//! Owner, 2026-11-05: *"If they are logged in they proved their access."*
//! Moving a tenant's version (`std.deployment.pin`,
//! [`NeverAsks::VersionMove`]) asks no touch of anyone, strict or
//! not. The same day: a system caller is never asked for a touch on an op
//! its credential is granted. A machine key needs none in the home space
//! (`deployment_access`). A delegated token is refused every op that asks
//! for presence as not delegable, before presence is read, so it is never
//! told to touch a passkey (`tests/presence.rs` guards this).
//!
//! **One op is never exempt**: `std.deployment.breakGlassRehearsal`
//! ([`NEVER_EXEMPT`]). Breaking glass skips the staging check, so it takes
//! the owner's own touch whatever the list says. A prefix such as
//! `std.deployment.*` leaves it out; naming it exactly refuses the boot and
//! says why.
//!
//! An entry that names no platform op refuses the boot, listing the names
//! that exist. A misspelt exemption would otherwise leave the op requiring
//! presence while its owner believes it does not.
//!
//! # What it does not touch
//!
//! The role gate is unchanged. An exempt op is still refused to a caller the
//! engine does not list for it, and the owner-only ops stay owner-only.
//! Only the second half of the check, the presence, is removed. **An exempt
//! op is also one a capability token may be granted**, because the
//! structural rule that keeps a delegation from satisfying step-up has
//! nothing to say about an op that asks for none.

use std::sync::OnceLock;

use crate::platform_ops::NeverAsks;

/// The ops [`ENV`] can never exempt. Breaking glass on the rehearsal gate
/// skips the staging check and always asks the deployment owner to reauth
/// (owner, 2026-11-25).
pub const NEVER_EXEMPT: [&str; 1] = [crate::rehearsals::BREAK_GLASS];

/// The environment variable. Read once, at boot.
pub const ENV: &str = "ORDO_STEP_UP_EXEMPT_OPS";

/// The strict setting: `on` asks for presence on reads too. Default `off`.
pub const READS_ENV: &str = "ORDO_PRESENCE_ON_READS";

/// The list of ops that **do** require presence whatever the level says
/// ([`crate::security_level`]). Same shape as [`ENV`].
pub const REQUIRED_ENV: &str = "ORDO_STEP_UP_REQUIRED_OPS";

/// Where platform ops require presence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PresencePolicy {
    exempt: Vec<String>,
    /// Presence on reads too ([`READS_ENV`]). Off by default.
    reads: bool,
    /// `ORDO_SECURITY_LEVEL`: which writes ask when no list names them.
    level: crate::security_level::SecurityLevel,
    /// [`REQUIRED_ENV`]: writes that ask whatever the level.
    required: Vec<String>,
}

fn matches(pattern: &str, op: &str) -> bool {
    match pattern.strip_suffix(".*") {
        Some(prefix) => {
            op.len() > prefix.len() + 1
                && op.starts_with(prefix)
                && op[prefix.len()..].starts_with('.')
        }
        None => pattern == op,
    }
}

impl PresencePolicy {
    /// Every platform op requires presence, reads included: the strict
    /// deployment, `ORDO_PRESENCE_ON_READS=on` with no exemptions.
    pub fn everything_required() -> PresencePolicy {
        PresencePolicy {
            reads: true,
            level: crate::security_level::SecurityLevel::High,
            ..PresencePolicy::default()
        }
    }

    /// What a deployment that sets nothing gets: `ORDO_SECURITY_LEVEL`
    /// standard, so a change asks where the level's table says, and no read
    /// does.
    pub fn standard() -> PresencePolicy {
        PresencePolicy::default()
    }

    /// The same policy with presence on reads set to `on` or `off`.
    pub fn with_reads(mut self, on: bool) -> PresencePolicy {
        self.reads = on;
        self
    }

    /// Read a list of entries, checking each against the platform ops that
    /// exist (`known`). An entry that names none is a refusal that says what
    /// does exist. Reads are left free; see [`PresencePolicy::with_reads`].
    pub fn parse(list: &str, known: &[String]) -> Result<PresencePolicy, String> {
        let mut exempt = Vec::new();
        for entry in list.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            if NEVER_EXEMPT.contains(&entry) {
                return Err(format!(
                    "`{entry}` can never be exempt: breaking glass skips the staging \
                     check, so it always takes the owner's touch. Remove `{entry}` from {ENV}"
                ));
            }
            if !known.iter().any(|k| matches(entry, k)) {
                let mut names = known.to_vec();
                names.sort();
                return Err(format!(
                    "`{entry}` names no platform op. Use an exact name or a prefix ending \
                     `.*`. The platform ops are: {}",
                    names.join(", ")
                ));
            }
            if !exempt.iter().any(|e| e == entry) {
                exempt.push(entry.to_string());
            }
        }
        Ok(PresencePolicy {
            exempt,
            ..PresencePolicy::default()
        })
    }

    /// From [`ENV`]. Unset is the default. [`READS_ENV`] is read apart, by
    /// [`reads_from_env`], so each refusal names its own setting.
    pub fn from_env(known: &[String]) -> Result<PresencePolicy, String> {
        match std::env::var(ENV) {
            Ok(list) => PresencePolicy::parse(&list, known),
            Err(_) => Ok(PresencePolicy::standard()),
        }
    }

    /// Does this platform op demand a fresh passkey assertion? A read asks
    /// for none unless the deployment is strict.
    pub fn requires(&self, op: &str, kind: ordo_api::OpKind) -> bool {
        // Moving a tenant between versions asks no touch of anyone signed
        // in (owner, 2026-11-05: "If they are logged in they proved their
        // access"), and neither does a step of the consent ceremony but the
        // approval (11-4b). Strict mode does not bring it back.
        if crate::platform_ops::never_asks(op).is_some() {
            return false;
        }
        if self.names_required(op) {
            return true;
        }
        if kind == ordo_api::OpKind::Read {
            return self.reads && !self.exempts(op);
        }
        !self.exempts(op) && crate::security_level::asks_for_op(self.level, op)
    }

    /// The per-op setting that decides this op's touch whatever a tenant
    /// chooses, or `None` when the level (and a tenant's own choice, where
    /// the app developer exposed it) decides. The order the door reads is:
    /// these settings, the tenant's choice, the level
    /// ([`crate::tenant_touches`], owner 2026-11-05).
    pub fn decided_by(&self, op: &str) -> Option<&'static str> {
        match crate::platform_ops::never_asks(op) {
            Some(NeverAsks::VersionMove) => return Some("a version move, which never asks"),
            Some(NeverAsks::OwnDelegation) => {
                return Some("a step of the consent ceremony, which never asks")
            }
            None => {}
        }
        if NEVER_EXEMPT.contains(&op) {
            return Some("breaking glass, which always asks");
        }
        if self.names_required(op) {
            return Some(REQUIRED_ENV);
        }
        if self.exempts(op) {
            return Some(ENV);
        }
        None
    }

    /// The same policy at `level` (`ORDO_SECURITY_LEVEL`).
    pub fn with_level(mut self, level: crate::security_level::SecurityLevel) -> PresencePolicy {
        self.level = level;
        self
    }

    /// The level this policy was built at.
    pub fn level(&self) -> crate::security_level::SecurityLevel {
        self.level
    }

    /// The same policy with [`REQUIRED_ENV`]'s list, read as [`ENV`]'s is.
    /// An entry the exemptions also name exactly, or one naming an op that
    /// never asks, refuses the boot.
    pub fn with_required(mut self, list: &str, known: &[String]) -> Result<PresencePolicy, String> {
        let named = PresencePolicy::parse(list, known).map_err(|e| e.replace(ENV, REQUIRED_ENV))?;
        for entry in &named.exempt {
            if crate::platform_ops::never_asks(entry) == Some(NeverAsks::VersionMove) {
                return Err(format!(
                    "`{entry}` never asks for a touch: moving a tenant's version is open to \
                     anyone signed in who may move it (owner, 2026-11-05). Remove it from \
                     {REQUIRED_ENV}"
                ));
            }
            if self.exempt.iter().any(|e| e == entry) {
                return Err(format!(
                    "`{entry}` is in both {ENV} and {REQUIRED_ENV}. Remove it from one"
                ));
            }
        }
        self.required = named.exempt;
        Ok(self)
    }

    /// [`REQUIRED_ENV`] from the environment, over this policy. Unset is
    /// none.
    pub fn required_from_env(self, known: &[String]) -> Result<PresencePolicy, String> {
        match std::env::var(REQUIRED_ENV) {
            Ok(list) => self.with_required(&list, known),
            Err(_) => Ok(self),
        }
    }

    /// Does [`REQUIRED_ENV`] name this op?
    fn names_required(&self, op: &str) -> bool {
        self.required.iter().any(|p| matches(p, op))
    }

    /// Does the app developer's list name this op? Never for
    /// [`NEVER_EXEMPT`].
    pub fn exempts(&self, op: &str) -> bool {
        !NEVER_EXEMPT.contains(&op) && self.exempt.iter().any(|p| matches(p, op))
    }

    /// Is presence asked on reads too?
    pub fn reads_require_presence(&self) -> bool {
        self.reads
    }

    /// The entries as written, for the census.
    pub fn exempt(&self) -> &[String] {
        &self.exempt
    }

    /// The boot banner's line.
    pub fn describe(&self) -> String {
        let reads = if self.reads {
            "required on reads too (ORDO_PRESENCE_ON_READS=on)"
        } else {
            "not required on reads (ORDO_PRESENCE_ON_READS=on requires it)"
        };
        let mut parts = vec![format!(
            "on changes as ORDO_SECURITY_LEVEL={} says",
            self.level.as_str()
        )];
        if !self.exempt.is_empty() {
            parts.push(format!(
                "NOT required on: {} (ORDO_STEP_UP_EXEMPT_OPS)",
                self.exempt.join(", ")
            ));
        }
        if !self.required.is_empty() {
            parts.push(format!(
                "required on: {} (ORDO_STEP_UP_REQUIRED_OPS)",
                self.required.join(", ")
            ));
        }
        parts.push(reads.to_string());
        parts.join("; ")
    }
}

/// [`READS_ENV`], read with the one on/off reader (`ordo_env::switch`);
/// unset is off. Any other value is a refusal that names the setting's
/// values.
pub fn reads_from_env() -> Result<bool, String> {
    reads_from(std::env::var(READS_ENV).ok().as_deref())
}

/// [`reads_from_env`] over a value already read.
pub fn reads_from(raw: Option<&str>) -> Result<bool, String> {
    ordo_env::switch_from(raw, false).map_err(|e| {
        format!(
            "{e}. On asks for presence on platform reads too; off (the default) asks on \
             changes only"
        )
    })
}

static INSTALLED: OnceLock<PresencePolicy> = OnceLock::new();

/// Install the deployment's policy. Called once by `assemble`, before any
/// engine is built; a second call is ignored, because an engine built under
/// one policy and rebuilt under another is a presence requirement that
/// changes while the server runs.
pub fn install(policy: PresencePolicy) {
    let _ = INSTALLED.set(policy);
}

/// The policy engines are built under: what was installed, or the default.
pub fn current() -> PresencePolicy {
    INSTALLED.get().cloned().unwrap_or_default()
}

// ── a provider's two-step claim (`plan-auth-federated.md` §8.2) ─────────

mod upstream;
pub use upstream::{acceptance, install_upstream, upstream, DEPLOYMENT_ACTS};
