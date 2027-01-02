//! A database error is classified by its **type**, never by its words
//! (AGENTS.md rule 9, owner 2026-10-23; `docs/audit-service-interfaces.md`,
//! fix order step 1).
//!
//! `ordo_exec::PoolError` is the database's one typed error: `class()` says
//! busy, retryable, refused or broken, the narrower questions are methods on
//! it (`is_busy`, `is_lock_timeout`, `is_missing_table`,
//! `is_foreign_key_violation`, ...), and the driver error is its `source()`.
//! This scan reads every crate's non-test source and fails on code that
//! decides by matching an error's text instead: the server-busy words, a
//! SQLSTATE spelled in a string, or Postgres's English.
//!
//! The few places still allowed are listed by file with a count and a
//! reason. Each is a place a later fix-order step removes; the count stops
//! a second one joining it.

use std::path::{Path, PathBuf};

/// Built so this file never holds the needles it looks for.
fn needle(parts: &[&str]) -> String {
    parts.concat()
}

fn needles() -> Vec<String> {
    // The helper that reads the busy words.
    let mut out = vec![needle(&["carries_server", "_busy("])];
    // The busy words compared, however the constant is spelled.
    for constant in [
        "SATURATED_MESSAGE",
        "ordo_exec::SATURATED_MESSAGE",
        "SERVER_BUSY_MESSAGE",
        "ordo_api::SERVER_BUSY_MESSAGE",
    ] {
        for op in [
            ".contains(",
            ".starts_with(",
            ".ends_with(",
            ".strip_suffix(",
            "== ",
            "!= ",
        ] {
            out.push(needle(&[op, constant]));
        }
    }
    for method in ["contains", "starts_with", "ends_with"] {
        for words in [
            "server_busy",
            "does not exist",
            "violates foreign key",
            "foreign key",
            "violates",
            "violates unique",
            "violates check",
            "lock timeout",
            "could not serialize",
            "deadlock",
            "connection refused",
            "connection reset",
            "password authentication",
            "40001",
            "40P01",
            "55P03",
            "55p03",
            "57014",
            "42P01",
            "23503",
            "23505",
            "28P01",
            "28000",
        ] {
            out.push(needle(&[".", method, "(\"", words]));
        }
    }
    out
}

/// File (relative to `crates/`), needle fragment, how many times, and why.
const ALLOWED: &[(&str, &str, usize)] = &[
    // `with_password_hint` adds a remedy to a boot or log line and decides
    // nothing. One of the cases it hints on, the driver's "password
    // missing", has no SQLSTATE to read.
    ("ordo-host/src/runtime/custody.rs", "28P01", 1),
    ("ordo-host/src/runtime/custody.rs", "28000", 1),
];

fn sources() -> Vec<(String, String)> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut out = Vec::new();
    let mut stack: Vec<PathBuf> = std::fs::read_dir(&crates)
        .expect("crates/")
        .map(|e| e.expect("entry").path().join("src"))
        .filter(|p| p.is_dir())
        .collect();
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("dir") {
            let p = entry.expect("entry").path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "rs") {
                let rel = p
                    .strip_prefix(&crates)
                    .expect("under crates/")
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, std::fs::read_to_string(&p).expect("source")));
            }
        }
    }
    out.sort();
    assert!(
        out.len() > 200
            && out.iter().any(|(p, _)| p == "ordo-pool/src/pool_error.rs")
            && out.iter().any(|(p, _)| p == "ordo-api/src/error.rs"),
        "the scan is reading the wrong tree"
    );
    out
}

/// The source with its unit-test module cut off, and comments dropped: a
/// test may assert on what an error says, and prose may quote it.
fn code_lines(body: &str) -> Vec<&str> {
    let end = body.find("#[cfg(test)]\nmod ").unwrap_or(body.len());
    body[..end]
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect()
}

