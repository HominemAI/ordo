//! The settings a refusal asks for, each with a value to set.
//!
//! A refusal for a setting that is not there is built from a [`Needed`], and
//! the only ones are declared here, so none can leave the value out. Each
//! example is also in that setting's row of `docs/settings.md`, and a test
//! holds the two together. A leaf: it reads nothing.

/// A setting a refusal can ask the deployment owner to set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Needed {
    name: &'static str,
    example: &'static str,
}

impl Needed {
    /// The variable.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// A value to set, or the command that makes one. Never a secret.
    pub fn example(&self) -> &'static str {
        self.example
    }
}

macro_rules! needed {
    ($($id:ident = $name:literal, $example:literal;)*) => {
        $(pub const $id: Needed = Needed { name: $name, example: $example };)*
        /// Every one of them.
        pub const ALL: &[Needed] = &[$($id),*];
    };
}

needed! {
    APEX_DOMAIN = "ORDO_APEX_DOMAIN", "ORDO_APEX_DOMAIN=example.com";
    AUTH_ORIGINS = "ORDO_AUTH_ORIGINS", "ORDO_AUTH_ORIGINS=https://app.example.com";
    AUTH_RETURN_URLS = "ORDO_AUTH_RETURN_URLS", "ORDO_AUTH_RETURN_URLS=https://app.example.com";
    BLOB_STORE = "ORDO_BLOB_STORE", "ORDO_BLOB_STORE=s3";
    KEY_PROVIDER = "ORDO_KEY_PROVIDER", "ORDO_KEY_PROVIDER=sealed-master";
    MAIL_KIND = "ORDO_MAIL_KIND", "ORDO_MAIL_KIND=smtp";
    MASTER_KEY_FILE = "ORDO_MASTER_KEY_FILE",
        "ORDO_MASTER_KEY_FILE=docker/secrets/master.key (scripts/make-secrets.sh one makes the file)";
    MASTER_KEY_PASSPHRASE_FILE = "ORDO_MASTER_KEY_PASSPHRASE_FILE",
        "ORDO_MASTER_KEY_PASSPHRASE_FILE=docker/secrets/master-passphrase (scripts/make-secrets.sh one makes the file)";
    PAGE_KEY = "ORDO_PAGE_KEY",
        "ORDO_PAGE_KEY_FILE=docker/secrets/page-key (scripts/make-secrets.sh one makes the file)";
    PG_DB = "ORDO_PG_DB", "ORDO_PG_DB=ordo";
    PG_HOST = "ORDO_PG_HOST", "ORDO_PG_HOST=db.internal";
    PG_USER = "ORDO_PG_USER", "ORDO_PG_USER=ordo";
    PUBLIC_URL = "ORDO_PUBLIC_URL", "ORDO_PUBLIC_URL=https://app.example.com";
    SPACE = "ORDO_SPACE", "ORDO_SPACE=system";
    TENANT_ATTACH_HOSTS = "ORDO_TENANT_ATTACH_HOSTS", "ORDO_TENANT_ATTACH_HOSTS=s3.example.com";
    TENANT_CREDENTIALS_DIR = "ORDO_TENANT_CREDENTIALS_DIR",
        "ORDO_TENANT_CREDENTIALS_DIR=/run/secrets/tenant-credentials";
    TOKEN_KEY = "ORDO_TOKEN_KEY",
        "ORDO_TOKEN_KEY_FILE=docker/secrets/token-key (scripts/make-secrets.sh one makes the file)";
}
