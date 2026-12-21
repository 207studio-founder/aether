use crate::config::AppPaths;
use aether_core::{workspace_ledger_path, LedgerSource, TaskState};
use aether_exec::AETHER_LEDGER_PATH_ENV;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

const USAGE: &str = "\
Usage: note [--ledger PATH] <subcommand> ...
  note fact <text...> [--cmd CMD] [--hash HASH]
  note dead-end <text...> [--reason REASON]
  note hyp <text...>
  note resolve <id-or-substr> [resolution...]
  note target <path> [summary...]
  note show";

pub fn is_note_shim_name(arg0: &OsStr) -> bool {
    Path::new(arg0)
        .file_stem()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("note"))
}

pub fn run_note_cli_from_env() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run_note_cli(&args, None) {
        Ok(out) => {
            if !out.is_empty() {
                println!("{out}");
            }
            0
        }
        Err(e) => {
            eprintln!("note: {e}");
            1
        }
    }
}

pub fn run_note_cli(args: &[String], explicit_ledger: Option<&Path>) -> Result<String, String> {
    let mut ledger_override = explicit_ledger.map(Path::to_path_buf);
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--ledger" {
            let Some(val) = args.get(i + 1) else {
                return Err("missing value for --ledger".to_string());
            };
            ledger_override = Some(PathBuf::from(val));
            i += 2;
            continue;
        }
        rest.push(args[i].clone());
        i += 1;
    }

    let Some(sub) = rest.first().map(String::as_str) else {
        return Ok(USAGE.to_string());
    };
    if matches!(sub, "-h" | "--help" | "help") {
        return Ok(USAGE.to_string());
    }

    let ledger_path = resolve_ledger_path(ledger_override.as_deref())?;
    let mut state = TaskState::load_or_create(&ledger_path, "ledger", "")
        .map_err(|e| format!("failed to load ledger {}: {e}", ledger_path.display()))?;
    let tail = &rest[1..];

    match sub {
        "show" => Ok(state.render_handoff_capsule(2_000)),
        "fact" => {
            let (text, cmd, hash) = parse_fact_args(tail)?;
            let id = state.record_verified_fact(text, cmd, hash, None, LedgerSource::Agent);
            state
                .save_locked_merge(&ledger_path)
                .map_err(|e| format!("failed to save ledger: {e}"))?;
            Ok(format!("recorded {id}"))
        }
        "dead-end" | "deadend" => {
            let (text, reason) = parse_flag_value(tail, "--reason")?;
            if text.is_empty() {
                return Err("usage: note dead-end <text...> [--reason REASON]".to_string());
            }
            let id = state.record_dead_end(text, reason, None, LedgerSource::Agent);
            state
                .save_locked_merge(&ledger_path)
                .map_err(|e| format!("failed to save ledger: {e}"))?;
            Ok(format!("recorded {id}"))
        }
        "hyp" | "hypothesis" => {
            let text = tail.join(" ").trim().to_string();
            if text.is_empty() {
                return Err("usage: note hyp <text...>".to_string());
            }
            let id = state.record_hypothesis(text, LedgerSource::Agent);
            state
                .save_locked_merge(&ledger_path)
                .map_err(|e| format!("failed to save ledger: {e}"))?;
            Ok(format!("recorded {id}"))
        }
        "resolve" => {
            let Some(query) = tail.first().map(String::as_str) else {
                return Err("usage: note resolve <id-or-substr> [resolution...]".to_string());
            };
            let resolution = if tail.len() > 1 {
                Some(tail[1..].join(" "))
            } else {
                None
            };
            if !state.resolve_hypothesis(query, resolution) {
                return Err(format!("no active hypothesis matching `{query}`"));
            }
            state
                .save_locked_merge(&ledger_path)
                .map_err(|e| format!("failed to save ledger: {e}"))?;
            Ok(format!("resolved `{query}`"))
        }
        "target" => {
            let Some(path) = tail.first().map(String::as_str) else {
                return Err("usage: note target <path> [summary...]".to_string());
            };
            let summary = if tail.len() > 1 {
                Some(tail[1..].join(" "))
            } else {
                None
            };
            let ws = std::env::var_os("AETHER_WORKSPACE")
                .map(PathBuf::from)
                .filter(|p| !p.as_os_str().is_empty())
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("."));
            let full = if Path::new(path).is_absolute() {
                PathBuf::from(path)
            } else {
                ws.join(path)
            };
            let hash = std::fs::read(&full)
                .ok()
                .map(|b| blake3::hash(&b).to_hex().to_string());
            state.record_working_target(path.to_string(), summary, hash);
            state
                .save_locked_merge(&ledger_path)
                .map_err(|e| format!("failed to save ledger: {e}"))?;
            Ok(format!("recorded target {path}"))
        }
        other => Err(format!("unknown subcommand `{other}`\n{USAGE}")),
    }
}

