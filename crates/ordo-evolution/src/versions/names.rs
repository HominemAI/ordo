//! How a version is named and read: its order number, its label and git
//! commit ([`Provenance`]), version order, and a time to the minute.

use std::collections::BTreeMap;

use ordo_exec::registry;
use ordo_exec::sql_lit;

use super::*;

/// The longest git commit a version may record: a SHA-256 commit and
/// `-dirty`.
pub const MAX_COMMIT_CHARS: usize = 64 + "-dirty".len();

/// What a person said about a version, apart from its content: its label
/// and the git commit of the source it was applied from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Provenance {
    pub label: Option<String>,
    pub git_commit: Option<String>,
}

/// A label as stored: trimmed, one line, at most `limits.label_chars`
/// characters. Anything else is refused, saying the limit.
pub fn check_label(text: &str) -> Result<String, VersionRefusal> {
    let max = crate::input_caps::InputCaps::current().label_chars;
    let label = text.trim();
    let n = label.chars().count();
    if n == 0 {
        return Err(VersionRefusal::Label(format!(
            "a label is 1 to {max} characters; this one is empty. \
             `ordo versions label <version> --clear` removes a label"
        )));
    }
    if label.chars().any(char::is_control) {
        return Err(VersionRefusal::Label(format!(
            "a label is one line of at most {max} characters; this one has a \
             line break or another control character"
        )));
    }
    if n > max {
        return Err(VersionRefusal::Label(format!(
            "a label is at most {max} characters; this one is {n}. `ordo versions set limits.label_chars <n> --reason \"...\"` changes the limit"
        )));
    }
    Ok(label.to_string())
}

/// A git commit as stored: 7 to 64 lowercase hex digits, then `-dirty`
/// when the applied files had changes not in it.
pub fn check_git_commit(text: &str) -> Result<String, VersionRefusal> {
    let commit = text.trim();
    let hex = commit.strip_suffix("-dirty").unwrap_or(commit);
    if (7..=64).contains(&hex.len())
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Ok(commit.to_string());
    }
    Err(VersionRefusal::GitCommit(format!(
        "`{}` is not a git commit: 7 to 64 lowercase hex digits, then `-dirty` or nothing",
        commit.chars().take(MAX_COMMIT_CHARS).collect::<String>()
    )))
}

/// A revoke's or unrevoke's reason as stored: trimmed, 1 to
/// `limits.reason_chars` characters, any text. Anything else is refused,
/// saying the limit.
pub fn check_reason(text: &str) -> Result<String, VersionRefusal> {
    let max = crate::input_caps::InputCaps::current().reason_chars;
    let reason = text.trim();
    let n = reason.chars().count();
    if n == 0 {
        return Err(VersionRefusal::Reason(format!(
            "a reason is 1 to {max} characters; this one is empty. \
             `--reason \"...\"` says why, and stays on record"
        )));
    }
    if n > max {
        return Err(VersionRefusal::Reason(format!(
            "a reason is at most {max} characters; this one is {n}. `ordo versions set limits.reason_chars <n> --reason \"...\"` changes the limit"
        )));
    }
    Ok(reason.to_string())
}

/// A commit as a person reads it: 12 hex digits, and `-dirty` when it was.
pub fn short_commit(commit: &str) -> String {
    let (hex, dirty) = match commit.strip_suffix("-dirty") {
        Some(h) => (h, "-dirty"),
        None => (commit, ""),
    };
    format!("{}{dirty}", hex.get(..12).unwrap_or(hex))
}

/// Two version names in order: dotted numbers compared as numbers, part by
/// part; anything else compared as text.
pub fn version_order(a: &str, b: &str) -> std::cmp::Ordering {
    let parts = |v: &str| -> Option<Vec<u64>> {
        v.split(['.', '-', '+'])
            .take(3)
            .map(|p| p.parse::<u64>().ok())
            .collect()
    };
    match (parts(a), parts(b)) {
        (Some(x), Some(y)) => x.cmp(&y),
        _ => a.cmp(b),
    }
}

/// Seconds since the epoch as `2026-11-05 14:02 UTC`, to the minute.
pub fn utc_minute(at: u64) -> String {
    let days = (at / 86_400) as i64;
    let secs = at % 86_400;
    // Howard Hinnant's days-to-civil.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        secs / 3600,
        (secs % 3600) / 60
    )
}

impl<'a> Versions<'a> {
    // ── names, labels and commits ──────────────────────────────────────

    /// The stored version a person named: by its name, or by its order
    /// number as `#4`. Refused naming every stored version when there is
    /// none.
    pub async fn resolve(&self, name: &str) -> Result<String, VersionRefusal> {
        let name = name.trim();
        let found = match name.strip_prefix('#').map(str::parse::<u64>) {
            Some(Ok(n)) => self
                .pool
                .rows(&format!(
                    "SELECT \"version\" FROM \"$artifacts\" WHERE \"ordinal\" = {n} \
                     AND \"removed_at\" IS NULL"
                ))
                .await?
                .first()
                .and_then(|r| r.first().cloned().flatten()),
            Some(Err(_)) => None,
            None => registry::get(self.pool, name).await?.map(|a| a.version),
        };
        match found {
            Some(v) => Ok(v),
            None => Err(VersionRefusal::NotStored {
                asked: name.to_string(),
                stored: self.named_all().await?,
            }),
        }
    }

