//! Between-block hot reload of params.json with zero restart.
//! Reload work runs between blocks (may allocate); plan() itself never does.

use super::StrategyParams;
use std::fs;

pub const MAX_PARAMS_FILE_BYTES: usize = 16 * 1024;

#[derive(Debug)]
pub enum ReloadOutcome {
    Unchanged,
    Applied(StrategyParams),
    Rejected(String),
}

pub struct ParamsReloader {
    path: String,
    last_modified: u64,
    current: StrategyParams,
}

impl ParamsReloader {
    pub fn new(path: &str, initial: StrategyParams) -> Self {
        Self {
            path: path.to_string(),
            last_modified: 0,
            current: initial,
        }
    }

    pub fn current(&self) -> &StrategyParams {
        &self.current
    }

    /// Check if params file changed and reload if so.
    /// This runs between blocks and may allocate.
    pub fn poll(&mut self) -> ReloadOutcome {
        let meta = match fs::metadata(&self.path) {
            Ok(m) => m,
            Err(_) => return ReloadOutcome::Unchanged,
        };

        use std::os::unix::fs::MetadataExt;
        let mtime = meta.mtime() as u64;
        if mtime == self.last_modified {
            return ReloadOutcome::Unchanged;
        }

        let bytes = match fs::read(&self.path) {
            Ok(b) => b,
            Err(e) => return ReloadOutcome::Rejected(format!("read: {e}")),
        };

        if bytes.len() > MAX_PARAMS_FILE_BYTES {
            return ReloadOutcome::Rejected("file too large".into());
        }

        let params: StrategyParams = match serde_json::from_slice(&bytes) {
            Ok(p) => p,
            Err(e) => return ReloadOutcome::Rejected(format!("parse: {e}")),
        };

        if !params.is_valid() {
            return ReloadOutcome::Rejected("invalid params".into());
        }

        self.last_modified = mtime;
        self.current = params;
        ReloadOutcome::Applied(params)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_validation() {
        let p = StrategyParams::default();
        assert!(p.is_valid());
        let mut bad = p;
        bad.min_profit_wei = 0;
        assert!(!bad.is_valid());
    }
}
