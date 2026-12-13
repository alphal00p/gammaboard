use super::*;
use feynkit_observables::ObservableBundleDefinition;
use gammaloop_api::state_metadata::*;
use gammalooprs::integrands::process::sampling::SamplingCatalogueInputs;
use std::{fs, path::Path};
fn fixture_metadata() -> StateMetadata {
    let groups = (0..2)
        .map(|index| GroupMetadata {
            original_id: OriginalGroupIndex(index),
            master_name: format!("graph_{index}"),
            graph_ids: vec![index],
            graph_names: vec![format!("graph_{index}")],
            loop_momenta: index + 1,
            loop_edges: index + 2,
            tropical_available: true,
            orientation_sampling_supported: true,
            orientation_labels: (0..index + 2)
                .map(|orientation| format!("orientation_{orientation}"))
                .collect(),
            channels: SamplingCatalogueInputs {
                graph_name: format!("graph_{index}"),
                all_lmbs: vec![(0, vec![0]), (1, vec![1])],
                optimized_lmbs: vec![0, 1],
                parent_lmb: vec![0],
                massless_edges: Vec::new(),
            },
        })
        .collect();
    let definition = ObservableBundleDefinition::default();
    StateMetadata {
        schema_version: METADATA_SCHEMA_VERSION,
        state_format_version: STATE_FORMAT_VERSION,
        revision: String::new(),
        producer_os: "fixture".into(),
        producer_arch: "fixture".into(),
        model: ModelReference {
            name: "fixture".into(),
            definition: "model.json".into(),
            parameters: "model_parameters.json".into(),
            structure_id: "model-v1".into(),
        },
        processes: vec![ProcessMetadata {
            id: 7,
            name: "fixture".into(),
            kind: ProcessKind::Amplitude,
            integrands: vec![IntegrandMetadata {
                name: "default".into(),
                integrand_id: String::new(),
                physics_id: String::new(),
                program_file: "processes/amplitudes/fixture/default/integrand/integrand.bin".into(),
                generated: true,
                baseline_loop_momenta: 1,
                settings: json!({ "sampling": { "graphs": "monte_carlo", "orientations": "monte_carlo", "sampling_multichanneling": true, "sampling_channels": "monte_carlo" }, "general": { "evaluator_method": "SingleParametric" }, "quantities": {}, "observables": {}, "selectors": {} }),
                groups,
                observables: Some(ObservableMetadata {
                    definition_id: definition.id(),
                    definition,
                    histograms: BTreeMap::new(),
                }),
                output: OutputCapabilities {
                    components: vec![
                        OutputComponent::Real,
                        OutputComponent::Imag,
                        OutputComponent::AbsoluteReal,
                        OutputComponent::AbsoluteImag,
                    ],
                    supports_observable_accumulation: true,
                    has_observables_configured: false,
                    supports_details: true,
                    supports_diagnostics: true,
                    numeric_weighting: "unweighted".into(),
                    observable_weighting: "weighted".into(),
                },
                representations: vec![serde_json::from_value(json!("cff")).unwrap()],
                compilation: json!("Eager"),
                external_artifact_paths: Vec::new(),
                external_compilation_required: false,
                explicit_orientation_sum_only: false,
                generation_constraint: Some(GenerationConstraint {
                    depends_on_model_values: true,
                    recorded_point: json!({ "frozen": true }),
                }),
                physical_context: json!({"parameters": {"mass": 1.0}}),
                preparation_requirements: Vec::new(),
            }],
        }],
        artifacts: BTreeMap::new(),
        external_artifacts: BTreeMap::new(),
    }
}

fn save(root: &Path, metadata: StateMetadata) {
    fs::write(
        root.join("state_manifest.toml"),
        format!("version={}", metadata.state_format_version),
    )
    .unwrap();
    fs::write(root.join("state_metadata.lock"), "").unwrap();
    let mut value = serde_json::to_value(metadata).unwrap();
    value.sort_all_objects();
    let revision = blake3::hash(&serde_json::to_vec(&value).unwrap())
        .to_hex()
        .to_string();
    value["revision"] = json!(revision);
    fs::write(
        root.join("state_metadata.json"),
        serde_json::to_vec(&value).unwrap(),
    )
    .unwrap();
}

#[test]
fn metadata_version_matches_a_fresh_upstream_state() {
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
    let reader = StateMetadataReader::open(&path).unwrap();
    assert_eq!(reader.metadata().state_format_version, STATE_FORMAT_VERSION);
}

