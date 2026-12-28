//! Which call runs next: the slots of 1 replica, shared between its tenants.
//!
//! - **The replica's limit** ([`crate::PER_REPLICA`]) bounds every tenant
//!   together, and with it the memory the calls hold.
//! - **A tenant's cap** ([`crate::PER_TENANT`]) is there only when the
//!   deployment owner sets it. Without one, a tenant alone may use every slot.
//! - **A freed slot goes to the waiting tenant that holds the fewest**, and
//!   between equals to the one that has waited longest. Nothing that runs is
//!   stopped for it.
//!
//! A page call takes a slot now or is refused ([`crate::FnHost::slot`]). A
//! run its trigger woke may wait ([`crate::FnHost::slot_within`]). A slot is handed over as it is
//! freed, so one is never free while a call that may have it waits, and a page
//! call cannot take it first.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use crate::{BusyScope, FnError};

/// How long a tenant with no slot and nothing waiting keeps its place. A run
/// put back returns well inside it; one that never does (another replica ran
/// it) is forgotten.
const PLACE_KEPT: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Tenant {
    held: usize,
    /// Since when it has waited without being given a slot. A run that gave
    /// up and came back has waited since the first time.
    since: Option<Instant>,
    seen: Option<Instant>,
}

struct Waiter {
    id: u64,
    tenant: String,
    give: oneshot::Sender<Slot>,
}

#[derive(Default)]
struct State {
    held: usize,
    tenants: HashMap<String, Tenant>,
    waiting: Vec<Waiter>,
    next_id: u64,
}

/// The slots of one [`crate::FnHost`].
pub(crate) struct Slots {
    per_replica: usize,
    /// `None` when unset, and when it is no lower than the replica's limit:
    /// that one is met first.
    per_tenant: Option<usize>,
    state: Mutex<State>,
}

/// One call's place on this replica, until it is dropped.
pub struct Slot {
    slots: Arc<Slots>,
    tenant: String,
}

impl std::fmt::Debug for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Slot({})", self.tenant)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        {
            let mut state = self.slots.state();
            state.held -= 1;
            if let Some(t) = state.tenants.get_mut(&self.tenant) {
                t.held -= 1;
                if t.held == 0 && t.since.is_none() {
                    state.tenants.remove(&self.tenant);
                }
            }
        }
        self.slots.hand_out();
    }
}

/// Takes the waiter out of the line however its wait ends.
struct InLine<'a> {
    slots: &'a Slots,
    id: u64,
}

impl Drop for InLine<'_> {
    fn drop(&mut self) {
        self.slots.state().waiting.retain(|w| w.id != self.id);
    }
}

