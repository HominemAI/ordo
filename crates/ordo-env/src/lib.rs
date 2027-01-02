//! The one reader of a deployment's settings: a secret ([`secret`]), an
//! on/off setting ([`switch`]) and a number ([`Number`]).
//!
//! # A setting that holds a secret
//!
//! A secret setting `<NAME>` can be given two ways:
//!
//! - `<NAME>_FILE`: the path of a file that holds the value. This is the
//!   form a secret store mounts, and the form the console's supervisor
//!   always uses (`plan-console.md` 6.3): a value in a variable shows in
//!   `/proc/<pid>/environ` and in every `docker inspect`.
//! - `<NAME>`: the value itself, for a laptop.
//!
//! Setting both is refused, so a stale value never wins silently. Trailing
//! line ends are trimmed from a file, since editors add one.
//!
//! Every crate that reads a key, a password or a token from the environment
//! calls [`secret`], so each one takes the file form the same way, and its
//! own error names the variable to fix.

mod number;

use std::fmt;
use std::path::Path;

pub use number::{BadSetting, Number, Unit, Unset};

/// Why a console, or an image, with no identity service does not start.
/// Said with [`HOW_TO_TURN_ON_IDENTITY`].
pub const NO_IDENTITY_SERVICE: &str = "no identity service is configured, and the people who \
     manage this deployment sign in there and nowhere else";
/// How a deployment owner turns the identity service on: the one image's
/// settings, then a program run outside it. Said by everything that refuses
/// for want of the service.
pub const HOW_TO_TURN_ON_IDENTITY: &str = "set ORDO_IDENTITY_DATABASE_URL (or \
     ORDO_IDENTITY_DATABASE_URL_FILE), or set ORDO_IDENTITY_SHARE_CONSOLE_DB_SERVER=true, and \
     restart. A host run outside the image names a running service in ORDO_IDENTITY_URL";

/// The deployment settings that hold a secret: the one list (console step
/// 2b, review of step 3a). The console seals each in its database and hands
/// it to the child as `<NAME>_FILE`; `ordo-host` reads each through
/// [`secret`], so it takes the file form. The boot record never hashes one
/// by value ([`hides_value`]).
///
/// Names the host refuses in plain form (the mail, human-check and CDN
/// secrets) are here too: the console seals them all the same.
///
/// `ORDO_AUTH_CLAIM_CODE` is here since console step 6: it reached the
/// deployment as a plain setting in a revision row before. The host reads it
/// through [`secret`], so the file form works, and the console seals it.
pub const SECRET_SETTINGS: &[&str] = &[
    "ORDO_PG_PASSWORD",
    "ORDO_TOKEN_KEY",
    "ORDO_PAGE_KEY",
    "ORDO_MASTER_KEY",
    "ORDO_MASTER_KEY_PASSPHRASE",
    "ORDO_CHECKPOINT_KEY",
    "ORDO_SECURITY_CHECKPOINT_KEY",
    "ORDO_BLOB_S3_SECRET_ACCESS_KEY",
    "ORDO_MAIL_KEY",
    "ORDO_MAIL_CREDENTIALS",
    "ORDO_MAIL_PASSWORD",
    "ORDO_PUBLIC_HUMAN_SECRET",
    "ORDO_PUBLIC_CDN_PURGE_SECRET",
    "ORDO_AUTH_HUMAN_CHECK_SECRET",
    "ORDO_AUTH_CLAIM_CODE",
];

/// Endings that make a setting a sealed secret beyond [`SECRET_SETTINGS`]:
/// a sign-in provider's `ORDO_AUTH_<P>_CLIENT_SECRET`, and any later
/// password or passphrase. The host reads every one in file form.
pub const SEALED_ENDINGS: &[&str] = &["_SECRET", "_PASSWORD", "_PASSPHRASE"];

/// Endings whose value is never shown, logged or hashed: the sealed ones,
/// and settings such as `ORDO_PG_TENANT_CREDENTIAL` that the host reads in
/// plain form. Erring wide here costs nothing: a public value left out of a
/// fingerprint is still named as set.
pub const HIDDEN_ENDINGS: &[&str] = &[
    "_SECRET",
    "_PASSWORD",
    "_PASSPHRASE",
    "_KEY",
    "_CREDENTIALS",
    "_CREDENTIAL",
    "_CODE",
];

