use crate::api::ApiError;
use serde::Serialize;
use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

pub(crate) const TEMPLATE_FILE_ROUTE: &str = "/templates/:kind/*name";

#[derive(Debug, Clone, Serialize)]
pub struct TemplateFile {
    pub name: String,
    pub toml: String,
}

/// Lists template-relative paths. Hidden folders and the root support/ tree
/// contain helpers rather than selectable templates; direct loading still works.
pub fn list_templates(dir: &Path) -> Result<Vec<String>, ApiError> {
    let root = match dir.canonicalize() {
        Ok(root) => root,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_error(dir, error)),
    };
    let mut items = Vec::new();
    collect_templates(&root, Path::new(""), &mut BTreeSet::new(), &mut items)?;
    items.sort();
    Ok(items)
}

fn collect_templates(
    root: &Path,
    relative: &Path,
    ancestors: &mut BTreeSet<PathBuf>,
    items: &mut Vec<String>,
) -> Result<(), ApiError> {
    let dir = root.join(relative);
    let resolved = dir.canonicalize().map_err(|error| io_error(&dir, error))?;
    if !resolved.starts_with(root) || !ancestors.insert(resolved.clone()) {
        return Ok(());
    }
    for entry in fs::read_dir(&dir).map_err(|error| io_error(&dir, error))? {
        let entry = entry.map_err(|error| io_error(&dir, error))?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.starts_with('.') || (relative.as_os_str().is_empty() && name == "support") {
            continue;
        }
        let path = entry.path();
        // Do not expose dangling links or links outside the template root.
        let Ok(resolved_entry) = path.canonicalize() else {
            continue;
        };
        if !resolved_entry.starts_with(root) {
            continue;
        }
        let relative = relative.join(name);
        if resolved_entry.is_dir() {
            collect_templates(root, &relative, ancestors, items)?;
        } else if resolved_entry.is_file() && path.extension().is_some_and(|ext| ext == "toml") {
            let name = relative
                .iter()
                .map(|part| part.to_str().expect("UTF-8 entry name"))
                .collect::<Vec<_>>()
                .join("/");
            if normalize_template_name(&name).is_ok_and(|normalized| normalized == name) {
                items.push(name);
            }
        }
    }
    ancestors.remove(&resolved);
    Ok(())
}

/// Loads a named template file from a template directory.
pub fn load_template(dir: &Path, name: &str) -> Result<TemplateFile, ApiError> {
    let name = normalize_template_name(name)?;
    let path = existing_template_path(dir, &name)?;
    let toml = fs::read_to_string(&path)
        .map_err(|err| ApiError::Internal(format!("failed reading {}: {err}", path.display())))?;
    Ok(TemplateFile { name, toml })
}

/// Saves a named template file in a template directory.
pub fn save_template(dir: &Path, name: &str, toml: &str) -> Result<TemplateFile, ApiError> {
    let name = normalize_template_name(name)?;
    fs::create_dir_all(dir).map_err(|err| {
        ApiError::Internal(format!(
            "failed creating template directory {}: {err}",
            dir.display()
        ))
    })?;
    let root = dir.canonicalize().map_err(|error| io_error(dir, error))?;
    let mut parent = root.clone();
    let relative = Path::new(&name);
    for part in relative.parent().into_iter().flat_map(Path::components) {
        let next = parent.join(part.as_os_str());
        match fs::symlink_metadata(&next) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {
                fs::create_dir(&next).map_err(|error| io_error(&next, error))?;
            }
            Err(error) => return Err(io_error(&next, error)),
        }
        parent = contained_path(&root, &next)?;
        if !parent.is_dir() {
            return Err(ApiError::BadRequest(
                "template parent is not a directory".into(),
            ));
        }
    }
    let path = parent.join(relative.file_name().expect("normalized file name"));
    if fs::symlink_metadata(&path).is_ok() {
        contained_path(&root, &path)?;
    }
    fs::write(&path, toml)
        .map_err(|err| ApiError::Internal(format!("failed writing {}: {err}", path.display())))?;
    Ok(TemplateFile {
        name,
        toml: toml.to_string(),
    })
}

