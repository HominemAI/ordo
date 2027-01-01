//! The listener key a queued run carries, and what it wakes in a program.
//!
//! A leaf, so the loop that runs routines (`routines`) and the ops over the
//! runs' records (`command_log_ops`) read a key the same way.

use ordo_exec::triggers::{ClockRoutine, Listener};
use ordo_syntax::{RoutineDecl, RoutineTrigger};

/// The listener key and the clock key a routine's runs carry, so the
/// handler can find the routine a run is for.
pub fn run_keys(r: &RoutineDecl, domain: &str, version: &str) -> String {
    trigger_key(&r.name.name, &r.trigger, domain, version)
}

/// The key the runs of whatever `trigger` wakes carry: a routine, or a
/// triggered function (increment 5). Names are unique across both
/// (`invalid_function`), so one key finds one of them.
pub fn trigger_key(name: &str, trigger: &RoutineTrigger, domain: &str, version: &str) -> String {
    match trigger {
        RoutineTrigger::Clock(schedule) => ClockRoutine {
            routine: name.to_string(),
            version: version.to_string(),
            schedule: *schedule,
        }
        .key(),
        RoutineTrigger::Change { pattern, modifiers } => Listener {
            domain: domain.to_string(),
            pattern: pattern.clone(),
            routine: name.to_string(),
            version: version.to_string(),
            modifiers: *modifiers,
        }
        .key(),
    }
}

/// What a queued run is for, in the version its tenant is served.
#[derive(Debug, Clone, Copy)]
pub enum Woken<'a> {
    Routine(&'a RoutineDecl),
    Function(&'a ordo_syntax::FunctionDecl),
}

impl<'a> Woken<'a> {
    pub fn name(&self) -> &'a str {
        match self {
            Woken::Routine(r) => &r.name.name,
            Woken::Function(f) => &f.name.name,
        }
    }

    /// Whether the app developer has it run in a paused tenant too.
    pub fn nopause(&self) -> bool {
        match self {
            Woken::Routine(r) => r.flags.nopause,
            Woken::Function(f) => f.nopause,
        }
    }
}

/// The routine, or else the triggered function, of `schema` that runs for
/// the listener key `listener`. `None`: it declares none, so such a run is
/// not executed. No key has a version in it ([`trigger_key`]).
pub fn woken_by<'a>(schema: &'a ordo_schema::Schema, listener: &str) -> Option<Woken<'a>> {
    woken(schema)
        .find(|(w, trigger)| key_in(schema, w.name(), trigger) == listener)
        .map(|(w, _)| w)
}

/// The listener keys that wake the routine or function `name` of `schema`.
pub fn keys_of_name(schema: &ordo_schema::Schema, name: &str) -> Vec<String> {
    woken(schema)
        .filter(|(w, _)| w.name() == name)
        .map(|(_, trigger)| key_in(schema, name, trigger))
        .collect()
}

fn key_in(schema: &ordo_schema::Schema, name: &str, trigger: &RoutineTrigger) -> String {
    let domain = schema.domain.as_deref().unwrap_or_default();
    trigger_key(name, trigger, domain, "")
}

/// Everything a trigger wakes in `schema`: its routines, then its triggered
/// functions.
pub fn woken(schema: &ordo_schema::Schema) -> impl Iterator<Item = (Woken<'_>, &RoutineTrigger)> {
    let routines = schema.routines.iter();
    let functions = schema.functions.iter();
    routines
        .map(|r| (Woken::Routine(r), &r.trigger))
        .chain(functions.filter_map(|f| Some((Woken::Function(f), &f.trigger.as_ref()?.0))))
}
