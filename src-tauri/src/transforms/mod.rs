//! Transform engine: manifest registry, subprocess runner (JSON over stdin/stdout, contract v1 in
//! CLAUDE.md) and per-transform rate limiting.
//!
//! Transforms come from two folders, each with a `manifest.json`: the built-in one shipped with the app
//! and the user's own (in the app data folder). A user transform whose id clashes with a built-in one is
//! skipped. User transforms run in their own folder with the built-in folder on `PYTHONPATH`, so they can
//! `from osint_transform import Transform, main`.

pub mod manifest;
pub mod runner;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::sync::{Mutex, Semaphore};

pub use manifest::{Manifest, ManifestEntry, TransformSource};
pub use runner::{InputEntity, TransformRequest, TransformResponse};

use crate::error::{AppError, AppResult};
use crate::vault::SecretStore;

const MANIFEST_FILE: &str = "manifest.json";

/// Starter manifest written when the user opens their (still empty) transforms folder.
pub const USER_MANIFEST_TEMPLATE: &str = "{\n  \"contract_version\": 1,\n  \"transforms\": []\n}\n";

/// How a lookup may use the network.
#[derive(Debug, Clone, Default)]
pub struct Network {
    /// Route through this proxy (`OSINT_PROXY`); never falls back to a direct connection.
    pub proxy: Option<String>,
    /// Let the lookup reach local and private addresses (localhost, 192.168.x.x, …). Off by default;
    /// the UI only sets it for lookups the user runs themself, never for the AI investigator's.
    pub allow_private: bool,
}

fn run_options(net: Network) -> AppResult<runner::RunOptions> {
    let mut opts = runner::RunOptions::default();
    if let Some(p) = net.proxy.filter(|p| !p.trim().is_empty()) {
        opts.env.push(("OSINT_PROXY".into(), runner::validate_proxy(&p)?));
    }
    if net.allow_private {
        opts.env.push(("OSINT_ALLOW_PRIVATE_NETWORK".into(), "1".into()));
    }
    Ok(opts)
}

/// The loaded transforms, plus problems with the user's folder (shown in Settings, never fatal).
struct Registry {
    transforms: Vec<ManifestEntry>,
    warnings: Vec<String>,
}

/// Where transforms come from, for Settings ▸ Your transforms.
#[derive(Debug, Clone, Serialize)]
pub struct FolderInfo {
    pub builtin_dir: PathBuf,
    pub user_dir: Option<PathBuf>,
    pub builtin_count: usize,
    pub user_count: usize,
    pub warnings: Vec<String>,
    /// Set when the built-in manifest itself could not be loaded.
    pub error: Option<String>,
}

/// One API key some transform needs, for Settings ▸ API keys. Never carries the key itself.
#[derive(Debug, Clone, Serialize)]
pub struct KeyStatus {
    pub name: String,
    pub set: bool,
    /// Some transform cannot run without it (otherwise it only adds results when stored).
    pub required: bool,
    /// Names of the transforms that use it.
    pub used_by: Vec<String>,
}

/// Shared state managed by Tauri.
pub struct TransformEngine {
    pub builtin_dir: PathBuf,
    pub user_dir: Option<PathBuf>,
    keys: Arc<dyn SecretStore>,
    registry: RwLock<Result<Registry, String>>,
    limits: Mutex<HashMap<String, Arc<Limiter>>>,
}

struct Limiter {
    slots: Semaphore,
    min_interval: Duration,
    last_start: Mutex<Option<Instant>>,
}

fn read_registry(builtin_dir: &Path, user_dir: Option<&Path>) -> Result<Registry, String> {
    let mut transforms = Manifest::load(&builtin_dir.join(MANIFEST_FILE)).map_err(|e| e.to_string())?.transforms;
    for t in &mut transforms {
        t.source = TransformSource::Builtin;
        t.dir = builtin_dir.to_owned();
    }
    let mut warnings = Vec::new();
    if let Some(dir) = user_dir {
        let path = dir.join(MANIFEST_FILE);
        if path.is_file() {
            match Manifest::load(&path) {
                Ok(m) => {
                    let taken: HashSet<String> = transforms.iter().map(|t| t.id.clone()).collect();
                    for mut t in m.transforms {
                        if taken.contains(&t.id) {
                            warnings.push(format!("{}: skipped, a built-in lookup already uses the id {:?}", t.name, t.id));
                            continue;
                        }
                        t.source = TransformSource::User;
                        t.dir = dir.to_owned();
                        transforms.push(t);
                    }
                }
                Err(e) => warnings.push(format!("{}: {e}", path.display())),
            }
        }
    }
    Ok(Registry { transforms, warnings })
}

