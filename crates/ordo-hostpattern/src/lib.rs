//! The one host matcher: an exact name, `*.example.com` or `*`.
//!
//! Every list of hosts Ordo checks a destination against reads a
//! [`HostPattern`]: a function's `egress` line, a secret's `for` hosts, the
//! deployment's own list for functions and `ORDO_EGRESS_PRIVATE_HOSTS`. One
//! matcher, so the four can never disagree about what a pattern means
//! (AGENTS.md rule 11).
//!
//! # The forms (owner, 2026-12-24)
//!
//! The owner's words: "call endpoints can regularly change. Domains are
//! generally owned by the same party and domain attack is hardly ever a
//! concern these days. Wildcards should be allowed." And: "Do not get in
//! the way of ease of use. We do not force security standards only give
//! strong defaults and functionality for best practice is the motto."
//!
//! | Written | Matches | Does not match |
//! |---|---|---|
//! | `api.example.com` | that name | any other name |
//! | `*.example.com` | `a.example.com`, `a.b.example.com` (any depth) | `example.com`, an IP address |
//! | `*` | any host, an IP address included | nothing |
//!
//! A wildcard is a leading `*.` label or the whole `*`. Any other `*`
//! (`api.*.com`, `*example.com`, `foo*`) is refused, and the refusal names
//! the accepted forms. Case is ignored, and one trailing dot
//! (`api.example.com.`) is the same name without it.
//!
//! A pattern decides only which **names** pass the list. It never opens an
//! address: the deny list still refuses a name that resolves inside the
//! deployment, under `*` too. Only `ORDO_EGRESS_PRIVATE_HOSTS` opens one.
//!
//! One crate for one job (owner, 2026-12-24: "As long as we are sticking
//! with SOLID"): is a pattern well-formed, and does a host name match it.
//! The egress kernel and the definition language both depend on it, and it
//! depends on nothing: no state, no I/O, only `std`. So it builds for the
//! browser, and the egress kernel may hold it without reaching anything
//! (`ordo-egress/tests/holds_nothing.rs`).

use std::fmt;
use std::net::IpAddr;

/// One entry of a host list. Built by [`HostPattern::parse`], which
/// lowercases and drops one trailing dot.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HostPattern {
    /// One name, or one IP address written as a host.
    Exact(String),
    /// `*.suffix`: every name ending in `.suffix`, at any depth, and not
    /// `suffix` itself. Holds the suffix without the `*.`.
    Subdomains(String),
    /// `*`: any host.
    Any,
}

/// What the refusal of a bad pattern says the accepted forms are.
pub const ACCEPTED_FORMS: &str = "write an exact host (`api.example.com`), `*.example.com` for \
     every name under it at any depth, or `*` for any host";

/// Lowercase, without one trailing dot.
fn normal(host: &str) -> String {
    let h = host.strip_suffix('.').unwrap_or(host);
    h.to_ascii_lowercase()
}

fn is_ip(host: &str) -> bool {
    let h = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    h.parse::<IpAddr>().is_ok()
}

