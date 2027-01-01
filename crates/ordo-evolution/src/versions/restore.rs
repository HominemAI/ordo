//! What a restore needs of the versions: where it leaves a tenant's pin, and
//! which versions it may still need ([`RestoreHold`]).

use ordo_exec::registry;

use super::revocations::ensure_revocations;
use super::*;

/// A version a restore may still need ([`Versions::restore_hold`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreHold {
    pub version: String,
    /// When it last served, in seconds.
    pub last_served: u64,
    /// It serves now.
    pub serving: bool,
    /// The window in force, in seconds.
    pub window: u64,
    /// The window is the default, `versions.restore_window` being unset.
    pub by_default: bool,
}

impl RestoreHold {
    /// The hold in words, naming the setting that frees it.
    pub fn line(&self) -> String {
        let since = if self.serving {
            "serves now".to_string()
        } else {
            format!("last served {} UTC", utc_minute(self.last_served))
        };
        let source = if self.by_default {
            format!(
                "`{RESTORE_WINDOW_SETTING}` is unset, so it is the default, {} (your backup \
                 retention when Ordo knows it, else 30 days)",
                duration_words(self.window)
            )
        } else {
            format!(
                "`{RESTORE_WINDOW_SETTING}` is {}",
                duration_words(self.window)
            )
        };
        format!(
            "`{}` {since}, and {source}, so a backup or bundle taken then may still need it \
             until {} UTC. Wait, or set the window to how long you keep backups and bundles \
             (`ordo versions set restore-window <duration> --reason \"...\"`; `0` holds none)",
            self.version,
            utc_minute(self.last_served.saturating_add(self.window)),
        )
    }
}

/// A window in seconds as a person set it: `30d`, `12h`, `0`.
fn duration_words(secs: u64) -> String {
    match secs {
        0 => "0".into(),
        s if s % 86_400 == 0 => format!("{}d", s / 86_400),
        s if s % 3_600 == 0 => format!("{}h", s / 3_600),
        s if s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

impl<'a> Versions<'a> {
    /// **The pin after a tenant's own database was restored** (§2.9,
    /// increment 17). `data` is the version the restored database records
    /// (`$migrations`). The pin follows the data, so the tenant serves the
    /// version its rows are shaped for:
    ///
    /// - already pinned there: nothing moves;
    /// - stored, not revoked, served and not below `versions.minimum`:
    ///   pinned there, cause `restore`, a new epoch;
    /// - revoked, left out of `versions.served`, or below the minimum (Q13,
    ///   ruled 2026-11-23): the restore stands and the pin is left where it
    ///   is, ahead of the data. The tenant is held closed as any tenant
    ///   whose database is behind (`SchemaBehind`) until the database is
    ///   brought to its pin;
    /// - not stored: refused, naming the version and how to store it.
    ///
    /// Asked before the restore marker is written, so a refusal leaves the
    /// tenant closed and the same command runs again once the version is
    /// stored. Moves the pin only for a version that passes every check.
    pub async fn restore_pin(
        &self,
        space: &str,
        data: &str,
        actor: &str,
        at: u64,
    ) -> Result<RestorePin, VersionRefusal> {
        let check = self.restore_check(space, data).await?;
        match check {
            RestorePin::Pinned { .. } => Ok(RestorePin::Pinned {
                change: self
                    .pin_as(space, data, actor, at, PinCause::Restore)
                    .await?,
            }),
            other => Ok(other),
        }
    }

    /// What [`Versions::restore_pin`] would do, moving nothing: refused for
    /// a version not stored, otherwise the answer with no pin written (a
    /// `Pinned` here carries the change that would be made, epoch 0).
    pub async fn restore_check(
        &self,
        space: &str,
        data: &str,
    ) -> Result<RestorePin, VersionRefusal> {
        let pin = self
            .pin_of(space)
            .await?
            .ok_or_else(|| VersionRefusal::NoTenant {
                space: space.to_string(),
            })?;
        if registry::get(self.pool, data).await?.is_none() {
            let stored: Vec<String> = registry::stored(self.pool)
                .await?
                .into_iter()
                .map(|(v, _, _)| v)
                .collect();
            let newer = stored
                .iter()
                .all(|v| version_order(data, v) == std::cmp::Ordering::Greater);
            return Err(VersionRefusal::RestoreNotStored {
                version: data.to_string(),
                newer,
                stored,
            });
        }
        if pin.version.as_deref() == Some(data) {
            return Ok(RestorePin::Unchanged {
                version: data.to_string(),
            });
        }
        ensure_revocations(self.pool).await?;
        let held = if let Some(mark) = self.revocation_of(data).await? {
            Some(format!(
                "{data} is revoked ({}). Lift the mark (`ordo versions unrevoke {data} --reason \"...\"`), or \
                 bring the database to its pin",
                mark.reason
            ))
        } else {
            match self.check_served(data).await {
                Ok(()) => None,
                Err(
                    e @ (VersionRefusal::NotServed { .. } | VersionRefusal::BelowMinimum { .. }),
                ) => Some(e.to_string()),
                Err(e) => return Err(e),
            }
        };
        Ok(match held {
            Some(why) => RestorePin::Held {
                data: data.to_string(),
                pin: pin.version,
                why,
            },
            None => RestorePin::Pinned {
                change: PinChange {
                    seq: 0,
                    space: space.to_string(),
                    from: pin.version,
                    to: data.to_string(),
                    epoch: 0,
                    actor: String::new(),
                    cause: PinCause::Restore.as_str().to_string(),
                    at: 0,
                    dropped: None,
                },
            },
        })
    }

    /// **Whether a restore may still need `version`** (increment 17, §2.7):
    /// a database backup or an exit bundle taken while it served. Held when
    /// it served within `versions.restore_window`, or ever, when the window
    /// is unset. `None`: nothing can be at it, so it may be removed and a
    /// field only it declares may be pruned.
    pub async fn restore_hold(
        &self,
        version: &str,
        now: u64,
    ) -> Result<Option<RestoreHold>, VersionRefusal> {
        let Some(last) = self.last_served(version, now).await? else {
            return Ok(None);
        };
        let settings = self.settings().await?;
        let window = settings.restore_window_secs(None);
        let held = last.saturating_add(window) > now;
        Ok(held.then(|| RestoreHold {
            version: version.to_string(),
            last_served: last,
            serving: last >= now,
            window,
            by_default: settings.restore_window_set_secs().is_none(),
        }))
    }
}