#[test]
fn discovery_rejects_old_and_future_state_formats() {
    for version in [STATE_FORMAT_VERSION - 1, STATE_FORMAT_VERSION + 1] {
        let root = tempfile::tempdir().unwrap();
        let mut metadata = fixture_metadata();
        metadata.state_format_version = version;
        save(root.path(), metadata);
        let params = GammaLoopParams {
            state_folder: root.path().into(),
            ..Default::default()
        };
        assert!(
            inspect(&params)
                .unwrap_err()
                .to_string()
                .contains("incompatible")
        );
    }
}

#[test]
fn discovery_uses_no_integrand_and_preserves_reordered_indices() {
    let root = tempfile::tempdir().unwrap();
    save(root.path(), fixture_metadata());
    let params = GammaLoopParams {
        state_folder: root.path().into(),
        graph_groups: Some(vec![1, 0]),
        ..Default::default()
    };
    let first = inspect(&params).unwrap();
    let second = inspect(&params).unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(first.integrand.process_id, 7);
    assert_eq!(
        first
            .integrand
            .domain
            .branches()
            .iter()
            .map(|b| (
                b.local_group.map(|i| i.0),
                b.evaluation_group.map(|i| i.0),
                b.original_group.map(|i| i.0)
            ))
            .collect::<Vec<_>>(),
        [(Some(0), Some(1), Some(1)), (Some(1), Some(0), Some(0))]
    );
    assert!(
        first
            .domain
            .continuous_dims_at_discrete_path(&[0, 2, 1])
            .is_ok()
    );
    assert!(
        first
            .domain
            .continuous_dims_at_discrete_path(&[1, 2, 1])
            .is_err()
    );
    assert!(first.descriptor(&params).unwrap().observables);
    assert_eq!(first.metadata(&params)["state_folder"], json!(root.path()));
    assert!(!root.path().join("symbolica_state.bin").exists());
}

#[test]
fn revision_changes_invalidate_discovery_and_preview_receipts() {
    let root = tempfile::tempdir().unwrap();
    let mut metadata = fixture_metadata();
    save(root.path(), metadata.clone());
    let params = GammaLoopParams {
        state_folder: root.path().into(),
        ..Default::default()
    };
    let first = inspect(&params).unwrap();
    let mut resources = super::super::validation_cache::ValidationResources::default();
    resources
        .include(&crate::EvaluatorConfig::Gammaloop {
            params: params.clone(),
        })
        .unwrap();
    resources.verify().unwrap();
    fs::write(root.path().join("results.json"), "{}").unwrap();
    assert!(Arc::ptr_eq(&first, &inspect(&params).unwrap()));
    metadata.processes[0].integrands[0].physics_id = "changed".into();
    save(root.path(), metadata);
    assert!(resources.verify().is_err());
    let second = inspect(&params).unwrap();
    assert_ne!(
        first.integrand.saved_revision,
        second.integrand.saved_revision
    );
    fs::write(root.path().join("state_metadata.pending"), "").unwrap();
    assert!(
        inspect(&params)
            .unwrap_err()
            .to_string()
            .contains("incomplete")
    );
}

#[test]
fn missing_metadata_and_preprocessing_do_not_load_or_repair_states() {
    let root = tempfile::tempdir().unwrap();
    let mut params = GammaLoopParams {
        state_folder: root.path().into(),
        ..Default::default()
    };
    assert!(
        inspect(&params)
            .unwrap_err()
            .to_string()
            .contains("missing")
    );
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    save(root.path(), fixture_metadata());
    params
        .preprocessing
        .commands
        .push("set process kv x=1".into());
    assert!(
        inspect(&params)
            .unwrap_err()
            .to_string()
            .contains("preparation")
    );
}

#[test]
fn run_preflight_and_sampler_metadata_need_no_physics_payloads() {
    let root = tempfile::tempdir().unwrap();
    save(root.path(), fixture_metadata());
    let raw = format!(
        r#"name='metadata-only'
[evaluator]
kind='gammaloop'
state_folder='{}'
[[task_queue]]
kind='sample'
stop_condition={{max_samples=10}}
accumulator={{config='gammaloop'}}
sampler={{config={{kind='naive_monte_carlo'}}}}
"#,
        root.path().display()
    );
    let config = crate::api::runs::parse_run_add_config_toml(&raw).unwrap();
    let validation = crate::api::runs::validate_run(config, false).unwrap();
    assert_eq!(validation.runtime_probes, 0);
    let evaluator = crate::EvaluatorConfig::Gammaloop {
        params: GammaLoopParams {
            state_folder: root.path().into(),
            ..Default::default()
        },
    };
    assert_eq!(evaluator.resolve_metadata().unwrap()["process_id"], 7);
    assert!(!root.path().join("symbolica_state.bin").exists());
}

