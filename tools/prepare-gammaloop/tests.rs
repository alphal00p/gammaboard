use super::*;

fn args(cwd: &Path, card: &str, command: Option<&str>) -> Args {
    Args {
        destination: None,
        cwd: cwd.into(),
        card: Some(card.into()),
        command: command.map(str::to_owned),
        output: None,
        check: false,
    }
}

fn initialize() {
    gammaboard::activate_symbolica_oem_license().unwrap();
    gammalooprs::initialisation::initialise().unwrap();
}

#[test]
fn bundled_showcase_commands_match_the_pinned_gammaloop() {
    initialize();
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("showcase.toml"),
        include_str!("../prepare-gammaloop/generation.toml"),
    )
    .unwrap();
    prepare(&args(temp.path(), "showcase.toml", Some("run generate"))).unwrap();
    assert!(!temp.path().join("gammaloop_state").exists());
}

#[test]
fn resource_tree_paths_and_output_override_do_not_rewrite_card() {
    initialize();
    let temp = tempfile::tempdir().unwrap();
    let resources = temp.path().join("resources");
    let directory = resources.join("states/my process/LO");
    std::fs::create_dir_all(&directory).unwrap();
    let card = directory.join("run.toml");
    let source = r#"
        [cli_settings.state]
        folder = "states/my process/LO/state"
        [[command_blocks]]
        name = "generate"
        commands = ["import model sm-default.json", "save state -o"]
    "#;
    std::fs::write(&card, source).unwrap();
    let mut options = args(
        &resources,
        "states/my process/LO/run.toml",
        Some("run generate"),
    );
    let prepared = prepare(&options).unwrap();
    assert_eq!(prepared.output, directory.join("state"));
    assert_eq!(prepared.card.as_deref(), Some(card.as_path()));
    assert_eq!(prepared.cwd, resources);
    options.output = Some("states/another output".into());
    assert_eq!(
        prepare(&options).unwrap().output,
        resources.join("states/another output")
    );
    options.output = Some(temp.path().join("absolute output"));
    assert_eq!(
        prepare(&options).unwrap().output,
        temp.path().join("absolute output")
    );
    assert_eq!(std::fs::read_to_string(card).unwrap(), source);
    assert!(!directory.join("state").exists());
}

#[test]
fn validation_rejects_existing_output_and_unknown_blocks_before_execution() {
    initialize();
    let temp = tempfile::tempdir().unwrap();
    let card = temp.path().join("run.toml");
    std::fs::write(&card, "commands = [\"import model scalars\"]").unwrap();
    let mut options = args(temp.path(), "run.toml", Some("run missing"));
    assert!(
        prepare(&options)
            .err()
            .unwrap()
            .to_string()
            .contains("missing")
    );
    options.command = None;
    let prepared = prepare(&options).unwrap();
    assert_eq!(prepared.output, temp.path().join("gammaloop_state"));
    std::fs::create_dir(&prepared.output).unwrap();
    let marker = prepared.output.join("keep.txt");
    std::fs::write(&marker, "untouched").unwrap();
    assert!(
        prepare(&options)
            .err()
            .unwrap()
            .to_string()
            .contains("already exists")
    );
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "untouched");
}

#[test]
fn block_only_cards_need_an_explicit_command() {
    initialize();
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("run.toml"),
        "[[command_blocks]]\nname = \"generate\"\ncommands = [\"save state\"]",
    )
    .unwrap();
    let error = prepare(&args(temp.path(), "run.toml", None)).err().unwrap();
    assert!(error.to_string().contains("--command 'run BLOCK'"));
    assert!(!temp.path().join("gammaloop_state").exists());
}