fn label_ok(l: &str) -> bool {
    !l.is_empty()
        && l.len() <= 63
        && !l.starts_with('-')
        && !l.ends_with('-')
        && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Letters, digits and inner hyphens in each label, at most 253 bytes.
fn name_ok(h: &str) -> bool {
    !h.is_empty() && h.len() <= 253 && h.split('.').all(label_ok)
}

impl HostPattern {
    /// Read one entry, strictly: an exact DNS name, `*.name` or `*`.
    ///
    /// An exact entry is any dotted name of letters, digits and inner
    /// hyphens; a caller with a stricter rule for exact names (two labels,
    /// no IP address) applies it to [`HostPattern::Exact`] itself. The
    /// suffix of `*.name` follows the same rule, and its last label may not
    /// be all digits, so no pattern reads as part of an IP address.
    pub fn parse(raw: &str) -> Result<HostPattern, String> {
        let t = raw.trim();
        if t == "*" {
            return Ok(HostPattern::Any);
        }
        let bad = || format!("`{t}` is not a host this list accepts: {ACCEPTED_FORMS}");
        if let Some(suffix) = t.strip_prefix("*.") {
            let s = normal(suffix);
            if s.contains('*') || !name_ok(&s) {
                return Err(bad());
            }
            if s.rsplit('.')
                .next()
                .is_some_and(|l| l.bytes().all(|b| b.is_ascii_digit()))
            {
                return Err(bad());
            }
            return Ok(HostPattern::Subdomains(s));
        }
        let h = normal(t);
        if h.contains('*') || !name_ok(&h) {
            return Err(bad());
        }
        Ok(HostPattern::Exact(h))
    }

    /// [`HostPattern::parse`], or an exact entry of the text as written
    /// when it does not parse. For a list already checked where it was
    /// written (the program, a setting): an entry that slipped through
    /// matches only its own spelling, never more.
    pub fn lenient(raw: &str) -> HostPattern {
        HostPattern::parse(raw).unwrap_or_else(|_| HostPattern::Exact(normal(raw.trim())))
    }

    /// Exactly `host`, never a pattern, whatever it holds. For the one
    /// destination an owner signed.
    pub fn exact(host: &str) -> HostPattern {
        HostPattern::Exact(normal(host))
    }

    /// Does `host` (a name, or an IP address as a URL carries it) pass?
    pub fn matches(&self, host: &str) -> bool {
        let h = normal(host);
        match self {
            HostPattern::Any => !h.is_empty(),
            HostPattern::Exact(e) => *e == h,
            HostPattern::Subdomains(s) => {
                !is_ip(&h)
                    && h.len() > s.len() + 1
                    && h.ends_with(s.as_str())
                    && h.as_bytes()[h.len() - s.len() - 1] == b'.'
            }
        }
    }

    /// Could some host match both? The rule for a secret's hosts against
    /// the `egress` list of a function that uses it: they agree when at
    /// least one host is on both. `*` overlaps everything; `*.a.com`
    /// overlaps `*.b.a.com` and `x.a.com`, never `a.com`.
    pub fn overlaps(&self, other: &HostPattern) -> bool {
        match (self, other) {
            (HostPattern::Any, _) | (_, HostPattern::Any) => true,
            (HostPattern::Exact(e), p) | (p, HostPattern::Exact(e)) => p.matches(e),
            (HostPattern::Subdomains(a), HostPattern::Subdomains(b)) => {
                a == b || a.ends_with(&format!(".{b}")) || b.ends_with(&format!(".{a}"))
            }
        }
    }

    /// Does every host `other` matches also match this one?
    pub fn covers(&self, other: &HostPattern) -> bool {
        match (self, other) {
            (HostPattern::Any, _) => true,
            (_, HostPattern::Any) => false,
            (p, HostPattern::Exact(e)) => p.matches(e),
            (HostPattern::Exact(_), HostPattern::Subdomains(_)) => false,
            (HostPattern::Subdomains(a), HostPattern::Subdomains(b)) => {
                a == b || b.ends_with(&format!(".{a}"))
            }
        }
    }

    /// Is this a wildcard (`*.x` or `*`)?
    pub fn is_wildcard(&self) -> bool {
        !matches!(self, HostPattern::Exact(_))
    }
}

impl fmt::Display for HostPattern {
    /// As written, lowercased: `api.example.com`, `*.example.com`, `*`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HostPattern::Exact(h) => f.write_str(h),
            HostPattern::Subdomains(s) => write!(f, "*.{s}"),
            HostPattern::Any => f.write_str("*"),
        }
    }
}

/// Does any entry of `list` match `host`?
pub fn any_matches(list: &[HostPattern], host: &str) -> bool {
    list.iter().any(|p| p.matches(host))
}

#[cfg(test)]
mod tests {
    use super::HostPattern as P;

    fn p(s: &str) -> P {
        P::parse(s).unwrap_or_else(|e| panic!("{s}: {e}"))
    }

    #[test]
    fn the_accepted_forms() {
        assert_eq!(p("api.example.com"), P::Exact("api.example.com".into()));
        assert_eq!(p("*.example.com"), P::Subdomains("example.com".into()));
        assert_eq!(p("*"), P::Any);
        assert_eq!(p(" *.Example.COM. "), P::Subdomains("example.com".into()));
        assert_eq!(p("localhost"), P::Exact("localhost".into()));
        assert_eq!(p("*.internal"), P::Subdomains("internal".into()));
        for s in ["api.example.com", "*.example.com", "*"] {
            assert_eq!(p(s).to_string(), s);
        }
    }

