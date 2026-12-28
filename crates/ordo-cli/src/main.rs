use std::path::Path;
use std::process::exit;

use ordo_cli::commands::{self, Runs, USAGE};
use ordo_cli::Sources;

fn usage() -> ! {
    eprint!("{USAGE}");
    exit(2);
}

/// A compiler command's path. A word that starts with `-` is a flag in the
/// wrong place or a flag that does not exist, never a file to open.
fn not_a_flag<'a>(cmd: &str, path: &'a str) -> &'a str {
    if path.starts_with('-') {
        eprintln!(
            "ordo {cmd}: `{path}` is not a file or directory. The path comes before the flags; \
             `ordo {cmd} --help` lists them"
        );
        exit(2);
    }
    path
}

/// `--out <dir>`, wherever it appears in the trailing arguments.
fn out_dir(rest: &[String]) -> Option<String> {
    let i = rest.iter().position(|a| a == "--out")?;
    match rest.get(i + 1) {
        Some(dir) => Some(dir.clone()),
        None => {
            eprintln!("--out needs a directory");
            exit(2);
        }
    }
}

/// `<flag> <value>`, wherever it appears in the trailing arguments.
fn flag_value(rest: &[String], flag: &str) -> Option<String> {
    let i = rest.iter().position(|a| a == flag)?;
    match rest.get(i + 1) {
        Some(v) => Some(v.clone()),
        None => {
            eprintln!("{flag} needs a value");
            exit(2);
        }
    }
}

/// The first argument that is neither a flag nor the value of one of
/// `valued`.
fn positional(rest: &[String], valued: &[&str]) -> Option<String> {
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        if valued.contains(&a.as_str()) {
            it.next();
        } else if !a.starts_with("--") {
            return Some(a.clone());
        }
    }
    None
}

/// `ordo dev --gen <command>` (D4): the generator seam, not the generator.
fn gen_command(rest: &[String]) -> Option<String> {
    let i = rest.iter().position(|a| a == "--gen")?;
    match rest.get(i + 1) {
        Some(cmd) => Some(cmd.clone()),
        None => {
            eprintln!("--gen needs a command");
            exit(2);
        }
    }
}