/// Deletes a named template file from a template directory.
pub fn delete_template(dir: &Path, name: &str) -> Result<(), ApiError> {
    let name = normalize_template_name(name)?;
    let path = existing_template_path(dir, &name)?;
    fs::remove_file(&path)
        .map_err(|err| ApiError::Internal(format!("failed deleting {}: {err}", path.display())))?;
    Ok(())
}

fn normalize_template_name(name: &str) -> Result<String, ApiError> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
        || trimmed
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        || Path::new(trimmed)
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(ApiError::BadRequest("invalid template name".to_string()));
    }
    let normalized = if trimmed.ends_with(".toml") {
        trimmed.to_string()
    } else {
        format!("{trimmed}.toml")
    };
    Ok(normalized)
}

fn existing_template_path(dir: &Path, name: &str) -> Result<PathBuf, ApiError> {
    let root = dir.canonicalize().map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            ApiError::NotFound(format!("template {name} not found"))
        } else {
            io_error(dir, error)
        }
    })?;
    let path = root.join(name);
    contained_path(&root, &path)?;
    if !path.is_file() {
        return Err(ApiError::NotFound(format!("template {name} not found")));
    }
    Ok(path)
}

fn contained_path(root: &Path, path: &Path) -> Result<PathBuf, ApiError> {
    let resolved = path.canonicalize().map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            ApiError::NotFound(format!("template path {} not found", path.display()))
        } else {
            io_error(path, error)
        }
    })?;
    if !resolved.starts_with(root) {
        return Err(ApiError::BadRequest(
            "template path must stay inside its template directory".into(),
        ));
    }
    Ok(resolved)
}

