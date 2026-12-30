//! **What a create grants its creator** on an entity with `acl` (DL §acl,
//! "Bootstrap"): the access row, its image for the log, and who is given
//! one. The write path runs it in the create's own command group; a step
//! that adds `acl` to an entity with rows runs it for each of them
//! (`ordo_evolution::creator_grants`). One spelling, so the two never grant
//! differently.

use ordo_commandlog::{Image, Value};
use ordo_schema::Schema;

use crate::write::{q_ident, sql_str};

/// The access row of an entity with `acl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatorAccess {
    /// The derived access entity, `<entity>Access`.
    pub link: String,
    /// Its ref to the entity's row.
    pub back: String,
    /// Its id prefix.
    pub key: String,
    /// The top level: what a creator holds.
    pub level: String,
}

impl CreatorAccess {
    /// `None` for an entity without `acl`.
    pub fn of(schema: &Schema, entity: &str) -> Option<CreatorAccess> {
        let level = schema.entity(entity)?.acl_levels.as_ref()?.last()?.clone();
        let (link, back) = ordo_schema::acl_link_names(entity);
        Some(CreatorAccess {
            key: schema.entity(&link)?.key.clone(),
            link,
            back,
            level,
        })
    }

    /// One access row for each `(id, row, member)`, with no `;`.
    pub fn insert_sql(&self, space: &str, rows: &[(&str, &str, &str)]) -> String {
        let values = rows
            .iter()
            .map(|(id, row, member)| {
                format!(
                    "({}, {}, {}, {}, {}, 1)",
                    sql_str(space),
                    sql_str(id),
                    sql_str(row),
                    sql_str(member),
                    sql_str(&self.level),
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "INSERT INTO {} ({}, {}, {}, {}, {}, {}) VALUES {values}",
            q_ident(&self.link),
            q_ident(ordo_schema::SPACE_COLUMN),
            q_ident("id"),
            q_ident(&self.back),
            q_ident("member"),
            q_ident("level"),
            q_ident("rev"),
        )
    }

    /// The same row as the log records it.
    pub fn image(&self, id: &str, row: &str, member: &str) -> Image {
        [
            ("id".to_string(), Value::Id(id.to_string())),
            ("rev".to_string(), Value::Int(1)),
            (self.back.clone(), Value::Id(row.to_string())),
            ("member".to_string(), Value::Id(member.to_string())),
            ("level".to_string(), Value::Text(self.level.clone())),
        ]
        .into_iter()
        .collect()
    }
}

/// Which of `ids` are **members of the space**, as bootstrap rule 4 means
/// it: a `members` row with a role. A guest, a person who left and one
/// whose account was deleted hold none, and a principal with no row is not
/// in the answer either.
pub fn members_sql(space: &str, ids: &[&str]) -> String {
    format!(
        "SELECT {id} FROM {} WHERE {} = {} AND {id} IN ({}) AND {} IS NOT NULL",
        q_ident("members"),
        q_ident(ordo_schema::SPACE_COLUMN),
        sql_str(space),
        ids.iter()
            .map(|i| sql_str(i))
            .collect::<Vec<_>>()
            .join(", "),
        q_ident("role"),
        id = q_ident("id"),
    )
}
