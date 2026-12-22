use super::*;
use feynkit_observables::{
    BinContribution, HistogramSample, HistogramStatisticsSnapshot, ObservableBundleDefinition,
    ObservableSample,
};
use gammaloop_api::state_metadata::*;
use gammalooprs::integrands::process::sampling::SamplingCatalogueInputs;
use std::{fs, path::Path};
pub(crate) fn fixture_metadata() -> StateMetadata {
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

pub(crate) fn save(root: &Path, metadata: StateMetadata) {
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
fn flagged_row_rejection_appears_in_metadata_only_when_set() {
    let root = tempfile::tempdir().unwrap();
    save(root.path(), fixture_metadata());
    let params = GammaLoopParams {
        state_folder: root.path().into(),
        ..Default::default()
    };
    let strict = GammaLoopParams {
        reject_flagged_rows: true,
        ..params.clone()
    };
    let description = inspect(&params).unwrap();
    let mut metadata = description.metadata(&params);
    assert!(metadata.get("reject_flagged_rows").is_none());
    let strict_description = inspect(&strict).unwrap();
    assert_eq!(
        strict_description.descriptor(&strict).unwrap(),
        description.descriptor(&params).unwrap()
    );
    metadata["reject_flagged_rows"] = json!(true);
    assert_eq!(strict_description.metadata(&strict), metadata);
}

#[test]
fn flagged_row_zeroing_appears_in_metadata_only_when_set_and_excludes_rejection() {
    let root = tempfile::tempdir().unwrap();
    save(root.path(), fixture_metadata());
    let params = GammaLoopParams {
        state_folder: root.path().into(),
        ..Default::default()
    };
    let zeroing = GammaLoopParams {
        zero_flagged_rows: true,
        ..params.clone()
    };
    let description = inspect(&params).unwrap();
    let mut metadata = description.metadata(&params);
    assert!(metadata.get("zero_flagged_rows").is_none());
    let zeroing_description = inspect(&zeroing).unwrap();
    assert_eq!(
        zeroing_description.descriptor(&zeroing).unwrap(),
        description.descriptor(&params).unwrap()
    );
    assert!(zeroing_description.observable_components(&zeroing).is_ok());
    metadata["zero_flagged_rows"] = json!(true);
    assert_eq!(zeroing_description.metadata(&zeroing), metadata);
    assert!(
        zeroing_description
            .metadata(&zeroing)
            .get("reject_flagged_rows")
            .is_none()
    );

    let both = GammaLoopParams {
        reject_flagged_rows: true,
        ..zeroing
    };
    let both_config = crate::EvaluatorConfig::Gammaloop {
        params: both.clone(),
    };
    for error in [
        description
            .observable_components(&both)
            .unwrap_err()
            .to_string(),
        inspect(&both).unwrap_err().to_string(),
        both_config.resolve_metadata().unwrap_err().to_string(),
        both_config.resolve_domain().unwrap_err().to_string(),
    ] {
        assert!(
            error.contains("reject_flagged_rows and zero_flagged_rows are mutually exclusive"),
            "{error}"
        );
    }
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
    use gammaboard_gammaloop::config::{
        BinSelector, CombinationProjection, ObservableComponent, TrainingProjection,
    };
    // The two-bin CosTheta replacement for the removed `afb` quantity, beside a
    // one-bin total `b_all` that precedes it in the definition.
    let settings = json!({
        "quantities":{"b_cos":{"type":"particle","pdgs":[5],"computation":"scalar",
            "quantity":"CosTheta","beam_pdg":11}},
        "observables":{"b_hemispheres":{"quantity":"b_cos","phase":"real","x_min":-1.0,
            "x_max":1.0,"n_bins":2,"include_upper_edge":true,"covariance":{"type":"full"}},
            "b_all":{"quantity":"b_cos","phase":"real","x_min":-1.0,"x_max":1.0,"n_bins":1,
            "include_upper_edge":true}}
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
        let description = inspect(&params)?;
        Ok::<_, EngineError>((
            descriptor(&description, &params)?,
            description.observable_components(&params)?,
        ))
    };
    let valid = component("b_hemispheres", 1.into());
    let (bound, _) = descriptor(true, true, valid.clone(), false).unwrap();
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
    // F − B − ⅛·all with a qualified `b_all`, bound to the saved definition's
    // positions, which prepared samples carry.
    let ratio = ObservableComponent {
        bins: vec![
            (1.into(), 1.0),
            (0.into(), -1.0),
            (BinSelector::qualified("b_all", 0), -0.125),
        ],
        ..valid.clone()
    };
    let (bound, components) = descriptor(true, true, ratio.clone(), false).unwrap();
    assert_eq!(bound.components, ["real", "imag", "afb"]);
    let fill = |index, weight| BinContribution {
        index,
        weight,
        entry_count: 1,
        mitigated_fill_count: 0,
    };
    let in_range = |entries| HistogramStatisticsSnapshot {
        in_range_entry_count: entries,
        ..Default::default()
    };
    let sample = ObservableSample::new(
        &definition,
        vec![
            HistogramSample {
                observable_index: 0,
                bins: vec![fill(0, 8.0)],
                statistics: in_range(1),
            },
            HistogramSample {
                observable_index: 1,
                bins: vec![fill(0, 3.0), fill(1, 5.0)],
                statistics: in_range(2),
            },
        ],
    )
    .unwrap();
    assert_eq!(
        components[0].1.value(&sample, 2.0).unwrap(),
        (5.0 - 3.0 - 8.0 / 8.0) / 2.0
    );
    for (bin, message) in [
        (
            BinSelector::qualified("b_all", 3),
            "selects bin 3 of 'b_all'",
        ),
        (
            BinSelector::qualified("b_hemispheres", 1),
            "selects canonical bin 1 of 'b_hemispheres' twice",
        ),
        (
            BinSelector::qualified("b", 0),
            "names 'b', which is not a configured observable",
        ),
    ] {
        let mut component = ratio.clone();
        component.bins.push((bin, 1.0));
        let error = descriptor(true, true, component, false).unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
    }
}

#[test]
fn descriptors_do_not_depend_on_the_process_wide_default_policy() {
    use gammalooprs::utils::serde_utils::ShowDefaultsGuard;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicBool, Ordering};
    let settings = json!({
        "quantities":{"b_cos":{"type":"particle","pdgs":[5],"computation":"scalar",
            "quantity":"CosTheta","beam_pdg":11}},
        "observables":{"b_hemispheres":{"quantity":"b_cos","phase":"real","x_min":-1.0,
            "x_max":1.0,"n_bins":2}}
    });
    let saved = ObservableBundleDefinition::new(&serde_json::from_value(settings.clone()).unwrap())
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut metadata = fixture_metadata();
    let integrand = &mut metadata.processes[0].integrands[0];
    for key in ["quantities", "observables"] {
        integrand.settings[key] = settings[key].clone();
    }
    integrand.observables = Some(ObservableMetadata {
        definition_id: saved.id(),
        definition: saved,
        histograms: BTreeMap::new(),
    });
    save(root.path(), metadata);
    let params = GammaLoopParams {
        state_folder: root.path().into(),
        ..Default::default()
    };
    let config = crate::EvaluatorConfig::Gammaloop {
        params: params.clone(),
    };
    let description = inspect(&params).unwrap();
    let definition = &description
        .integrand
        .observables
        .as_ref()
        .unwrap()
        .definition;
    // The schema is sensitive to the policy, so a regression would show. It
    // spells defaults out, as some cannot be read back when omitted; the
    // compact metadata, which is never read back, omits them.
    let with_defaults = {
        let _defaults = ShowDefaultsGuard::new(true);
        serde_json::to_value(definition).unwrap()
    };
    let schema = gammaboard_gammaloop::metadata::to_value_with_defaults(definition).unwrap();
    assert_eq!(schema, with_defaults);
    assert_ne!(
        schema,
        gammaboard_gammaloop::metadata::to_value_without_defaults(definition).unwrap()
    );
    let expected = config.resolve_descriptor().unwrap();
    assert_eq!(expected.observable_schema.as_ref(), Some(&schema));
    let expected_metadata = config.resolve_metadata().unwrap();

    // Describing or saving a state on another thread holds the policy: a
    // descriptor or metadata built meanwhile waits for it and is unchanged.
    for show_defaults in [true, false] {
        let held = Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _defaults = ShowDefaultsGuard::new(show_defaults);
                held.wait();
                std::thread::sleep(std::time::Duration::from_millis(50));
            });
            held.wait();
            assert_eq!(descriptor(&description, &params).unwrap(), expected);
            assert_eq!(description.metadata(&params), expected_metadata);
        });
    }

    // Concurrent descriptors and metadata while other threads toggle the policy.
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut show_defaults = true;
            while !stop.load(Ordering::Relaxed) {
                let _defaults = ShowDefaultsGuard::new(show_defaults);
                show_defaults = !show_defaults;
                std::thread::yield_now();
            }
        });
        let workers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    for _ in 0..50 {
                        assert_eq!(config.resolve_descriptor().unwrap(), expected);
                        assert_eq!(
                            description.descriptor(&params).unwrap().observable_schema,
                            Some(schema.clone())
                        );
                        assert_eq!(config.resolve_metadata().unwrap(), expected_metadata);
                    }
                })
            })
            .collect();
        for worker in workers {
            let result = worker.join();
            stop.store(true, Ordering::Relaxed);
            result.unwrap();
        }
        stop.store(true, Ordering::Relaxed);
    });
}
