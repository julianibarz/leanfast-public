//! Gives an engine that reads its imports from `LEAN_PATH`, as stock Lean does, the dependency
//! fingerprint of `lf_core::roots`: file-system work only, nothing of the engine is touched. The
//! remembered content hashes are kept in `STORE/deps-hashes.bin` across restarts.

use lf_core::cache::StoreLayout;
use lf_core::config::Config;
use lf_core::json::Json;
use lf_core::roots::RootFingerprints;
use lf_core::{CancelToken, CheckRequest, CheckResponse, Engine};
use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;

pub struct ByContent {
    engine: Arc<dyn Engine>,
    cfg: Config,
    roots: RootFingerprints,
    layout: StoreLayout,
}

impl ByContent {
    pub fn new(engine: Arc<dyn Engine>, cfg: &Config) -> Arc<ByContent> {
        let b = ByContent { engine, cfg: cfg.clone(), roots: RootFingerprints::new(), layout: StoreLayout::new(&cfg.store) };
        if cfg.deps_by_content {
            if let Err(e) = b.roots.load(&b.file()) {
                lf_core::platform::write_stderr(&format!("leanfastd: remembered content hashes not loaded: {e}\n"));
            }
        }
        Arc::new(b)
    }

    fn file(&self) -> PathBuf {
        self.layout.root.join("deps-hashes.bin")
    }
}

impl Engine for ByContent {
    fn check(&self, req: &CheckRequest, cancel: &CancelToken) -> CheckResponse {
        self.engine.check(req, cancel)
    }

    fn check_isolated(&self, req: &CheckRequest, cancel: &CancelToken) -> CheckResponse {
        self.engine.check_isolated(req, cancel)
    }

    fn kill(&self, id: u64) {
        self.engine.kill(id)
    }

    fn dependency_fingerprint(&self, req: &CheckRequest) -> Option<String> {
        if let Some(own) = self.engine.dependency_fingerprint(req) {
            return Some(own);
        }
        let lean_path = req.env_var("LEAN_PATH").unwrap_or("");
        // Static roots are not read, but the keys of their files count (`RootFingerprints`): a module
        // rebuilt under one is a new dependency, whatever its size and times.
        if !self.cfg.deps_by_content {
            return None;
        }
        let lib = self.cfg.toolchain_lib();
        self.roots.fingerprint_pinned(&req.cwd, lean_path, &|abs| self.cfg.is_static_root(abs), &|abs| lib.as_deref() == Some(abs))
    }

    fn check_memory(&self, id: u64) -> Option<u64> {
        self.engine.check_memory(id)
    }

    fn header_pass_age(&self) -> Option<std::time::Duration> {
        self.engine.header_pass_age()
    }

    fn external_memory(&self) -> u64 {
        self.engine.external_memory()
    }

    fn release_memory(&self) {
        self.engine.release_memory()
    }

    fn releasing(&self) -> bool {
        self.engine.releasing()
    }

    fn pause_store_writes(&self, paused: bool) {
        self.engine.pause_store_writes(paused)
    }

    fn status_json(&self) -> Option<String> {
        let r = &self.roots;
        let deps = Json::obj()
            .with("fingerprints", r.computed.load(Relaxed))
            .with("unknown", r.unknown.load(Relaxed))
            .with("files_hashed", r.files_hashed.load(Relaxed))
            .with("files_remembered", r.files_remembered.load(Relaxed))
            .with("bytes_hashed", r.bytes_hashed.load(Relaxed))
            .with("loaded", r.loaded.load(Relaxed))
            .with("evicted", r.evicted.load(Relaxed));
        let own = self.engine.status_json().and_then(|t| Json::parse(&t).ok());
        let j = match own {
            Some(j @ Json::Obj(_)) => j,
            _ => Json::obj(),
        };
        Some(j.with("deps", deps).to_string())
    }

    fn save_state(&self) -> Result<(), String> {
        self.engine.save_state()?;
        let file = self.file();
        self.roots.save(&file, &self.layout.tmp()).map(|_| ()).map_err(|e| format!("cannot write {}: {e}", file.display()))
    }
}