impl TransformEngine {
    pub fn load(builtin_dir: PathBuf, user_dir: Option<PathBuf>, keys: Arc<dyn SecretStore>) -> Self {
        let registry = read_registry(&builtin_dir, user_dir.as_deref());
        Self { builtin_dir, user_dir, keys, registry: RwLock::new(registry), limits: Mutex::new(HashMap::new()) }
    }

    /// Every registered transform, built-in first.
    pub fn transforms(&self) -> AppResult<Vec<ManifestEntry>> {
        match &*self.registry.read().unwrap() {
            Ok(r) => Ok(r.transforms.clone()),
            Err(e) => Err(AppError::Storage(format!("transform manifest unavailable: {e}"))),
        }
    }

    pub fn get(&self, transform_id: &str) -> AppResult<ManifestEntry> {
        self.transforms()?.into_iter().find(|t| t.id == transform_id).ok_or_else(|| AppError::NotFound(format!("transform {transform_id}")))
    }

    pub fn folder_info(&self) -> FolderInfo {
        let reg = self.registry.read().unwrap();
        let (builtin_count, user_count, warnings, error) = match &*reg {
            Ok(r) => {
                let user = r.transforms.iter().filter(|t| t.source == TransformSource::User).count();
                (r.transforms.len() - user, user, r.warnings.clone(), None)
            }
            Err(e) => (0, 0, vec![], Some(e.clone())),
        };
        FolderInfo { builtin_dir: self.builtin_dir.clone(), user_dir: self.user_dir.clone(), builtin_count, user_count, warnings, error }
    }

    /// Re-read both manifests (after the user edited theirs).
    pub async fn reload(&self) -> FolderInfo {
        let registry = read_registry(&self.builtin_dir, self.user_dir.as_deref());
        *self.registry.write().unwrap() = registry;
        // Rate limits may have changed; running jobs keep their own limiter.
        self.limits.lock().await.clear();
        self.folder_info()
    }

    /// Create the user's transforms folder with an empty manifest, if it doesn't exist yet.
    pub fn ensure_user_dir(&self) -> AppResult<PathBuf> {
        let dir = self.user_dir.clone().ok_or_else(|| AppError::Unavailable("no app data folder for your transforms".into()))?;
        std::fs::create_dir_all(&dir)?;
        let manifest = dir.join(MANIFEST_FILE);
        if !manifest.exists() {
            std::fs::write(&manifest, USER_MANIFEST_TEMPLATE)?;
        }
        Ok(dir)
    }

    /// The API keys the registered transforms need and whether each is in the vault.
    pub fn key_status(&self) -> AppResult<Vec<KeyStatus>> {
        let mut used: BTreeMap<String, (bool, Vec<String>)> = BTreeMap::new();
        for t in self.transforms()? {
            for (k, required) in t.requires_keys.iter().map(|k| (k, true)).chain(t.optional_keys.iter().map(|k| (k, false))) {
                let e = used.entry(k.clone()).or_default();
                e.0 |= required;
                if !e.1.contains(&t.name) {
                    e.1.push(t.name.clone());
                }
            }
        }
        used.into_iter()
            .map(|(name, (required, used_by))| {
                let set = self.keys.get(&name)?.is_some_and(|v| !v.is_empty());
                Ok(KeyStatus { name, set, required, used_by })
            })
            .collect()
    }

    pub fn keys(&self) -> &dyn SecretStore {
        &*self.keys
    }

