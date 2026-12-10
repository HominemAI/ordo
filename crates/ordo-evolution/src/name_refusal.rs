//! Why an apply could not name a program, and how that reads.
//!
//! Moved out of `crate::schema_apply` (2026-12-05) so `crate::apply_refused`
//! renders it without naming `schema_apply`, which reaches `apply_refused`
//! back. `crate::schema_apply` re-exports it, so callers keep their paths.

/// Why [`crate::schema_apply::name_version`] could not name a program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameRefusal {
    /// The declared `@` version is stored with different content. The
    /// developer raises the number; `next` is the one to use, when the
    /// stored numbers read as `x.y.z`.
    Taken {
        version: String,
        next: Option<String>,
    },
    /// The declared `@` version is lower than one already applied, so the
    /// numbers would stop rising in the order changes were made (ask 9).
    Behind {
        version: String,
        highest: String,
        next: Option<String>,
    },
    /// Reading the registry failed. The store's class and cause are kept.
    Registry(ordo_fault::StoreFault),
}

impl std::fmt::Display for NameRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NameRefusal::Taken { version, next } => {
                write!(
                    f,
                    "version_taken: version {version} is already applied with different \
                     content. Comments and spacing never count; this is a real change, so \
                     it needs a version of its own. "
                )?;
                match next {
                    Some(n) => write!(
                        f,
                        "Set `domain … @ {n}` in the source, or run `ordo apply --bump` to \
                         have the file changed for you."
                    ),
                    None => write!(f, "Raise `domain … @ {version}` in the source."),
                }
            }
            NameRefusal::Behind {
                version,
                highest,
                next,
            } => {
                write!(
                    f,
                    "version_behind: version {version} is lower than {highest}, which is \
                     already applied. Version numbers rise in the order changes are made. "
                )?;
                match next {
                    Some(n) => write!(
                        f,
                        "Set `domain … @ {n}` in the source, or run `ordo apply --bump` to \
                         have the file changed for you."
                    ),
                    None => write!(f, "Raise `domain … @ {version}` above {highest}."),
                }
            }
            NameRefusal::Registry(e) => write!(f, "registry: {e}"),
        }
    }
}

impl NameRefusal {
    /// The version and the next number from a [`NameRefusal::Taken`] as
    /// rendered, wherever it travelled: the door sends the text alone, and
    /// `ordo apply --bump` reads it back here, beside the one place that
    /// writes it.
    pub fn read_taken(text: &str) -> Option<(String, String)> {
        let at = ["version_taken: version ", "version_behind: version "]
            .iter()
            .find_map(|m| text.find(m).map(|i| i + m.len()))?;
        let rest = &text[at..];
        let version = rest.split(' ').next()?.to_string();
        let set = &rest[rest.find("Set `domain … @ ")? + "Set `domain … @ ".len()..];
        let next = set.split('`').next()?.to_string();
        Some((version, next))
    }
}
