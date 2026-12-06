//! Between-block hot reload with zero restart:
//! * [`ParamsReloader`]: atomically replaced (rename) JSON `StrategyParams` file; invalid files are
//!   rejected and the previous params stay active.
//! * [`HotStrategy`]: optionally dispatches `plan` to a compiled native strategy (.so) through a
//!   versioned C ABI, with load-time validation and automatic rollback / fallback to the built-in planner.
//!
//! Reload work runs between blocks (it may allocate); `plan()` itself never does.
//!
//! Plugin ABI (version [`MEV_STRATEGY_ABI_VERSION`]), exported by the shared object:
//! ```text
//! extern "C" fn mev_strategy_abi_version() -> u32;
//! extern "C" fn mev_strategy_plan(graph: *const PoolGraph, ctx: *const PlanContext,
//!     params: *const StrategyParams, arena: *mut SearchArena, out: *mut PlanOutput) -> i32; // 0 = ok
//! extern "C" fn mev_strategy_layout_fingerprint() -> u64;   // optional: must equal layout_fingerprint()
//! ```
//! The plugin must be built with the same rustc and this crate version (types are passed by pointer).
//! Replace the .so by rename (never overwrite in place).

use super::{SearchArena, StrategyParams, VenueMath};
use crate::graph::PoolGraph;
use crate::types::{PlanContext, PlanOutput};
use libloading::Library;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const MEV_STRATEGY_ABI_VERSION: u32 = 1;
/// A params file larger than this is rejected without being parsed.
pub const MAX_PARAMS_FILE_BYTES: usize = 16 * 1024;
/// After this many consecutive plugin failures the plugin is unloaded (built-in planner only).
pub const MAX_PLUGIN_FAILURES: u32 = 8;

