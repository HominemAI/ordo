use ordo_schema::Schema;
use std::collections::BTreeMap;

// ── the program ─────────────────────────────────────────────────────────

/// A compiled program, in the four forms an apply needs.
#[derive(Debug, Clone)]
pub struct Program {
    pub schema: Schema,
    /// The byte-stable artifact document.
    pub doc: serde_json::Value,
    pub ddl: String,
    /// The name this program is stored and served under. Compiled, it is
    /// the declared version, or for a program that declares none the
    /// 16-hex digest of what it compiles to. An apply settles it with
    /// [`name_version`](super::name_version), which may answer a stored name.
    pub version: String,
    /// The `@` version the source declares, if any.
    pub declared: Option<String>,
    /// `ordo_plan::artifact::source_identity`: a fingerprint of what the
    /// developer wrote. A check, not a name.
    pub source_id: String,
    /// `ordo_plan::artifact::build_identity`: what this release built.
    pub build_id: String,
    pub source: String,
}

impl Program {
    /// Compile one program text through the same pipeline the load gate
    /// uses (`ordo_conformance::Fixture::from_source`), so what is planned
    /// against a database is what a node would load.
    pub fn compile(source: &str) -> Result<Program, String> {
        let mut fixture = ordo_conformance::Fixture::from_source(source, "")?;
        let doc = ordo_plan::artifact::program_artifact(&fixture.schema, &fixture.registry)
            .map_err(|e| format!("artifact: {e}"))?;
        let ddl = ordo_schema::ddl_for(&fixture.schema).map_err(|e| format!("ddl: {e}"))?;
        // Each external's schema from its setting, after the artifact is
        // taken: the artifact and its identity carry what the file wrote,
        // the same in every environment. The check and the apply then read
        // the schema this environment names.
        ordo_exec::peer::resolve(&mut fixture.schema, &ordo_exec::schema_from_env())
            .map_err(|e| e.to_string())?;
        Ok(Program::assemble(
            fixture.schema,
            doc,
            ddl,
            source.to_string(),
        ))
    }

    /// A program from its compiled parts, with both identities taken and
    /// the version named by the source identity.
    pub fn assemble(
        schema: Schema,
        doc: serde_json::Value,
        ddl: String,
        source: String,
    ) -> Program {
        let mut p = Program {
            schema,
            doc,
            ddl,
            version: String::new(),
            declared: None,
            source_id: String::new(),
            build_id: String::new(),
            source,
        };
        p.identify();
        p
    }

    fn identify(&mut self) {
        use ordo_plan::artifact as a;
        self.source_id = a::source_identity(
            &self.source,
            ordo_plan::edition::of_source(&self.source),
            &a::code_hashes(&self.doc),
        );
        self.build_id = a::build_identity(&self.doc, &self.ddl, a::ORDO_RELEASE);
        self.declared = a::declared_version(&self.source);
        self.version = match &self.declared {
            Some(d) => d.clone(),
            None => a::program_version(&self.doc, &self.ddl),
        };
    }

    /// Fills in each function's `code_hash` from `hashes` (code path to
    /// hash) and takes the identities again, so a change to a function's
    /// code alone is a new version (`plan-backend-functions.md` §4.3). A
    /// program with no functions is unchanged.
    pub fn bind_code(&mut self, hashes: &BTreeMap<String, String>) -> Result<(), String> {
        if self.schema.functions.is_empty() {
            return Ok(());
        }
        ordo_plan::artifact::bind_function_code(&mut self.doc, hashes)?;
        self.identify();
        Ok(())
    }

    /// The program a stored artifact holds: its source compiled, with each
    /// function's code hash read back from the stored document, under the
    /// name it was stored under. Compiling the source alone loses the
    /// hashes, and with them the identity.
    pub fn from_artifact(a: &crate::versions::Artifact) -> Result<Program, String> {
        let mut program = Program::compile(&a.source)?;
        if !program.schema.functions.is_empty() {
            let stored: serde_json::Value = serde_json::from_str(&a.artifact)
                .map_err(|e| format!("the stored artifact {} is not JSON: {e}", a.version))?;
            program.bind_code(&ordo_plan::artifact::code_hashes(&stored))?;
        }
        program.version = a.version.clone();
        Ok(program)
    }

    /// Whether this release builds `a` to the bytes stored for it. A
    /// release that renders the same source differently has a new build of
    /// the same version (`plan-versions.md` §1.1).
    pub fn builds_as(&self, a: &crate::versions::Artifact) -> bool {
        ordo_plan::artifact::to_bytes(&self.doc) == a.artifact && self.ddl == a.ddl
    }

    /// Whether this and `other` are the same program: the same compiled
    /// document and DDL. Comments and spacing do not reach either.
    pub(super) fn same_program(&self, other: &Program) -> bool {
        self.doc == other.doc && self.ddl == other.ddl
    }
}
