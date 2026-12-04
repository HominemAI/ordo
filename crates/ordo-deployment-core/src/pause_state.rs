//! **A paused tenant, as a replica holds it**: the record, the refusal it
//! answers with, and the app developer's setting for that answer. Plain
//! state and one pure function, read by the resolver on every call. Which
//! ops still answer on a paused tenant, and the ops that pause and resume,
//! are a layer above (`pause`).

use ordo_api::{ErrorCode, ExecError};
use ordo_evolution::tenants::{self, PAUSED_BY_DEPLOYMENT, PAUSE_NOTES};

/// One paused tenant, as every replica holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PauseRecord {
    pub space: String,
    /// When, in seconds.
    pub at: u64,
    /// [`PAUSED_BY_TENANT`] or [`PAUSED_BY_DEPLOYMENT`]. Never a name.
    pub by: String,
    /// A word from [`PAUSE_NOTES`].
    pub note: String,
}

impl From<&tenants::Tenant> for PauseRecord {
    fn from(t: &tenants::Tenant) -> PauseRecord {
        PauseRecord {
            space: t.id.clone(),
            at: t.paused_at,
            by: t.paused_by.clone(),
            note: t.paused_note.clone(),
        }
    }
}

/// The refusal a paused tenant answers with.
///
/// The default message names the layer and the reason word and nothing else:
/// no person, and no free text. The app developer may set, per reason word,
/// the status and the message ([`PauseAnswers`]); the class stays
/// `space_paused` whatever the status. Who may resume is the app's own screen
/// to say.
pub fn refusal(record: &PauseRecord, answers: &PauseAnswers) -> ExecError {
    let reason = if record.note.is_empty() {
        "other"
    } else {
        record.note.as_str()
    };
    let set = answers.get(reason);
    let message = match set.and_then(|a| a.message.clone()) {
        Some(text) => text,
        None => {
            let by = if record.by == PAUSED_BY_DEPLOYMENT {
                "the deployment"
            } else {
                "the tenant"
            };
            format!(
                "space_paused: this tenant is paused (by {by}, reason `{reason}`, since {}). \
                 Nothing ran. It answers again once it is resumed",
                record.at,
            )
        }
    };
    let mut e = ExecError::new(ErrorCode::SpacePaused, message);
    e.status = set.and_then(|a| a.status);
    e
}

// ── what a paused tenant answers: the app developer's setting ────────────

/// The setting: a JSON object keyed by reason word.
pub const PAUSE_ANSWERS_ENV: &str = "ORDO_TENANT_PAUSE_ANSWERS";

/// The statuses a pause may answer with: any 4xx, and 503.
pub fn status_allowed(status: u16) -> bool {
    (400..=499).contains(&status) || status == 503
}

/// What one reason answers. A field left out keeps today's answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PauseAnswer {
    /// The HTTP status. `None`: 423.
    pub status: Option<u16>,
    /// The message text, the app developer's fixed words. `None`: the
    /// default message.
    pub message: Option<String>,
}

/// **What a paused tenant answers, per reason** (owner, 2026-10-06: *"what it
/// actually is/responds should be up to the app dev. The API makes sense but
/// a message as to way should be overrideable dev."*).
///
/// The class is always `space_paused`. The status is 4xx or 503, 423 unless
/// set. A 503 is still never replayed from the cache. The message is fixed
/// text from the app developer: it never carries a person's name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PauseAnswers {
    by_reason: std::collections::BTreeMap<String, PauseAnswer>,
}

impl PauseAnswers {
    /// From the setting's text, `{"billing": {"status": 402, "message": "..."}}`.
    /// A reason word outside the closed list, a status outside 4xx and 503,
    /// an empty message and any other key refuse.
    pub fn parse(text: &str) -> Result<PauseAnswers, String> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(PauseAnswers::default());
        }
        let value: serde_json::Value = serde_json::from_str(text).map_err(|e| {
            format!(
                "is not JSON ({e}). Write it as {{\"billing\": {{\"status\": 402, \
                 \"message\": \"Payment is overdue.\"}}}}"
            )
        })?;
        let Some(object) = value.as_object() else {
            return Err("must be a JSON object keyed by reason word".to_string());
        };
        let mut by_reason = std::collections::BTreeMap::new();
        for (reason, body) in object {
            if !PAUSE_NOTES.contains(&reason.as_str()) {
                return Err(format!(
                    "`{reason}` is not a pause reason. The reasons are {}",
                    PAUSE_NOTES.join(", ")
                ));
            }
            let Some(fields) = body.as_object() else {
                return Err(format!(
                    "`{reason}` must be an object with `status` and `message`"
                ));
            };
            let mut answer = PauseAnswer::default();
            for (key, v) in fields {
                match key.as_str() {
                    "status" => {
                        let status = v
                            .as_u64()
                            .and_then(|n| u16::try_from(n).ok())
                            .filter(|n| status_allowed(*n))
                            .ok_or_else(|| {
                                format!(
                                    "`{reason}`: status {v} is not allowed. Use a 4xx status \
                                     or 503"
                                )
                            })?;
                        answer.status = Some(status);
                    }
                    "message" => {
                        let text = v
                            .as_str()
                            .map(str::trim)
                            .filter(|t| !t.is_empty())
                            .ok_or_else(|| format!("`{reason}`: message must be non-empty text"))?;
                        answer.message = Some(text.to_string());
                    }
                    other => {
                        return Err(format!(
                            "`{reason}`: `{other}` is not a field. The fields are status \
                             and message"
                        ))
                    }
                }
            }
            by_reason.insert(reason.clone(), answer);
        }
        Ok(PauseAnswers { by_reason })
    }

    /// From [`PAUSE_ANSWERS_ENV`]. Unset: every reason answers as today.
    pub fn from_env() -> Result<PauseAnswers, String> {
        match std::env::var(PAUSE_ANSWERS_ENV) {
            Ok(text) => PauseAnswers::parse(&text),
            Err(_) => Ok(PauseAnswers::default()),
        }
    }

    /// What `reason` answers, if the app developer set it.
    pub fn get(&self, reason: &str) -> Option<&PauseAnswer> {
        self.by_reason.get(reason)
    }

    /// The reason words an answer is set for, in order.
    pub fn reasons(&self) -> Vec<String> {
        self.by_reason.keys().cloned().collect()
    }
}