fn main() {
    // The settings the language layer is given, before anything compiles.
    ordo_host::settings_declared::install_language_settings();
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Help is answered first, before a path, a setting or a database is read.
    match commands::help_asked(&args) {
        Some(Ok(text)) => {
            // A reader that closes early (`| head`) is not an error.
            let _ = std::io::Write::write_all(&mut std::io::stdout(), text.as_bytes());
            exit(0);
        }
        Some(Err(e)) => {
            eprintln!("{e}");
            exit(2);
        }
        None => {}
    }
    let Some((cmd, rest)) = args.split_first() else {
        usage()
    };
    let Some(runs) = commands::runs(cmd) else {
        usage()
    };

    // The deployment commands take flags rather than a bare path, so they are
    // dispatched before the source-loading the compiler commands share.
    if runs == Runs::Deployment {
        let out = ordo_cli::deployment::run(cmd, rest);
        if out.code == 0 {
            print!("{}", out.report);
        } else {
            eprint!("{}", out.report);
        }
        exit(out.code);
    }

    // `ordo login`, `logout`, `whoami`, `people`: deployment people at the
    // identity service (`plan-identity-service.md` 5.5 to 5.7).
    if runs == Runs::SignIn {
        let out = ordo_cli::signin::run(cmd, rest);
        if out.code == 0 {
            print!("{}", out.report);
        } else {
            eprint!("{}", out.report);
        }
        exit(out.code);
    }

    // `ordo console recover`: the console's lockout failsafe
    // (`plan-console.md` 5.3 item 7). Run inside the image.
    if runs == Runs::Console {
        let (code, report) = ordo_console::recover::run_cli(rest);
        if code == 0 {
            print!("{report}");
        } else {
            eprint!("{report}");
        }
        exit(code);
    }

    // `plan --against <db>` is a DEPLOYMENT command wearing `plan`'s name,
    // and that is deliberate: §9's engine is `plan` then `apply`, and an
    // deployment owner asking "what will this deploy do to my database" should not
    // have to learn a second verb to ask it. It dispatches before the
    // source-loading path because it needs flags, a database and a runtime.
    if cmd == "plan" && rest.iter().any(|a| a == "--against" || a == "--host") {
        let out = ordo_cli::deployment::run("plan", rest);
        if out.code == 0 {
            print!("{}", out.report);
        } else {
            eprint!("{}", out.report);
        }
        exit(out.code);
    }

    // `ordo dev <dir>` — the sub-second hot loop (`plan-dev-loop.md`).
    // Dispatched before the source-loading path below because it does its
    // own reading, over and over, rather than once.
    if cmd == "dev" {
        let [path, flags @ ..] = rest else { usage() };
        let opts = ordo_cli::dev::DevOptions {
            fresh: flags.iter().any(|a| a == "--fresh"),
            out: out_dir(flags).map(std::path::PathBuf::from),
            gen: gen_command(flags),
        };
        if let Err(e) = ordo_cli::dev::run(Path::new(not_a_flag(cmd, path)), opts) {
            eprintln!("ordo dev: {e}");
            exit(1);
        }
        exit(0);
    }

    // `ordo ops <dir> [query]`: the derived lookup of what an app may call.
    if cmd == "ops" {
        let [path, flags @ ..] = rest else { usage() };
        let path = not_a_flag(cmd, path);
        let query = ordo_cli::ops::Query {
            text: positional(flags, &["--entity", "--file"]),
            entity: flag_value(flags, "--entity"),
            file: flag_value(flags, "--file"),
        };
        let src = match Sources::read(Path::new(path)) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("{e}");
                exit(1);
            }
        };
        let (code, out, err) = ordo_cli::ops::run(&src, &query, path);
        print!("{out}");
        eprint!("{err}");
        exit(code);
    }

    // `ordo fix <dir> [--write]`: rewrite a source to the current language
    // edition (`plan-versions.md` §2.8). No door and no database.
    if cmd == "fix" {
        if let Some(f) = rest.iter().find(|a| a.starts_with("--") && *a != "--write") {
            eprintln!("ordo fix: unknown flag `{f}`; the one flag is `--write`");
            exit(2);
        }
        let path = positional(rest, &[]).unwrap_or_else(|| usage());
        let out = ordo_cli::fix::run(Path::new(&path), rest.iter().any(|a| a == "--write"));
        if out.code == 0 {
            print!("{}", out.report);
        } else {
            eprint!("{}", out.report);
        }
        exit(out.code);
    }

    // `ordo skill install [<dir>]`: the agent skill this binary carries.
    if cmd == "skill" {
        let [sub, flags @ ..] = rest else { usage() };
        if sub != "install" {
            eprintln!("`ordo skill {sub}`: the only subcommand is `install`");
            exit(2);
        }
        let dir = positional(flags, &[]).unwrap_or_else(|| ".".to_string());
        let force = flags.iter().any(|a| a == "--force");
        match ordo_cli::skill::install(Path::new(&dir), force) {
            Ok(report) => print!("{report}"),
            Err(e) => {
                eprintln!("{e}");
                exit(1);
            }
        }
        exit(0);
    }

    // `gen` takes a backend name before its path, because there will be more
    // than one backend (`tooling-and-embedding-plan.md` §B6 sequences Python,
    // Go and Java behind TypeScript) and a flagless `ordo gen <dir>` would
    // have to grow one later, breaking every script that had learned it.
    let (cmd, rest) = if cmd == "gen" {
        let [backend, rest @ ..] = rest else { usage() };
        if backend != "ts" {
            eprintln!(
                "`ordo gen {backend}` — the only backend is `ts`. Python, Go and \
                 Java are planned (tooling-and-embedding-plan.md §B6) and each is \
                 a pure consumer of the same descriptor; none is built."
            );
            exit(2);
        }
        (&"gen ts".to_string(), rest)
    } else {
        (cmd, rest)
    };

    let [path, rest @ ..] = rest else { usage() };
    let path = not_a_flag(cmd, path);
    let src = match Sources::read(Path::new(path)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            exit(1);
        }
    };
    let out_root = out_dir(rest).unwrap_or_else(|| ".".to_string());
    let result = match cmd.as_str() {
        "check" => ordo_cli::check_sources(&src),
        "plan" => ordo_cli::plan_artifact(&src, rest.first().map(|s| s.as_str())),
        "interface" => ordo_cli::interface_json(&src),
        "gen ts" => match flag_value(rest, "--app") {
            Some(app) => ordo_cli::generate_app(&src, path, Path::new(&app)),
            None => ordo_cli::generate_ts(&src, Path::new(&out_root)),
        },
        _ => usage(),
    };
    let out = match result {
        Ok(out) => out,
        Err(e) => {
            eprintln!("{e}");
            exit(1);
        }
    };

    // `--out <dir>` writes the file `tooling-and-embedding-plan.md` §A1 names
    // (`out/interface.json`), rather than asking every build script to
    // redirect stdout and get the filename right. Stdout stays the default,
    // because that is what every other compiler command here does.
    if cmd == "interface" {
        if let Some(dir) = out_dir(rest) {
            let path = Path::new(&dir).join("interface.json");
            if let Err(e) = std::fs::create_dir_all(dir).and_then(|()| std::fs::write(&path, &out))
            {
                eprintln!("{}: {e}", path.display());
                exit(1);
            }
            println!("{}", path.display());
            return;
        }
    }
    print!("{out}");
    if cmd == "plan" {
        // On stderr, so the artifact on stdout stays byte-stable JSON.
        for n in ordo_cli::plan_notes(&src) {
            eprintln!("{n}");
        }
    }
    if cmd == "check" {
        // On stderr, beside the refusals, so the report on stdout stays the
        // program's shape. A warning never changes the exit code.
        for w in ordo_cli::check_warnings(&src) {
            eprintln!("{w}");
        }
        exit(check_exit(&src, &expected_failures(rest)));
    }
}

/// `--expect-fail <op>`, repeatable: an op the caller knows does not compile
/// yet, such as one waiting on an unbuilt feature. Named one at a time so the
/// allowance is greppable, and it fails the check once the op compiles, so it
/// cannot outlive its reason.
fn expected_failures(rest: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        if a == "--expect-fail" {
            match it.next() {
                Some(op) => out.push(op.clone()),
                None => {
                    eprintln!("--expect-fail needs an op name");
                    exit(2);
                }
            }
        }
    }
    out
}

/// `ordo check`'s exit code (reported fix 25p): 1 when an op does not compile
/// and was not expected to fail, or was expected to fail and now compiles.
fn check_exit(src: &Sources, expected: &[String]) -> i32 {
    let failed = match ordo_cli::uncompiled_ops(src) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let mut code = 0;
    for (op, why) in &failed {
        if !expected.contains(op) {
            eprintln!("ordo check: `{op}` does not compile [{why}]");
            code = 1;
        }
    }
    for op in expected {
        if !failed.iter().any(|(f, _)| f == op) {
            eprintln!(
                "ordo check: `{op}` was expected to fail and did not: it compiles, or no op \
                 by that name is in this program; drop --expect-fail {op}"
            );
            code = 1;
        }
    }
    code
}