/// Whether the console seals `name` and hands it over as `<NAME>_FILE`.
pub fn is_sealed_secret(name: &str) -> bool {
    SECRET_SETTINGS.contains(&name) || SEALED_ENDINGS.iter().any(|e| name.ends_with(e))
}

/// Whether `name`'s value must never be shown, logged or hashed by value.
/// Every sealed secret, and more.
pub fn hides_value(name: &str) -> bool {
    is_sealed_secret(name) || HIDDEN_ENDINGS.iter().any(|e| name.ends_with(e))
}

/// Why a secret setting could not be read. Each case names the variable a
/// deployment owner changes.
#[derive(Debug)]
pub enum SecretError {
    /// `<NAME>_FILE` names a file that could not be read.
    Unreadable {
        var: String,
        path: String,
        cause: std::io::Error,
    },
    /// `<NAME>_FILE` names an empty file.
    Empty { var: String, path: String },
    /// Both `<NAME>` and `<NAME>_FILE` are set.
    Both { name: String },
}

impl SecretError {
    /// The variable the deployment owner changes.
    pub fn var(&self) -> String {
        match self {
            SecretError::Unreadable { var, .. } | SecretError::Empty { var, .. } => var.clone(),
            SecretError::Both { name } => format!("{name}_FILE"),
        }
    }
}

impl fmt::Display for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SecretError::Unreadable { var, path, cause } => write!(
                f,
                "{var} names `{path}`, which could not be read ({cause}); point {var} at a \
                 file this process can read"
            ),
            SecretError::Empty { var, path } => write!(
                f,
                "{var} names `{path}`, which is empty; put the value in the file"
            ),
            SecretError::Both { name } => write!(
                f,
                "{name} and {name}_FILE are both set; unset one (the file form is the safer: \
                 a value in a variable shows in a process listing)"
            ),
        }
    }
}

impl std::error::Error for SecretError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SecretError::Unreadable { cause, .. } => Some(cause),
            _ => None,
        }
    }
}

/// Read the secret setting `name` from this process's environment:
/// `Ok(None)` when neither form is set.
pub fn secret(name: &str) -> Result<Option<String>, SecretError> {
    secret_from(name, &|k| std::env::var(k).ok(), &|p| {
        std::fs::read_to_string(p)
    })
}

/// [`secret`] over any variable source and file reader, for tests and for
/// a caller that holds its variables in a map.
pub fn secret_from(
    name: &str,
    get: &dyn Fn(&str) -> Option<String>,
    read: &dyn Fn(&Path) -> std::io::Result<String>,
) -> Result<Option<String>, SecretError> {
    let var = format!("{name}_FILE");
    let file = get(&var).filter(|v| !v.trim().is_empty());
    let value = get(name);
    match (file, value) {
        (Some(_), Some(_)) => Err(SecretError::Both {
            name: name.to_string(),
        }),
        (None, value) => Ok(value),
        (Some(path), None) => {
            let path = path.trim().to_string();
            let text = read(Path::new(&path)).map_err(|cause| SecretError::Unreadable {
                var: var.clone(),
                path: path.clone(),
                cause,
            })?;
            let text = text.trim_end_matches(['\n', '\r']).to_string();
            if text.is_empty() {
                return Err(SecretError::Empty { var, path });
            }
            Ok(Some(text))
        }
    }
}

/// Reads the secret setting `name` again from the file its `_FILE` form
/// names, for a secret that is changed while the process runs. `None` when
/// the setting is not in the file form: a variable cannot change under a
/// running process.
pub fn secret_again(
    name: &str,
) -> Option<impl Fn() -> Result<String, SecretError> + Send + Sync + 'static> {
    secret_again_from(name, &|k| std::env::var(k).ok())
}

/// [`secret_again`] over any variable source.
pub fn secret_again_from(
    name: &str,
    get: &dyn Fn(&str) -> Option<String>,
) -> Option<impl Fn() -> Result<String, SecretError> + Send + Sync + 'static> {
    let (name, var) = (name.to_string(), format!("{name}_FILE"));
    let path = get(&var).filter(|p| !p.trim().is_empty())?;
    Some(move || {
        let file = |k: &str| (k == var).then(|| path.clone());
        let held = secret_from(&name, &file, &|p| std::fs::read_to_string(p))?;
        held.ok_or_else(|| SecretError::Empty {
            var: var.clone(),
            path: path.clone(),
        })
    })
}