fn resolve_ledger_path(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    if let Some(env_p) = std::env::var_os(AETHER_LEDGER_PATH_ENV).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(env_p));
    }
    let ws = std::env::var_os("AETHER_WORKSPACE")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| std::env::current_dir().ok())
        .ok_or_else(|| "cannot resolve workspace for ledger".to_string())?;
    let paths = AppPaths::resolve();
    Ok(workspace_ledger_path(&paths.state_dir, &ws))
}

fn parse_fact_args(args: &[String]) -> Result<(String, Option<String>, Option<String>), String> {
    let mut words = Vec::new();
    let mut cmd = None;
    let mut hash = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--cmd" => {
                let Some(v) = args.get(i + 1) else {
                    return Err("missing value for --cmd".to_string());
                };
                cmd = Some(v.clone());
                i += 2;
            }
            "--hash" => {
                let Some(v) = args.get(i + 1) else {
                    return Err("missing value for --hash".to_string());
                };
                hash = Some(v.clone());
                i += 2;
            }
            other => {
                words.push(other.to_string());
                i += 1;
            }
        }
    }
    let text = words.join(" ").trim().to_string();
    if text.is_empty() {
        return Err("usage: note fact <text...> [--cmd CMD] [--hash HASH]".to_string());
    }
    Ok((text, cmd, hash))
}

fn parse_flag_value(args: &[String], flag: &str) -> Result<(String, Option<String>), String> {
    let mut words = Vec::new();
    let mut val = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            let Some(v) = args.get(i + 1) else {
                return Err(format!("missing value for {flag}"));
            };
            val = Some(v.clone());
            i += 2;
            continue;
        }
        words.push(args[i].clone());
        i += 1;
    }
    Ok((words.join(" ").trim().to_string(), val))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn note_cli_records_facts_dead_ends_hypotheses_targets_and_shows_capsule() {
        let dir = tempdir().unwrap();
        let ledger = dir.path().join("ledger.json");
        let target = dir.path().join("demo.txt");
        std::fs::write(&target, "hello\n").unwrap();

        let r1 = run_note_cli(
            &[
                "fact".into(),
                "api".into(),
                "returns".into(),
                "200".into(),
                "--cmd".into(),
                "curl -s /healthz".into(),
                "--hash".into(),
                "aabbccddeeff".into(),
            ],
            Some(&ledger),
        )
        .unwrap();
        assert!(r1.contains("fact_"));

        let r2 = run_note_cli(
            &[
                "dead-end".into(),
                "retry".into(),
                "loop".into(),
                "--reason".into(),
                "hits 429".into(),
            ],
            Some(&ledger),
        )
        .unwrap();
        assert!(r2.contains("dead_"));

        let r3 = run_note_cli(&["hyp".into(), "cache".into(), "stale".into()], Some(&ledger)).unwrap();
        let hyp_id = r3.trim_start_matches("recorded ").to_string();

        run_note_cli(
            &[
                "target".into(),
                target.to_string_lossy().into_owned(),
                "entry file".into(),
            ],
            Some(&ledger),
        )
        .unwrap();

        let shown = run_note_cli(&["show".into()], Some(&ledger)).unwrap();
        assert!(shown.contains("api returns 200"));
        assert!(shown.contains("ev:aabbccddee"));
        assert!(shown.contains("retry loop (hits 429)"));
        assert!(shown.contains(&hyp_id));
        assert!(shown.contains("entry file"));

        run_note_cli(&["resolve".into(), hyp_id.clone(), "fixed".into()], Some(&ledger)).unwrap();
        let shown2 = run_note_cli(&["show".into()], Some(&ledger)).unwrap();
        assert!(!shown2.contains(&hyp_id));
    }
}
