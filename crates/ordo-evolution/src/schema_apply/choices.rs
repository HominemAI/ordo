use ordo_schema::diff::PlacesChoice;
use std::collections::BTreeMap;

// ── what the developer stated ───────────────────────────────────────────

/// What a developer stated for a change the plan cannot decide alone.
/// Today one kind: what happens to a stored money or decimal field's
/// amounts when its places change (25aa, ruled 2026-10-05).
///
/// Carried by the call (`ordo evolve --places`, `ordo plan --places`), because the
/// stored plan that should hold every choice (`plan-evolution-plans.md`
/// §3.1 and §3.2) is not built. Once applied, each choice is written to
/// `$places` with the change, and a tenant's database brought forward later
/// reads it from the deployment's own database ([`bring_forward_from`](super::bring_forward_from)).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Choices {
    /// `(entity, field)` to the stated choice.
    pub places: BTreeMap<(String, String), PlacesChoice>,
    /// `(entity, field)` to the backfill that fills it (`plan-versions.md`
    /// increment 10b): a new required field with no default (B2), or an
    /// optional field made required (B5). Only a stored plan carries these
    /// (`crate::evolve`); the apply path never states one, so there B2 and
    /// B5 stay refused as before.
    pub fills: BTreeMap<(String, String), Fill>,
    /// A declared rename (`prev`, §5 B4) is copied by the backfill worker,
    /// in chunks, rather than by one `UPDATE` in the step (increment 11a).
    /// Set by a stored plan (`crate::evolve`), whose step can run with live
    /// writes beside it: the new column lands open to nulls, the worker
    /// fills it, and its `NOT NULL` waits for the move's close. Never
    /// stated by a person, so outside the options text.
    pub renames_backfill: bool,
    /// A stored plan renders or runs this step (`crate::evolve`). Only then
    /// is a field that becomes sealed (B7) sealed, through the backfill
    /// worker with a key lease per space (`plan-versions.md` increment 13).
    /// The apply path leaves it `false`, and B7 stays refused there. Not
    /// part of the stored options: every stored plan has it.
    pub stored: bool,
    /// `seal.keep_plaintext` (`plan-versions.md` §2.2, D9): the fields
    /// whose plaintext column a seal keeps, renamed
    /// `<column>$plaintext` and orphaned, instead of dropping it. Off by
    /// default; stated by name with `--keep-plaintext <entity>.<field>`.
    pub keep_plaintext: std::collections::BTreeSet<(String, String)>,
    /// The uniques and checks, by constraint name, a stored step holds to
    /// its close ([`Triaged::held`](super::Triaged::held)), as its receipt says. A run again of
    /// the step, which finds its new columns there and so no backfill,
    /// still holds them. Not part of the stored options.
    pub held: std::collections::BTreeSet<String>,
    /// The blind-index backfills (B8, B10) the database being planned is
    /// in the middle of, `(entity, field)`, read from its `$seals` by a
    /// stored step's run. A run again after the expand no longer sees the
    /// index column arrive, and a `unique` over it still lands at the
    /// backfill's end. Never stated by a person; not in the options.
    pub indexing_live: std::collections::BTreeSet<(String, String)>,
    /// `--reverse <entity>.<old field>=<expression>` (increment 15b): for a
    /// split or a merge (B12), each old field's value from the new
    /// version's fields. With one for every old field, the step is two-way:
    /// the soak keeps the old columns current and a revert loses nothing.
    pub reverses: BTreeMap<(String, String), String>,
    /// `--one-way`: the developer accepts a split or a merge with an old
    /// field that has no reverse (`forward-gaps` ask 18). Its soak cannot
    /// be reverted; the old columns are kept, orphaned, for a revert by
    /// hand.
    pub one_way: bool,
    /// `--correspond <part>.<link>` (entity splits, `forward-gaps` ask 8):
    /// part to the link field naming the whole row each of its rows comes
    /// from. One part row per whole row.
    pub correspond: BTreeMap<String, String>,
    /// The rules that name more than a link (`forward-gaps` ask 7): a pick
    /// (`first`, `latest`, `all`), its field, a condition. In the order
    /// written: a row is in the first rule whose condition it meets. Each
    /// rule's entity and link are in [`Choices::correspond`] too.
    pub rules: Vec<CorrespondRule>,
    /// The stored step's digest, set by its run (`crate::evolve`). An
    /// entity split records it in `$renames`, a system statement outside
    /// the digest, so each grant its mirror copies is logged with the
    /// step's actor (owner, 2026-11-29). Never stated; not in the options.
    pub step: Option<String>,
    /// The spaces, each with the pin epoch it moves to next, whose fence
    /// rises in the transaction that converts stored values in place
    /// (`crate::evolve`, a step that rescales amounts). Set by the step's
    /// run. Never stated; not in the options.
    pub fences: Vec<(String, i64)>,
}

