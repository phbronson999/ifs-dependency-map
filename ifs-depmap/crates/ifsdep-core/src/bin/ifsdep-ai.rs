//! `ifsdep-ai`: IFS Dependency Map for AI coding assistants (see `ai.rs`).
//!
//! `ifsdep-ai init --core <dir> --cust <dir> [--prev-core <dir>] [--workspace <dir>]` writes the
//! AI index and the `ifs-codebase` skill into a workspace, and keeps Core's parsed files next to
//! the index (`ifsdep-ai.core`). `ifsdep-ai update` rebuilds an index after Cust code changed:
//! it re-reads only Cust and takes Core from that cache. Only these two commands write.
//! `ifsdep-ai find | callers | callees | impact | unit | trace <name>`, `ifsdep-ai findings` and
//! `ifsdep-ai status` answer questions from the AI index.

use ifsdep_core::build::{read_root, try_index_with, RootFiles};
use ifsdep_core::model::Layer;
use ifsdep_core::{ai, IndexOptions};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "usage:
  ifsdep-ai init --core <dir> [--cust <dir>] [--prev-core <dir>] [--workspace <dir>]
  ifsdep-ai update [--index <file>]
  ifsdep-ai find|callers|callees|impact|unit|trace <name> [--depth N] [--limit N] [--index <file>]
  ifsdep-ai findings [--file <part of path>] [--unit <name>] [--rule <RULE>] [--all] [--limit N] [--index <file>]
  ifsdep-ai status [--index <file>]

init writes ifsdep-ai.idx and .claude/skills/ifs-codebase/SKILL.md into the workspace
(the current folder unless --workspace is given), for Claude Code sessions started there.
update rebuilds an index from the same folders after Cust code changed, re-reading only Cust:
Core comes from the cache init keeps next to the index. If Core changed (status says so),
run init again.";

const QUERIES: &[&str] = &["find", "callers", "callees", "impact", "unit", "trace", "findings", "status"];

/// `a` lies in or under `b` (Windows paths: any case).
fn is_under(a: &Path, b: &Path) -> bool {
    let low = |p: &Path| p.display().to_string().replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase();
    let (a, b) = (low(a), low(b));
    a == b || a.starts_with(&format!("{b}\\"))
}

