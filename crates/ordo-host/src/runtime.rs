//! R1 — the server runtime: the environment, the assembly, and the socket.
//!
//! `ordo-host` was a library that returned a `Router` and nothing in the
//! workspace bound a port to it. This module is the missing half, split in
//! three so that `ordo dev` and a production server are the *same*
//! assembly:
//!
//! ```ignore
//! let cfg = RuntimeConfig::from_env()?;   // the ONLY environment reader
//! let rt  = assemble(&cfg).await?;        // pool, custody, gate, door
//! serve(rt).await                         // the socket, and the shutdown
//! ```
//!
//! `assemble` works over the **struct**, never over the environment, which
//! is what lets a dev loop build a config it composed itself and get
//! exactly the deployment a server gets — gate included. `plan-dev-loop.md`
//! §7 rejects "serve ungated in dev" outright, and this split is what makes
//! that rejection structural rather than a matter of discipline.
//!
//! # Refusal postures
//!
//! Three, and which one a variable gets is a decision:
//!
//! - **Refuse to boot** — the deployment is unsafe or incoherent without
//!   it. Every secret is here.
//! - **Refuse the feature, boot, and say so** — the platform is coherent
//!   without it, and pretending otherwise turns a missing option into an
//!   outage. The checkpoint keys are here.
//! - **Default, and publish the default** — a tuning knob with one obvious
//!   right answer.
//!
//! What is never available: silently defaulting a secret, and silently
//! disabling a mandatory control.
//!
//! **Every environment refusal precedes every dial.** A deployment missing
//! its token key fails in milliseconds with one message rather than after a
//! pool timeout against a database it should never have touched — and a
//! misconfigured replica in a rolling deploy dies before it takes a
//! connection slot from a healthy one.
//!
//! # Logging
//!
//! `println!`/`eprintln!`. No framework, no structured logs, no tracing.
//! The platform has none anywhere (`howto-operating.md`), and adding one
//! inside the entrypoint would make the binary's observability better than
//! the library's — which is backwards, and would choose a framework on
//! behalf of every crate in a plan about deployment.

mod access;
mod assemble;
mod blob;
mod config;
mod credentials;
mod custody;
mod deploy_listener;
mod door;
mod serving;
mod supervisor;

pub use access::{refresh_access, refresh_access_for, SwappableAccess};
pub use assemble::{assemble, assemble_dev, assemble_embedded, Runtime, TriggerWiring};
pub use blob::blob_from_env;
pub(crate) use blob::blob_needed;
pub use config::{
    provider_roots, store_pool_config, wildcards_from_env, AuthConfig, BlobBinding, BlobRouting,
    BootRefusal, CustodyChoice, RuntimeConfig, STORE_ACQUIRE_TIMEOUT_DEFAULT_MS,
    STORE_ACQUIRE_TIMEOUT_ENV, STORE_ACQUIRE_TIMEOUT_MAX_MS, STORE_POOL_SIZE_DEFAULT,
    STORE_POOL_SIZE_ENV, STORE_POOL_SIZE_MAX, SWITCH_SETTINGS,
};
pub use credentials::{credentials_from_env, legacy_routing, tenant_credentials};
pub use custody::direct_custody;
pub use serving::{door, serve};

/// Wall clock in seconds since the epoch. It lives in `ordo_exec::clock`
/// so evolution can read it without naming the host; this path stays for
/// the host's callers.
pub use ordo_exec::clock::now_secs;
