//! Whose words a failure's message carries.

/// Whose words a failure's message carries: said once, where the failure
/// is caught and its type is known, and read once, at the server's edge
/// (AGENTS.md rule 9). The edge never answers a caller with the
/// database's own words; they stay in the deployment's log.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Words {
    /// Nobody said. The type was lost on the way, so the edge falls back
    /// to reading the message.
    #[default]
    Unmarked,
    /// Written for the caller by Ordo or by the app: not a database fault,
    /// or one whose sentence is the caller's to act on. Never hidden,
    /// whatever it says.
    Own,
    /// The database's own words, alone or inside a sentence. Never shown,
    /// however they are worded.
    Database,
}