impl Slots {
    pub(crate) fn new(per_replica: usize, per_tenant: Option<usize>) -> Arc<Slots> {
        Arc::new(Slots {
            per_replica,
            per_tenant: per_tenant.filter(|n| *n < per_replica),
            state: Mutex::default(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Why `tenant` cannot have a slot now, if it cannot. Its own cap first:
    /// waiting for another tenant's call to end would not help it.
    fn refusal(&self, state: &State, tenant: &str) -> Option<FnError> {
        let held = state.tenants.get(tenant).map_or(0, |t| t.held);
        match self.per_tenant {
            Some(limit) if held >= limit => Some(FnError::Busy {
                scope: BusyScope::Tenant,
                limit,
            }),
            _ if state.held >= self.per_replica => Some(FnError::Busy {
                scope: BusyScope::Process,
                limit: self.per_replica,
            }),
            _ => None,
        }
    }

    fn take(self: &Arc<Self>, state: &mut State, tenant: &str) -> Slot {
        state.held += 1;
        let now = Instant::now();
        let more = state.waiting.iter().any(|w| w.tenant == tenant);
        let t = state.tenants.entry(tenant.to_owned()).or_default();
        t.held += 1;
        // What else of it waits, waits from now: the others had no slot.
        t.since = more.then_some(now);
        t.seen = Some(now);
        Slot {
            slots: self.clone(),
            tenant: tenant.to_owned(),
        }
    }

    /// A slot for `tenant`, or the limit it met.
    pub(crate) fn now(self: &Arc<Self>, tenant: &str) -> Result<Slot, FnError> {
        let mut state = self.state();
        match self.refusal(&state, tenant) {
            Some(e) => Err(e),
            None => Ok(self.take(&mut state, tenant)),
        }
    }

    /// A slot for `tenant`, waiting for at most `at_most` while the replica
    /// is full. A tenant at its own cap is refused at once.
    pub(crate) async fn wait(
        self: &Arc<Self>,
        tenant: &str,
        at_most: Duration,
    ) -> Result<Slot, FnError> {
        let (line, mut given) = {
            let mut state = self.state();
            match self.refusal(&state, tenant) {
                None => return Ok(self.take(&mut state, tenant)),
                Some(
                    e @ FnError::Busy {
                        scope: BusyScope::Tenant,
                        ..
                    },
                ) => return Err(e),
                Some(_) => {}
            }
            let now = Instant::now();
            state.tenants.retain(|_, t| {
                t.held > 0 || t.seen.is_some_and(|s| now.duration_since(s) < PLACE_KEPT)
            });
            let t = state.tenants.entry(tenant.to_owned()).or_default();
            t.since.get_or_insert(now);
            t.seen = Some(now);
            let id = state.next_id;
            state.next_id += 1;
            let (give, given) = oneshot::channel();
            state.waiting.push(Waiter {
                id,
                tenant: tenant.to_owned(),
                give,
            });
            (InLine { slots: self, id }, given)
        };
        if let Ok(Ok(slot)) = tokio::time::timeout(at_most, &mut given).await {
            return Ok(slot);
        }
        drop(line);
        // It may have been given one as the time ran out.
        if let Ok(slot) = given.try_recv() {
            return Ok(slot);
        }
        let mut state = self.state();
        if let Some(t) = state.tenants.get_mut(tenant) {
            t.seen = Some(Instant::now());
        }
        // The limit that holds it now. Freed since, the replica's is still
        // the one it waited for.
        Err(self.refusal(&state, tenant).unwrap_or(FnError::Busy {
            scope: BusyScope::Process,
            limit: self.per_replica,
        }))
    }

    /// Give every free slot that a waiter may have to the waiter it is due.
    fn hand_out(self: &Arc<Self>) {
        loop {
            let (slot, give) = {
                let mut state = self.state();
                let Some(at) = self.due(&state) else {
                    return;
                };
                let w = state.waiting.remove(at);
                (self.take(&mut state, &w.tenant), w.give)
            };
            // One whose waiter has just gone comes back here as it drops, so
            // it is dropped with the state unlocked.
            drop(give.send(slot));
        }
    }

    /// The waiter the next free slot is due to.
    fn due(&self, state: &State) -> Option<usize> {
        state
            .waiting
            .iter()
            .enumerate()
            .filter(|(_, w)| self.refusal(state, &w.tenant).is_none())
            .min_by_key(|(_, w)| {
                let t = state.tenants.get(&w.tenant);
                (t.map_or(0, |t| t.held), t.and_then(|t| t.since), w.id)
            })
            .map(|(at, _)| at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(30);

    fn waiting(slots: &Arc<Slots>, tenant: &'static str) -> tokio::task::JoinHandle<Slot> {
        let slots = slots.clone();
        tokio::spawn(async move { slots.wait(tenant, LONG).await.expect("a slot in time") })
    }

    async fn in_line(slots: &Slots, n: usize) {
        while slots.state().waiting.len() != n {
            tokio::task::yield_now().await;
        }
    }

    fn setting_of(e: &FnError) -> &'static str {
        match e {
            FnError::Busy { scope, .. } => scope.setting().name,
            other => panic!("{other}"),
        }
    }

    #[test]
    fn one_tenant_alone_uses_every_slot_when_nothing_is_set() {
        let config = crate::HostConfig::default();
        let slots = Slots::new(config.per_process, config.per_space);
        let held: Vec<Slot> = (0..100).map(|_| slots.now("a").expect("room")).collect();
        let full = slots.now("a").expect_err("the replica is full");
        assert_eq!(setting_of(&full), "ORDO_FN_PER_REPLICA");
        assert!(full.to_string().contains("ORDO_FN_PER_REPLICA is 100;"));
        drop(held);
        assert!(slots.now("a").is_ok());
    }

    #[tokio::test]
    async fn the_waiting_tenant_that_holds_fewer_gets_the_next_slot() {
        let slots = Slots::new(4, None);
        let mut a: Vec<Slot> = (0..3).map(|_| slots.now("a").unwrap()).collect();
        let _b = slots.now("b").unwrap();
        // `a` waits first and holds more.
        let more_a = waiting(&slots, "a");
        in_line(&slots, 1).await;
        let more_b = waiting(&slots, "b");
        in_line(&slots, 2).await;
        drop(a.pop());
        let got = more_b.await.unwrap();
        assert!(!more_a.is_finished(), "`a` holds 2 and waits on");
        assert!(slots.now("c").is_err(), "no slot was free in between");
        drop(got);
        // Only `a` waits now, so it has the next one.
        more_a.await.unwrap();
    }

    #[tokio::test]
    async fn between_equals_the_longest_waiting_is_first_even_after_it_gave_up_once() {
        let slots = Slots::new(1, None);
        let held = slots.now("x").unwrap();
        let gave_up = slots.wait("a", Duration::from_millis(1)).await;
        assert_eq!(setting_of(&gave_up.unwrap_err()), "ORDO_FN_PER_REPLICA");
        assert!(slots.state().waiting.is_empty(), "it left the line");
        let b = waiting(&slots, "b");
        in_line(&slots, 1).await;
        let a = waiting(&slots, "a");
        in_line(&slots, 2).await;
        drop(held);
        let got = a.await.unwrap();
        assert!(!b.is_finished());
        drop(got);
        b.await.unwrap();
    }

    #[tokio::test]
    async fn a_set_cap_holds_while_slots_are_free_and_names_itself() {
        let slots = Slots::new(10, Some(2));
        let _held = [slots.now("a").unwrap(), slots.now("a").unwrap()];
        for refused in [slots.now("a"), slots.wait("a", LONG).await] {
            let e = refused.expect_err("at its cap");
            assert!(e.to_string().contains("ORDO_FN_PER_TENANT is 2;"), "{e}");
        }
        assert!(slots.now("b").is_ok(), "another tenant has room");
        // One no lower than the replica's limit is the replica's limit.
        let slots = Slots::new(1, Some(5));
        let _one = slots.now("a").unwrap();
        let e = slots.now("a").expect_err("full");
        assert_eq!(setting_of(&e), "ORDO_FN_PER_REPLICA");
    }

    #[tokio::test]
    async fn a_waiter_that_goes_away_loses_no_slot() {
        let slots = Slots::new(1, None);
        let held = slots.now("a").unwrap();
        let gone = waiting(&slots, "b");
        in_line(&slots, 1).await;
        gone.abort();
        assert!(gone.await.is_err());
        in_line(&slots, 0).await;
        drop(held);
        assert!(slots.now("c").is_ok());
        assert_eq!(slots.state().held, 0);
    }
}