/// **A named correspondence rule** (`forward-gaps` ask 7, owner: *"dev
/// named"*): `<entity>.<link> [first|latest|all] [by <field>] [where
/// <condition>]`. `entity` holds the link; the condition is an Ordo
/// condition over its fields, in the version serving now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorrespondRule {
    pub entity: String,
    pub link: String,
    pub pick: Option<ordo_exec::pick::Pick>,
    pub by: Option<String>,
    pub condition: Option<String>,
}

impl CorrespondRule {
    /// The rule as it is written, and stored.
    pub fn text(&self) -> String {
        let mut s = format!("{}.{}", self.entity, self.link);
        if let Some(p) = self.pick {
            s.push_str(&format!(" {}", p.as_str()));
        }
        if let Some(b) = &self.by {
            s.push_str(&format!(" by {b}"));
        }
        if let Some(c) = &self.condition {
            s.push_str(&format!(" where {c}"));
        }
        s
    }

    /// Read one rule. The words are `first`, `latest`, `all`, `by` and
    /// `where`, in that order; everything after `where` is the condition.
    pub fn parse(rule: &str) -> Result<CorrespondRule, String> {
        let rule = rule.trim();
        let form = "write `<entity>.<link> [first|latest|all] [by <field>] [where <condition>]`";
        let (head, rest) = match rule.split_once(char::is_whitespace) {
            Some((h, r)) => (h, r.trim_start()),
            None => (rule, ""),
        };
        let (entity, link) = head
            .split_once('.')
            .ok_or_else(|| format!("`{rule}`: name the link as `<entity>.<link>`; {form}"))?;
        let word = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_alphanumeric() || c == '_');
        if !word(entity) || !word(link) {
            return Err(format!("`{rule}`: {form}"));
        }
        // `where` as a word of its own: everything after it is the
        // condition.
        let at = rest.match_indices("where").map(|(i, _)| i).find(|&i| {
            (i == 0 || rest[..i].ends_with(char::is_whitespace))
                && rest[i + 5..].starts_with(char::is_whitespace)
        });
        let (before, condition) = match at {
            Some(i) => (rest[..i].trim(), Some(rest[i + 5..].trim().to_string())),
            None => (rest.trim(), None),
        };
        if condition.as_deref() == Some("") {
            return Err(format!("`{rule}`: `where` takes a condition; {form}"));
        }
        let mut words = before.split_whitespace();
        let mut pick = None;
        let mut by = None;
        let mut next = words.next();
        if let Some(w) = next {
            if let Some(p) = ordo_exec::pick::Pick::parse(w) {
                pick = Some(p);
                next = words.next();
            }
        }
        if let Some(w) = next {
            if w != "by" {
                return Err(format!("`{rule}`: `{w}` is not a word of a rule; {form}"));
            }
            let f = words
                .next()
                .filter(|f| word(f))
                .ok_or_else(|| format!("`{rule}`: `by` names a field; {form}"))?;
            by = Some(f.to_string());
            if let Some(w) = words.next() {
                return Err(format!("`{rule}`: `{w}` is not a word of a rule; {form}"));
            }
        }
        Ok(CorrespondRule {
            entity: entity.to_string(),
            link: link.to_string(),
            pick,
            by,
            condition,
        })
    }

    /// A rule that names only its link: the one row per row rule.
    pub fn is_plain(&self) -> bool {
        self.pick.is_none() && self.by.is_none() && self.condition.is_none()
    }
}

/// One backfill as the plan states it (`plan-backfill-dual-writes.md` §2,
/// §5, §6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fill {
    pub mapping: FillMapping,
    /// Summarised by default (ruled 2026-09-08); full images on request.
    pub audit: ordo_commandlog::BackfillAudit,
}