#[derive(Debug, thiserror::Error)]
pub enum ReloadError {
    #[error("params io error: {0}")]
    Io(#[from] io::Error),
    #[error("params file larger than {MAX_PARAMS_FILE_BYTES} bytes")]
    TooLarge,
    #[error("params parse error: {0}")]
    Parse(#[from] serde_json::Error),
    #[error("params invalid: {0}")]
    Invalid(&'static str),
}

#[derive(Debug)]
pub enum ReloadOutcome {
    Unchanged,
    /// New params active; carries the new generation counter.
    Updated(u64),
    /// File changed but was rejected; previous params remain active.
    Rejected(ReloadError),
}

type Fingerprint = (SystemTime, u64, u64);

/// Polls a JSON params file between blocks.
pub struct ParamsReloader {
    path: PathBuf,
    params: StrategyParams,
    seen: Option<Fingerprint>,
    generation: u64,
    rejected: u64,
}

impl ParamsReloader {
    pub fn new(path: impl Into<PathBuf>, initial: StrategyParams) -> Self {
        assert!(initial.validate().is_ok(), "initial params must be valid");
        Self { path: path.into(), params: initial, seen: None, generation: 0, rejected: 0 }
    }

    pub fn params(&self) -> &StrategyParams {
        &self.params
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn rejected_count(&self) -> u64 {
        self.rejected
    }

    /// Check the file; swap params in atomically if it changed and validates.
    pub fn poll(&mut self) -> ReloadOutcome {
        let md = match fs::metadata(&self.path) {
            Ok(m) => m,
            Err(_) => return ReloadOutcome::Unchanged, // absent file: keep running on current params
        };
        let fp: Fingerprint = (md.modified().unwrap_or(SystemTime::UNIX_EPOCH), md.len(), md.ino());
        if self.seen == Some(fp) {
            return ReloadOutcome::Unchanged;
        }
        self.seen = Some(fp); // do not re-parse a rejected file every poll
        match read_params(&self.path) {
            Ok(p) => {
                if p == self.params {
                    return ReloadOutcome::Unchanged;
                }
                self.params = p;
                self.generation += 1;
                ReloadOutcome::Updated(self.generation)
            }
            Err(e) => {
                self.rejected += 1;
                ReloadOutcome::Rejected(e)
            }
        }
    }
}

/// Read and validate a params file using a bounded stack buffer (no heap).
pub fn read_params(path: &Path) -> Result<StrategyParams, ReloadError> {
    let mut f = File::open(path)?;
    let mut buf = [0u8; MAX_PARAMS_FILE_BYTES + 1];
    let mut n = 0usize;
    loop {
        let got = f.read(&mut buf[n..])?;
        if got == 0 {
            break;
        }
        n += got;
        if n > MAX_PARAMS_FILE_BYTES {
            return Err(ReloadError::TooLarge);
        }
    }
    let p: StrategyParams = serde_json::from_slice(&buf[..n])?;
    p.validate().map_err(ReloadError::Invalid)?;
    Ok(p)
}

/// Write params next to `path` and atomically rename over it (readers never see a partial file).
pub fn write_params_atomic(path: &Path, params: &StrategyParams) -> io::Result<()> {
    params.validate().map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let json = serde_json::to_vec_pretty(params).map_err(io::Error::other)?;
    write_bytes_atomic(path, &json)
}

/// Atomic file replace: write to a sibling temp file, fsync, rename.
pub fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp.{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// Fingerprint of the in-memory layouts shared with a plugin (size+align of every type crossing the ABI).
pub fn layout_fingerprint() -> u64 {
    use std::mem::{align_of, size_of};
    let parts = [
        (size_of::<PoolGraph>(), align_of::<PoolGraph>()),
        (size_of::<PlanContext>(), align_of::<PlanContext>()),
        (size_of::<StrategyParams>(), align_of::<StrategyParams>()),
        (size_of::<SearchArena>(), align_of::<SearchArena>()),
        (size_of::<PlanOutput>(), align_of::<PlanOutput>()),
    ];
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for (s, a) in parts {
        h = (h ^ s as u64).wrapping_mul(0x0000_0100_0000_01b3);
        h = (h ^ a as u64).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

type AbiVersionFn = unsafe extern "C" fn() -> u32;
type FingerprintFn = unsafe extern "C" fn() -> u64;
type PlanFn = unsafe extern "C" fn(
    *const PoolGraph,
    *const PlanContext,
    *const StrategyParams,
    *mut SearchArena,
    *mut PlanOutput,
) -> i32;

#[derive(Debug, thiserror::Error)]
pub enum PluginError {
    #[error("cannot load plugin: {0}")]
    Load(String),
    #[error("plugin missing symbol {0}")]
    MissingSymbol(&'static str),
    #[error("plugin ABI version {found} != host {expected}")]
    AbiMismatch { found: u32, expected: u32 },
    #[error("plugin layout fingerprint mismatch")]
    LayoutMismatch,
    #[error("plugin plan returned status {0}")]
    PlanFailed(i32),
}

struct LoadedPlugin {
    plan: PlanFn,
    generation: u64,
    path: PathBuf,
    // Dropped last: keeps the code behind `plan` mapped.
    _lib: Library,
}

fn load_plugin(path: &Path, generation: u64) -> Result<LoadedPlugin, PluginError> {
    // SAFETY: loading a shared object runs its initialisers; the operator controls the plugin path.
    let lib = unsafe { Library::new(path) }.map_err(|e| PluginError::Load(e.to_string()))?;
    // SAFETY: symbol types are fixed by the ABI contract documented at the top of this module.
    unsafe {
        let ver: AbiVersionFn = *lib
            .get::<AbiVersionFn>(b"mev_strategy_abi_version\0")
            .map_err(|_| PluginError::MissingSymbol("mev_strategy_abi_version"))?;
        let found = ver();
        if found != MEV_STRATEGY_ABI_VERSION {
            return Err(PluginError::AbiMismatch { found, expected: MEV_STRATEGY_ABI_VERSION });
        }
        if let Ok(fp) = lib.get::<FingerprintFn>(b"mev_strategy_layout_fingerprint\0") {
            if (*fp)() != layout_fingerprint() {
                return Err(PluginError::LayoutMismatch);
            }
        }
        let plan: PlanFn = *lib
            .get::<PlanFn>(b"mev_strategy_plan\0")
            .map_err(|_| PluginError::MissingSymbol("mev_strategy_plan"))?;
        Ok(LoadedPlugin { plan, generation, path: path.to_owned(), _lib: lib })
    }
}

/// Hot-reloadable strategy host: params from JSON, optional native plugin, built-in fallback.
pub struct HotStrategy {
    reloader: ParamsReloader,
    plugin: Option<LoadedPlugin>,
    plugin_generation: u64,
    consecutive_failures: u32,
    plugin_fallbacks: u64,
}

impl HotStrategy {
    pub fn new(params_path: impl Into<PathBuf>, initial: StrategyParams) -> Self {
        Self {
            reloader: ParamsReloader::new(params_path, initial),
            plugin: None,
            plugin_generation: 0,
            consecutive_failures: 0,
            plugin_fallbacks: 0,
        }
    }

    pub fn params(&self) -> &StrategyParams {
        self.reloader.params()
    }
    pub fn params_generation(&self) -> u64 {
        self.reloader.generation()
    }
    pub fn poll_params(&mut self) -> ReloadOutcome {
        self.reloader.poll()
    }
    /// Generation of the active plugin (0 = none).
    pub fn plugin_generation(&self) -> u64 {
        self.plugin.as_ref().map_or(0, |p| p.generation)
    }
    pub fn plugin_path(&self) -> Option<&Path> {
        self.plugin.as_ref().map(|p| p.path.as_path())
    }
    pub fn plugin_fallbacks(&self) -> u64 {
        self.plugin_fallbacks
    }

    /// Load (or replace) the native strategy. The candidate is fully validated before the swap, so on
    /// any error the previous plugin (or none) stays active: rollback is implicit.
    pub fn load_plugin(&mut self, path: &Path) -> Result<u64, PluginError> {
        let next = self.plugin_generation + 1;
        let loaded = load_plugin(path, next)?;
        self.plugin_generation = next;
        self.consecutive_failures = 0;
        self.plugin = Some(loaded); // old library unloaded here, between blocks
        Ok(next)
    }

    pub fn unload_plugin(&mut self) {
        self.plugin = None;
    }

    /// Plan with the active plugin, falling back to the built-in planner on any plugin failure.
    pub fn plan<M: VenueMath>(
        &mut self,
        graph: &PoolGraph,
        ctx: &PlanContext,
        math: &M,
        arena: &mut SearchArena,
    ) -> (PlanOutput, Option<PluginError>) {
        if let Some(pl) = &self.plugin {
            let mut out = PlanOutput::default();
            // SAFETY: ABI contract; pointers are valid for the call and exclusively ours (arena, out).
            let rc = unsafe { (pl.plan)(graph, ctx, self.reloader.params(), arena, &mut out) };
            if rc == 0 {
                self.consecutive_failures = 0;
                return (out, None);
            }
            // A failed plugin may have left the overlay dirty: restore the invariant.
            arena.reset_overlay();
            self.consecutive_failures += 1;
            self.plugin_fallbacks += 1;
            if self.consecutive_failures >= MAX_PLUGIN_FAILURES {
                self.plugin = None;
            }
            let fallback = super::plan(graph, ctx, self.reloader.params(), math, arena);
            return (fallback, Some(PluginError::PlanFailed(rc)));
        }
        (super::plan(graph, ctx, self.reloader.params(), math, arena), None)
    }
}
