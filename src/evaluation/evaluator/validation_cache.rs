//! Small validation metadata, shared across requests; evaluator instances are never cached.
use super::gammaloop_config::GammaLoopParams;
#[cfg(any(feature = "gammaloop", test))]
use crate::Domain;
use crate::{EngineError, EvaluatorConfig};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
#[cfg(feature = "gammaloop")]
use std::sync::LazyLock;
#[cfg(any(feature = "gammaloop", test))]
use std::sync::{Arc, Mutex};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ValidationResources(BTreeMap<PathBuf, String>);

impl ValidationResources {
    pub(crate) fn include(&mut self, evaluator: &EvaluatorConfig) -> Result<(), EngineError> {
        if let EvaluatorConfig::Gammaloop { params } = evaluator {
            if !params.preprocessing.read_only || !params.preprocessing.commands.is_empty() {
                return Ok(());
            }
            let path = state_path(params)?;
            if !self.0.contains_key(&path) {
                self.0.insert(path.clone(), fingerprint(&path)?);
            }
        }
        Ok(())
    }

    pub(crate) fn verify(&self) -> Result<(), EngineError> {
        for (path, expected) in &self.0 {
            if &fingerprint(path)? != expected {
                return Err(EngineError::invalid_input(
                    "evaluator state changed; review a fresh preview before applying",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn extend(&mut self, other: Self) -> Result<(), EngineError> {
        for (path, stamp) in other.0 {
            if self.0.get(&path).is_some_and(|old| old != &stamp) {
                return Err(EngineError::invalid_input(
                    "evaluator state changed during validation; retry",
                ));
            }
            self.0.insert(path, stamp);
        }
        Ok(())
    }
}

fn io_error(error: impl std::fmt::Display) -> EngineError {
    EngineError::build(format!("cannot inspect evaluator state: {error}"))
}

fn state_path(params: &GammaLoopParams) -> Result<PathBuf, EngineError> {
    crate::resources::resolve_resource_path(&params.state_folder)
        .map_err(io_error)?
        .canonicalize()
        .map_err(io_error)
}

/// Hash small configuration contents and file identities, not the large integrand binaries.
/// ctime/inode also catch atomic replacements and same-size edits preserving mtime on Unix.
fn fingerprint(root: &Path) -> Result<String, EngineError> {
    fn visit(
        path: &Path,
        hash: &mut Sha256,
        visited: &mut BTreeSet<PathBuf>,
    ) -> Result<(), EngineError> {
        let canonical = path.canonicalize().map_err(io_error)?;
        hash.update(path.as_os_str().as_encoded_bytes());
        hash.update(canonical.as_os_str().as_encoded_bytes());
        let metadata = fs::metadata(&canonical).map_err(io_error)?;
        if metadata.is_dir() {
            if !visited.insert(canonical) {
                return Ok(());
            }
            let mut entries = fs::read_dir(path)
                .map_err(io_error)?
                .map(|entry| entry.map(|e| e.path()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(io_error)?;
            entries.sort();
            for entry in entries {
                // Logs and rendered graph documents are not evaluator inputs.
                if entry.file_name().is_some_and(|name| name == "logs") {
                    continue;
                }
                if entry.is_dir()
                    || entry.extension().is_some_and(|ext| {
                        ["toml", "json", "bin", "so", "dylib", "dll", "wasm"]
                            .contains(&ext.to_str().unwrap_or(""))
                    })
                {
                    visit(&entry, hash, visited)?;
                }
            }
        } else {
            hash.update(metadata.len().to_le_bytes());
            hash.update(format!("{:?}", metadata.modified().map_err(io_error)?));
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                hash.update(metadata.dev().to_le_bytes());
                hash.update(metadata.ino().to_le_bytes());
                hash.update(metadata.ctime().to_le_bytes());
                hash.update(metadata.ctime_nsec().to_le_bytes());
            }
            if metadata.len() <= 1024 * 1024
                && path
                    .extension()
                    .is_some_and(|ext| ext == "toml" || ext == "json")
            {
                hash.update(fs::read(path).map_err(io_error)?);
            }
        }
        Ok(())
    }
    let mut hash = Sha256::new();
    visit(root, &mut hash, &mut BTreeSet::new())?;
    Ok(format!("{:x}", hash.finalize()))
}

#[cfg(any(feature = "gammaloop", test))]
type Slot = Arc<Mutex<Option<(String, Domain)>>>;

#[cfg(any(feature = "gammaloop", test))]
#[derive(Default)]
struct MetadataCache(Mutex<BTreeMap<String, Slot>>);

#[cfg(any(feature = "gammaloop", test))]
impl MetadataCache {
    fn resolve(
        &self,
        params: GammaLoopParams,
        load: impl FnOnce(GammaLoopParams) -> Result<Domain, EngineError>,
    ) -> Result<Domain, EngineError> {
        // Arbitrary preprocessing can execute commands or depend on external inputs.
        if !params.preprocessing.read_only || !params.preprocessing.commands.is_empty() {
            return load(params);
        }
        let mut params = params;
        params.state_folder = state_path(&params)?;
        let key = serde_json::to_string(&params).map_err(io_error)?;
        let slot = {
            let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = entries.get(&key) {
                slot.clone()
            } else {
                if entries.len() >= 64
                    && let Some(old) = entries
                        .iter()
                        .find(|(_, v)| Arc::strong_count(v) == 1)
                        .map(|(k, _)| k.clone())
                {
                    entries.remove(&old);
                }
                let slot = Slot::default();
                if entries.len() < 64 {
                    entries.insert(key, slot.clone());
                }
                slot
            }
        };
        // One in-flight discovery per configuration. Recheck files after waiting.
        let mut saved = slot.lock().unwrap_or_else(|e| e.into_inner());
        let before = fingerprint(&params.state_folder)?;
        if let Some((stamp, domain)) = saved.as_ref()
            && stamp == &before
        {
            return Ok(domain.clone());
        }
        *saved = None;
        let path = params.state_folder.clone();
        let domain = load(params)?;
        if fingerprint(&path)? != before {
            return Err(EngineError::invalid_input(
                "evaluator state changed during validation; retry",
            ));
        }
        *saved = Some((before, domain.clone()));
        Ok(domain)
    }
}

#[cfg(feature = "gammaloop")]
pub(super) fn resolve_domain(params: GammaLoopParams) -> Result<Domain, EngineError> {
    static CACHE: LazyLock<MetadataCache> = LazyLock::new(MetadataCache::default);
    CACHE.resolve(
        params,
        super::gammaloop::GammaLoopEvaluator::resolve_domain_from_params,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn fixture() -> (tempfile::TempDir, GammaLoopParams) {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("settings.toml"), "dimensions=1").unwrap();
        let params = GammaLoopParams {
            state_folder: temp.path().to_owned(),
            ..Default::default()
        };
        (temp, params)
    }

    #[test]
    fn shares_discovery_and_invalidates_modified_or_replaced_state() {
        let (temp, params) = fixture();
        let cache = MetadataCache::default();
        let calls = AtomicUsize::new(0);
        let load = |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(Domain::continuous(1))
        };
        cache.resolve(params.clone(), load).unwrap();
        cache.resolve(params.clone(), load).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        fs::write(temp.path().join("settings.toml"), "dimensions=2").unwrap();
        cache.resolve(params.clone(), load).unwrap();
        let mut changed = params.clone();
        changed.graph_groups = Some(vec![1]);
        cache.resolve(changed, load).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        fs::write(temp.path().join("integrand.bin"), b"one").unwrap();
        cache.resolve(params.clone(), load).unwrap();
        fs::write(temp.path().join("replacement"), b"two").unwrap();
        fs::rename(
            temp.path().join("replacement"),
            temp.path().join("integrand.bin"),
        )
        .unwrap();
        cache.resolve(params, load).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 5);
    }

    #[test]
    fn concurrent_requests_share_one_load_and_failures_are_retryable() {
        let (_temp, params) = fixture();
        let cache = MetadataCache::default();
        assert!(
            cache
                .resolve(params.clone(), |_| Err(EngineError::build("failed")))
                .is_err()
        );
        let calls = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let (cache, params, calls) = (&cache, params.clone(), &calls);
                scope.spawn(move || {
                    cache
                        .resolve(params, |_| {
                            calls.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(std::time::Duration::from_millis(20));
                            Ok(Domain::continuous(1))
                        })
                        .unwrap()
                });
            }
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn preprocessing_is_not_cached_and_preview_detects_changes() {
        let (temp, mut params) = fixture();
        let mut resources = ValidationResources::default();
        resources
            .include(&EvaluatorConfig::Gammaloop {
                params: params.clone(),
            })
            .unwrap();
        resources.verify().unwrap();
        let cache = MetadataCache::default();
        let calls = AtomicUsize::new(0);
        params.preprocessing.commands.push("custom command".into());
        for _ in 0..2 {
            cache
                .resolve(params.clone(), |_| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(Domain::continuous(1))
                })
                .unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        fs::write(temp.path().join("settings.toml"), "dimensions=3").unwrap();
        assert!(resources.verify().is_err());
    }

    #[test]
    fn changed_state_during_discovery_is_not_published() {
        let (temp, params) = fixture();
        let cache = MetadataCache::default();
        let mut old = ValidationResources::default();
        old.include(&EvaluatorConfig::Gammaloop {
            params: params.clone(),
        })
        .unwrap();
        assert!(
            cache
                .resolve(params.clone(), |_| {
                    fs::write(temp.path().join("settings.toml"), "dimensions=2").unwrap();
                    Ok(Domain::continuous(1))
                })
                .is_err()
        );
        let mut new = ValidationResources::default();
        new.include(&EvaluatorConfig::Gammaloop {
            params: params.clone(),
        })
        .unwrap();
        assert!(old.extend(new).is_err());
        assert_eq!(
            cache
                .resolve(params, |_| Ok(Domain::continuous(2)))
                .unwrap(),
            Domain::continuous(2)
        );
    }
}