/// What computes the new value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FillMapping {
    /// An Ordo expression over the row's own fields (`title`, `price * 2`).
    Expr(String),
    /// A backend function of the version the step goes to (D16), called
    /// once per chunk, rows in and values out. `secrets` and `hosts` are
    /// what it may use (ruled 2026-11-23, Q14): anything else is refused,
    /// and the plan shows both.
    Function {
        name: String,
        secrets: Vec<String>,
        hosts: Vec<String>,
        /// **The value a row the function fails on takes** (owner ruling
        /// 2026-11-30): an expression over the row's own fields, declared
        /// with `else <expression>`, so it shows in the plan, its digest
        /// and the receipt. `None` lists such a row instead.
        fallback: Option<String>,
    },
    /// A sealed backfill (B7, increment 13): each row's plaintext sealed
    /// under its space's key, at its row. No mapping: the value is the
    /// same, only its custody changes.
    Seal,
    /// A blind-index backfill (B8, increment 13): each row's sealed value
    /// opened under its space's key and its blind index written.
    BlindIndex,
    /// An entity rename's copy (B4 on an entity): every row of the old
    /// table, named here, copied whole into the new one, in chunks.
    Copy(String),
    /// An entity split's copy (B13): one part row per row of the whole,
    /// its link naming that row, its id `<key>_<whole id>`, the moved
    /// columns copied. A part with `acl` of its own starts with a copy of
    /// each access row of its whole row (`access`, owner 2026-11-29).
    Part {
        whole: String,
        link: String,
        key: String,
        access: Option<ordo_exec::overlay::PartAccess>,
    },
    /// A move from another entity, or an entity merge (B14): each row of
    /// `from` gives its moved columns to the row its link names. `key` is
    /// `from`'s id prefix, for a row the new version gives back to it.
    Merge {
        from: String,
        link: String,
        key: String,
        columns: Vec<String>,
        /// `from` is gone in the new version.
        merge: bool,
        /// A move through a link that is not unique: its rule, as
        /// [`ordo_exec::pick::PickMove`] JSON. `None` pairs rows one to one.
        pick: Option<String>,
    },
    /// An entity that becomes a tree (B9): each row's path and depth, from
    /// the parent ref in column `parent` ([`super::TreePlaces`]).
    Tree { parent: String },
    /// An entity that gains `acl` with rows (A6): each row's access row,
    /// for the person the tenant's command log says made it
    /// ([`crate::creator_grants`]).
    Creator(crate::creator_grants::CreatorGrants),
}

impl FillMapping {
    /// **No per-row rule keeps it current** while the version before
    /// writes: a backend function runs outside the database, and a row's
    /// place in a tree changes when a parent far above it moves. Such a
    /// write empties the column, and the move's catch-up works it out
    /// again: before the switch, with writes held at the switch, and
    /// verified after it. A row's creator is on the log once its write
    /// commits, so the version before empties nothing there.
    pub fn by_catch_up(&self) -> bool {
        matches!(
            self,
            FillMapping::Function { .. } | FillMapping::Tree { .. } | FillMapping::Creator(_)
        )
    }

