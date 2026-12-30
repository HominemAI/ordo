//! **Why a step did not happen**, typed (AGENTS.md rule 9; owner,
//! 2026-12-05, `rule-9-the-database-error-loses` ask 1).
//!
//! A step fails in one of two ways, and they are told apart by type:
//!
//! - **It was refused.** A guard, a missing row, a program that does not
//!   compile, a check the rows break. Its words are the answer, and it has
//!   no store class.
//! - **The store under it failed.** The client's typed error is kept whole
//!   in a [`StoreFault`]: its [`FaultClass`] and, as its `source()`, the
//!   client error itself. A busy pool stays busy, so the edge answers
//!   `server_busy` with `Retry-After`, never a 500.
//!
//! One definition, used by the write protocol
//! (`ordo_write::write::WriteFail`) and the schema step
//! (`ordo_evolution::schema_apply::SchemaFail`), which each name it.

use crate::{FaultClass, Faulty, StoreFault, Words};

/// Why a step did not happen: refused, in words, or the store failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fail {
    /// The step was refused, or could not be built. Its words are the
    /// answer; it has no store class.
    Refused(String),
    /// The store failed under the step. Class and cause are kept.
    Store(StoreFault),
    /// Either of the two, raised for one element of a list a caller sent
    /// ([`Fail::for_element`]) or for the list as a whole
    /// ([`Fail::for_list`]). `fail` is the failure itself, never another
    /// `At`; the edge answers its class and names the element.
    At { element: Element, fail: Box<Fail> },
}

/// One element of a list parameter, or the whole list, as a refusal names
/// it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Element {
    /// The list parameter's name.
    pub list: String,
    /// The element's place, from 0. `None` is the list itself.
    pub index: Option<usize>,
}

impl Element {
    /// Where on the wire: `lines[7]`, or `lines`.
    pub fn param(&self) -> String {
        match self.index {
            Some(i) => format!("{}[{i}]", self.list),
            None => self.list.clone(),
        }
    }

    /// A refusal's words, led by the element: ``element 7 of `lines`: …``,
    /// or by the list: ``parameter `lines`: …``.
    pub fn leads(&self, words: &str) -> String {
        match self.index {
            Some(i) => format!("element {i} of `{}`: {words}", self.list),
            None => format!("parameter `{}`: {words}", self.list),
        }
    }
}

impl Fail {
    /// The store's fault, when the store is what failed.
    pub fn store(&self) -> Option<&StoreFault> {
        match self {
            Fail::Store(f) => Some(f),
            Fail::Refused(_) => None,
            Fail::At { fail, .. } => fail.store(),
        }
    }

    /// The same failure, raised for element `index` of the list `list`.
    ///
    /// Only for what the caller's data did: a refusal, or a store fault of
    /// class [`FaultClass::Refused`] (a declared check, a constraint). A
    /// busy or conflicting store is no element's doing and stays as it is,
    /// so the retry that reads its type still does.
    pub fn for_element(self, list: &str, index: usize) -> Fail {
        self.placed(list, Some(index))
    }

    /// The same failure, raised for the list `list` as a whole: what its
    /// elements are together, and no one of them alone. Only for what
    /// [`Fail::for_element`] is for.
    pub fn for_list(self, list: &str) -> Fail {
        self.placed(list, None)
    }

    fn placed(self, list: &str, index: Option<usize>) -> Fail {
        let theirs = match &self {
            Fail::Refused(_) => true,
            Fail::Store(f) => f.class() == FaultClass::Refused,
            Fail::At { .. } => false,
        };
        if !theirs {
            return self;
        }
        Fail::At {
            element: Element {
                list: list.to_string(),
                index,
            },
            fail: Box::new(self),
        }
    }

    /// The store's class when the store failed; `None` for a refusal.
    pub fn store_class(&self) -> Option<FaultClass> {
        self.store().map(StoreFault::class)
    }