    /// Run a transform, honouring its `rate_limit`. `on_log` receives each stderr line.
    pub async fn run(
        &self,
        transform_id: &str,
        entity: InputEntity,
        params: serde_json::Map<String, serde_json::Value>,
        net: Network,
        on_log: impl Fn(&str) + Send + Sync + 'static,
    ) -> AppResult<TransformResponse> {
        let mut opts = run_options(net)?;
        let entry = self.get(transform_id)?;
        if !entry.input_types.contains(&entity.entity_type) {
            return Err(AppError::InvalidInput(format!("{} does not accept {} input", entry.id, entity.entity_type.as_str())));
        }
        if !entry.requires_keys.is_empty() || !entry.optional_keys.is_empty() {
            // The keychain can block (or ask the user for access), so keep it off the async workers.
            let (keys, required, optional) = (self.keys.clone(), entry.requires_keys.clone(), entry.optional_keys.clone());
            let found = tokio::task::spawn_blocking(move || {
                let mut found = crate::vault::resolve(&*keys, &required)?;
                found.extend(crate::vault::resolve_optional(&*keys, &optional)?);
                Ok::<_, AppError>(found)
            })
            .await
            .map_err(|e| AppError::Storage(format!("keychain task failed: {e}")))?
            .map_err(|e| match e {
                AppError::InvalidInput(m) => AppError::InvalidInput(format!("{}: {m}", entry.name)),
                other => other,
            })?;
            opts.env.extend(found);
        }
        if entry.source == TransformSource::User {
            opts.env.push(("PYTHONPATH".into(), self.builtin_dir.to_string_lossy().into_owned()));
        }

        let limiter = self.limiter(&entry).await;
        let _slot = limiter.slots.acquire().await.map_err(|_| AppError::Storage("rate limiter closed".into()))?;
        {
            let mut last = limiter.last_start.lock().await;
            if let Some(prev) = *last {
                let wait = limiter.min_interval.saturating_sub(prev.elapsed());
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
            }
            *last = Some(Instant::now());
        }

        let request = TransformRequest::new(&entry.id, entity, params);
        runner::run(&entry, &entry.dir, &request, &opts, on_log).await
    }

    /// Settings ▸ Test connection: run `net_check.py` (not a registered lookup) with the given proxy.
    pub async fn network_check(&self, proxy: Option<String>) -> AppResult<TransformResponse> {
        let opts = run_options(Network { proxy, allow_private: false })?;
        let entry = ManifestEntry {
            id: "net_check".into(),
            name: "Network check".into(),
            description: String::new(),
            command: vec!["python3".into(), "net_check.py".into()],
            input_types: vec![crate::model::EntityType::Url],
            output_types: vec![],
            timeout_s: 40,
            rate_limit: Default::default(),
            requires_keys: vec![],
            optional_keys: vec![],
            source: TransformSource::Builtin,
            dir: self.builtin_dir.clone(),
        };
        let entity = InputEntity {
            id: String::new(),
            entity_type: crate::model::EntityType::Url,
            value: "https://api.ipify.org".into(),
            properties: Default::default(),
        };
        let request = TransformRequest::new("net_check", entity, Default::default());
        runner::run(&entry, &self.builtin_dir, &request, &opts, |_| {}).await
    }

    async fn limiter(&self, entry: &ManifestEntry) -> Arc<Limiter> {
        let mut map = self.limits.lock().await;
        map.entry(entry.id.clone())
            .or_insert_with(|| {
                Arc::new(Limiter {
                    slots: Semaphore::new(entry.rate_limit.max_concurrent.max(1) as usize),
                    min_interval: Duration::from_millis(entry.rate_limit.min_interval_ms),
                    last_start: Mutex::new(None),
                })
            })
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::EntityType;
    use crate::vault::MemoryStore;

    const BUILTIN: &str = r#"{"contract_version":1,"transforms":[
        {"id":"echo_env","name":"Echo env","command":["python3","echo_env.py"],"input_types":["Domain"],"timeout_s":10,"requires_keys":["DEMO_KEY"],"optional_keys":["EXTRA_KEY"]}
    ]}"#;
    const ECHO_ENV: &str = r#"
import json, os, sys
sys.stdin.read()
print(json.dumps({"contract_version": 1, "entities": [], "data": {
    "key": os.environ.get("OSINT_KEY_DEMO_KEY"),
    "other": os.environ.get("OSINT_KEY_OTHER"),
    "extra": os.environ.get("OSINT_KEY_EXTRA_KEY"),
    "private": os.environ.get("OSINT_ALLOW_PRIVATE_NETWORK"),
    "pythonpath": os.environ.get("PYTHONPATH"),
    "cwd": os.getcwd()}}))