// ── on/off settings ──────────────────────────────────────────────────────

/// The text setting `name` from the environment, trimmed. Empty is unset.
pub fn text(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// The spellings an on/off setting takes for on, in any case.
pub const SWITCH_ON: &[&str] = &["on", "true", "yes", "1"];
/// The spellings an on/off setting takes for off, in any case.
pub const SWITCH_OFF: &[&str] = &["off", "false", "no", "0"];

/// One on/off value: `Some(true)` for a [`SWITCH_ON`] spelling,
/// `Some(false)` for a [`SWITCH_OFF`] one, in any case and with spaces
/// trimmed, `None` for anything else. The one reading of an on/off setting
/// (PR 59 finding: `ORDO_USAGE_LEDGER=on` was read as off while other
/// switches took `on`).
pub fn parse_switch(raw: &str) -> Option<bool> {
    let v = raw.trim().to_ascii_lowercase();
    if SWITCH_ON.contains(&v.as_str()) {
        Some(true)
    } else if SWITCH_OFF.contains(&v.as_str()) {
        Some(false)
    } else {
        None
    }
}

/// The setting `name` whose value is a word or a path, trimmed. `None` when
/// unset or blank. Whoever owns the setting reads the word.
pub fn text(name: &str) -> Option<String> {
    let v = std::env::var(name).ok()?;
    let v = v.trim();
    (!v.is_empty()).then(|| v.to_string())
}

/// The on/off setting `name` from the environment. Unset or empty is
/// `default`. A value that is neither is refused, and the refusal names
/// the accepted values, for the boot to refuse with the setting's name.
pub fn switch(name: &str, default: bool) -> Result<bool, String> {
    switch_from(std::env::var(name).ok().as_deref(), default)
}

/// [`switch`] over a value already read.
pub fn switch_from(raw: Option<&str>, default: bool) -> Result<bool, String> {
    match raw.map(str::trim) {
        None | Some("") => Ok(default),
        Some(v) => parse_switch(v).ok_or_else(|| {
            format!(
                "`{v}` is not on or off; it takes {} for on, or {} for off; unset it for the \
                 default, {}",
                SWITCH_ON.join(", "),
                SWITCH_OFF.join(", "),
                if default { "on" } else { "off" }
            )
        }),
    }
}

/// [`switch`], with a value it cannot read taken as `default`. Only for a
/// setting the boot has already checked with [`switch`].
pub fn switch_on(name: &str, default: bool) -> bool {
    switch(name, default).unwrap_or(default)
}

/// A setting given under both its name and the name it had before, with
/// different values. Names both, so the deployment owner unsets the old.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenamedBoth {
    pub new: String,
    pub old: String,
}

impl fmt::Display for RenamedBoth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{new} and {old} are both set, to different values; {old} is the earlier name of \
             {new}. Unset {old}",
            new = self.new,
            old = self.old
        )
    }
}

impl std::error::Error for RenamedBoth {}