#[test]
fn no_database_error_is_classified_by_its_text() {
    let needles = needles();
    let mut wrong = Vec::new();
    let mut used: Vec<(String, String, usize)> = Vec::new();
    for (file, body) in sources() {
        for line in code_lines(&body) {
            for n in &needles {
                if !line.contains(n.as_str()) {
                    continue;
                }
                let allow = ALLOWED
                    .iter()
                    .find(|(f, frag, _)| *f == file && n.contains(frag));
                match allow {
                    Some((f, frag, _)) => {
                        match used
                            .iter_mut()
                            .find(|(uf, ufrag, _)| uf == f && ufrag == frag)
                        {
                            Some(u) => u.2 += 1,
                            None => used.push((f.to_string(), frag.to_string(), 1)),
                        }
                    }
                    None => wrong.push(format!("{file}: {}", line.trim())),
                }
            }
        }
    }
    for (f, frag, n) in &used {
        let (_, _, may) = ALLOWED
            .iter()
            .find(|(af, afrag, _)| af == f && afrag == frag)
            .expect("listed");
        if n > may {
            wrong.push(format!(
                "{f}: `{frag}` {n} times, {may} allowed; decide by the error's type"
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "a database error classified by its text; use `PoolError::class()` or an \
         `is_*` method on the type instead:\n{}",
        wrong.join("\n")
    );
}

/// The scan sees what it is for, and ignores tests and prose.
#[test]
fn the_scan_sees_a_text_match() {
    let needles = needles();
    let hits = |body: &str| {
        code_lines(body)
            .iter()
            .filter(|l| needles.iter().any(|n| l.contains(n.as_str())))
            .count()
    };
    let busy = needle(&["if ordo_api::carries_server", "_busy(&e.to_string()) {}"]);
    let missing = needle(&[
        "Err(e) if e.to_string().contains(\"does not",
        " exist\") => {}",
    ]);
    let words = needle(&["if why.ends_with(ordo_exec::SATURATED", "_MESSAGE) {}"]);
    assert_eq!(hits(&busy), 1);
    assert_eq!(hits(&missing), 1);
    assert_eq!(hits(&words), 1);
    assert_eq!(hits(&format!("// {missing}")), 0);
    assert_eq!(
        hits(&format!(
            "fn f() {{}}\n#[cfg(test)]\nmod tests {{\n{missing}\n}}"
        )),
        0
    );
}

/// The allowances shrink as the fix order lands: one that is no longer
/// used must be taken off the list, so it cannot be spent again later.
#[test]
fn every_allowance_is_still_used() {
    let needles = needles();
    let sources = sources();
    for (file, frag, _) in ALLOWED {
        let body = sources
            .iter()
            .find(|(p, _)| p == file)
            .map(|(_, b)| b.as_str())
            .unwrap_or_else(|| panic!("{file} is gone; take its allowance off the list"));
        let used = code_lines(body).iter().any(|l| {
            needles
                .iter()
                .any(|n| n.contains(frag) && l.contains(n.as_str()))
        });
        assert!(
            used,
            "{file} no longer matches `{frag}`; take it off the list"
        );
    }
}

/// The op handlers that once dropped a store error, or flattened it to text
/// for a `500`, keep it typed so its class decides the answer: a busy store
/// is `server_busy`, never `internal` or a bare `space_unavailable`.
#[test]
fn the_fixed_ops_keep_the_store_error_typed() {
    let dropped = needle(&["map_err(|", "_|"]);
    // What a dropped error may still be: a blocking task that did not come
    // back (no store error to keep), or a credential lookup whose failure is
    // deliberately not told apart.
    let not_a_store = ["recovery task failed", "store_config("];
    let flattened = needle(&["ExecError::internal(", "e.to_string()"]);
    let sources = sources();
    let body = |f: &str| {
        sources
            .iter()
            .find(|(p, _)| p == f)
            .map(|(_, b)| b.as_str())
            .unwrap_or_else(|| panic!("{f} is gone; move its check"))
    };
    let mut wrong = Vec::new();
    for file in [
        "ordo-host/src/bucket_ops.rs",
        "ordo-host/src/signin_ops/member_ops.rs",
        "ordo-host/src/signin_ops/identity_ops.rs",
    ] {
        for line in code_lines(body(file)) {
            if line.contains(&dropped) && !not_a_store.iter().any(|w| line.contains(w)) {
                wrong.push(format!("{file}: {}", line.trim()));
            }
        }
    }
    for line in code_lines(body("ordo-host/src/fn_runs.rs")) {
        if line.contains(&flattened) {
            wrong.push(format!("ordo-host/src/fn_runs.rs: {}", line.trim()));
        }
    }
    assert!(
        wrong.is_empty(),
        "a store error dropped or flattened to text on its way to the answer; \
         keep it and answer by its class (`ExecError::of_fault(e.class(), ..)`, \
         `op_store_unavailable`):\n{}",
        wrong.join("\n")
    );
}

/// The apply and the promotion answer a busy database `server_busy`
/// (owner, 2026-12-05): a store error that still has its class goes through
/// `ApplyRefused::from_fault`, never `Internal(e.to_string())`.
#[test]
fn the_apply_keeps_the_store_class() {
    let flattened = [
        needle(&["ApplyRefused::Internal(", "e.to_string())"]),
        needle(&["ApplyRefused::Internal(", "format!(\"registry tables"]),
        needle(&["ApplyRefused::Internal(", "other.to_string())"]),
    ];
    let sources = sources();
    let mut wrong = Vec::new();
    for file in [
        "ordo-host/src/evolution_ops/apply_op.rs",
        "ordo-host/src/evolution_ops/promotion_ops.rs",
        "ordo-evolution/src/promotion.rs",
    ] {
        let body = sources
            .iter()
            .find(|(p, _)| p == file)
            .map(|(_, b)| b.as_str())
            .unwrap_or_else(|| panic!("{file} is gone; move its check"));
        for line in code_lines(body) {
            if flattened.iter().any(|n| line.contains(n.as_str())) {
                wrong.push(format!("{file}: {}", line.trim()));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "a store error flattened to text in the apply; use \
         `ApplyRefused::from_fault(e.class(), e)`:\n{}",
        wrong.join("\n")
    );
}

/// The tenant lifecycle's two reads that flattened a store error to text
/// keep its class: the pin read in provisioning hands the pool's own error
/// on, and the release read keeps the error it stopped on beside its words.
#[test]
fn the_tenant_reads_keep_the_store_class() {
    let sources = sources();
    let body = |f: &str| {
        sources
            .iter()
            .find(|(p, _)| p == f)
            .map(|(_, b)| b.as_str())
            .unwrap_or_else(|| panic!("{f} is gone; move its check"))
    };
    // The file, what must not appear, what must.
    let checks = [
        (
            "ordo-host/src/tenant_ops/provision.rs",
            needle(&["Target(PoolError::db(", "e.to_string()))"]),
            needle(&[
                "VersionRefusal::Store(e)) => ",
                "return Err(ProvisionRefusal::Target(e))",
            ]),
        ),
        (
            "ordo-host/src/tenant_ops/release_ops.rs",
            needle(&["out.map_err(", "unavailable)"]),
            needle(&["unavailable(ordo_exec::ExecFail::", "of_write(&e))"]),
        ),
    ];
    let mut wrong = Vec::new();
    for (file, flattened, typed) in &checks {
        let lines = code_lines(body(file));
        for line in &lines {
            if line.contains(flattened.as_str()) {
                wrong.push(format!("{file}: {}", line.trim()));
            }
        }
        if !lines.iter().any(|l| l.contains(typed.as_str())) {
            wrong.push(format!(
                "{file}: no longer answers by the store error's class"
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "a store error flattened to text on its way to the answer; keep it and \
         answer by its class (`ExecError::of_fault(e.class(), ..)`):\n{}",
        wrong.join("\n")
    );
}

/// The write path keeps a store error typed from the database client to
/// the edge (owner, 2026-12-05, `rule-9-the-database-error-loses` ask 1).
/// A statement's failure is a `WriteFail::Store` holding the pool's own
/// error, the executor takes it back out by type, and the door answers it
/// through `ordo_exec::pool_refusal`. What this catches coming back: a
/// connection that hands the protocol text, a closure whose error is text,
/// the busy words rebuilt by hand, a release read that keeps the class in
/// a side slot, and the door reading a database error's class from words.
#[test]
fn the_write_path_keeps_the_store_error_typed() {
    let sources = sources();
    let body = |f: &str| {
        sources
            .iter()
            .find(|(p, _)| p == f)
            .map(|(_, b)| b.as_str())
            .unwrap_or_else(|| panic!("{f} is gone; move its check"))
    };
    let mut wrong = Vec::new();
    // Anywhere: a connection the protocol writes through answers text, or
    // the busy words built by hand.
    let anywhere = [
        needle(&[
            "fn rows(&self, sql: &str) -> Result<Vec<Vec<Option<String>>>, ",
            "String>",
        ]),
        needle(&["format!(\"server_", "busy: {"]),
    ];
    for (file, src) in &sources {
        for line in code_lines(src) {
            if anywhere.iter().any(|n| line.contains(n.as_str())) {
                wrong.push(format!("{file}: {}", line.trim()));
            }
        }
    }
    // The file, and what must not appear in it.
    let flattened = [
        // The protocol's work, or its failure, as text.
        (
            "ordo-exec/src/lib.rs",
            needle(&["-> Result<serde_json::Value, ", "String>"]),
        ),
        (
            "ordo-exec/src/lib.rs",
            needle(&["Err(ExecFail::Compile(", "e))"]),
        ),
        (
            "ordo-host/src/signin_ops/profile_ops.rs",
            needle(&[") -> Result<Value, ", "String>"]),
        ),
        // The class kept beside the words instead of in the error.
        (
            "ordo-host/src/tenant_ops/release_ops.rs",
            needle(&["Cell<Option<", "PoolError>>"]),
        ),
        (
            "ordo-host/src/tenant_ops/release_ops.rs",
            needle(&["-> Result<Value, ", "String>"]),
        ),
        // The door reading a database failure's class from its words.
        (
            "ordo-host/src/executor.rs",
            needle(&["classify(e.to_", "string())"]),
        ),
    ];
    for (file, n) in &flattened {
        if code_lines(body(file))
            .iter()
            .any(|l| l.contains(n.as_str()))
        {
            wrong.push(format!("{file}: `{n}`"));
        }
    }
    // The door answers a database failure by its variant, on reads and
    // on writes.
    let typed = needle(&["ordo_exec::pool_", "refusal(p)"]);
    let uses = code_lines(body("ordo-host/src/executor.rs"))
        .iter()
        .filter(|l| l.contains(typed.as_str()))
        .count();
    if uses < 2 {
        wrong.push(format!(
            "ordo-host/src/executor.rs: `{typed}` {uses} times; the read and the write answer by it"
        ));
    }
    assert!(
        wrong.is_empty(),
        "a store error flattened to text on the write path; carry it as \
         `WriteFail::Store(ordo_exec::store_fault(e))` and answer it with \
         `ordo_exec::pool_refusal`:\n{}",
        wrong.join("\n")
    );
}

/// The evolution's store refusals keep the class (owner, 2026-12-05,
/// `rule-9-the-database-error-loses` ask 1): `EvolveRefusal::Store`,
/// `NotHeld::Unread` and `NameRefusal::Registry` hold a `StoreFault`, built
/// from the pool's error (`ordo_exec::store_fault`, `store_fault_in`), so a
/// busy database is `server_busy` and not `space_unavailable` or
/// `internal`. And no owned string passes for a fault: `ordo_fault` has no
/// `impl Faulty for String`, which let a flattened error through as broken.
#[test]
fn the_evolution_keeps_the_store_class() {
    let flattened = [
        needle(&["EvolveRefusal::Store(", "e.to_string())"]),
        needle(&["EvolveRefusal::Store(format!(\"reading", " the live schema"]),
        needle(&["NotHeld::Unread(", "e.to_string())"]),
        needle(&["NameRefusal::Registry(", "e.to_string())"]),
        needle(&["impl Faulty for ", "String"]),
        needle(&["impl ordo_fault::Faulty for ", "String"]),
    ];
    let mut wrong = Vec::new();
    for (file, src) in sources() {
        for line in code_lines(&src) {
            if flattened.iter().any(|n| line.contains(n.as_str())) {
                wrong.push(format!("{file}: {}", line.trim()));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "a store error flattened to text in the evolution; keep it as a \
         `StoreFault` (`ordo_exec::store_fault(e)`, `store_fault_in(\"what\", e)`):\n{}",
        wrong.join("\n")
    );
}

/// The store sites typed in the rule 9 cleanup stay typed (owner,
/// 2026-10-23, AGENTS.md rule 9): in these files no error is turned to
/// text with `map_err(|e| e.to_string())`, and the grant registry's words
/// are not rebuilt around a flattened error. Across ordo-host, ordo-signin,
/// ordo-evolution and ordo-peer the flattening left only shrinks: each
/// remaining one is a worker's or the boot's log line, a CLI path, or not a
/// store's error at all.
#[test]
fn the_typed_store_sites_stay_typed() {
    let flattened = needle(&["map_err(|e| e.", "to_string())"]);
    let registry = needle(&["format!(\"the grant registry: ", "{e}\")"]);
    let typed = [
        "ordo-evolution/src/schema_apply/planning.rs",
        "ordo-evolution/src/schema_apply/steps.rs",
        "ordo-evolution/src/schema_apply/execution.rs",
        "ordo-evolution/src/schema_apply/conversions.rs",
        "ordo-evolution/src/grant_kills.rs",
        "ordo-evolution/src/grant_names.rs",
        "ordo-evolution/src/tenant_erased.rs",
        "ordo-evolution/src/dual_writes.rs",
        "ordo-host/src/directory.rs",
        "ordo-host/src/share_accept.rs",
        "ordo-host/src/functions.rs",
        "ordo-host/src/workers.rs",
        "ordo-host/src/tenant_ops/create.rs",
        "ordo-peer/src/peer_watch.rs",
        "ordo-signin/src/recovery.rs",
        "ordo-host/src/peer_door.rs",
        "ordo-host/src/signin_ops/consent.rs",
        "ordo-signin/src/session_policy.rs",
        "ordo-signin/src/tenant_origins.rs",
    ];
    // What is left, by file, and why. A count may only go down, and a file
    // whose count reaches 0 comes off the list.
    const LEFT: &[(&str, usize, &str)] = &[
        // Not a store's error.
        (
            "ordo-evolution/src/rollout_strategies.rs",
            2,
            "a mail address and job, not a store",
        ),
        (
            "ordo-evolution/src/schema_apply/program.rs",
            1,
            "a peer resolve, not a store",
        ),
        (
            "ordo-host/src/evolution_ops/promotion_ops.rs",
            1,
            "a stored code map's parse, not a store",
        ),
        ("ordo-host/src/routines.rs", 1, "a mail job, not a store"),
        (
            "ordo-host/src/runtime/assemble.rs",
            1,
            "a file read at boot, not a store",
        ),
        (
            "ordo-host/src/runtime/config.rs",
            2,
            "file reads at boot, not a store",
        ),
        (
            "ordo-peer/src/peer_client.rs",
            1,
            "a key derivation, not a store",
        ),
        (
            "ordo-signin/src/tenant_providers.rs",
            4,
            "a connection's checks and build, not a store",
        ),
        // A store's error that refuses the boot or a CLI command in words.
        (
            "ordo-host/src/supervisor.rs",
            3,
            "the schedule seed at start refuses the boot",
        ),
        (
            "ordo-signin/src/federation.rs",
            3,
            "the fingerprint check refuses the boot",
        ),
        (
            "ordo-host/src/tenant_ops/release_check.rs",
            1,
            "the CLI override prints it",
        ),
        // A store's error only logged, through text by design: the access
        // rebuild answers its space `server_busy` whatever the class.
        (
            "ordo-host/src/runtime/door.rs",
            1,
            "the access rebuild hook; callers test is_ok or log",
        ),
    ];
    let sources = sources();
    let mut wrong = Vec::new();
    let mut left: Vec<(&str, usize)> = Vec::new();
    for (file, src) in &sources {
        let in_scope = [
            "ordo-host/",
            "ordo-signin/",
            "ordo-evolution/",
            "ordo-peer/",
        ]
        .iter()
        .any(|c| file.starts_with(c));
        for line in code_lines(src) {
            let hit = line.contains(flattened.as_str());
            if in_scope && hit {
                match left.iter_mut().find(|(f, _)| f == file) {
                    Some(l) => l.1 += 1,
                    None => left.push((file.as_str(), 1)),
                }
            }
            if typed.contains(&file.as_str()) && (hit || line.contains(registry.as_str())) {
                wrong.push(format!("{file}: {}", line.trim()));
            }
        }
    }
    for file in typed {
        assert!(
            sources.iter().any(|(p, _)| p == file),
            "{file} is gone; move its check"
        );
    }
    assert!(
        wrong.is_empty(),
        "a store error flattened to text where it was typed; keep it as a \
         `StoreFault` (`ordo_exec::store_fault(e)`) or `SchemaFail`:\n{}",
        wrong.join("\n")
    );
    let mut over = Vec::new();
    for (file, n) in &left {
        let may = LEFT
            .iter()
            .find(|(f, _, _)| f == file)
            .map_or(0, |(_, may, _)| *may);
        if *n > may {
            over.push(format!("{file}: {n}, {may} allowed"));
        }
    }
    for (file, may, _) in LEFT {
        let n = left.iter().find(|(f, _)| f == file).map_or(0, |(_, n)| *n);
        if n < *may {
            over.push(format!("{file}: {n}, {may} listed; lower its count to {n}"));
        }
    }
    assert!(
        over.is_empty(),
        "errors flattened to text in ordo-host, ordo-signin, ordo-evolution and ordo-peer \
         differ from the list; type a new one by its store (`StoreFault`):\n{}",
        over.join("\n")
    );
}

/// An op's error built around a lower failure's text says whose words they
/// are (owner, 2027-01-02): `ExecError::of_store(&e, ..)`, or
/// `.with_words(..)`, so the one strip at the edge
/// (`ordo_api::error::caller_safe`) decides and never guesses. Read over the
/// crates whose code answers ops; what is left is listed with its reason, and
/// only shrinks.
#[test]
fn an_op_error_that_quotes_a_failure_says_whose_words() {
    const LEFT: &[(&str, usize, &str)] = &[
        (
            "ordo-host/src/bucket_ops.rs",
            4,
            "the caller's own endpoint, prefix and target; a probe's closed answer",
        ),
        (
            "ordo-host/src/evolution_ops/deploy_ops.rs",
            2,
            "a program's parse, for the deployment owner",
        ),
        (
            "ordo-host/src/tenant_ops/exit_ops.rs",
            3,
            "a program's compile errors",
        ),
        (
            "ordo-signin/src/contact_email.rs",
            1,
            "a setting's own sentence",
        ),
        (
            "ordo-secstream/src/attest_ops.rs",
            6,
            "a setting's parse, a confirmation's sentence",
        ),
        (
            "ordo-peer/src/grant_keys.rs",
            1,
            "its store case is marked above it",
        ),
        (
            "ordo-evolution/src/evolve.rs",
            1,
            "the deployment owner's op",
        ),
    ];
    let mut wrong = Vec::new();
    let mut met = 0;
    for (file, body) in sources() {
        let answers_ops = [
            "ordo-host/",
            "ordo-signin/",
            "ordo-secstream/",
            "ordo-peer/",
            "ordo-evolution/",
        ];
        if !answers_ops.iter().any(|c| file.starts_with(c)) {
            continue;
        }
        let found = unmarked(&code_lines(&body).join("\n"));
        let may = LEFT.iter().find(|(f, _, _)| *f == file).map_or(0, |l| l.1);
        met += usize::from(may > 0);
        if found.len() != may {
            wrong.push(format!(
                "{file}: {} found, {may} listed: {found:#?}",
                found.len()
            ));
        }
    }
    assert_eq!(
        met,
        LEFT.len(),
        "a listed file is gone; take it off the list"
    );
    assert!(
        wrong.is_empty(),
        "an op's error quotes a failure without saying whose words they are; use \
         `ExecError::of_store(&e, code, text)` or `.with_words(..)`:\n{}",
        wrong.join("\n")
    );
}

/// Each `ExecError::{new, internal, of_fault}(..)` whose arguments quote a
/// caught error and that no `.with_words(` follows.
fn unmarked(code: &str) -> Vec<String> {
    let mut out = Vec::new();
    for call in ["new(", "internal(", "of_fault("] {
        let call = format!("ExecError::{call}");
        for (at, _) in code.match_indices(&call) {
            let from = at + call.len();
            let mut depth = 1usize;
            let Some(len) = code[from..].find(|c| {
                match c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                depth == 0
            }) else {
                continue;
            };
            let args = &code[from..from + len];
            let quotes = [
                "{e}",
                "{err}",
                "(e.to_string()",
                " e.to_string()",
                "err.to_string()",
            ]
            .iter()
            .any(|q| args.contains(q))
                || args.starts_with("e.to_string()");
            let marked = code[from + len + 1..]
                .trim_start()
                .starts_with(".with_words(");
            if quotes && !marked {
                out.push(args.split_whitespace().collect::<Vec<_>>().join(" "));
            }
        }
    }
    out
}

#[test]
fn the_scan_sees_an_unmarked_quote() {
    let hit = needle(&["ExecError::", "internal(format!(\"x: {e}\"))"]);
    assert_eq!(unmarked(&hit).len(), 1);
    assert_eq!(unmarked(&format!("{hit}\n    .with_words(w)")).len(), 0);
    assert_eq!(
        unmarked(&needle(&["ExecError::", "internal(\"x\")"])).len(),
        0
    );
}