    /// Every stored version as `#n · name`, oldest first.
    async fn named_all(&self) -> Result<Vec<String>, VersionRefusal> {
        let rows = self
            .pool
            .rows(
                "SELECT \"version\", \"ordinal\" FROM \"$artifacts\" \
                 WHERE \"removed_at\" IS NULL ORDER BY \"ordinal\" NULLS LAST, \"version\"",
            )
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let v = r.first()?.clone()?;
                Some(match r.get(1).cloned().flatten() {
                    Some(n) => format!("#{n} · {v}"),
                    None => v,
                })
            })
            .collect())
    }

    /// Set or clear the label of the version a person named ([`resolve`]),
    /// and answer the version it was. `None` clears it. The label is
    /// checked first ([`check_label`]).
    ///
    /// [`resolve`]: Versions::resolve
    pub async fn set_label(
        &self,
        name: &str,
        label: Option<&str>,
    ) -> Result<String, VersionRefusal> {
        let label = label.map(check_label).transpose()?;
        let version = self.resolve(name).await?;
        self.pool
            .rows(&format!(
                "UPDATE \"$artifacts\" SET \"label\" = {} WHERE \"version\" = {}",
                label
                    .as_deref()
                    .map(sql_lit)
                    .unwrap_or_else(|| "NULL".into()),
                sql_lit(&version),
            ))
            .await?;
        Ok(version)
    }

    /// Record what an apply said about the version it stored. A label
    /// given replaces the one there. A commit is kept from the first apply
    /// that gave one: it says where the version came from, and a later
    /// apply of the same program from another checkout does not change
    /// that. Both are checked first.
    pub async fn record_provenance(
        &self,
        version: &str,
        p: &Provenance,
    ) -> Result<(), VersionRefusal> {
        if let Some(label) = &p.label {
            let label = check_label(label)?;
            self.pool
                .rows(&format!(
                    "UPDATE \"$artifacts\" SET \"label\" = {} WHERE \"version\" = {}",
                    sql_lit(&label),
                    sql_lit(version),
                ))
                .await?;
        }
        if let Some(commit) = &p.git_commit {
            let commit = check_git_commit(commit)?;
            self.pool
                .rows(&format!(
                    "UPDATE \"$artifacts\" SET \"git_commit\" = {} \
                     WHERE \"version\" = {} AND \"git_commit\" IS NULL",
                    sql_lit(&commit),
                    sql_lit(version),
                ))
                .await?;
        }
        Ok(())
    }

    /// One version's label and commit. Default when nothing is stored
    /// under it.
    pub async fn provenance(&self, version: &str) -> Result<Provenance, VersionRefusal> {
        let rows = self
            .pool
            .rows(&format!(
                "SELECT \"label\", \"git_commit\" FROM \"$artifacts\" WHERE \"version\" = {}",
                sql_lit(version)
            ))
            .await?;
        Ok(rows
            .first()
            .map(|r| Provenance {
                label: r.first().cloned().flatten(),
                git_commit: r.get(1).cloned().flatten(),
            })
            .unwrap_or_default())
    }

    /// Every version that carries a label or a commit, with them.
    pub async fn provenances(&self) -> Result<BTreeMap<String, Provenance>, VersionRefusal> {
        let rows = self
            .pool
            .rows(
                "SELECT \"version\", \"label\", \"git_commit\" FROM \"$artifacts\" \
                 WHERE \"label\" IS NOT NULL OR \"git_commit\" IS NOT NULL",
            )
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                Some((
                    r.first()?.clone()?,
                    Provenance {
                        label: r.get(1).cloned().flatten(),
                        git_commit: r.get(2).cloned().flatten(),
                    },
                ))
            })
            .collect())
    }

    // ── revoking ───────────────────────────────────────────────────────

    /// A version as a person reads it, `#4 · 0.2.1`.
    pub async fn named(&self, version: &str) -> Result<String, VersionRefusal> {
        Ok(match registry::ordinal_of(self.pool, version).await? {
            Some(n) => format!("#{n} · {version}"),
            None => version.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ordo_api::ErrorCode;

    #[test]
    fn times_print_as_utc_to_the_minute() {
        assert_eq!(utc_minute(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc_minute(1_762_351_320), "2025-11-05 14:02 UTC");
        assert_eq!(utc_minute(1_709_164_799), "2024-02-28 23:59 UTC");
        assert_eq!(utc_minute(1_709_164_800), "2024-02-29 00:00 UTC");
    }

    #[test]
    fn a_label_is_one_line_of_at_most_80_characters() {
        assert_eq!(check_label("  launch day  ").unwrap(), "launch day");
        assert!(check_label(&"x".repeat(80)).is_ok());
        let long = check_label(&"x".repeat(81)).unwrap_err();
        assert!(long.to_string().contains("at most 80"), "{long}");
        assert_eq!(long.remedy(), Remedy::FixInput);
        assert_eq!(long.to_exec_error("x").code, ErrorCode::InvalidParam);
        let two = check_label("one\ntwo").unwrap_err().to_string();
        assert!(two.contains("one line"), "{two}");
        assert!(check_label("   ")
            .unwrap_err()
            .to_string()
            .contains("--clear"));
        // Characters, not bytes: 80 of them in a script of 3 bytes each.
        assert!(check_label(&"é".repeat(80)).is_ok());
    }

    #[test]
    fn a_commit_is_hex_and_may_be_dirty() {
        let full = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(check_git_commit(full).unwrap(), full);
        assert!(check_git_commit(&format!("{full}-dirty")).is_ok());
        assert!(check_git_commit("main").is_err());
        assert!(check_git_commit("ABCDEF0").is_err());
        assert_eq!(short_commit(full), "0123456789ab");
        assert_eq!(short_commit(&format!("{full}-dirty")), "0123456789ab-dirty");
    }
}