/// The one reading of a renamed setting: `new`, else `old` when `new` is
/// unset, trimmed, with empty taken as unset. Both set to the same value is
/// that value; to different values is refused, naming both. An environment
/// written before the rename keeps working after it (owner, 2026-12-12:
/// "consumer" became "grantee" in `ORDO_*CONSUMER*`).
pub fn renamed(
    new: &str,
    old: &str,
    var: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<String>, RenamedBoth> {
    let read = |k: &str| {
        var(k)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    match (read(new), read(old)) {
        (Some(n), Some(o)) if n != o => Err(RenamedBoth {
            new: new.to_string(),
            old: old.to_string(),
        }),
        (Some(v), _) | (None, Some(v)) => Ok(Some(v)),
        (None, None) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_switch_takes_the_usual_spellings_and_refuses_the_rest_naming_them() {
        for on in ["on", "ON", " true", "yes", "1"] {
            assert_eq!(super::switch_from(Some(on), false), Ok(true), "{on}");
        }
        for off in ["off", "False", "no", "0"] {
            assert_eq!(super::switch_from(Some(off), true), Ok(false), "{off}");
        }
        assert_eq!(super::switch_from(None, true), Ok(true));
        assert_eq!(super::switch_from(Some(" "), false), Ok(false));
        let e = super::switch_from(Some("enabled"), false).unwrap_err();
        assert!(
            e.contains("`enabled`") && e.contains("on, true, yes, 1"),
            "{e}"
        );
        assert!(e.contains("off, false, no, 0"), "{e}");
    }

    #[test]
    fn every_sealed_secret_hides_its_value_and_so_do_codes_and_credentials() {
        for name in super::SECRET_SETTINGS {
            assert!(super::is_sealed_secret(name) && super::hides_value(name));
        }
        for name in [
            "ORDO_AUTH_CLAIM_CODE",
            "ORDO_PG_TENANT_CREDENTIAL",
            "ORDO_AUTH_X_CLIENT_SECRET",
        ] {
            assert!(super::hides_value(name), "{name}");
        }
        // Sealed since console step 6: a revision row never holds it.
        assert!(super::is_sealed_secret("ORDO_AUTH_CLAIM_CODE"));
        assert!(!super::hides_value("ORDO_PG_HOST"));
    }

    use super::*;
    use std::collections::HashMap;

    fn run(vars: &[(&str, &str)], files: &[(&str, &str)]) -> Result<Option<String>, SecretError> {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let files: HashMap<String, String> = files
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        secret_from("ORDO_X_KEY", &|k| vars.get(k).cloned(), &|p| {
            files
                .get(&p.display().to_string())
                .cloned()
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))
        })
    }

    #[test]
    fn the_file_form_is_read_and_its_line_end_trimmed() {
        let got = run(&[("ORDO_X_KEY_FILE", "/s/k")], &[("/s/k", "abc\n")]).unwrap();
        assert_eq!(got.as_deref(), Some("abc"));
    }

    #[test]
    fn the_value_form_and_neither() {
        assert_eq!(
            run(&[("ORDO_X_KEY", "v")], &[]).unwrap().as_deref(),
            Some("v")
        );
        assert_eq!(run(&[], &[]).unwrap(), None);
    }

    #[test]
    fn each_refusal_names_the_variable_to_change() {
        let e = run(&[("ORDO_X_KEY_FILE", "/nope")], &[]).unwrap_err();
        assert_eq!(e.var(), "ORDO_X_KEY_FILE");
        assert!(e.to_string().contains("/nope"), "{e}");
        let e = run(&[("ORDO_X_KEY_FILE", "/e")], &[("/e", "\n")]).unwrap_err();
        assert!(matches!(e, SecretError::Empty { .. }), "{e}");
        let e = run(&[("ORDO_X_KEY_FILE", "/s/k"), ("ORDO_X_KEY", "v")], &[]).unwrap_err();
        assert!(
            e.to_string().contains("ORDO_X_KEY and ORDO_X_KEY_FILE"),
            "{e}"
        );
    }

    #[test]
    fn a_renamed_setting_reads_the_old_name_and_refuses_two_different_values() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        let new_only = env(&[("ORDO_NEW", "a")]);
        assert_eq!(
            renamed("ORDO_NEW", "ORDO_OLD", &new_only),
            Ok(Some("a".into()))
        );
        let old_only = env(&[("ORDO_OLD", " b ")]);
        assert_eq!(
            renamed("ORDO_NEW", "ORDO_OLD", &old_only),
            Ok(Some("b".into()))
        );
        let same = env(&[("ORDO_NEW", "c"), ("ORDO_OLD", "c")]);
        assert_eq!(renamed("ORDO_NEW", "ORDO_OLD", &same), Ok(Some("c".into())));
        let empty_new = env(&[("ORDO_NEW", ""), ("ORDO_OLD", "d")]);
        assert_eq!(
            renamed("ORDO_NEW", "ORDO_OLD", &empty_new),
            Ok(Some("d".into()))
        );
        let none = env(&[]);
        assert_eq!(renamed("ORDO_NEW", "ORDO_OLD", &none), Ok(None));
        let both = env(&[("ORDO_NEW", "e"), ("ORDO_OLD", "f")]);
        let e = renamed("ORDO_NEW", "ORDO_OLD", &both).unwrap_err();
        assert!(
            e.to_string().contains("ORDO_NEW and ORDO_OLD are both set"),
            "{e}"
        );
    }
}
