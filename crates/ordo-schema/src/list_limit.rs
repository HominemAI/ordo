//! The deployment's limit on a list parameter
//! (`docs/plan-each-list-parameter.md` §4.2).
//!
//! `ORDO_LIST_MAX_ELEMENTS`, default 500, is the most elements one list
//! parameter may carry. An op may declare its own (`list of { … } <= 100`),
//! and the smaller of the two is in force. Over it the door answers
//! `bound_violation` and says which of the two it was.

use std::sync::OnceLock;

/// The shipped default.
pub const DEFAULT_MAX_ELEMENTS: usize = 500;

/// The variable the deployment owner sets.
pub const SETTING: &str = "ORDO_LIST_MAX_ELEMENTS";

static INSTALLED: OnceLock<usize> = OnceLock::new();

/// Give this process its limit. The host that owns the setting reads it and
/// calls this at boot, before it serves a request. The first call wins, as
/// for [`crate::json::install_limits`].
pub fn install(max: usize) {
    let _ = INSTALLED.set(max);
}

/// The setting's value in force: what the host installed, or the default.
pub fn setting() -> usize {
    INSTALLED.get().copied().unwrap_or(DEFAULT_MAX_ELEMENTS)
}

/// Why a list of `count` elements is refused, or `None` when it is not.
/// `declared` is the op's own `<= N`; `setting` the deployment's.
pub fn over(count: usize, declared: Option<u32>, setting: usize) -> Option<String> {
    let cap = ordo_syntax::LIST_MAX_ELEMENTS_CAP;
    match declared.map(|n| n as usize).filter(|n| *n <= setting) {
        Some(n) if count > n => Some(format!(
            "has {count} elements, and its declared bound is `<= {n}`"
        )),
        None if count > setting => Some(format!(
            "has {count} elements, and the limit is the setting `{SETTING}` ({setting}); the \
             deployment owner can raise it, up to {cap}"
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_smaller_limit_binds_and_is_the_one_named() {
        assert_eq!(over(3, Some(3), 500), None);
        assert_eq!(over(500, None, 500), None);
        assert_eq!(over(0, Some(1), 1), None);
        let declared = over(4, Some(3), 500).expect("over the op's own");
        assert!(declared.contains("has 4 elements") && declared.contains("`<= 3`"));
        assert!(!declared.contains(SETTING), "{declared}");
        for d in [None, Some(100)] {
            let set = over(6, d, 5).expect("over the setting");
            assert!(set.contains("`ORDO_LIST_MAX_ELEMENTS` (5)"), "{set}");
            assert!(set.contains("up to 10000"), "{set}");
        }
        assert!(over(6, Some(5), 5).expect("equal").contains("declared"));
    }
}
