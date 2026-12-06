//! Strategy artifacts: the compiled executor and strategy contracts, as one unit the simulator
//! loads, hot-swaps and labels its results with.

use alloy_primitives::{Bytes, keccak256};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Artifact {
    /// Name, by default the directory name.
    #[serde(default)]
    pub name: String,
    /// Creation code of the executor (FlashArb), no constructor arguments.
    pub executor: Bytes,
    /// Creation code of the strategy (Strategy), no constructor arguments.
    pub strategy: Bytes,
    /// Where it came from: the git commit of the searcher, if known.
    #[serde(default)]
    pub commit: Option<String>,
    /// Hash of executor and strategy code: two artifacts with the same id behave the same.
    #[serde(default)]
    pub id: String,
}

impl Artifact {
    pub fn new(name: String, executor: Bytes, strategy: Bytes, commit: Option<String>) -> Self {
        let mut a = Self { name, executor, strategy, commit, id: String::new() };
        a.id = a.code_id();
        a
    }

    fn code_id(&self) -> String {
        let mut buf = self.executor.to_vec();
        buf.extend_from_slice(&self.strategy);
        format!("{}", keccak256(&buf))[2..14].to_string()
    }

    /// Loads strategy.json from dir, or dir itself when it is a file.
    pub fn load(path: &Path) -> Result<Self, String> {
        let file = if path.is_dir() { path.join("strategy.json") } else { path.to_path_buf() };
        let text = std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        let mut a: Self = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", file.display()))?;
        if a.name.is_empty() {
            a.name = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        }
        a.id = a.code_id();
        Ok(a)
    }

    /// Reads a built searcher (forge out/ directory) into an artifact.
    pub fn from_searcher(dir: &Path, name: String) -> Result<Self, String> {
        let executor = creation_code(&dir.join("out/FlashArb.sol/FlashArb.json"))?;
        let strategy = creation_code(&dir.join("out/Strategy.sol/Strategy.json"))?;
        let commit = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["rev-parse", "--short=12", "HEAD"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        Ok(Self::new(name, executor, strategy, commit))
    }

    /// Writes dir/strategy.json atomically (write then rename), so a running follower never reads
    /// half a file.
    pub fn save(&self, dir: &Path) -> Result<PathBuf, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = dir.join("strategy.json");
        let tmp = dir.join(".strategy.json.tmp");
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(path)
    }
}

fn creation_code(path: &Path) -> Result<Bytes, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e} (run forge build)", path.display()))?;
    let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let hex = v["bytecode"]["object"].as_str().ok_or_else(|| format!("{}: no bytecode.object", path.display()))?;
    hex.parse::<Bytes>().map_err(|e| format!("{}: {e}", path.display()))
}

/// The strategies a follower runs: every subdirectory of a directory holding a strategy.json,
/// reloaded whenever a file changes.
#[derive(Default)]
pub struct Library {
    pub dir: PathBuf,
    pub loaded: BTreeMap<String, Artifact>,
}

/// A change Library::refresh made.
#[derive(Debug, Serialize)]
pub struct Change {
    pub event: &'static str,
    pub name: String,
    pub id: String,
    pub commit: Option<String>,
    pub error: Option<String>,
}

impl Library {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, loaded: BTreeMap::new() }
    }

    /// Re-reads the directory: new names are loaded, changed code replaces the old version,
    /// removed names are unloaded. A file that fails to parse keeps the version already loaded.
    pub fn refresh(&mut self) -> Vec<Change> {
        let mut changes = Vec::new();
        let mut seen = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return changes };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            let name = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            if name.starts_with('.') || !path.join("strategy.json").is_file() {
                continue;
            }
            seen.push(name.clone());
            match Artifact::load(&path) {
                Ok(mut a) => {
                    a.name = name.clone();
                    let old = self.loaded.get(&name).map(|o| o.id.clone());
                    if old.as_deref() != Some(a.id.as_str()) {
                        let event = if old.is_some() { "replaced" } else { "loaded" };
                        changes.push(Change { event, name: name.clone(), id: a.id.clone(), commit: a.commit.clone(), error: None });
                        self.loaded.insert(name, a);
                    }
                }
                Err(e) => changes.push(Change { event: "invalid", name, id: String::new(), commit: None, error: Some(e) }),
            }
        }
        let gone: Vec<String> = self.loaded.keys().filter(|k| !seen.contains(k)).cloned().collect();
        for name in gone {
            let a = self.loaded.remove(&name).expect("present");
            changes.push(Change { event: "unloaded", name, id: a.id, commit: a.commit, error: None });
        }
        changes
    }
}
