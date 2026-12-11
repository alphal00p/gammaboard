//! Compiler provenance of a GammaLoop state's integrand libraries.
//!
//! `prepare_gammaloop` writes [`PROVENANCE_FILE`] into the state folder after
//! saving the state: the compiler that built the integrand libraries (name and
//! version), each integrand's compile flags, and whether the libraries contain
//! `crtfastmath.o`. GCC before 13 links that object into shared objects built with
//! `-ffast-math`, `-Ofast` or `-funsafe-math-optimizations`; its constructor turns
//! on flush-to-zero and denormals-are-zero in the loading thread (see
//! [`crate::utils::float_env`]).
//!
//! The file is GammaBoard's, not part of GammaLoop's metadata. Its extension keeps
//! it out of GammaLoop's artifact inventory, so neither the state revision nor
//! `StateMetadataReader::verify_integrity` depends on it. It records the revision
//! it describes; after the state is saved again it counts as unknown. States
//! prepared before it existed have no provenance.
use crate::EngineError;
use crate::utils::float_env::FloatEnvironmentChange;
use gammaloop_api::state_metadata::{ArtifactKind, StateMetadata, StateMetadataReader};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// JSON, named so that GammaLoop's artifact inventory ignores it.
pub const PROVENANCE_FILE: &str = "gammaboard.provenance";
pub const PROVENANCE_SCHEMA_VERSION: u32 = 1;

