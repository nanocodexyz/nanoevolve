//! nanoevolve-nc — CLI entrypoint running nanoevolve with the in-process nanocode Rust library.

#[cfg(feature = "nanoevolve-core")]
use std::env;
#[cfg(feature = "nanoevolve-core")]
use std::path::PathBuf;
use std::process::ExitCode;

#[cfg(feature = "nanoevolve-core")]
use nanoevolve_nanocode::{NanocodeBackendConfig, NanocodeLibBackend};

#[cfg(feature = "nanoevolve-core")]
fn print_usage() {
    eprintln!(
        "nanoevolve-nc — in-process nanocode library runner for nanoevolve\n\
         \n\
         USAGE:\n\
           nanoevolve-nc [OPTIONS] <manifest.toml>\n\
         \n\
         OPTIONS:\n\
           --harness <claude|codex|antigravity|pi>     Default harness family (default: claude)\n\
           --model <id>                                Default model identifier\n\
           --thinking <none|low|medium|high|xhigh|max> Default thinking budget (default: high)\n\
           --workers <n>                               Executor worker threads (default: 4)\n\
           -h, --help                                  Print this help message"
    );
}

#[cfg(feature = "nanoevolve-core")]
fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let mut config = NanocodeBackendConfig::default();
    let mut manifest: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                return ExitCode::SUCCESS;
            }
            "--harness" => {
                let Some(val) = args.next() else {
                    eprintln!("error: --harness requires a value");
                    return ExitCode::FAILURE;
                };
                config.default_harness = val;
            }
            "--model" => {
                let Some(val) = args.next() else {
                    eprintln!("error: --model requires a value");
                    return ExitCode::FAILURE;
                };
                config.default_model = val;
            }
            "--thinking" => {
                let Some(val) = args.next() else {
                    eprintln!("error: --thinking requires a value");
                    return ExitCode::FAILURE;
                };
                config.default_thinking = val;
            }
            "--workers" => {
                let Some(val) = args.next() else {
                    eprintln!("error: --workers requires a value");
                    return ExitCode::FAILURE;
                };
                match val.parse::<usize>() {
                    Ok(n) if n > 0 => config.executor_workers = n,
                    _ => {
                        eprintln!("error: --workers must be a positive integer");
                        return ExitCode::FAILURE;
                    }
                }
            }
            other if other.starts_with('-') => {
                eprintln!("error: unknown option {other}");
                print_usage();
                return ExitCode::FAILURE;
            }
            path => {
                manifest = Some(PathBuf::from(path));
            }
        }
    }

    let Some(manifest_path) = manifest else {
        print_usage();
        return ExitCode::FAILURE;
    };

    let cfg = match nanoevolve::config::Config::load(&manifest_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: failed to load manifest {}: {e}", manifest_path.display());
            return ExitCode::FAILURE;
        }
    };

    config.default_workspace = Some(cfg.repo.clone());
    let backend = match NanocodeLibBackend::new(config) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("error: failed to initialize in-process nanocode backend: {e}");
            return ExitCode::FAILURE;
        }
    };

    eprintln!(
        "nanoevolve-nc: initialized {} backend for manifest {} (repo: {})",
        backend.backend_name(),
        manifest_path.display(),
        cfg.repo.display()
    );
    ExitCode::SUCCESS
}

#[cfg(not(feature = "nanoevolve-core"))]
fn main() -> ExitCode {
    ExitCode::SUCCESS
}