    /// The same failure with `context` leading its words. A store failure
    /// keeps its class and its cause ([`StoreFault::within`]).
    pub fn within(self, context: &str) -> Fail {
        match self {
            Fail::Refused(why) => Fail::Refused(format!("{context}: {why}")),
            Fail::Store(f) => Fail::Store(f.within(context)),
            Fail::At { element, fail } => Fail::At {
                element,
                fail: Box::new(fail.within(context)),
            },
        }
    }
}

/// A refusal in its own words.
impl From<String> for Fail {
    fn from(text: String) -> Fail {
        Fail::Refused(text)
    }
}

impl From<&str> for Fail {
    fn from(text: &str) -> Fail {
        Fail::Refused(text.to_string())
    }
}

impl From<StoreFault> for Fail {
    fn from(f: StoreFault) -> Fail {
        Fail::Store(f)
    }
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::Refused(m) => f.write_str(m),
            Fail::Store(s) => std::fmt::Display::fmt(s, f),
            // The class stays first: a refusal reads `class: message`.
            Fail::At { element, fail } => {
                let text = fail.to_string();
                match text.split_once(": ") {
                    Some((class, rest)) if is_class(class) => {
                        write!(f, "{class}: {}", element.leads(rest))
                    }
                    _ => f.write_str(&element.leads(&text)),
                }
            }
        }
    }
}

impl std::error::Error for Fail {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Fail::Store(s) => Some(s),
            Fail::Refused(_) => None,
            Fail::At { fail, .. } => fail.source(),
        }
    }
}

/// Does `word` read as a refusal's class (`check_violation`)?
fn is_class(word: &str) -> bool {
    !word.is_empty() && word.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

impl Faulty for Fail {
    /// A store failure answers its own class. A refusal has none, and reads
    /// as broken, the default; the edge answers it by its own words or code.
    fn fault_class(&self) -> FaultClass {
        self.store_class().unwrap_or_default()
    }

    fn words(&self) -> Words {
        self.store().map_or(Words::Unmarked, StoreFault::words)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_fault_keeps_its_class_and_cause_through_context() {
        let cause = std::io::Error::other("socket closed");
        let f: Fail = StoreFault::caused_by(FaultClass::Busy, "busy", cause).into();
        let f = f.within("creating");
        assert_eq!(f.store_class(), Some(FaultClass::Busy));
        assert_eq!(f.to_string(), "creating: busy");
        let store = std::error::Error::source(&f).expect("the fault");
        let cause = store.source().expect("the client error");
        assert_eq!(cause.to_string(), "socket closed");
    }

    #[test]
    fn an_elements_refusal_names_it_and_keeps_its_class_first() {
        let f = Fail::from("not_found: no such row").for_element("lines", 7);
        assert_eq!(
            f.to_string(),
            "not_found: element 7 of `lines`: no such row"
        );
        let Fail::At { element, .. } = &f else {
            panic!("placed")
        };
        assert_eq!(element.param(), "lines[7]");
        let f = Fail::from("arithmetic_error: no").for_list("lines");
        assert_eq!(f.to_string(), "arithmetic_error: parameter `lines`: no");
        let Fail::At { element, .. } = &f else {
            panic!("placed")
        };
        assert_eq!(element.param(), "lines");
        let f = Fail::from("bad Words: x").for_element("lines", 0);
        assert_eq!(f.to_string(), "element 0 of `lines`: bad Words: x");
        let check = std::io::Error::other("23514");
        let f = Fail::from(StoreFault::caused_by(FaultClass::Refused, "no", check))
            .for_element("lines", 1);
        assert_eq!(f.store_class(), Some(FaultClass::Refused));
    }

    #[test]
    fn a_busy_or_conflicting_store_is_no_elements_doing() {
        for class in [FaultClass::Busy, FaultClass::Retryable] {
            let cause = std::io::Error::other("40001");
            let f = Fail::from(StoreFault::caused_by(class, "again", cause));
            assert_eq!(f.clone().for_element("lines", 1), f);
        }
    }

    #[test]
    fn a_refusal_has_no_store_class() {
        let f = Fail::from("`x` is not declared").within("triage");
        assert_eq!(f.store_class(), None);
        assert_eq!(f.fault_class(), FaultClass::Broken);
        assert_eq!(f.to_string(), "triage: `x` is not declared");
    }
}