    /// The mapping as the plan stores it and the audit record names it.
    pub fn text(&self) -> String {
        match self {
            FillMapping::Expr(e) => e.clone(),
            FillMapping::Function {
                name,
                secrets,
                hosts,
                fallback,
            } => {
                let mut s = format!("fn {name}");
                if !secrets.is_empty() {
                    s.push_str(&format!(" secrets {}", secrets.join(",")));
                }
                if !hosts.is_empty() {
                    s.push_str(&format!(" hosts {}", hosts.join(",")));
                }
                if let Some(f) = fallback {
                    s.push_str(&format!(" else {f}"));
                }
                s
            }
            FillMapping::Seal => "seal".into(),
            FillMapping::BlindIndex => "blind index".into(),
            FillMapping::Copy(from) => format!("every row of {from}"),
            FillMapping::Tree { parent } => format!("each row's path and depth, from {parent}"),
            FillMapping::Creator(g) => format!(
                "`{}` on each row for the person who made it, from the command log",
                g.access.level
            ),
            FillMapping::Part { whole, link, .. } => {
                format!("one row per row of {whole}, by {link}")
            }
            FillMapping::Merge {
                from,
                link,
                pick: None,
                ..
            } => {
                format!("each row of {from}, into the row its {link} names")
            }
            FillMapping::Merge {
                from,
                pick: Some(_),
                ..
            } => match self.pick() {
                Some(p) => format!(
                    "the values of {from}, by the rule over {}.{} ({})",
                    p.many,
                    p.link,
                    p.rules
                        .iter()
                        .map(|r| r.pick.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                None => format!("the values of {from}, by a rule"),
            },
        }
    }

    /// A move through a link that is not unique: its rule.
    pub fn pick(&self) -> Option<ordo_exec::pick::PickMove> {
        match self {
            FillMapping::Merge { pick: Some(p), .. } => {
                ordo_exec::pick::PickMove::from_json(&serde_json::from_str(p).ok()?)
            }
            _ => None,
        }
    }

    /// Read a mapping back: `fn <name> [secrets a,b] [hosts h,i] [else
    /// <expression>]`, or an expression.
    pub fn parse(text: &str) -> Result<FillMapping, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err(
                "the mapping is empty: write an expression, `title`, or `fn <name>`".into(),
            );
        }
        if text.contains(';') || text.contains('\n') {
            return Err(format!(
                "`{text}`: a mapping holds no `;` and no line break; `;` separates fills"
            ));
        }
        let Some(rest) = text.strip_prefix("fn ") else {
            return Ok(FillMapping::Expr(text.to_string()));
        };
        // `else <expression>`: the value a row the function fails on takes.
        let (rest, fallback) = match rest.split_once(" else ") {
            Some((head, expr)) => {
                let expr = expr.trim();
                if expr.is_empty() {
                    return Err(format!(
                        "`{text}`: `else` names the value a failing row takes: `fn <name> else \
                         <expression>`"
                    ));
                }
                (head, Some(expr.to_string()))
            }
            None => (rest, None),
        };
        let mut words = rest.split_whitespace();
        let name = words
            .next()
            .ok_or("`fn` names a function: `fn <name>`")?
            .to_string();
        let (mut secrets, mut hosts) = (Vec::new(), Vec::new());
        while let Some(w) = words.next() {
            let list = words
                .next()
                .ok_or_else(|| format!("`{w}` needs a comma-separated list after it"))?;
            let items: Vec<String> = list
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            match w {
                "secrets" => secrets = items,
                "hosts" => hosts = items,
                other => {
                    return Err(format!(
                        "`{other}`: after `fn {name}` come only `secrets <a,b>` and `hosts <h,i>`"
                    ))
                }
            }
        }
        Ok(FillMapping::Function {
            name,
            secrets,
            hosts,
            fallback,
        })
    }
}