/// Flags for which GCC before 13 links `crtfastmath.o`, also into shared objects.
const FAST_MATH_FLAGS: [&str; 3] = ["-ffast-math", "-Ofast", "-funsafe-math-optimizations"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateProvenance {
    pub schema_version: u32,
    /// `state_metadata.json` revision this record describes.
    pub state_revision: String,
    pub recorded_at: String,
    pub recorded_by: Recorder,
    pub compilers: Vec<CompilerIdentity>,
    pub integrands: Vec<IntegrandCompilation>,
    pub libraries: LibraryScan,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Recorder {
    pub tool: String,
    pub gammaboard_version: String,
    pub gammaboard_revision: Option<String>,
    pub os: String,
    pub arch: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompilerIdentity {
    /// The executable as configured in the state, e.g. `g++`.
    pub command: String,
    /// `gcc`, `clang` or `unknown`.
    pub name: String,
    pub version: Option<String>,
    pub major: Option<u32>,
    /// First line of `COMMAND --version`, or why it could not be run.
    pub version_line: String,
}

impl CompilerIdentity {
    /// GCC before 13 adds `crtfastmath.o` to shared objects built with fast-math flags.
    pub fn links_crtfastmath_into_shared_objects(&self) -> Option<bool> {
        match (self.name.as_str(), self.major) {
            ("gcc", Some(major)) => Some(major < 13),
            _ => None,
        }
    }

    fn describe(&self) -> String {
        match &self.version {
            Some(version) => format!("{} ({} {version})", self.command, self.name),
            None => format!("{} (version unknown: {})", self.command, self.version_line),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrandCompilation {
    pub process: String,
    pub integrand: String,
    /// `eager`, `symjit`, `c++` or `assembly`.
    pub backend: String,
    /// External compiler command; none for in-process backends.
    pub compiler: Option<String>,
    /// Arguments Symbolica passes to the compiler besides `-o` and the source.
    pub flags: Vec<String>,
}

impl IntegrandCompilation {
    pub fn fast_math(&self) -> bool {
        self.flags
            .iter()
            .any(|flag| FAST_MATH_FLAGS.contains(&flag.as_str()))
    }
}

/// Compiled libraries of the state searched for `crtfastmath.o`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryScan {
    pub scanned: usize,
    pub with_crtfastmath: usize,
    /// Missing or unreadable libraries; stripped ones count as scanned without it.
    pub unreadable: usize,
}

impl StateProvenance {
    /// Integrands compiled with fast-math flags by a compiler that adds
    /// `crtfastmath.o` to shared objects, or whose libraries contain it.
    pub fn fast_math_risk(&self) -> Option<String> {
        let fast: Vec<&IntegrandCompilation> =
            self.integrands.iter().filter(|i| i.fast_math()).collect();
        let mut reasons = Vec::new();
        for compiler in &self.compilers {
            if compiler.links_crtfastmath_into_shared_objects() != Some(true) {
                continue;
            }
            let users: Vec<_> = fast
                .iter()
                .filter(|i| i.compiler.as_deref() == Some(compiler.command.as_str()))
                .collect();
            if let Some(first) = users.first() {
                reasons.push(format!(
                    "{} integrand(s) compiled by {} with {}",
                    users.len(),
                    compiler.describe(),
                    first
                        .flags
                        .iter()
                        .filter(|flag| FAST_MATH_FLAGS.contains(&flag.as_str()))
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(" ")
                ));
            }
        }
        if self.libraries.with_crtfastmath > 0 {
            reasons.push(format!(
                "{} of {} libraries contain crtfastmath.o",
                self.libraries.with_crtfastmath, self.libraries.scanned
            ));
        }
        (!reasons.is_empty()).then(|| reasons.join("; "))
    }

    fn summary(&self) -> String {
        let compilers = self
            .compilers
            .iter()
            .map(CompilerIdentity::describe)
            .collect::<Vec<_>>();
        let fast = self.integrands.iter().filter(|i| i.fast_math()).count();
        format!(
            "compilers [{}], {} of {} integrands with fast-math flags, crtfastmath.o in {} of {} libraries",
            compilers.join(", "),
            fast,
            self.integrands.len(),
            self.libraries.with_crtfastmath,
            self.libraries.scanned
        )
    }
}

/// What a state's provenance file says, as seen by an evaluator or validation.
#[derive(Debug, Clone, PartialEq)]
pub enum ProvenanceStatus {
    Recorded(Box<StateProvenance>),
    /// No file, an unreadable or unsupported one, or one for another revision.
    Unknown(String),
}

/// Read the provenance recorded for the state's current revision.
pub fn read(state_folder: &Path, current_revision: &str) -> ProvenanceStatus {
    let path = state_folder.join(PROVENANCE_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return ProvenanceStatus::Unknown(format!(
                "no {PROVENANCE_FILE} (prepared before GammaBoard recorded compiler provenance)"
            ));
        }
        Err(err) => {
            return ProvenanceStatus::Unknown(format!("cannot read {}: {err}", path.display()));
        }
    };
    let value: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(err) => return ProvenanceStatus::Unknown(format!("invalid {PROVENANCE_FILE}: {err}")),
    };
    if value["schema_version"].as_u64() != Some(PROVENANCE_SCHEMA_VERSION.into()) {
        return ProvenanceStatus::Unknown(format!(
            "{PROVENANCE_FILE} has schema {}, this build reads {PROVENANCE_SCHEMA_VERSION}",
            value["schema_version"]
        ));
    }
    match serde_json::from_value::<StateProvenance>(value) {
        Ok(provenance) if provenance.state_revision == current_revision => {
            ProvenanceStatus::Recorded(Box::new(provenance))
        }
        Ok(_) => ProvenanceStatus::Unknown(format!(
            "{PROVENANCE_FILE} describes another state revision (saved again after preparation)"
        )),
        Err(err) => ProvenanceStatus::Unknown(format!("invalid {PROVENANCE_FILE}: {err}")),
    }
}

/// A warning for the operator, if the state's libraries change, or may have
/// changed, the floating-point environment. `build_change` is what loading the
/// state did to the building thread, when it was built.
pub fn assess(
    state_folder: &Path,
    status: &ProvenanceStatus,
    build_change: Option<&FloatEnvironmentChange>,
) -> Option<String> {
    let state = state_folder.display();
    let regenerate = "GammaBoard restores the environment after loading and around every \
        GammaLoop call; regenerate the state with prepare-gammaloop in an image with GCC 13 or \
        newer to drop crtfastmath.o";
    let observed = |change: Option<&FloatEnvironmentChange>| {
        change.map_or_else(String::new, |change| {
            format!("; loading it changed the floating-point environment ({change})")
        })
    };
    match status {
        ProvenanceStatus::Recorded(provenance) => {
            if let Some(risk) = provenance.fast_math_risk() {
                Some(format!(
                    "GammaLoop state {state}: {risk}. Its libraries set flush-to-zero and \
                     denormals-are-zero when loaded{}. {regenerate}.",
                    observed(build_change)
                ))
            } else {
                build_change.map(|change| {
                    format!(
                        "GammaLoop state {state}: recorded provenance ({}) does not explain why \
                         loading it changed the floating-point environment ({change}). Check the \
                         libraries for crtfastmath.o and other initialisers.",
                        provenance.summary()
                    )
                })
            }
        }
        ProvenanceStatus::Unknown(reason) => build_change.map(|change| {
            format!(
                "GammaLoop state {state}: compiler provenance unknown ({reason}), and loading it \
                 changed the floating-point environment ({change}). It was probably compiled with \
                 -ffast-math by GCC < 13. {regenerate}."
            )
        }),
    }
}

/// Record the provenance of a freshly saved state. `tool` names the caller.
///
/// # Errors
/// Fails if the state metadata cannot be read or the file cannot be written.
pub fn record(state_folder: &Path, tool: &str) -> Result<StateProvenance, EngineError> {
    let error = |err: &dyn std::fmt::Display| {
        EngineError::build(format!("GammaLoop state provenance: {err}"))
    };
    let reader = StateMetadataReader::open(state_folder).map_err(|err| error(&err))?;
    let metadata = reader.metadata();
    let integrands = integrand_compilations(metadata).map_err(|err| error(&err))?;
    let commands: BTreeSet<&str> = integrands
        .iter()
        .filter_map(|integrand| integrand.compiler.as_deref())
        .collect();
    let provenance = StateProvenance {
        schema_version: PROVENANCE_SCHEMA_VERSION,
        state_revision: metadata.revision.clone(),
        recorded_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        recorded_by: Recorder {
            tool: tool.into(),
            gammaboard_version: env!("CARGO_PKG_VERSION").into(),
            gammaboard_revision: option_env!("GAMMABOARD_GIT_REVISION").map(str::to_owned),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
        },
        compilers: commands.into_iter().map(probe_compiler).collect(),
        integrands,
        libraries: scan_libraries(&library_paths(state_folder, metadata)),
    };
    let path = state_folder.join(PROVENANCE_FILE);
    let temporary = state_folder.join(format!("{PROVENANCE_FILE}.tmp"));
    let mut bytes = serde_json::to_vec_pretty(&provenance).map_err(|err| error(&err))?;
    bytes.push(b'\n');
    std::fs::write(&temporary, bytes).map_err(|err| error(&err))?;
    std::fs::rename(&temporary, &path).map_err(|err| error(&err))?;
    Ok(provenance)
}

/// Human-readable lines for the preparation log.
pub fn describe(provenance: &StateProvenance) -> Vec<String> {
    let mut lines = vec![format!("Compiler provenance: {}", provenance.summary())];
    if let Some(risk) = provenance.fast_math_risk() {
        lines.push(format!(
            "Warning: {risk}. These libraries set flush-to-zero and denormals-are-zero in \
             every thread that loads them. GammaBoard restores the environment, but other \
             hosts may not; prefer a compiler from GCC 13 on."
        ));
    }
    lines
}

fn integrand_compilations(metadata: &StateMetadata) -> Result<Vec<IntegrandCompilation>, String> {
    use gammalooprs::settings::global::FrozenCompilationMode;
    let mut result = Vec::new();
    for process in &metadata.processes {
        for integrand in &process.integrands {
            if integrand.compilation.is_null() {
                continue; // not generated
            }
            let mode: FrozenCompilationMode = serde_json::from_value(integrand.compilation.clone())
                .map_err(|err| {
                    format!(
                        "unrecognised compilation of {}/{}: {err}",
                        process.name, integrand.name
                    )
                })?;
            let (compiler, flags) = match mode.to_symbolica_compile_options() {
                Some(options) => {
                    // Symbolica's rendering of the exact compiler invocation.
                    let rendered = options.to_string();
                    let mut words = rendered.split_whitespace().map(str::to_owned);
                    (words.next(), words.collect())
                }
                None => (None, Vec::new()),
            };
            result.push(IntegrandCompilation {
                process: process.name.clone(),
                integrand: integrand.name.clone(),
                backend: mode.active_backend_name().into(),
                compiler,
                flags,
            });
        }
    }
    Ok(result)
}

fn probe_compiler(command: &str) -> CompilerIdentity {
    let output = std::process::Command::new(command)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output();
    let text = match output {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout).into(),
        Ok(output) => format!("{command} --version exited with {}", output.status),
        Err(err) => format!("cannot run {command} --version: {err}"),
    };
    parse_compiler_version(command, &text)
}

/// Identify GCC and Clang from `--version` output.
fn parse_compiler_version(command: &str, output: &str) -> CompilerIdentity {
    let first_line = output.lines().next().unwrap_or_default().trim().to_owned();
    let is_version = |word: &&str| {
        let mut parts = word.split('.');
        parts.clone().count() >= 2 && parts.all(|part| part.parse::<u32>().is_ok())
    };
    let (name, version) = if let Some(rest) = output.split("clang version ").nth(1) {
        ("clang", rest.split_whitespace().next().map(str::to_owned))
    } else if output.contains("Free Software Foundation")
        || first_line.contains("(GCC)")
        || first_line.starts_with("g++")
        || first_line.starts_with("gcc")
        || first_line.starts_with("c++")
    {
        (
            "gcc",
            first_line
                .split_whitespace()
                .rev()
                .find(is_version)
                .map(str::to_owned),
        )
    } else {
        ("unknown", None)
    };
    let major = version
        .as_deref()
        .and_then(|version| version.split('.').next())
        .and_then(|major| major.parse().ok());
    CompilerIdentity {
        command: command.into(),
        name: if version.is_some() { name } else { "unknown" }.into(),
        version,
        major,
        version_line: first_line,
    }
}

fn library_paths(state_folder: &Path, metadata: &StateMetadata) -> Vec<PathBuf> {
    let mut paths: BTreeSet<PathBuf> = metadata
        .artifacts
        .iter()
        .filter(|(_, artifact)| artifact.kind == ArtifactKind::ExternalLibrary)
        .map(|(path, _)| state_folder.join(path))
        .collect();
    // Absolute, or relative to the evaluator's working directory as recorded.
    paths.extend(metadata.external_artifacts.keys().map(PathBuf::from));
    paths.into_iter().collect()
}

fn scan_libraries(paths: &[PathBuf]) -> LibraryScan {
    let mut scan = LibraryScan::default();
    for path in paths {
        match std::fs::read(path) {
            Ok(bytes) => {
                scan.scanned += 1;
                if contains_crtfastmath(&bytes) {
                    scan.with_crtfastmath += 1;
                }
            }
            Err(_) => scan.unreadable += 1,
        }
    }
    scan
}

/// Symbol-table evidence of `crtfastmath.o`: its file symbol or its constructor.
/// Stripped libraries carry neither.
fn contains_crtfastmath(bytes: &[u8]) -> bool {
    [b"crtfastmath.o\0".as_slice(), b"set_fast_math\0".as_slice()]
        .iter()
        .any(|needle| bytes.windows(needle.len()).any(|window| window == *needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compiler(version_line: &str) -> CompilerIdentity {
        parse_compiler_version(
            "g++",
            &format!("{version_line}\nCopyright (C) 2022 Free Software Foundation, Inc.\n"),
        )
    }

    fn provenance(version_line: &str, flags: &[&str], with_crtfastmath: usize) -> StateProvenance {
        StateProvenance {
            schema_version: PROVENANCE_SCHEMA_VERSION,
            state_revision: "rev".into(),
            recorded_at: "2026-12-11T00:00:00Z".into(),
            recorded_by: Recorder {
                tool: "test".into(),
                gammaboard_version: "0".into(),
                gammaboard_revision: None,
                os: "linux".into(),
                arch: "x86_64".into(),
            },
            compilers: vec![compiler(version_line)],
            integrands: vec![IntegrandCompilation {
                process: "epem_a_tth".into(),
                integrand: "NLO".into(),
                backend: "assembly".into(),
                compiler: Some("g++".into()),
                flags: flags.iter().map(|flag| (*flag).to_owned()).collect(),
            }],
            libraries: LibraryScan {
                scanned: 2,
                with_crtfastmath,
                unreadable: 0,
            },
        }
    }

    const FAST: [&str; 6] = [
        "-shared",
        "-O1",
        "-fPIC",
        "-ffast-math",
        "-funsafe-math-optimizations",
        "-march=native",
    ];

    #[test]
    fn compiler_versions_are_parsed() {
        let debian = compiler("g++ (Debian 12.2.0-14) 12.2.0");
        assert_eq!(
            (
                debian.name.as_str(),
                debian.version.as_deref(),
                debian.major
            ),
            ("gcc", Some("12.2.0"), Some(12))
        );
        assert_eq!(debian.links_crtfastmath_into_shared_objects(), Some(true));
        let trixie = compiler("g++ (Debian 14.2.0-19) 14.2.0");
        assert_eq!(trixie.links_crtfastmath_into_shared_objects(), Some(false));
        let nix = parse_compiler_version("g++", "g++ (GCC) 14.3.0\n");
        assert_eq!(nix.major, Some(14));
        let clang = parse_compiler_version(
            "clang++",
            "Debian clang version 19.1.7 (3)\nTarget: x86_64-pc-linux-gnu\n",
        );
        assert_eq!(
            (clang.name.as_str(), clang.version.as_deref(), clang.major),
            ("clang", Some("19.1.7"), Some(19))
        );
        assert_eq!(clang.links_crtfastmath_into_shared_objects(), None);
        let missing = parse_compiler_version("g++", "cannot run g++ --version: not found");
        assert_eq!((missing.name.as_str(), missing.major), ("unknown", None));
    }

    #[test]
    fn fast_math_with_old_gcc_or_crtfastmath_is_a_risk() {
        let risk = provenance("g++ (Debian 12.2.0-14) 12.2.0", &FAST, 0)
            .fast_math_risk()
            .unwrap();
        assert_eq!(
            risk,
            "1 integrand(s) compiled by g++ (gcc 12.2.0) with -ffast-math -funsafe-math-optimizations"
        );
        assert!(
            provenance("g++ (Debian 14.2.0-19) 14.2.0", &FAST, 0)
                .fast_math_risk()
                .is_none()
        );
        assert!(
            provenance("g++ (Debian 12.2.0-14) 12.2.0", &["-shared", "-O3"], 0)
                .fast_math_risk()
                .is_none()
        );
        assert_eq!(
            provenance("clang version 19.1.7", &FAST, 2)
                .fast_math_risk()
                .unwrap(),
            "2 of 2 libraries contain crtfastmath.o"
        );
    }

    #[test]
    fn evaluator_warnings_depend_on_provenance_and_observed_changes() {
        use crate::utils::float_env::FloatEnvironment;
        let folder = Path::new("/states/nlo");
        let change = FloatEnvironmentChange {
            before: FloatEnvironment::IEEE_DEFAULT,
            after: FloatEnvironment::from_mxcsr(0x9fc0),
        };
        let old = ProvenanceStatus::Recorded(Box::new(provenance(
            "g++ (Debian 12.2.0-14) 12.2.0",
            &FAST,
            0,
        )));
        let warning = assess(folder, &old, None).unwrap();
        assert!(warning.starts_with(
            "GammaLoop state /states/nlo: 1 integrand(s) compiled by g++ (gcc 12.2.0)"
        ));
        assert!(
            assess(folder, &old, Some(&change))
                .unwrap()
                .contains("FTZ off -> on")
        );
        let new = ProvenanceStatus::Recorded(Box::new(provenance(
            "g++ (Debian 14.2.0-19) 14.2.0",
            &FAST,
            0,
        )));
        assert_eq!(assess(folder, &new, None), None);
        assert!(
            assess(folder, &new, Some(&change))
                .unwrap()
                .contains("does not explain")
        );
        let unknown = ProvenanceStatus::Unknown("no file".into());
        assert_eq!(assess(folder, &unknown, None), None);
        let warning = assess(folder, &unknown, Some(&change)).unwrap();
        assert!(
            warning.contains("compiler provenance unknown (no file)"),
            "{warning}"
        );
        assert!(warning.contains("DAZ off -> on"), "{warning}");
    }

    #[test]
    fn provenance_is_read_only_for_its_revision() {
        let root = tempfile::tempdir().unwrap();
        assert!(
            matches!(read(root.path(), "rev"), ProvenanceStatus::Unknown(reason) if reason.starts_with("no gammaboard.provenance"))
        );
        let recorded = provenance("g++ (Debian 12.2.0-14) 12.2.0", &FAST, 1);
        std::fs::write(
            root.path().join(PROVENANCE_FILE),
            serde_json::to_vec(&recorded).unwrap(),
        )
        .unwrap();
        assert_eq!(
            read(root.path(), "rev"),
            ProvenanceStatus::Recorded(Box::new(recorded.clone()))
        );
        assert!(
            matches!(read(root.path(), "other"), ProvenanceStatus::Unknown(reason) if reason.contains("another state revision"))
        );
        let mut future = serde_json::to_value(&recorded).unwrap();
        future["schema_version"] = 2.into();
        std::fs::write(root.path().join(PROVENANCE_FILE), future.to_string()).unwrap();
        assert!(
            matches!(read(root.path(), "rev"), ProvenanceStatus::Unknown(reason) if reason.contains("schema 2"))
        );
    }

    #[test]
    fn crtfastmath_is_found_in_symbol_tables() {
        let root = tempfile::tempdir().unwrap();
        let linked = root.path().join("linked.so");
        let plain = root.path().join("plain.so");
        std::fs::write(&linked, b"\x7fELF....crtfastmath.o\0set_fast_math\0").unwrap();
        std::fs::write(&plain, b"\x7fELF....integrand\0").unwrap();
        let scan = scan_libraries(&[linked, plain, root.path().join("missing.so")]);
        assert_eq!(
            scan,
            LibraryScan {
                scanned: 2,
                with_crtfastmath: 1,
                unreadable: 1
            }
        );
    }

    #[test]
    fn compile_flags_follow_the_frozen_compilation_mode() {
        let mut metadata: StateMetadata = serde_json::from_value(serde_json::json!({
            "schema_version": 5, "state_format_version": 27, "revision": "rev",
            "model": {"name": "sm", "definition": "m.json", "parameters": "p.json", "structure_id": "s"},
            "processes": [{"id": 0, "name": "epem_a_tth", "kind": "cross_section", "integrands": []}],
            "artifacts": {}, "external_artifacts": {},
            "producer_os": "linux", "producer_arch": "x86_64"
        }))
        .unwrap();
        let integrand = |name: &str, compilation: serde_json::Value| {
            serde_json::from_value(serde_json::json!({
                "name": name, "integrand_id": "", "physics_id": "",
                "program_file": "processes/x/integrand.bin", "generated": true,
                "baseline_loop_momenta": 1, "settings": {}, "groups": [], "observables": null,
                "output": {"components": [], "supports_observable_accumulation": false,
                    "has_observables_configured": false, "supports_details": false,
                    "supports_diagnostics": false, "numeric_weighting": "", "observable_weighting": ""},
                "representations": [], "compilation": compilation,
                "external_artifact_paths": [], "external_compilation_required": true,
                "explicit_orientation_sum_only": false, "generation_constraint": null,
                "physical_context": {}, "preparation_requirements": []
            }))
            .unwrap()
        };
        metadata.processes[0].integrands = vec![
            integrand(
                "NLO",
                serde_json::json!({"Assembly": {"optimization_level": "O1"}}),
            ),
            integrand(
                "LO",
                serde_json::json!({"Cpp": {"fast_math": false, "unsafe_math": false, "compiler": "clang++"}}),
            ),
            integrand("jit", serde_json::json!({"Symjit": {}})),
            integrand("pending", serde_json::Value::Null),
        ];
        let compiled = integrand_compilations(&metadata).unwrap();
        assert_eq!(compiled.len(), 3);
        assert_eq!(
            (
                compiled[0].backend.as_str(),
                compiled[0].compiler.as_deref()
            ),
            ("assembly", Some("g++"))
        );
        assert_eq!(compiled[0].flags, FAST);
        assert!(compiled[0].fast_math());
        assert_eq!(compiled[1].compiler.as_deref(), Some("clang++"));
        assert!(!compiled[1].fast_math());
        assert_eq!(
            (
                compiled[2].backend.as_str(),
                compiled[2].compiler.as_deref()
            ),
            ("symjit", None)
        );
    }

    #[test]
    fn recording_keeps_a_fresh_upstream_state_verifiable() {
        crate::activate_symbolica_oem_license().unwrap();
        gammalooprs::initialisation::initialise().unwrap();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state");
        let mut loaded = gammaloop_api::StateLoadOption {
            state_folder: Some(path.clone()),
            ..Default::default()
        }
        .load()
        .unwrap();
        gammaloop_api::commands::save::SaveState::default()
            .save(
                &mut loaded.state,
                &loaded.run_history,
                &loaded.default_runtime_settings,
                &loaded.cli_settings,
            )
            .unwrap();
        let recorded = record(&path, "test").unwrap();
        let reader = StateMetadataReader::open(&path).unwrap();
        reader.verify_integrity().unwrap();
        assert_eq!(recorded.state_revision, reader.metadata().revision);
        assert_eq!(
            read(&path, &reader.metadata().revision),
            ProvenanceStatus::Recorded(Box::new(recorded))
        );
    }
}
