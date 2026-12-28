//! The Ordo console: its own server and its own Postgres database
//! (`docs/plan-console.md`, checklist item 18o).
//!
//! [`server`] answers health and the page's calls, [`page`] serves the page
//! from `ORDO_CONSOLE_PAGE_DIR`, and [`store`] holds the console's own
//! database: the runtime revision history, managed secrets sealed with the
//! console's key ([`sealing`]), and the audit log. Every failure is one
//! [`ConsoleError`], turned into an HTTP answer in one place.
//!
//! People sign in at the identity service (`plan-identity-service.md` 5.4),
//! and nowhere else. Every call carries its token as a bearer, verified
//! through one client ([`identity`]), and the console calls the
//! deployment's door as that person ([`door_as`]) through one client
//! ([`door`]). A console with no `ORDO_IDENTITY_URL` refuses to start.
//!
//! In the one image the console manages the deployment through the
//! supervisor's socket ([`runtime`]). Without
//! `ORDO_CONSOLE_SUPERVISOR_SOCKET` it is in door-only mode: it reaches the
//! deployment through its door alone. The console binary holds no code that
//! starts a process in either mode.
//!
//! The console never connects to the deployment's database: boot refuses a
//! console database URL that names it ([`config`]).

pub mod config;
pub mod door;
pub mod door_as;
pub mod error;
pub mod harden;
pub mod identity;
pub mod page;
pub mod runtime;
pub mod sealing;
pub mod server;
pub mod store;

pub use config::{ConsoleConfig, DatabaseSettings, Mode};
pub use error::ConsoleError;
pub use ordo_identity::clock::Clock;
pub use runtime::{ChildState, Phase, Runtime};
pub use server::{BootOptions, Console};