impl Choices {
    /// Parse `notes.heading=title;notes.words=fn count`, adding to these
    /// choices. `images` names the fills whose audit is full per-row
    /// images, `notes.heading,notes.words`.
    pub fn parse_fills(&mut self, spec: &str, images: &str) -> Result<(), String> {
        for part in spec.split(';').map(str::trim).filter(|p| !p.is_empty()) {
            let (target, mapping) = part
                .split_once('=')
                .ok_or_else(|| format!("`{part}`: write `<entity>.<field>=<expression>`"))?;
            let (entity, field) = target
                .trim()
                .split_once('.')
                .ok_or_else(|| format!("`{target}`: name the field as `<entity>.<field>`"))?;
            self.fills.insert(
                (entity.trim().to_string(), field.trim().to_string()),
                Fill {
                    mapping: FillMapping::parse(mapping)?,
                    audit: ordo_commandlog::BackfillAudit::Summarised,
                },
            );
        }
        for target in images.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let key = target
                .split_once('.')
                .map(|(e, f)| (e.trim().to_string(), f.trim().to_string()))
                .ok_or_else(|| format!("`{target}`: name the field as `<entity>.<field>`"))?;
            let fill = self.fills.get_mut(&key).ok_or_else(|| {
                format!("`{target}` has no fill; images are chosen for a field the step fills")
            })?;
            fill.audit = ordo_commandlog::BackfillAudit::Images;
        }
        Ok(())
    }

    /// Parse `person.fullName=first + " " + last;...` into
    /// [`Choices::reverses`] (increment 15b).
    pub fn parse_reverses(&mut self, spec: &str) -> Result<(), String> {
        for part in spec.split(';').map(str::trim).filter(|p| !p.is_empty()) {
            let (target, mapping) = part
                .split_once('=')
                .ok_or_else(|| format!("`{part}`: write `<entity>.<old field>=<expression>`"))?;
            let (entity, field) = target
                .trim()
                .split_once('.')
                .ok_or_else(|| format!("`{target}`: name the field as `<entity>.<field>`"))?;
            let mapping = mapping.trim();
            if mapping.is_empty() || mapping.contains('\n') {
                return Err(format!(
                    "`{part}`: the reverse is one expression on one line"
                ));
            }
            self.reverses.insert(
                (entity.trim().to_string(), field.trim().to_string()),
                mapping.to_string(),
            );
        }
        Ok(())
    }

    /// Parse `--correspond` into [`Choices::correspond`] and
    /// [`Choices::rules`]. Rules are separated by `;`; a list of plain
    /// rules may also be separated by `,` (`stars.note,address.person`).
    /// A plain rule names a link: one row per row. A rule with a pick, a
    /// field or a condition is a named rule (`forward-gaps` ask 7).
    pub fn parse_correspond(&mut self, spec: &str) -> Result<(), String> {
        let parts: Vec<&str> = if spec.contains(';') || spec.trim().contains(char::is_whitespace) {
            spec.split(';').collect()
        } else {
            spec.split(',').collect()
        };
        for part in parts.into_iter().map(str::trim).filter(|p| !p.is_empty()) {
            self.add_correspond_rule(part)?;
        }
        Ok(())
    }

    /// Add one rule, as a stored plan holds it: the whole line, so a
    /// condition may hold any character.
    pub fn add_correspond_rule(&mut self, part: &str) -> Result<(), String> {
        let rule = CorrespondRule::parse(part)?;
        match self.correspond.get(&rule.entity) {
            Some(l) if *l != rule.link => {
                return Err(format!(
                    "`{part}`: the rules for `{}` name one link, and an earlier rule names `{l}`",
                    rule.entity
                ))
            }
            Some(_) if rule.is_plain() != self.rules_for(&rule.entity).is_empty() => {
                return Err(format!(
                    "`{part}`: `{}` has a plain rule and a named one. Write every rule for it \
                     with its pick (`first`, `latest`, `all`), or one plain rule",
                    rule.entity
                ))
            }
            _ => {}
        }
        self.correspond
            .insert(rule.entity.clone(), rule.link.clone());
        if !rule.is_plain() {
            self.rules.push(rule);
        }
        Ok(())
    }

    /// The named rules for `entity`, in the order written.
    pub fn rules_for(&self, entity: &str) -> Vec<&CorrespondRule> {
        self.rules.iter().filter(|r| r.entity == entity).collect()
    }

    /// Parse `notes.body,notes.title` into [`Choices::keep_plaintext`].
    pub fn parse_keep_plaintext(&mut self, spec: &str) -> Result<(), String> {
        for target in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (e, f) = target
                .split_once('.')
                .ok_or_else(|| format!("`{target}`: name the field as `<entity>.<field>`"))?;
            self.keep_plaintext
                .insert((e.trim().to_string(), f.trim().to_string()));
        }
        Ok(())
    }

    pub fn keeps_plaintext(&self, entity: &str, field: &str) -> bool {
        self.keep_plaintext
            .contains(&(entity.to_string(), field.to_string()))
    }

    pub fn fill_for(&self, entity: &str, field: &str) -> Option<&Fill> {
        self.fills.get(&(entity.to_string(), field.to_string()))
    }

    /// Parse `invoices.total=rescale,fees.rate=keep`.
    pub fn parse_places(spec: &str) -> Result<Choices, String> {
        let mut out = Choices::default();
        for part in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (target, choice) = part.split_once('=').ok_or_else(|| {
                format!("`{part}`: write `<entity>.<field>=rescale` or `<entity>.<field>=keep`")
            })?;
            let (entity, field) = target
                .trim()
                .split_once('.')
                .ok_or_else(|| format!("`{target}`: name the field as `<entity>.<field>`"))?;
            let choice = PlacesChoice::parse(choice)
                .ok_or_else(|| format!("`{choice}`: the choice is `rescale` or `keep`"))?;
            out.places.insert(
                (entity.trim().to_string(), field.trim().to_string()),
                choice,
            );
        }
        Ok(out)
    }

    pub fn places_for(&self, entity: &str, field: &str) -> Option<PlacesChoice> {
        self.places
            .get(&(entity.to_string(), field.to_string()))
            .copied()
    }
}