#[test]
fn native_card_execution_saves_once_honors_quit_and_requires_output() {
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(|| {
            initialize();
            let temp = tempfile::tempdir().unwrap();
            let cases = [
                // A second execution of the top-level commands would fail strict saving.
                (
                    "once",
                    r#"commands = ["import model scalars", "save state --strict"]"#,
                    None,
                    true,
                ),
                (
                    "block",
                    r#"
                commands = ["import model sm-default.json"]
                [[command_blocks]]
                name = "generate"
                commands = ["save state -o"]
            "#,
                    Some("run generate"),
                    true,
                ),
                // quit saves and prevents the appended command from executing.
                (
                    "quit",
                    r#"commands = ["import model scalars", "quit"]"#,
                    Some("import model ./absent.json"),
                    true,
                ),
                (
                    "quit_no_save",
                    r#"commands = ["import model scalars", "quit -n"]"#,
                    Some("save state -o"),
                    false,
                ),
                (
                    "saved_quit",
                    r#"commands = ["import model scalars", "save state --strict", "quit -n"]"#,
                    Some("import model ./absent.json"),
                    true,
                ),
                (
                    "implicit_save",
                    r#"commands = ["import model scalars"]"#,
                    None,
                    true,
                ),
            ];
            for (name, source, command, success) in cases {
                let card = format!("{name}.toml");
                std::fs::write(temp.path().join(&card), source).unwrap();
                let mut options = args(temp.path(), &card, command);
                options.output = Some(name.into());
                let prepared = prepare(&options).unwrap();
                let output = prepared.output.clone();
                // Built-in imports and absolute output paths need no process cwd change.
                let result = execute(prepared);
                if success {
                    result.unwrap();
                    assert!(output.join("state_manifest.toml").is_file());
                    assert!(output.join("model.json").is_file());
                } else {
                    assert!(
                        result
                            .unwrap_err()
                            .to_string()
                            .contains("no state was saved")
                    );
                    assert!(!output.join("state_manifest.toml").exists());
                }
                assert_eq!(
                    std::fs::read_to_string(temp.path().join(card)).unwrap(),
                    source
                );
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn configuration_after_intermediate_save_is_persisted() {
    initialize();
    let temp = tempfile::tempdir().unwrap();
    let source = r#"
commands = ["import model scalars", "save state -o"]
[[command_blocks]]
name = "configure"
commands = ["""set default-runtime string '
[quantities.integral]
type = "integral"
[observables.jet_pt_002]
quantity = "integral"
title = "jet_pt"
kind = "discrete"
domain = { type = "single_bin" }
labels = { type = "custom", labels = ["total"] }
[observables.jet_pt_050]
quantity = "integral"
title = "jet_pt"
kind = "discrete"
domain = { type = "single_bin" }
labels = { type = "custom", labels = ["total"] }
'"""]
"#;
    std::fs::write(temp.path().join("run.toml"), source).unwrap();
    let prepared = prepare(&args(temp.path(), "run.toml", Some("run configure"))).unwrap();
    let output = prepared.output.clone();
    execute(prepared).unwrap();
    let saved: toml::Value = toml::from_str(
        &std::fs::read_to_string(output.join("default_runtime_settings.toml")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        saved["observables"]["jet_pt_002"]["title"].as_str(),
        Some("jet_pt")
    );
    assert_eq!(
        saved["observables"]["jet_pt_050"]["title"].as_str(),
        Some("jet_pt")
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("run.toml")).unwrap(),
        source
    );
}

#[test]
fn bundled_and_custom_cli_modes_preserve_existing_commands() {
    initialize();
    let temp = tempfile::tempdir().unwrap();
    let options =
        Args::try_parse_from(["prepare", "--cwd", temp.path().to_str().unwrap(), "--check"])
            .unwrap();
    let prepared = prepare(&options).unwrap();
    assert!(prepared.card.is_none());
    assert!(prepared.command.is_some());
    assert_eq!(
        prepared.output,
        temp.path().join("resources/states/showcase/gg_hhh")
    );
    assert!(!prepared.output.exists());
    let options = Args::try_parse_from([
        "prepare",
        "my example",
        "--cwd",
        temp.path().to_str().unwrap(),
    ])
    .unwrap();
    assert_eq!(
        prepare(&options).unwrap().output,
        temp.path().join("my example")
    );
    assert!(Args::try_parse_from(["prepare", "output", "--card", "card.toml"]).is_err());
    assert!(Args::try_parse_from(["prepare", "output", "--output", "other"]).is_err());
}