"#;

    fn domain() -> InputEntity {
        InputEntity { id: String::new(), entity_type: EntityType::Domain, value: "example.com".into(), properties: Default::default() }
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        builtin: PathBuf,
        user: PathBuf,
        keys: Arc<MemoryStore>,
        engine: TransformEngine,
    }

    fn fixture(user_manifest: Option<&str>) -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let builtin = tmp.path().join("builtin");
        let user = tmp.path().join("user");
        std::fs::create_dir_all(&builtin).unwrap();
        std::fs::write(builtin.join("manifest.json"), BUILTIN).unwrap();
        std::fs::write(builtin.join("echo_env.py"), ECHO_ENV).unwrap();
        if let Some(m) = user_manifest {
            std::fs::create_dir_all(&user).unwrap();
            std::fs::write(user.join("manifest.json"), m).unwrap();
            std::fs::write(user.join("mine.py"), ECHO_ENV).unwrap();
        }
        let keys = Arc::new(MemoryStore::default());
        let engine = TransformEngine::load(builtin.clone(), Some(user.clone()), keys.clone());
        Fixture { _tmp: tmp, builtin, user, keys, engine }
    }

    #[tokio::test]
    async fn keys_are_required_and_injected() {
        let f = fixture(None);
        let err = f.engine.run("echo_env", domain(), Default::default(), Network::default(), |_| {}).await.unwrap_err();
        assert!(err.to_string().contains("DEMO_KEY"), "{err}");
        let status = f.engine.key_status().unwrap();
        assert_eq!(status.len(), 2);
        assert!(status.iter().all(|k| !k.set));
        assert!(status.iter().find(|k| k.name == "EXTRA_KEY").is_some_and(|k| !k.required));

        f.keys.set("DEMO_KEY", "s3cret").unwrap();
        f.keys.set("OTHER", "not for this transform").unwrap();
        let data = f.engine.run("echo_env", domain(), Default::default(), Network::default(), |_| {}).await.unwrap().data.unwrap();
        assert_eq!(data["key"], "s3cret");
        assert!(data["other"].is_null(), "only declared keys are passed");
        assert!(data["extra"].is_null(), "a missing optional key is fine");
        assert!(data["private"].is_null(), "private addresses are blocked unless allowed");
        assert!(data["pythonpath"].is_null(), "built-in transforms get no PYTHONPATH");
        let status = f.engine.key_status().unwrap();
        assert_eq!((status[0].name.as_str(), status[0].set, status[0].required), ("DEMO_KEY", true, true));
        assert_eq!(status[0].used_by, vec!["Echo env"]);
        f.keys.set("EXTRA_KEY", "optional").unwrap();
        let data = f.engine.run("echo_env", domain(), Default::default(), Network::default(), |_| {}).await.unwrap().data.unwrap();
        assert_eq!(data["extra"], "optional");
        let net = Network { proxy: None, allow_private: true };
        let data = f.engine.run("echo_env", domain(), Default::default(), net, |_| {}).await.unwrap().data.unwrap();
        assert_eq!(data["private"], "1");
    }

    #[tokio::test]
    async fn user_transforms_load_run_in_their_folder_and_reload() {
        let user = r#"{"contract_version":1,"transforms":[
            {"id":"echo_env","name":"Clash","command":["python3","mine.py"],"input_types":["Domain"],"timeout_s":10},
            {"id":"mine","name":"Mine","command":["python3","mine.py"],"input_types":["Domain"],"timeout_s":10}
        ]}"#;
        let f = fixture(Some(user));
        let info = f.engine.folder_info();
        assert_eq!((info.builtin_count, info.user_count), (1, 1));
        assert!(info.warnings[0].contains("Clash"), "{:?}", info.warnings);
        assert_eq!(f.engine.get("echo_env").unwrap().source, TransformSource::Builtin);

        let data = f.engine.run("mine", domain(), Default::default(), Network::default(), |_| {}).await.unwrap().data.unwrap();
        assert_eq!(data["pythonpath"], f.builtin.to_string_lossy().as_ref());
        let cwd = std::fs::canonicalize(data["cwd"].as_str().unwrap()).unwrap();
        assert_eq!(cwd, std::fs::canonicalize(&f.user).unwrap());

        std::fs::write(f.user.join("manifest.json"), "{ not json").unwrap();
        let info = f.engine.reload().await;
        assert_eq!(info.user_count, 0);
        assert_eq!(info.warnings.len(), 1);
        assert!(f.engine.get("mine").is_err());
        assert!(f.engine.get("echo_env").is_ok(), "a broken user manifest never hides built-in lookups");
    }

    #[test]
    fn ensure_user_dir_writes_an_empty_manifest() {
        let f = fixture(None);
        let dir = f.engine.ensure_user_dir().unwrap();
        let text = std::fs::read_to_string(dir.join("manifest.json")).unwrap();
        assert_eq!(Manifest::parse(&text).unwrap().transforms.len(), 0);
        std::fs::write(dir.join("manifest.json"), "keep me").unwrap();
        f.engine.ensure_user_dir().unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("manifest.json")).unwrap(), "keep me");
    }
}
