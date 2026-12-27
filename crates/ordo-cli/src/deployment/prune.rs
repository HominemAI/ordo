//! `ordo prune`.

use super::checkpoint_keys::{now, verifier};
use super::connect::connect;
use super::flags::Flags;
use super::outcome::Outcome;
use ordo_commandlog::SpaceId;

// ── prune ────────────────────────────────────────────────────────────────

/// `ordo prune` — cut a space's chain back to its floor, or show where the
/// floor is and what is holding it.
///
/// # `--dry-run` is not a courtesy, it is the normal reading
///
/// This is the only command in the tool that **destroys audit evidence**, so
/// the useful mode is the one that answers "where would you cut, and who is
/// stopping you". `ordo_exec::prune::floor` computes that without touching
/// anything, and the report names the holder — a deployment owner told only that
/// the log is not shrinking cannot act, and the report that names
/// `routine:digest` at position 4,102 is the one that gets fixed.
///
/// # The verifying key is required, and there is no default
///
/// A prune must verify the checkpoint it is cutting to and the prefix it is
/// about to remove. Both need the key, so an unset key is a refusal rather
/// than a prune that skips the checks — which would be a prune with its two
/// safety properties silently off. `--dry-run` does not need it, and does
/// not ask for it.
///
/// # The policy comes from `LogPolicy::DEFAULT`, and that is a stated gap
///
/// `policy commandlog { … }` is a declaration form and parsing it out of
/// `.ordo` source is not built. Until it is, this command uses the
/// specification's own defaults and prints them, so a deployment owner can see the
/// horizon that produced the floor rather than assume theirs was read.
pub(super) async fn prune(flags: Flags) -> Outcome {
    if let Err(e) = flags.only(&["--space", "--db", "--key-id", "--public-key", "--dry-run"]) {
        return Outcome::usage(e);
    }
    let space = match flags.require("--space") {
        Ok(s) => SpaceId(s.to_string()),
        Err(e) => return Outcome::usage(e),
    };
    let verifier = match verifier(&flags) {
        Ok(v) => v,
        Err(e) => return Outcome::usage(e),
    };
    let policy = ordo_exec::cadence::LogPolicy::DEFAULT;
    let pool = match connect(&flags).await {
        Ok(p) => p,
        Err(o) => return o,
    };
    if let Err(e) = ordo_exec::prune::ensure_tables(&pool).await {
        return Outcome::failed(format!("consumer table: {e}\n"));
    }

    if flags.has("--dry-run") {
        return match ordo_exec::prune::floor(&pool, &space, &policy, now().0).await {
            Ok(f) => Outcome::ok(floor_report(&f, &policy)),
            Err(e) => Outcome::failed(format!("space   {space}\ndatabase: {e}\n")),
        };
    }
    let Some(verifier) = verifier else {
        return Outcome::usage(
            "`--key-id` and `--public-key` are required to prune: the cut point's signature \
             and the prefix about to be destroyed are both checked, and a prune that skipped \
             them would be a prune with both of its safety properties off. \
             `--dry-run` needs no key."
                .into(),
        );
    };
    match ordo_exec::prune::prune(&pool, &space, &verifier, &policy, now().0).await {
        Ok(ordo_exec::prune::Pruned::Removed {
            floor,
            entries,
            payloads,
            verifiable_from,
        }) => Outcome::ok(format!(
            "{}PRUNED  {entries} entr{} and {payloads} sealed payload{} below position {}\n\
             clients recomputation now starts at {verifiable_from} \
             (served as `x-ordo-verifiable-from`)\n",
            floor_report(&floor, &policy),
            if entries == 1 { "y" } else { "ies" },
            if payloads == 1 { "" } else { "s" },
            floor.position,
        )),
        Ok(ordo_exec::prune::Pruned::NothingToPrune { floor, reason }) => Outcome::ok(format!(
            "{}UNCHANGED  {reason}\n",
            floor_report(&floor, &policy)
        )),
        Err(e) => Outcome::failed(format!("space   {space}\nREFUSED {e}\n")),
    }
}

/// The floor, its holder, and every mirror that stopped holding it.
///
/// Evictions are printed whether or not anything was pruned, because an
/// eviction is a deployment owner alert in its own right: a mirror that stalled
/// past `consumerStall` stopped protecting its own cursor, and the deployment owner
/// finds that out here or not at all.
fn floor_report(f: &ordo_exec::prune::Floor, policy: &ordo_exec::cadence::LogPolicy) -> String {
    let mut out = format!(
        "space   {}\npolicy  undoHorizon {}d · consumerStall {}d (defaults: `policy commandlog` \
         is not yet parsed from source)\nretained from {}\nhorizon at position {}\n\
         bound   {} — held by {}\n",
        f.space,
        policy.undo_horizon.as_secs() / 86_400,
        policy.consumer_stall.as_secs() / 86_400,
        f.first_stored,
        f.horizon_position,
        f.live_bound,
        f.holder,
    );
    match &f.anchor {
        Some(cp) => out.push_str(&format!(
            "floor   {} — the checkpoint at or below the bound, signed by {}\n",
            cp.upto, cp.key_id
        )),
        None => out.push_str(
            "floor   none — no checkpoint sits at or below the bound, and a checkpoint is the \
             only legal cut point\n",
        ),
    }
    for e in &f.evicted {
        out.push_str(&format!(
            "EVICTED mirror `{}` at position {} — idle {}s, past consumerStall. It no longer \
             holds the floor; re-registering it will not recover what is pruned.\n",
            e.name, e.position, e.idle_for
        ));
    }
    out
}