fn io_error(path: &Path, error: std::io::Error) -> ApiError {
    ApiError::Internal(format!("template path {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loading_a_run_template_preserves_file_references() {
        let dir = tempfile::tempdir().unwrap();
        let raw = "kind = 'integration_campaign'\nname = 'campaign'\n[[children]]\nname = 'child'\nrun = { file = 'integrations/child.toml' }\n";
        fs::write(dir.path().join("campaign.toml"), raw).unwrap();

        let template = load_template(dir.path(), "campaign.toml").unwrap();

        assert_eq!(template.toml, raw);
    }

    #[test]
    fn nested_templates_keep_full_names_and_support_file_operations() {
        let dir = tempfile::tempdir().unwrap();
        save_template(dir.path(), "sample", "name='root'").unwrap();
        save_template(dir.path(), "physics/lo/sample", "name='lo'").unwrap();
        let nested = save_template(dir.path(), "physics/nlo/sample.toml", "name='nlo'").unwrap();
        assert_eq!(nested.name, "physics/nlo/sample.toml");
        assert_eq!(
            list_templates(dir.path()).unwrap(),
            vec![
                "physics/lo/sample.toml",
                "physics/nlo/sample.toml",
                "sample.toml"
            ]
        );
        assert_eq!(
            load_template(dir.path(), "physics/nlo/sample")
                .unwrap()
                .toml,
            "name='nlo'"
        );
        save_template(dir.path(), "physics/nlo/sample", "name='updated'").unwrap();
        assert_eq!(
            load_template(dir.path(), "physics/nlo/sample.toml")
                .unwrap()
                .toml,
            "name='updated'"
        );
        delete_template(dir.path(), "physics/nlo/sample").unwrap();
        assert!(load_template(dir.path(), "physics/nlo/sample").is_err());
        assert_eq!(
            load_template(dir.path(), "physics/lo/sample").unwrap().toml,
            "name='lo'"
        );
    }

    #[test]
    fn helper_trees_are_hidden_but_remain_loadable_without_rewriting_references() {
        let dir = tempfile::tempdir().unwrap();
        let raw = "kind='integration_campaign'\nname='nested'\nstop_condition={max_total_samples=1}\n[[children]]\nname='child'\nrun={file='support/nested/child.toml'}\n";
        let helper =
            "name='helper'\n[[task_queue]]\nkind='sample'\nstop_condition={max_samples=1}\n";
        save_template(dir.path(), "physics/campaign.toml", raw).unwrap();
        save_template(dir.path(), "support/nested/child.toml", helper).unwrap();
        save_template(dir.path(), "physics/.private/draft.toml", "name='draft'").unwrap();
        fs::write(dir.path().join("physics/readme.txt"), "notes").unwrap();
        assert_eq!(
            list_templates(dir.path()).unwrap(),
            ["physics/campaign.toml"]
        );
        assert_eq!(
            load_template(dir.path(), "physics/campaign.toml")
                .unwrap()
                .toml,
            raw
        );
        assert_eq!(
            load_template(dir.path(), "support/nested/child.toml")
                .unwrap()
                .toml,
            helper
        );
        crate::api::runs::parse_run_add_config_toml_from_base(raw, dir.path()).unwrap();
        assert!(
            list_templates(&dir.path().join("missing"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn template_paths_reject_traversal_and_empty_components() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "",
            "../outside.toml",
            "/outside.toml",
            "folder/../outside.toml",
            "./file.toml",
            "folder//file.toml",
            "folder/",
            "folder\\file.toml",
            "bad\0name.toml",
        ] {
            assert!(load_template(dir.path(), name).is_err(), "{name:?}");
            assert!(
                save_template(dir.path(), name, "name='bad'").is_err(),
                "{name:?}"
            );
            assert!(delete_template(dir.path(), name).is_err(), "{name:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn links_cannot_escape_the_root_and_directory_cycles_are_skipped() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("card.toml"), "untouched").unwrap();
        save_template(dir.path(), "group/card", "name='inside'").unwrap();
        symlink(outside.path(), dir.path().join("escape")).unwrap();
        symlink(
            outside.path().join("card.toml"),
            dir.path().join("outside.toml"),
        )
        .unwrap();
        symlink(dir.path(), dir.path().join("loop")).unwrap();
        symlink(dir.path().join("group"), dir.path().join("alias")).unwrap();
        assert_eq!(
            list_templates(dir.path()).unwrap(),
            ["alias/card.toml", "group/card.toml"]
        );
        assert_eq!(
            load_template(dir.path(), "alias/card").unwrap().toml,
            "name='inside'"
        );
        for name in ["escape/card.toml", "outside.toml", "escape/new/card.toml"] {
            assert!(load_template(dir.path(), name).is_err());
            assert!(save_template(dir.path(), name, "bad").is_err());
            assert!(delete_template(dir.path(), name).is_err());
        }
        assert_eq!(
            fs::read_to_string(outside.path().join("card.toml")).unwrap(),
            "untouched"
        );
        assert!(!outside.path().join("new").exists());
    }

    #[tokio::test]
    async fn template_route_accepts_nested_and_encoded_paths() {
        use axum::{Json, Router, extract::Path as AxumPath, routing::get};
        let dir = tempfile::tempdir().unwrap();
        save_template(dir.path(), "root", "name='root'").unwrap();
        save_template(dir.path(), "physics/nlo set/card", "name='nested'").unwrap();
        let path = dir.path().to_owned();
        let app = Router::new().route(
            TEMPLATE_FILE_ROUTE,
            get(move |AxumPath((_kind, name)): AxumPath<(String, String)>| {
                let path = path.clone();
                async move { load_template(&path, &name).map(Json) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for (url, name) in [
            ("root.toml", "root.toml"),
            ("physics/nlo%20set/card.toml", "physics/nlo set/card.toml"),
            (
                "physics%2Fnlo%20set%2Fcard.toml",
                "physics/nlo set/card.toml",
            ),
        ] {
            let response = reqwest::get(format!("http://{address}/templates/runs/{url}"))
                .await
                .unwrap();
            assert!(response.status().is_success());
            let value: serde_json::Value =
                serde_json::from_str(&response.text().await.unwrap()).unwrap();
            assert_eq!(value["name"], name);
        }
        server.abort();
    }
}