fn init(args: Vec<String>) -> ExitCode {
    let (mut core, mut cust, mut prev_core, mut workspace) = (None, None, None, None);
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let v = it.next().map(PathBuf::from);
        match a.as_str() {
            "--core" => core = v,
            "--cust" => cust = v,
            "--prev-core" => prev_core = v,
            "--workspace" => workspace = v,
            _ => {
                eprintln!("unknown argument: {a}\n{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    if core.is_none() && cust.is_none() {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }
    let abs = |p: Option<PathBuf>| p.map(|p| std::path::absolute(&p).unwrap_or(p));
    let (core, cust, prev_core) = (abs(core), abs(cust), abs(prev_core));
    let workspace = abs(workspace).unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    // Check before spending half a minute indexing.
    if !workspace.is_dir() {
        eprintln!("the workspace folder {} doesn't exist; create it or pick another with --workspace", workspace.display());
        return ExitCode::from(2);
    }
    // The IFS folders are read-only input.
    for root in [&core, &cust, &prev_core].into_iter().flatten() {
        if is_under(&workspace, root) {
            eprintln!("the workspace {} is inside the IFS folder {}, which is never written to; pick the folder above it with --workspace", workspace.display(), root.display());
            return ExitCode::from(2);
        }
    }

    eprintln!("indexing (about 15 seconds on a full Core)…");
    build(core, cust, prev_core, &workspace, None)
}

/// Indexes, writes the index and skill into `workspace`, and keeps Core's parsed files there.
/// `cached` is Core already read (from the cache, for `update`).
fn build(core: Option<PathBuf>, cust: Option<PathBuf>, prev_core: Option<PathBuf>, workspace: &Path, cached: Option<RootFiles>) -> ExitCode {
    let start = std::time::Instant::now();
    let from_cache = cached.is_some();
    let core_files = match (cached, &core) {
        (Some(c), _) => Some(c),
        (None, Some(c)) if c.is_dir() => read_root(c, None, None, Layer::Core).ok(),
        _ => None,
    };
    let cache_bytes = core_files.as_ref().filter(|_| !from_cache).map(RootFiles::encode);
    let opts = IndexOptions { core: core.as_deref(), cust: cust.as_deref(), prev_core: prev_core.as_deref(), ..Default::default() };
    let Ok(idx) = try_index_with(&opts, core_files) else {
        eprintln!("indexing was cancelled");
        return ExitCode::FAILURE;
    };
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("ifsdep-ai"));
    let w = match ai::init(&idx, prev_core.as_deref(), workspace, &exe) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let cache = workspace.join(ai::CORE_CACHE);
    if let Some(bytes) = cache_bytes {
        if let Err(e) = ai::write_replacing(&cache, &bytes) {
            eprintln!("note: {e}; `ifsdep-ai update` will read Core again");
        }
    }

    println!(
        "{} files, {} units, {} objects, {} links, {} findings in {} ms{}",
        idx.stats.files,
        idx.stats.units,
        idx.stats.objects,
        idx.stats.edges,
        idx.findings.len(),
        start.elapsed().as_millis(),
        if from_cache { " (Core from the cache)" } else { "" }
    );
    println!("wrote {} ({:.1} MB)", w.index.display(), w.index_bytes as f64 / 1e6);
    println!("wrote {}", w.skill.display());
    println!("Claude Code sessions started in {} now pick up the ifs-codebase skill.", workspace.display());
    println!("Run `ifsdep-ai update` after Cust code changes, or this again after Core changes.");
    // The process ends here: freeing the index would only add time.
    std::mem::forget(idx);
    ExitCode::SUCCESS
}

fn update(args: Vec<String>) -> ExitCode {
    let mut index_path = None;
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--index" => index_path = it.next().map(PathBuf::from),
            _ => {
                eprintln!("unknown argument: {a}\n{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let Some(path) = ai::locate(index_path.as_deref()) else {
        eprintln!("no {} here or in any folder above; build one with `ifsdep-ai init --core <dir> --cust <dir>`, or pass --index", ai::FILE_NAME);
        return ExitCode::from(2);
    };
    if path.file_name().and_then(|n| n.to_str()) != Some(ai::FILE_NAME) {
        eprintln!("update rewrites {} in its folder, so --index must name a file called {}", path.display(), ai::FILE_NAME);
        return ExitCode::from(2);
    }
    let (core, cust, prev_core) = match ai::roots_of(&path) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let workspace = std::path::absolute(&path).unwrap_or(path.clone()).parent().map(Path::to_path_buf).unwrap_or_default();
    let cached = core.as_ref().and_then(|c| {
        let cache = workspace.join(ai::CORE_CACHE);
        match std::fs::read(&cache).map_err(|e| e.to_string()).and_then(|b| RootFiles::decode(&b, c)) {
            Ok(r) => Some(r),
            Err(e) => {
                eprintln!("reading Core again ({}: {e})", cache.display());
                None
            }
        }
    });
    build(core, cust, prev_core, &workspace, cached)
}

fn query(cmd: &str, args: Vec<String>) -> ExitCode {
    let mut name: Option<String> = None;
    let (mut file, mut unit, mut rule, mut index_path) = (None, None, None, None);
    let mut cust = true;
    let mut opts = ai::Opts { depth: if cmd == "impact" { 6 } else { 1 }, limit: if cmd == "findings" { 30 } else { 150 } };
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--depth" | "--limit" => {
                let Some(n) = it.next().and_then(|v| v.parse::<usize>().ok()).filter(|&n| n > 0) else {
                    eprintln!("{a} needs a number");
                    return ExitCode::from(2);
                };
                if a == "--depth" {
                    opts.depth = n;
                } else {
                    opts.limit = n;
                }
            }
            "--file" => file = it.next(),
            "--unit" => unit = it.next(),
            "--rule" => rule = it.next(),
            "--index" => index_path = it.next().map(PathBuf::from),
            "--cust" => cust = true,
            "--all" => cust = false,
            s if !s.starts_with("--") && name.is_none() => name = Some(a),
            _ => {
                eprintln!("unknown argument: {a}\n{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let needs_name = !matches!(cmd, "findings" | "status");
    if needs_name && name.is_none() {
        eprintln!("ifsdep-ai {cmd} needs a name, e.g. Customer_Order_API.Get_Customer_Po_No\n{USAGE}");
        return ExitCode::from(2);
    }
    let Some(path) = ai::locate(index_path.as_deref()) else {
        eprintln!("no {} here or in any folder above; build one with `ifsdep-ai init --core <dir> --cust <dir>`, or pass --index", ai::FILE_NAME);
        return ExitCode::from(2);
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("could not read {}: {e}", path.display());
            return ExitCode::FAILURE;
        }
    };
    let ix = match ai::parse(&text) {
        Ok(ix) => ix,
        Err(e) => {
            eprintln!("{}: {e}", path.display());
            return ExitCode::FAILURE;
        }
    };
    drop(text);
    let name = name.unwrap_or_default();
    let result = match cmd {
        "find" => ix.find(&name, &opts),
        "callers" => ix.links(&name, true, &opts),
        "callees" => ix.links(&name, false, &opts),
        "impact" => ix.impact(&name, &opts),
        "unit" => ix.unit(&name, &opts),
        "trace" => ix.trace(&name, &opts),
        "findings" => ix.findings_list(file.as_deref(), unit.as_deref(), rule.as_deref(), cust, &opts),
        _ => Ok(ix.status()),
    };
    match result {
        Ok(s) => {
            print!("{s}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprint!("{e}");
            if !e.ends_with('\n') {
                eprintln!();
            }
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let cmd = args.next().unwrap_or_default();
    match cmd.as_str() {
        "init" => init(args.collect()),
        "update" => update(args.collect()),
        c if QUERIES.contains(&c) => query(c, args.collect()),
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}