    #[test]
    fn any_other_star_is_refused_and_the_refusal_names_the_forms() {
        for bad in [
            "api.*.com",
            "*example.com",
            "foo*",
            "*.*.example.com",
            "**",
            "*.",
            "*.-a.com",
            "*.10.0.0.1",
            "*.0.1",
            "a..b",
            "",
            "https://x.com",
            "x.com:443",
            "x.com/path",
        ] {
            let e = P::parse(bad).unwrap_err();
            assert!(
                e.contains("*.example.com") && e.contains("`*`"),
                "{bad}: {e}"
            );
        }
    }

    #[test]
    fn a_subdomain_pattern_matches_any_depth_and_not_the_bare_domain() {
        let w = p("*.example.com");
        assert!(w.matches("a.example.com"));
        assert!(w.matches("a.b.example.com"));
        assert!(w.matches("A.B.EXAMPLE.COM"));
        assert!(w.matches("a.example.com."));
        assert!(!w.matches("example.com"));
        assert!(!w.matches("example.com."));
        assert!(!w.matches("badexample.com"));
        assert!(!w.matches("a.example.com.evil.net"));
        assert!(!w.matches(".example.com"));
    }

    #[test]
    fn an_exact_entry_is_one_name() {
        let e = p("hooks.example.com");
        assert!(e.matches("hooks.example.com"));
        assert!(e.matches("HOOKS.EXAMPLE.COM"));
        assert!(e.matches("hooks.example.com."));
        assert!(!e.matches("example.com"));
        assert!(!e.matches("evil.hooks.example.com"));
        assert!(!e.matches("hooks.example.com.evil.net"));
    }

    /// An IP literal never matches `*.x`. `*` is any host, so it matches
    /// one; the deny list still refuses an address inside the deployment.
    #[test]
    fn ip_literals() {
        assert!(P::parse("*.1").is_err());
        assert!(P::parse("*.0.1").is_err());
        // Even a pattern built around the parser does not match one.
        assert!(!P::Subdomains("0.1".into()).matches("10.0.0.1"));
        assert!(!p("*.example.com").matches("::1"));
        assert!(!p("*.example.com").matches("[::1]"));
        assert!(p("*").matches("93.184.216.34"));
        assert!(p("*").matches("2606:4700::1111"));
        assert!(!p("*").matches(""));
        assert!(P::exact("10.0.0.5").matches("10.0.0.5"));
    }

    #[test]
    fn overlap_is_some_host_on_both() {
        let yes = [
            ("*", "api.example.com"),
            ("*", "*.example.com"),
            ("*.example.com", "api.example.com"),
            ("*.example.com", "a.b.example.com"),
            ("*.example.com", "*.b.example.com"),
            ("*.example.com", "*.example.com"),
            ("api.example.com", "api.example.com"),
        ];
        for (a, b) in yes {
            assert!(p(a).overlaps(&p(b)), "{a} {b}");
            assert!(p(b).overlaps(&p(a)), "{b} {a}");
        }
        let no = [
            ("*.example.com", "example.com"),
            ("*.example.com", "*.example.net"),
            ("*.a.example.com", "b.example.com"),
            ("*.a.example.com", "*.b.example.com"),
            ("api.example.com", "www.example.com"),
        ];
        for (a, b) in no {
            assert!(!p(a).overlaps(&p(b)), "{a} {b}");
            assert!(!p(b).overlaps(&p(a)), "{b} {a}");
        }
    }

    #[test]
    fn cover_is_every_host_of_one_on_the_other() {
        assert!(p("*").covers(&p("*")));
        assert!(p("*").covers(&p("*.x.com")));
        assert!(p("*.x.com").covers(&p("a.x.com")));
        assert!(p("*.x.com").covers(&p("*.a.x.com")));
        assert!(!p("*.a.x.com").covers(&p("*.x.com")));
        assert!(!p("*.x.com").covers(&p("x.com")));
        assert!(!p("*.x.com").covers(&p("*")));
        assert!(!p("a.x.com").covers(&p("*.x.com")));
    }

    #[test]
    fn lenient_never_widens() {
        assert_eq!(P::lenient("api.*.com"), P::Exact("api.*.com".into()));
        assert!(!P::lenient("api.*.com").matches("api.x.com"));
        assert_eq!(P::lenient("*.x.com"), P::Subdomains("x.com".into()));
    }
}
