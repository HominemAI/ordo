//! How a version is named in printed lines.

/// A version's label and commit, one line each, as the apply report and
/// `ordo versions show` print them. Nothing for one that has neither.
pub(crate) fn provenance_lines(p: &ordo_host::versions::Provenance) -> String {
    let mut out = String::new();
    if let Some(l) = &p.label {
        out.push_str(&format!("label      {l}\n"));
    }
    if let Some(c) = &p.git_commit {
        out.push_str(&format!(
            "commit     {}\n",
            ordo_host::versions::short_commit(c)
        ));
    }
    out
}

/// A version's label and commit on one line, after its name, as `ordo
/// deploys` and `ordo versions list` print them.
pub(super) fn provenance_inline(p: Option<&ordo_host::versions::Provenance>) -> String {
    let Some(p) = p else {
        return String::new();
    };
    let mut out = String::new();
    if let Some(c) = &p.git_commit {
        out.push_str(&format!(
            "  commit {}",
            ordo_host::versions::short_commit(c)
        ));
    }
    if let Some(l) = &p.label {
        out.push_str(&format!("  \"{l}\""));
    }
    out
}

/// A version as a person reads it: its order number, then its name,
/// `#4 · 0.2.1` (owner, 2026-11-03, ask 8). The name alone when the number
/// is not known, from a host older than that.
pub(crate) fn numbered(ordinal: Option<u64>, version: &str) -> String {
    match ordinal {
        Some(n) => format!("#{n} · {version}"),
        None => version.to_string(),
    }
}

/// What `ordo versions revoked` prints, on both paths.
pub(crate) fn revoked_list(list: &[ordo_host::versions::RevokedVersion]) -> String {
    let mut out = format!("REVOKED ({})\n", list.len());
    if list.is_empty() {
        out.push_str("  none\n");
    }
    for r in list {
        out.push_str(&format!(
            "  {}  by {} at {}  \"{}\"\n    moves to: {}\n    tenants pinned: {}\n",
            numbered(r.ordinal, &r.mark.version),
            r.mark.actor,
            ordo_host::versions::utc_minute(r.mark.at),
            r.mark.reason,
            r.mark.move_to.as_deref().unwrap_or("the active version"),
            r.tenant_count
        ));
        for t in &r.tenants {
            let window = match t.next_window {
                Some(at) => format!("next window {}", ordo_host::versions::utc_minute(at as u64)),
                None => "no window".to_string(),
            };
            let target = t
                .target
                .as_deref()
                .map(|v| format!("  target {v}"))
                .unwrap_or_default();
            out.push_str(&format!(
                "      {}  {}  {}  {window}{target}\n",
                t.space, t.state, t.name
            ));
        }
        if (r.tenants.len() as u64) < r.tenant_count {
            out.push_str(&format!(
                "      and {} more\n",
                r.tenant_count - r.tenants.len() as u64
            ));
        }
    }
    out
}

/// What `ordo versions label` prints, on both paths.
pub(crate) fn labelled(ordinal: Option<u64>, version: &str, label: Option<&str>) -> String {
    match label {
        Some(l) => format!("labelled   {}  \"{l}\"\n", numbered(ordinal, version)),
        None => format!("unlabelled {}\n", numbered(ordinal, version)),
    }
}