#[test]
fn named_filter_and_saved_numeric_reference_resolve_before_local_group_selection() {
    let root = tempfile::tempdir().unwrap();
    save(root.path(), fixture_metadata());
    let mut params = GammaLoopParams {
        state_folder: root.path().into(),
        process_id: Some(ProcessRef::Unqualified("7".into())),
        graph_groups: Some(vec![0]),
        runtime_overrides: json!({"sampling":{"graph_names":["graph_1"]}}),
        ..Default::default()
    };
    let resolved = inspect(&params).unwrap();
    assert_eq!(
        resolved.descriptor(&params).unwrap().components,
        ["real", "imag"]
    );
    let branch = &resolved.integrand.domain.branches()[0];
    assert_eq!(
        (
            branch.local_group.map(|i| i.0),
            branch.evaluation_group.map(|i| i.0),
            branch.original_group.map(|i| i.0)
        ),
        (Some(0), Some(0), Some(1))
    );
    params.graph_groups = Some(vec![1]);
    assert!(inspect(&params).is_err());
}

#[test]
fn observable_components_bind_against_the_saved_definition() {
    use super::super::gammaloop_config::{
        BinSelector, CombinationProjection, ObservableComponent, TrainingProjection,
    };
    // The two-bin CosTheta replacement for the removed `afb` quantity.
    let settings = json!({
        "quantities":{"b_cos":{"type":"particle","pdgs":[5],"computation":"scalar",
            "quantity":"CosTheta","beam_pdg":11}},
        "observables":{"b_hemispheres":{"quantity":"b_cos","phase":"real","x_min":-1.0,
            "x_max":1.0,"n_bins":2,"include_upper_edge":true,"covariance":{"type":"full"}}}
    });
    let definition =
        ObservableBundleDefinition::new(&serde_json::from_value(settings.clone()).unwrap())
            .unwrap();
    let component = |observable: &str, last: BinSelector| ObservableComponent {
        observable: observable.into(),
        bins: vec![(last, 1.0), (0.into(), -1.0)],
        projection: CombinationProjection::Real,
    };
    let descriptor = |observables: bool, accumulation: bool, component, gaussian: bool| {
        let root = tempfile::tempdir().unwrap();
        let mut metadata = fixture_metadata();
        let integrand = &mut metadata.processes[0].integrands[0];
        if observables {
            for key in ["quantities", "observables"] {
                integrand.settings[key] = settings[key].clone();
            }
        }
        integrand.observables = observables.then(|| ObservableMetadata {
            definition_id: definition.id(),
            definition: definition.clone(),
            histograms: BTreeMap::new(),
        });
        integrand.output.supports_observable_accumulation = accumulation;
        save(root.path(), metadata);
        let params = GammaLoopParams {
            state_folder: root.path().into(),
            training_projection: TrainingProjection::Component("afb".into()),
            observable_components: [("afb".to_string(), component)].into(),
            reference_gaussian: gaussian.then(|| {
                gammalooprs::integrands::process::GaussianReferenceFunction::new(
                    1.5,
                    vec![0.2, -0.3, 0.1],
                )
                .unwrap()
            }),
            ..Default::default()
        };
        descriptor(&*inspect(&params)?, &params)
    };
    let valid = component("b_hemispheres", 1.into());
    let bound = descriptor(true, true, valid.clone(), false).unwrap();
    assert_eq!(bound.components, ["real", "imag", "afb"]);
    assert_eq!(
        bound.scalar_projection,
        Some(TrainingProjection::Component("afb".into()))
    );
    // Overflow of a two-bin histogram is canonical index 3.
    descriptor(true, true, component("b_hemispheres", 3.into()), false).unwrap();
    for (observables, accumulation, component, gaussian, message) in [
        (
            true,
            true,
            component("b_hemispheres", 4.into()),
            false,
            "selects bin 4",
        ),
        (
            true,
            true,
            component("b_hemispheres", "forward".into()),
            false,
            "it has no bin labels",
        ),
        (
            true,
            true,
            component("afb", 1.into()),
            false,
            "not a configured observable",
        ),
        (
            false,
            true,
            valid.clone(),
            false,
            "require observables configured",
        ),
        (
            true,
            false,
            valid.clone(),
            false,
            "native observable accumulation",
        ),
        (true, true, valid.clone(), true, "reference_gaussian"),
    ] {
        let error = descriptor(observables, accumulation, component, gaussian).unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
    }
}
