//! E2E tests for the root crate. Real I/O only; every test is `#[ignore]`d
//! and runs through `cargo test-e2e`.

mod common;

use apg::testutil::{fixture_db_config, with_cwd};
use apg::*;
use lbug::{Connection, Database};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The version this release gate guards. Bump this literal in lockstep with
/// the `[package] version` line on every release: the assertions below fail
/// on any drift (manifest/lockfile/compiled constant ahead of or behind the
/// advertised release), so a bump commit cannot silently skip it.
const RELEASE_VERSION: &str = "0.32.0";

/// The `version = "..."` declared directly under a Cargo.toml `[package]`
/// header.
fn cargo_manifest_version(manifest: &str) -> Option<&str> {
    let in_package = manifest
        .lines()
        .position(|l| l.trim() == "[package]")
        .map(|i| i + 1)?;
    manifest.lines().skip(in_package).find_map(|l| {
        l.trim()
            .strip_prefix("version = ")
            .map(|v| v.trim_matches('"'))
    })
}

/// The `version = "..."` of the named `[[package]]` entry in a Cargo.lock.
fn cargo_lock_package_version<'a>(lock: &'a str, name: &str) -> Option<&'a str> {
    let lines: Vec<&str> = lock.lines().collect();
    let start = lines.iter().position(|l| l.trim() == "[[package]]")?;
    let mut pkg = String::new();
    for l in lines.iter().skip(start) {
        let t = l.trim();
        if t == "[[package]]" {
            pkg.clear();
            continue;
        }
        if let Some(n) = t.strip_prefix("name = ") {
            pkg = n.trim_matches('"').to_string();
        } else if let Some(v) = t.strip_prefix("version = ")
            && pkg == name
        {
            return Some(v.trim_matches('"'));
        }
    }
    None
}

/// `&[&str]` → the `Vec<String>` argv shape `cmd_node`/`cmd_edge`/`cmd_plan`
/// take (the top-level dispatch slice `main` would hand them).
fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

/// A real project context for the strict-surface acceptance sweep: a git
/// repo whose worktree `foo` on branch `foo` carries a real branch DB
/// (scanned from a committed hermetic payload) and a fresh scan_meta — so
/// the top-level `cmd_node`/`cmd_edge`/`cmd_plan` dispatch runs exactly as
/// it does inside a project. Returns `(wt_apg_root, repo, wt_root)`.
fn strict_surface_fixture(tag: &str) -> (PathBuf, testutil::Repo, PathBuf) {
    let repo = testutil::Repo::new(&format!("strict-{tag}"));
    let wt = repo.start_project("foo");
    let seed = wt.join("code/seed.scan.jsonl");
    std::fs::create_dir_all(seed.parent().unwrap()).unwrap();
    // Carry the assigned-Agent roster in the scanned payload: a task names
    // exactly one Agent from the branch graph (`--assigned-to`).
    let mut payload = testutil::code_payload("fixture.mod", "/abs/store.go", &["Store"]);
    payload.push_str(
        "{\"type\":\"agent\",\"name\":\"implementer\",\"path\":\".opencode/agents/implementer.md\",\"start_line\":1,\"end_line\":1}\n",
    );
    std::fs::write(&seed, payload).unwrap();
    {
        let r = git2::Repository::open(&wt).unwrap();
        let mut index = r.index().unwrap();
        index.add_path(Path::new("code/seed.scan.jsonl")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = r.find_tree(tree_id).unwrap();
        let sig = r.signature().unwrap();
        let head = r.head().unwrap().peel_to_commit().unwrap();
        r.commit(Some("HEAD"), &sig, &sig, "seed code", &tree, &[&head])
            .unwrap();
    }
    testutil::scan_checkout(&wt).unwrap();
    (wt.join(specs::LAYOUT), repo, wt)
}

/// Initializes a bare scratch git repo at `dir` (branch `main`) with the
/// test identity configured — the fresh NON-FIXTURE target of the
/// external-project acceptance (no `apg/` layout: the real `apg init` is
/// part of the test).
fn scratch_repo_init(dir: &Path) -> git2::Repository {
    std::fs::create_dir_all(dir).unwrap();
    let mut opts = git2::RepositoryInitOptions::new();
    opts.initial_head("refs/heads/main");
    let repo = git2::Repository::init_opts(dir, &opts).unwrap();
    {
        let mut cfg = repo.config().unwrap();
        cfg.set_str("user.name", "apg scratch test").unwrap();
        cfg.set_str("user.email", "apg-scratch@example.com")
            .unwrap();
    }
    repo
}

/// Commits every change under `dir` (git2 — the git CLI is never shelled
/// out to anywhere in src). Tolerates an unborn HEAD (the first commit).
fn scratch_commit_all(dir: &Path, msg: &str) {
    let repo = git2::Repository::open(dir).unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    index.write().unwrap();
    let tree_id = index.write_tree().unwrap();
    let tree = repo.find_tree(tree_id).unwrap();
    let sig = repo.signature().unwrap();
    let head = repo.head().ok().map(|h| h.peel_to_commit().unwrap());
    let parents: Vec<&git2::Commit> = head.iter().collect();
    repo.commit(Some("HEAD"), &sig, &sig, msg, &tree, parents.as_slice())
        .unwrap();
}

/// A scratch git repo (from [`scratch_repo_init`]) whose **committed** main
/// checkout carries the versioned `apg/config.json` + the apg `.gitignore`
/// entries, and which hosts a linked worktree `proj` at
/// `<main>/apg/.worktrees/proj` (raw git2 — the production `apg project start`
/// is exercised by project_cmd's own tests). Returns
/// `(base, main_checkout, home, worktree)`; `home` is a fresh isolated HOME
/// with the suite dependency dir pre-created so a real `apg init` never shells
/// out to `bun install`, and `base` is for teardown.
fn init_worktree_scratch(tag: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!("apg-init-wt-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo_dir = base.join("repo");
    let home = base.join("home");
    std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin")).unwrap();
    scratch_repo_init(&repo_dir);
    std::fs::write(repo_dir.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
    // The committed layout is written directly (not by `apg init`), so the
    // refused init under test is the only layout writer that could change it.
    let apg_dir = repo_dir.join(specs::LAYOUT);
    std::fs::create_dir_all(&apg_dir).unwrap();
    std::fs::write(
        apg_dir.join("config.json"),
        format!(
            "{{\n  \"default\": \"src\",\n  \"types\": [],\n  \"version\": \"{}\"\n}}\n",
            env!("CARGO_PKG_VERSION")
        ),
    )
    .unwrap();
    std::fs::write(
        repo_dir.join(".gitignore"),
        "apg/.trans/\napg/.worktrees/\napg/.scratch/\n",
    )
    .unwrap();
    scratch_commit_all(&repo_dir, "init source");
    let worktree = repo_dir.join(specs::LAYOUT).join(".worktrees").join("proj");
    std::fs::create_dir_all(worktree.parent().unwrap()).unwrap();
    git2::Repository::open(&repo_dir)
        .unwrap()
        .worktree("proj", &worktree, None)
        .unwrap();
    let wt_repo = git2::Repository::open(&worktree).unwrap();
    wt_repo.set_head("refs/heads/proj").unwrap();
    wt_repo
        .checkout_head(Some(&mut git2::build::CheckoutBuilder::new().force()))
        .unwrap();
    (base, repo_dir, home, worktree)
}

/// A scratch repo with real Go sources, a `go.mod`, and an `apg/` layout at
/// the binary's version. Returns `(base, repo_dir)` (base for teardown).
fn winb_scratch(tag: &str, files: &[(&str, &str)]) -> (PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!("apg-winb-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo_dir = base.join("repo");
    let home = base.join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin")).unwrap();
    scratch_repo_init(&repo_dir);
    std::fs::write(repo_dir.join("go.mod"), "module scratch\n\ngo 1.21\n").unwrap();
    for (rel, body) in files {
        let p = repo_dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }
    scratch_commit_all(&repo_dir, "init source");
    (base, repo_dir)
}

/// The standard three-package Go fixture: `a` (leaf), `b` (depends on a),
/// `c` (depends on b).
fn winb_go_fixture() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "a/a.go",
            "package a\n\n// A is a struct.\ntype A struct {\n\tX int\n}\n\n// Leaf is the leaf function.\nfunc Leaf() int { return 1 }\n",
        ),
        (
            "b/b.go",
            "package b\n\nimport \"scratch/a\"\n\n// B is a struct.\ntype B struct {\n\tA a.A\n}\n\n// Foo calls the leaf.\nfunc Foo() int { return a.Leaf() }\n",
        ),
        (
            "c/c.go",
            "package c\n\nimport \"scratch/b\"\n\n// Bar calls Foo.\nfunc Bar() int { return b.Foo() }\n",
        ),
    ]
}

fn winb_run(repo_dir: &Path, home: &Path, args: &[&str]) -> std::process::Output {
    testutil::ApgCommand::new(args)
        .cwd(repo_dir)
        .env("HOME", &home.to_string_lossy())
        .output()
}

/// Parse the scan database into comparable node/edge/unresolved sets.
fn winb_graph(
    repo_dir: &Path,
) -> (
    BTreeSet<String>,
    BTreeSet<(String, String)>,
    BTreeSet<String>,
) {
    let mut nodes = BTreeSet::new();
    let mut edges = BTreeSet::new();
    let mut unresolved = BTreeSet::new();
    for v in db_records(repo_dir) {
        let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match ty {
            "module" | "file" | "struct" | "function" => {
                nodes.insert(format!(
                    "{}:{}",
                    ty,
                    v.get("fqn").and_then(|f| f.as_str()).unwrap_or("")
                ));
            }
            "contains" | "calls" | "uses" | "unresolved_call" | "unresolved_use" => {
                edges.insert((
                    ty.to_string(),
                    format!(
                        "{}->{}",
                        v.get("from").and_then(|f| f.as_str()).unwrap_or(""),
                        v.get("to").and_then(|f| f.as_str()).unwrap_or("")
                    ),
                ));
            }
            "unresolved" => {
                unresolved.insert(format!(
                    "{}:{}",
                    v.get("fqn").and_then(|f| f.as_str()).unwrap_or(""),
                    v.get("category").and_then(|c| c.as_str()).unwrap_or("")
                ));
            }
            _ => {}
        }
    }
    (nodes, edges, unresolved)
}

/// The shared redb fact store's root: one database per repository.
fn shared_store_root(repo: &std::path::Path) -> std::path::PathBuf {
    repo.join(".git/apg")
}

/// Force the next scan onto a cold path: discard the redb store (+sidecars)
/// and the transitional JSON records beside it, plus any pre-cutover `facts/`.
fn clear_shared_fact_store(repo: &std::path::Path) {
    let root = shared_store_root(repo);
    for name in [
        "facts.db",
        "facts.db-wal",
        "facts.db-shm",
        "manifest.json",
        "scan.json",
    ] {
        let _ = std::fs::remove_file(root.join(name));
    }
    let _ = std::fs::remove_dir_all(root.join("index"));
    let _ = std::fs::remove_dir_all(root.join("facts"));
}

// -----------------------------------------------------------------------
// Scan-database readers (the retired `graph.jsonl` export helpers).
// Non-#[test] helpers, so they live at the `mod tests` root.
// -----------------------------------------------------------------------

/// Runs one read-only Cypher query over a scan's `apg/.trans/db.lbug` and
/// returns the raw rows (column order preserved, names discarded).
fn db_query(repo_dir: &Path, query: &str) -> Vec<Vec<String>> {
    let path = repo_dir.join("apg/.trans/db.lbug");
    let db = Database::new(&path, fixture_db_config().read_only(true))
        .unwrap_or_else(|_| panic!("open {}", path.display()));
    let conn = Connection::new(&db).unwrap();
    let (_, rows) = splice::query_rows(&conn, query)
        .unwrap_or_else(|e| panic!("{query} on {}: {e:#}", path.display()));
    drop(conn);
    drop(db);
    rows
}

/// One record in the retired export's shape (`type` + `fqn`), so the
/// assertion helpers below keep reading the same field names off the DB.
fn db_record(ty: &str, fqn: &str) -> serde_json::Map<String, serde_json::Value> {
    let mut m = serde_json::Map::new();
    m.insert("type".to_string(), ty.into());
    m.insert("fqn".to_string(), fqn.into());
    m
}

fn db_text(row: &[String], i: usize) -> String {
    row.get(i).cloned().unwrap_or_default()
}

fn db_num(row: &[String], i: usize) -> u64 {
    row.get(i).and_then(|s| s.trim().parse().ok()).unwrap_or(0)
}

/// The export omitted an empty status; the placeholder checks rely on that
/// absence, so only a planned row carries one.
fn db_status(m: &mut serde_json::Map<String, serde_json::Value>, status: &str) {
    if !status.is_empty() {
        m.insert("status".to_string(), status.into());
    }
}

/// Reads a scan's `apg/.trans/db.lbug` into the record shape the assertion
/// helpers use: the code node rows (language/module/file/struct/function/
/// agent/unresolved target) plus both halves of every code edge.
fn db_records(repo_dir: &Path) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    for r in db_query(repo_dir, "MATCH (n:Language) RETURN n.fqn") {
        out.push(serde_json::Value::Object(db_record(
            "language",
            &db_text(&r, 0),
        )));
    }
    for r in db_query(repo_dir, "MATCH (n:Module) RETURN n.fqn, n.status") {
        let mut m = db_record("module", &db_text(&r, 0));
        db_status(&mut m, &db_text(&r, 1));
        out.push(serde_json::Value::Object(m));
    }
    for r in db_query(
        repo_dir,
        "MATCH (n:File) RETURN n.fqn, n.start_line, n.end_line, n.code_type, n.status",
    ) {
        let mut m = db_record("file", &db_text(&r, 0));
        m.insert("start_line".to_string(), db_num(&r, 1).into());
        m.insert("end_line".to_string(), db_num(&r, 2).into());
        m.insert("code_type".to_string(), db_text(&r, 3).into());
        db_status(&mut m, &db_text(&r, 4));
        out.push(serde_json::Value::Object(m));
    }
    for (label, ty) in [("Struct", "struct"), ("Function", "function")] {
        for r in db_query(
            repo_dir,
            &format!(
                "MATCH (n:{label}) RETURN n.fqn, n.path, n.start_line, n.end_line, n.code_type, n.status"
            ),
        ) {
            let mut m = db_record(ty, &db_text(&r, 0));
            m.insert("path".to_string(), db_text(&r, 1).into());
            m.insert("start_line".to_string(), db_num(&r, 2).into());
            m.insert("end_line".to_string(), db_num(&r, 3).into());
            m.insert("code_type".to_string(), db_text(&r, 4).into());
            db_status(&mut m, &db_text(&r, 5));
            out.push(serde_json::Value::Object(m));
        }
    }
    for r in db_query(
        repo_dir,
        "MATCH (n:Agent) RETURN n.fqn, n.path, n.start_line, n.end_line, n.code_type",
    ) {
        let mut m = db_record("agent", &db_text(&r, 0));
        m.insert("path".to_string(), db_text(&r, 1).into());
        m.insert("start_line".to_string(), db_num(&r, 2).into());
        m.insert("end_line".to_string(), db_num(&r, 3).into());
        m.insert("code_type".to_string(), db_text(&r, 4).into());
        out.push(serde_json::Value::Object(m));
    }
    for r in db_query(
        repo_dir,
        "MATCH (n:UnresolvedTarget) RETURN n.fqn, n.category",
    ) {
        let mut m = db_record("unresolved", &db_text(&r, 0));
        m.insert("category".to_string(), db_text(&r, 1).into());
        out.push(serde_json::Value::Object(m));
    }
    for (label, ty) in [
        ("Contains", "contains"),
        ("Calls", "calls"),
        ("Uses", "uses"),
        ("UnresolvedCall", "unresolved_call"),
        ("UnresolvedUse", "unresolved_use"),
    ] {
        for r in db_query(
            repo_dir,
            &format!("MATCH (a)-[:{label}]->(b) RETURN a.fqn, b.fqn"),
        ) {
            let mut m = serde_json::Map::new();
            m.insert("type".to_string(), ty.into());
            m.insert("from".to_string(), db_text(&r, 0).into());
            m.insert("to".to_string(), db_text(&r, 1).into());
            out.push(serde_json::Value::Object(m));
        }
    }
    out
}

/// Module FQN → number of module rows carrying it. A count above 1 means the
/// same project was emitted twice — the workspace double-count that the dedup
/// by manifest root must prevent.
fn db_module_counts(records: &[serde_json::Value]) -> std::collections::BTreeMap<String, usize> {
    let mut counts = std::collections::BTreeMap::new();
    for r in records {
        if r.get("type").and_then(|t| t.as_str()) == Some("module")
            && let Some(fqn) = r.get("fqn").and_then(|f| f.as_str())
        {
            *counts.entry(fqn.to_string()).or_insert(0) += 1;
        }
    }
    counts
}

/// Every code-node location in the database (a File's fqn is its repo-relative
/// path; a Struct/Function carries `path`), so a caller can assert no node is
/// drawn from a generated/dependency tree.
fn db_code_locations(records: &[serde_json::Value]) -> Vec<String> {
    let mut out = Vec::new();
    for r in records {
        match r.get("type").and_then(|t| t.as_str()) {
            Some("file") => {
                if let Some(v) = r.get("fqn").and_then(|v| v.as_str()) {
                    out.push(v.to_string());
                }
            }
            Some("struct") | Some("function") => {
                if let Some(v) = r.get("path").and_then(|v| v.as_str()) {
                    out.push(v.to_string());
                }
            }
            _ => {}
        }
    }
    out
}

/// The Struct/Function FQNs in the database.
fn db_symbol_fqns(records: &[serde_json::Value]) -> BTreeSet<String> {
    records
        .iter()
        .filter(|r| {
            matches!(
                r.get("type").and_then(|t| t.as_str()),
                Some("struct") | Some("function")
            )
        })
        .filter_map(|r| r.get("fqn").and_then(|f| f.as_str()).map(str::to_string))
        .collect()
}

/// True when `path` (absolute) has a directory component named `name` BELOW
/// `root` — the discovery/emission exclusion predicate, anchored at the scan
/// root so the root path's own leading components never match.
fn under_component(root: &Path, path: &str, name: &str) -> bool {
    let rel = Path::new(path)
        .strip_prefix(root)
        .unwrap_or(Path::new(path));
    rel.components()
        .any(|c| matches!(c, std::path::Component::Normal(s) if s == name))
}

/// Module and symbol FQNs are rooted under a `<lang>.` segment; strip that
/// root so an assertion holds on the bare identity as well. Module
/// identities here are `apg` / `apg-rustfrontend` (no dot), their symbols
/// `apg.X` / `apg-rustfrontend.X`.
fn strip_lang_root(fqn: &str) -> String {
    match fqn.split_once('.') {
        Some(("rust", rest)) => rest.to_string(),
        _ => fqn.to_string(),
    }
}

/// The rust frontend binary the candidate stages, resolved from
/// `testutil::apg_bin()`'s profile dir (`<profile>/frontends/rustfrontend`)
/// — the same artifact `apg scan` spawns. Fails loudly naming the build.
fn rust_frontend_bin() -> PathBuf {
    let apg = apg::testutil::apg_bin();
    let bin = apg
        .parent()
        .expect("apg binary has a parent")
        .join("frontends")
        .join("rustfrontend");
    assert!(
        bin.is_file(),
        "rust frontend not found at {} — build it first: \
             cargo build --config 'env.APG_BUILD_FRONTENDS=\"rust\"'",
        bin.display()
    );
    bin
}

/// Runs the rust frontend directly over `repo_dir` and parses its emitted
/// unified-schema records — the fixture's scanner spool, fed to the
/// in-process ingestor (the in-process shadow counters cannot be observed
/// from the CLI's warning line alone).
fn rust_frontend_records(repo_dir: &Path) -> Vec<apg::schema::Record> {
    let bin = rust_frontend_bin();
    let out = std::process::Command::new(&bin)
        .arg(repo_dir)
        .output()
        .unwrap_or_else(|e| panic!("spawn {}: {e}", bin.display()));
    assert!(
        out.status.success(),
        "rustfrontend failed over {}: {}",
        repo_dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str::<apg::schema::Record>(l)
                .unwrap_or_else(|e| panic!("bad scanner record `{l}`: {e}"))
        })
        .collect()
}

// -----------------------------------------------------------------------
// Phase-07 Markdown frontend acceptance helpers (task-13), retargeted onto
// the bundled structural scanner (apg-0.17.0 phase-04 task-8). Non-#[test]
// helpers, so they live at the `mod tests` root.
// -----------------------------------------------------------------------

/// The staged bundled structural scanner the candidate runs
/// (`<profile>/frontends/structfrontend`), resolved from
/// `testutil::apg_bin()` — the same artifact `apg scan` spawns. It serves
/// the `md` stream (the absorbed Markdown frontend) among every structural
/// stream, so the Markdown acceptance drives it with `--stream md`. Fails
/// loudly naming the build, like [`rust_frontend_bin`].
fn md_frontend_bin() -> PathBuf {
    let apg = apg::testutil::apg_bin();
    let bin = apg
        .parent()
        .expect("apg binary has a parent")
        .join("frontends")
        .join("structfrontend");
    assert!(
        bin.is_file(),
        "structural frontend not found at {} — build it first: \
             cargo build --config 'env.APG_BUILD_FRONTENDS=\"struct\"'",
        bin.display()
    );
    bin
}

/// Runs the bundled structural scanner's `md` stream directly over
/// `repo_dir` and parses its emitted unified-schema records — the fixture's
/// scanner spool, fed to the in-process ingestor so the shadow counters can
/// be observed POSITIVELY (a real scan only prints a warning when they are
/// non-zero, so the warning's absence alone would be vacuous). `--stream md`
/// preserves the retired `mdfrontend`'s md-only emission (the one binary
/// otherwise emits every structural stream).
fn md_frontend_records(repo_dir: &Path) -> Vec<apg::schema::Record> {
    let bin = md_frontend_bin();
    let out = std::process::Command::new(&bin)
        .arg(repo_dir)
        .args(["--stream", "md"])
        .output()
        .unwrap_or_else(|e| panic!("spawn {}: {e}", bin.display()));
    assert!(
        out.status.success(),
        "structfrontend (md stream) failed over {}: {}",
        repo_dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str::<apg::schema::Record>(l)
                .unwrap_or_else(|e| panic!("bad scanner record `{l}`: {e}"))
        })
        .collect()
}

/// A scratch git repo for the Markdown acceptance fixture: the caller's
/// files, an isolated HOME (the suite dependency dir pre-created so `apg
/// init` never shells out to bun install), `apg init`, and both commits. Returns
/// `(base, repo_dir, home)`.
fn md_scratch(tag: &str, files: &[(&str, &str)]) -> (PathBuf, PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!("apg-md-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo_dir = base.join("repo");
    let home = base.join("home");
    std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin")).unwrap();
    scratch_repo_init(&repo_dir);
    for (rel, body) in files {
        let p = repo_dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }
    scratch_commit_all(&repo_dir, "init source");
    let init = testutil::ApgCommand::new(&["init", "."])
        .cwd(&repo_dir)
        .env("HOME", home.to_str().unwrap())
        .output();
    assert!(
        init.status.success(),
        "apg init failed in {}: {}{}",
        repo_dir.display(),
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );
    scratch_commit_all(&repo_dir, "apg init");
    (base, repo_dir, home)
}

/// The Markdown acceptance fixture: a mixed Go + Markdown repo carrying
/// every pinned acceptance shape — nested duplicate headings, a sibling
/// after a deeper heading (nearest preceding lower-level parent), a
/// heading-less document, same-stem `README.md`/`README.markdown` in one
/// directory, same-stem files in different directories, a subdirectory
/// module, an ignored `.mdx`, and a `gen/` document classified generated.
fn md_mixed_fixture() -> Vec<(&'static str, &'static str)> {
    vec![
        ("go.mod", "module scratch\n\ngo 1.21\n"),
        ("main.go", "package main\n\nfunc main() {}\n"),
        (
            "docs/overview.md",
            "# Overview\n\n## Overview\n\n### Overview 1\n",
        ),
        (
            "docs/nesting.md",
            "# Title\n\n## Child\n\n### Grandchild\n\n## Sibling\n",
        ),
        ("docs/empty.md", "Just prose, with no headings at all.\n"),
        ("docs/intro.md", "# Intro\n"),
        ("guides/intro.md", "# Intro\n"),
        ("docs/deep/page.md", "# Deep\n"),
        // The requirement's path-alias fixture: dot-joining a directory
        // path would collapse `docs/guide` and `docs.guide` to one prefix.
        ("docs/guide/x.md", "# X\n"),
        ("docs.guide/x.md", "# X\n"),
        ("notes/README.md", "# Notes\n"),
        ("notes/README.markdown", "# Notes\n"),
        ("notes/draft.mdx", "# Draft\n"),
        ("onlymdx/draft.mdx", "# Draft\n"),
        ("gen/generated.md", "# Generated\n"),
    ]
}

/// Builds a real on-disk DB at `path`: the schema comes from the process
/// [`apg::testutil::schema_db_at`] template, and the real `build_load_files +
/// copy_from` leg then loads the rows, so the dispatch under test sees a
/// genuine previous database.
fn win_c_build_db(path: &Path, graph: &graph::Graph) {
    let ldir = path.parent().unwrap().join("load");
    std::fs::create_dir_all(&ldir).unwrap();
    load::build_load_files(graph, &ldir).unwrap();
    let db = apg::testutil::schema_db_at(path);
    let conn = Connection::new(&db).unwrap();
    load::copy_from(&conn, &ldir).unwrap();
    drop(conn);
    drop(db);
}

/// A previous/next graph for the dispatch fixtures: the module, the target
/// file, a struct and one function, plus the single `Scan` head.
fn win_c_fixture(abs_file: &str, scan_sha: &str) -> graph::Graph {
    use apg::graph::{Graph, Location, Node, NodeKind};
    let located = |kind: NodeKind| Node {
        kind,
        location: Some(Location {
            path: PathBuf::from(abs_file),
            start: 0,
            end: 1,
            start_line: 1,
            end_line: 1,
        }),
        ..Node::default()
    };
    let mut g = Graph::default();
    g.nodes.insert(
        "mod".to_string(),
        Node {
            kind: NodeKind::Module,
            ..Node::default()
        },
    );
    g.nodes
        .insert(abs_file.to_string(), located(NodeKind::File));
    g.nodes
        .insert("mod.A".to_string(), located(NodeKind::Struct));
    g.nodes
        .insert("mod.A.f".to_string(), located(NodeKind::Function));
    g.nodes.insert(
        schema::SCAN_HEAD.to_string(),
        Node {
            kind: NodeKind::Scan,
            git_sha: Some(scan_sha.to_string()),
            content_key: Some(format!("key-{scan_sha}")),
            scanned_at: Some(format!("t-{scan_sha}")),
            ..Node::default()
        },
    );
    g.contains.insert(("mod".to_string(), abs_file.to_string()));
    g.contains
        .insert((abs_file.to_string(), "mod.A".to_string()));
    g.contains
        .insert(("mod.A".to_string(), "mod.A.f".to_string()));
    g
}

/// The incremental `PipelineInput` the dispatch fixtures pass: the reuse
/// plan (the eligibility marker) plus the incremental target set. `warm`
/// stays false (this drives the incremental splice path) and `previous` is the
/// empty snapshot — the fixture carries no captured previous-scan universe.
fn win_c_input(base: &Path, scan_root: &Path, targets_rel: &[&str]) -> incremental::PipelineInput {
    use apg::cache::{CacheKey, Manifest, ScanConfigKey};
    let key = CacheKey::compute(&ScanConfigKey::default());
    incremental::PipelineInput {
        store_root: Some(base.join("store")),
        cache_key: key.clone(),
        scan_root: scan_root.to_path_buf(),
        manifest: Manifest::default(),
        sha: "new".to_string(),
        reuse: Some(incremental::ReusePlan {
            store_root: base.join("store"),
            cache_key: key,
            files: Vec::new(),
            reader_root: scan_root.to_string_lossy().into_owned(),
            skipped_langs: BTreeSet::new(),
        }),
        warm: false,
        previous: Some(artifacts::PreviousScan {
            scanned: BTreeSet::new(),
            planned: BTreeSet::new(),
            kinds: BTreeMap::new(),
            agents: Vec::new(),
            content_key: None,
        }),
        targets_rel: targets_rel.iter().map(|s| s.to_string()).collect(),
        removed_fqns: BTreeSet::new(),
        recorded_content_key: Some("key-old".to_string()),
    }
}

// -----------------------------------------------------------------------
// Phase-04 Java targeted-emission / class-cache helpers (tasks 23/25).
// Non-#[test] helpers, so they live at the `mod tests` root.
// -----------------------------------------------------------------------

/// A scratch /tmp git repo holding a Java fixture plus an isolated
/// `APG_FRONTEND_DIR` carrying ONLY the candidate's staged `java-classes`
/// (so auto-detection yields exactly `java`, never every installed
/// frontend). Returns `(base, repo_dir, home, frontend_dir)`; the caller
/// removes `base` at teardown. Candidate binary only — never a real project
/// (`global.constraint.no-real-project-test`).
fn java_scratch(tag: &str, files: &[(&str, &str)]) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!("apg-java-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo_dir = base.join("repo");
    let home = base.join("home");
    std::fs::create_dir_all(&home).unwrap();
    // Keep `apg init` hermetic/fast: pre-create the opencode plugin dir so
    // it never shells out to bun install.
    std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin")).unwrap();
    scratch_repo_init(&repo_dir);
    for (rel, body) in files {
        let p = repo_dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }
    scratch_commit_all(&repo_dir, "init source");
    // The isolated java-only frontend dir (the candidate's staged artifact).
    let frontend_dir = base.join("frontends");
    let src = testutil::apg_bin()
        .parent()
        .expect("apg binary parent")
        .join("frontends")
        .join("java-classes");
    assert!(
        src.is_dir(),
        "the staged Java frontend must exist at {} — run `cargo build` first",
        src.display()
    );
    testutil::copy_dir(&src, &frontend_dir.join("java-classes"))
        .unwrap_or_else(|e| panic!("stage the isolated java frontend: {e:#}"));
    (base, repo_dir, home, frontend_dir)
}

/// Runs the candidate `apg` against a java scratch repo with the isolated
/// `HOME` + java-only `APG_FRONTEND_DIR`.
fn java_run(
    repo_dir: &Path,
    home: &Path,
    frontend_dir: &Path,
    args: &[&str],
) -> std::process::Output {
    testutil::ApgCommand::new(args)
        .cwd(repo_dir)
        .env("HOME", &home.to_string_lossy())
        .env("APG_FRONTEND_DIR", &frontend_dir.to_string_lossy())
        .output()
}

/// The per-worktree toolchain cache root (`<checkout>/apg/.trans/cache`) for a
/// scratch repo — where the Go, Java and TypeScript frontends keep their own
/// native build caches. Deliberately NOT the shared fact store
/// (`.git/apg/facts.db`).
fn java_store(repo_dir: &Path) -> PathBuf {
    repo_dir.join("apg/.trans/cache")
}

/// The enumerated per-rel-type oracle: rel type -> row count for the four Java
/// rel types the oracle enumerates (`Calls`/`Uses`/`UnresolvedCall`/`UnresolvedUse`,
/// i.e. wire `calls`/`uses`/`unresolved_call`/`unresolved_use`). Every type is
/// present with `0` when it has no rows, so a dropped rel type is a divergence
/// rather than an absent key.
fn java_rel_counts(repo_dir: &Path) -> std::collections::BTreeMap<String, usize> {
    let mut counts = std::collections::BTreeMap::new();
    for ty in ["calls", "uses", "unresolved_call", "unresolved_use"] {
        counts.insert(ty.to_string(), 0usize);
    }
    for v in db_records(repo_dir) {
        let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        if let Some(c) = counts.get_mut(ty) {
            *c += 1;
        }
    }
    counts
}

/// The `UnresolvedTarget` set by FQN -> category (the oracle: the set must
/// be EQUAL by FQN *with* categories, not by FQN alone).
fn java_unresolved(repo_dir: &Path) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    for (fqn, cat) in db_unresolved(&db_records(repo_dir)) {
        if let Some(prev) = out.insert(fqn.clone(), cat.clone()) {
            assert_eq!(prev, cat, "the unresolved target {fqn} has two categories");
        }
    }
    out
}

/// The `(from, to)` endpoints of one edge kind in the database
/// (`calls`/`uses`/…) — the positive half of the targeted-scan contract,
/// where the re-emitted file's references into the TARGET package must appear
/// as their real resolved FQNs (never a bare simple name or an error symbol).
fn java_edges(repo_dir: &Path, kind: &str) -> std::collections::BTreeSet<(String, String)> {
    db_records(repo_dir)
        .iter()
        .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some(kind))
        .map(|r| {
            (
                r.get("from")
                    .and_then(|f| f.as_str())
                    .unwrap_or("")
                    .to_string(),
                r.get("to")
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string(),
            )
        })
        .collect()
}

/// The simple names of every project `struct` the scan declared (the
/// "project class" set the bare-name leak is checked against).
fn java_project_class_simple_names(repo_dir: &Path) -> std::collections::BTreeSet<String> {
    db_records(repo_dir)
        .iter()
        .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("struct"))
        .filter_map(|r| r.get("fqn").and_then(|f| f.as_str()))
        .filter_map(|fqn| fqn.rsplit('.').next())
        .map(str::to_string)
        .collect()
}

/// True when the per-worktree toolchain cache holds a Java CLASS-cache
/// artifact — the keyless `<cache-dir>/java/{surface.tsv,classes}` the
/// targeted path consumes.
fn java_class_cache_seeded(store: &Path) -> bool {
    let java = store.join("java");
    java.join("surface.tsv").exists() || java.join("classes").is_dir()
}

/// Recursively collects every Java class-cache artifact (`surface.tsv` file
/// or `classes/` directory) under `root`. The no-hand-off control uses it to
/// catch a fabricated/defaulted cache path ANYWHERE in the scratch tree, not
/// merely under the per-worktree cache root.
fn collect_class_cache_artifacts(root: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name == "surface.tsv" || (name == "classes" && p.is_dir()) {
            out.push(p.display().to_string());
        }
        if p.is_dir() {
            collect_class_cache_artifacts(&p, out);
        }
    }
}

/// The `N` of a Java frontend `compiling N unchanged-package file(s)` line,
/// or `None` when the log carries no such line (i.e. nothing was rebuilt).
fn java_unchanged_package_compiles(log: &str) -> Option<usize> {
    for line in log.lines() {
        let Some(rest) = line.split("compiling ").nth(1) else {
            continue;
        };
        if !rest.contains("unchanged-package") {
            continue;
        }
        return rest.split_whitespace().next().and_then(|s| s.parse().ok());
    }
    None
}

/// The number of `.class` files under the per-worktree Java class cache
/// (`<store>/java/classes`). The nested-root fixture carries a source javac
/// cannot compile (`pkg.a.Broken`), so the
/// compile batch cannot emit bytecode and the count is ZERO — the positive
/// proof that the targeted scan's exact facts came from the corrected
/// `-sourcepath` (the actual source roots), NOT from a bytecode cache. A
/// non-zero count would mean the fixture could pass vacuously via the
/// classpath, so the test asserts this observable.
fn java_class_file_count(store: &Path) -> usize {
    count_class_files(&store.join("java/classes"))
}

/// Recursively counts `.class` files under a class dir.
fn count_class_files(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut n = 0usize;
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            n += count_class_files(&p);
        } else if p.extension().and_then(|x| x.to_str()) == Some("class") {
            n += 1;
        }
    }
    n
}

/// The Java targeted-scan fixture: a changed package (`pkg.b`) whose type is
/// referenced from an unchanged package (`pkg.c`) and which itself calls
/// into an unchanged package (`pkg.a`) — the cross-package resolution shape
/// the divergence class exercised on jgrapht (resolved -> unresolved when
/// the context is incomplete).
///
/// FIXTURE ROOT (REQUIRED): every source sits under a MAVEN-LIKE NESTED
/// SOURCE ROOT — `proj/src/main/java/pkg/...` under the scan root — so the
/// scan root is NOT a valid package root, exactly like jgrapht's Maven
/// multi-module layout (`<root>/jgrapht-core/src/main/java/org/jgrapht/…`).
/// This is what makes a `-sourcepath <scan root>` silently INEFFECTIVE:
/// javac looks for `<scan root>/pkg/a/A.java`, which does not exist, so a
/// reference into a non-target package degrades to a javac error symbol. A
/// fixture with `pkg/a/A.java` DIRECTLY under the scan root does NOT
/// reproduce the divergence (the scan root WAS a valid package root there)
/// and is exactly the wrong assumption an earlier frontend fixture encoded.
///
/// On top of the nested root, the fixture carries:
///
/// (a) `pkg.b.Target` — a TARGET-package declaration, declared in the
///     re-emitted package and referenced from the re-emitted `pkg.b.B` — so
///     the complete project-class index must cover the TARGET declarations
///     too, not the unchanged-package surface alone;
/// (b) `pkg.a.Broken` — a source javac cannot compile (it names the absent
///     package `missing`), dropped by `compileAndCollect`'s single-file
///     catch; its declarations must still contribute to the surface/class
///     dir, and (with the batch unable to emit bytecode) the class dir it
///     leaves behind is incomplete — the degraded-context shape the
///     frontend-level fixture (`CallGraphBuilderTest
///     .writeIncompleteContextFixture`) demonstrates as FAIL under an
///     incomplete context and PASS with the corrected one; and
/// (c) the NON-TARGET `pkg.a` (and `pkg.c`) packages the target package
///     references, in the nested-root layout, so the missing non-target
///     resolution context actually bites.
fn java_edge_exactness_fixture() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "proj/src/main/java/pkg/a/A.java",
            "package pkg.a;\n\npublic class A {\n    public int foo() { return 1; }\n}\n",
        ),
        (
            "proj/src/main/java/pkg/a/Util.java",
            "package pkg.a;\n\npublic class Util {\n    public static int twice(int n) { return n * 2; }\n}\n",
        ),
        // The un-attributable source: javac errors on `missing.Thing`, so
        // the batch cannot emit bytecode and the class dir is incomplete.
        (
            "proj/src/main/java/pkg/a/Broken.java",
            "package pkg.a;\n\npublic class Broken {\n    public missing.Thing boom() { return null; }\n}\n",
        ),
        // The TARGET-package declaration the re-emitted `pkg.b.B` uses: a
        // class whose simple name must never leak as an UnresolvedTarget.
        (
            "proj/src/main/java/pkg/b/Target.java",
            "package pkg.b;\n\npublic class Target {\n    public Target() {}\n\n    public int t() { return 2; }\n}\n",
        ),
        (
            "proj/src/main/java/pkg/b/B.java",
            "package pkg.b;\n\nimport pkg.a.A;\nimport pkg.a.Util;\n\npublic class B {\n    private final A a = new A();\n    private final Target t = new Target();\n\n    public int bar() { return Util.twice(a.foo()) + t.t(); }\n\n    public Target make() { return new Target(); }\n}\n",
        ),
        (
            "proj/src/main/java/pkg/c/C.java",
            "package pkg.c;\n\nimport pkg.b.B;\n\npublic class C {\n    public int baz() { return new B().bar(); }\n}\n",
        ),
        (
            "proj/src/main/java/pkg/c/ListUser.java",
            "package pkg.c;\n\nimport java.util.ArrayList;\nimport java.util.List;\n\npublic class ListUser {\n    public int size() {\n        List<String> xs = new ArrayList<>();\n        xs.add(\"x\");\n        return xs.size();\n    }\n}\n",
        ),
    ]
}

/// The first-targeted-scan fixture: a small target package (`pkg.target`)
/// with several UNCHANGED packages around it, so a first targeted scan that
/// still has to rebuild the class cache compiles a large fraction of the
/// fixture (the `compiling N unchanged-package file(s)` failure it catches).
fn java_seeding_fixture() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "pkg/target/T.java",
            "package pkg.target;\n\nimport pkg.dep.Dep;\n\npublic class T {\n    public int go() { return new Dep().v(); }\n}\n",
        ),
        (
            "pkg/dep/Dep.java",
            "package pkg.dep;\n\npublic class Dep {\n    public int v() { return 1; }\n}\n",
        ),
        (
            "pkg/x/X1.java",
            "package pkg.x;\n\npublic class X1 {\n    public int one() { return 1; }\n}\n",
        ),
        (
            "pkg/x/X2.java",
            "package pkg.x;\n\npublic class X2 {\n    public int two() { return 2; }\n}\n",
        ),
        (
            "pkg/y/Y1.java",
            "package pkg.y;\n\npublic class Y1 {\n    public int one() { return 1; }\n}\n",
        ),
        (
            "pkg/y/Y2.java",
            "package pkg.y;\n\npublic class Y2 {\n    public int two() { return 2; }\n}\n",
        ),
        (
            "pkg/z/Z1.java",
            "package pkg.z;\n\npublic class Z1 {\n    public int one() { return 1; }\n}\n",
        ),
        (
            "pkg/z/Z2.java",
            "package pkg.z;\n\npublic class Z2 {\n    public int two() { return 2; }\n}\n",
        ),
    ]
}

// Phase-06 unified JS/TS frontend acceptance helpers (tasks 12–15).
// Non-#[test] helpers, so they live at the `mod tests` root.
// -----------------------------------------------------------------------

/// The staged unified JS/TS frontend artifact the candidate runs
/// (`<profile>/frontends/tsfrontend/scanner.mjs` — the BUILT output).
/// Fails loudly naming the build when absent.
fn ts_frontend_artifact() -> PathBuf {
    let apg = apg::testutil::apg_bin();
    let p = apg
        .parent()
        .expect("apg binary has a parent")
        .join("frontends")
        .join("tsfrontend")
        .join("scanner.mjs");
    assert!(
        p.is_file(),
        "unified JS/TS frontend not found at {} — build it first: \
             cargo build --config 'env.APG_BUILD_FRONTENDS=\"ts\"'",
        p.display()
    );
    p
}

/// A scratch git repo for a JS/TS fixture: the caller's files, an isolated
/// HOME with the suite dependency dir pre-created, and a committed
/// `apg init` so the scan starts from a clean tree. Returns
/// `(base, repo_dir, home)`.
fn js_scratch_owned(tag: &str, files: &[(&str, String)]) -> (PathBuf, PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!("apg-js-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo_dir = base.join("repo");
    let home = base.join("home");
    std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin")).unwrap();
    scratch_repo_init(&repo_dir);
    for (rel, body) in files {
        let p = repo_dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }
    scratch_commit_all(&repo_dir, "init source");
    let init = testutil::ApgCommand::new(&["init", "."])
        .cwd(&repo_dir)
        .env("HOME", home.to_str().unwrap())
        .output();
    assert!(
        init.status.success(),
        "apg init failed in {}: {}{}",
        repo_dir.display(),
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );
    scratch_commit_all(&repo_dir, "apg init");
    (base, repo_dir, home)
}

/// [`js_scratch_owned`] over borrowed string literals.
fn js_scratch(tag: &str, files: &[(&str, &str)]) -> (PathBuf, PathBuf, PathBuf) {
    let owned: Vec<(&str, String)> = files.iter().map(|(r, b)| (*r, (*b).to_string())).collect();
    js_scratch_owned(tag, &owned)
}

/// The repo-relative source paths carried by `file` rows in the scan database.
fn db_file_paths(records: &[serde_json::Value]) -> BTreeSet<String> {
    records
        .iter()
        .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("file"))
        .filter_map(|r| r.get("fqn").and_then(|f| f.as_str()).map(str::to_string))
        .collect()
}

/// The module FQNs in the scan database.
fn db_modules(records: &[serde_json::Value]) -> BTreeSet<String> {
    records
        .iter()
        .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("module"))
        .filter_map(|r| r.get("fqn").and_then(|f| f.as_str()).map(str::to_string))
        .collect()
}

/// The Struct/Function FQNs whose declared `path` is exactly `path`.
fn db_symbols_at(records: &[serde_json::Value], path: &str) -> BTreeSet<String> {
    records
        .iter()
        .filter(|r| {
            matches!(
                r.get("type").and_then(|t| t.as_str()),
                Some("struct") | Some("function")
            )
        })
        .filter(|r| r.get("path").and_then(|p| p.as_str()) == Some(path))
        .filter_map(|r| r.get("fqn").and_then(|f| f.as_str()).map(str::to_string))
        .collect()
}

/// The resolve-only edge types (`calls`/`uses`/`unresolved_call`/
/// `unresolved_use`) whose `from` FQN is one of `sources`.
fn db_edge_types_from(
    records: &[serde_json::Value],
    sources: &BTreeSet<String>,
) -> BTreeSet<String> {
    records
        .iter()
        .filter(|r| {
            matches!(
                r.get("type").and_then(|t| t.as_str()),
                Some("calls") | Some("uses") | Some("unresolved_call") | Some("unresolved_use")
            )
        })
        .filter(|r| {
            r.get("from")
                .and_then(|f| f.as_str())
                .is_some_and(|f| sources.contains(f))
        })
        .filter_map(|r| r.get("type").and_then(|t| t.as_str()).map(str::to_string))
        .collect()
}

/// True when the database carries at least one `calls`/`uses` edge whose two
/// endpoints are both declared project symbols (a resolve-only edge, never
/// an unresolved target).
fn has_resolved_project_edge(records: &[serde_json::Value]) -> bool {
    let project = db_symbol_fqns(records);
    records.iter().any(|r| {
        let ty = r.get("type").and_then(|t| t.as_str());
        if !matches!(ty, Some("calls") | Some("uses")) {
            return false;
        }
        let from = r.get("from").and_then(|f| f.as_str()).unwrap_or("");
        let to = r.get("to").and_then(|t| t.as_str()).unwrap_or("");
        project.contains(from) && project.contains(to)
    })
}

/// The `(fqn, category)` pairs of `unresolved` records.
fn db_unresolved(records: &[serde_json::Value]) -> BTreeSet<(String, String)> {
    records
        .iter()
        .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("unresolved"))
        .map(|r| {
            (
                r.get("fqn")
                    .and_then(|f| f.as_str())
                    .unwrap_or("")
                    .to_string(),
                r.get("category")
                    .and_then(|c| c.as_str())
                    .unwrap_or("")
                    .to_string(),
            )
        })
        .collect()
}

/// The `calls`/`uses` edge targets in the database.
fn db_resolved_edge_targets(records: &[serde_json::Value]) -> BTreeSet<String> {
    records
        .iter()
        .filter(|r| {
            matches!(
                r.get("type").and_then(|t| t.as_str()),
                Some("calls") | Some("uses")
            )
        })
        .filter_map(|r| r.get("to").and_then(|t| t.as_str()).map(str::to_string))
        .collect()
}

/// The first `file` record path ending with `suffix` — symlink-agnostic
/// (`/var/...` vs `/private/var/...` on macOS) and identity-shape-agnostic:
/// a `File` fqn is now the repo-relative identity (`calc.js`), so a
/// leading-`/`suffix (`/calc.js`) matches either the relative fqn or an
/// absolute path.
fn db_file_ending(records: &[serde_json::Value], suffix: &str) -> Option<String> {
    let bare = suffix.trim_start_matches('/');
    db_file_paths(records)
        .into_iter()
        .find(|f| f.ends_with(suffix) || f.ends_with(bare))
}

/// A JS-only fixture package: all four accepted JS extensions plus a
/// `node_modules` dependency tree that must be skipped.
fn js_only_fixture() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "calc.js",
            "function jsInner() { return 1; }\nfunction jsOuter() { return jsInner(); }\nmodule.exports = { jsOuter, jsInner };\n",
        ),
        (
            "widget.jsx",
            "function Widget() { return null; }\nfunction useWidget() { return Widget(); }\nfunction App() { return <Widget/>; }\nmodule.exports = { App, Widget, useWidget };\n",
        ),
        (
            "esm.mjs",
            "export function mjsInner() { return 2; }\nexport function mjsOuter() { return mjsInner(); }\n",
        ),
        (
            "cjs.cjs",
            "function loadDep() { return require('./dep.cjs'); }\nmodule.exports = { loadDep };\n",
        ),
        (
            "node_modules/leftpad/index.js",
            "function leftpadLeak() { return 3; }\nmodule.exports = { leftpadLeak };\n",
        ),
    ]
}

/// A mixed JS/TS fixture package scanned ONCE under `ts`.
/// Direction A: a `.js` file imports a `.ts` definition. Direction B: a
/// `.ts` file imports a `.js` definition. Plus `package.json`
/// `main`/`exports` self-name resolution, a JS workspace package resolved by
/// name (the `workspaceHost` JS-candidate path), and `.d.ts` handling.
fn mixed_js_ts_fixture() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "package.json",
            "{\n  \"name\": \"mixed\",\n  \"type\": \"module\",\n  \"workspaces\": [\"lib\"],\n  \"main\": \"./src/index.js\",\n  \"exports\": { \".\": \"./src/index.js\" }\n}\n",
        ),
        (
            "lib/package.json",
            "{\n  \"name\": \"mixed-lib\",\n  \"type\": \"module\",\n  \"main\": \"./index.js\"\n}\n",
        ),
        (
            "lib/index.js",
            "export function libHelper() { return 7; }\n",
        ),
        (
            "src/tsdef.ts",
            "export function tsHelper(): number { return 1; }\n",
        ),
        (
            "src/jsdef.js",
            "export function jsHelper(x) { return x + 1; }\n",
        ),
        ("src/types.d.ts", "export interface Config { x: number; }\n"),
        (
            "src/jsconsumer.js",
            "import { tsHelper } from \"./tsdef\";\nexport function useTs() { return tsHelper(); }\n",
        ),
        (
            "src/tsconsumer.ts",
            "import { jsHelper } from \"./jsdef\";\nimport type { Config } from \"./types\";\nexport function useJs(): number { return jsHelper(1); }\nexport function readConfig(c: Config): number { return c.x; }\n",
        ),
        (
            "src/index.js",
            "export function indexHelper() { return 42; }\n",
        ),
        (
            "src/selfconsumer.js",
            "import { indexHelper } from \"mixed\";\nimport { libHelper } from \"mixed-lib\";\nexport function useIndex() { return indexHelper(); }\nexport function useLib() { return libHelper(); }\n",
        ),
    ]
}

/// A dynamic-JS fixture: `require(expr)` and computed access only — the
/// never-fabricate rule for untyped JavaScript.
fn dynamic_js_fixture() -> Vec<(&'static str, &'static str)> {
    vec![(
        "dynamic.js",
        "function loadDynamic(name) {\n  const m = require(name);\n  return m();\n}\nfunction computed(obj, key) {\n  return obj[key]();\n}\nmodule.exports = { loadDynamic, computed };\n",
    )]
}

/// A self-scan fixture: a COPY of the whole ported `src/tslib` source set —
/// `scanner.ts` and its `.mjs` sidecars plus its `package.json`
/// (`name: apg-tsfrontend`), skipping `node_modules` and every non-source
/// file — as the scan target. Reading the real repo source is why this is
/// e2e.
fn tslib_self_scan_fixture() -> Vec<(&'static str, String)> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dir = root.join("src/tslib");
    let mut entries: Vec<_> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .map(|e| e.unwrap_or_else(|e| panic!("read {} entry: {e}", dir.display())))
        .collect();
    entries.sort_by_key(|e| e.file_name());
    entries
        .into_iter()
        .filter_map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                return None; // skip `node_modules` and any nested directory
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_source = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e == "ts" || e == "mjs");
            if name != "package.json" && !is_source {
                return None; // only .ts/.mjs sources plus the package manifest
            }
            let body = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            let key: &'static str = Box::leak(format!("tslib/{name}").into_boxed_str());
            Some((key, body))
        })
        .collect()
}

// -----------------------------------------------------------------------
// Phase-08 Python frontend acceptance helpers (tasks 17–20). Non-#[test]
// helpers, so they live at the `mod tests` root.
// -----------------------------------------------------------------------

/// The staged Python frontend the candidate runs
/// (`<profile>/frontends/pyfrontend`), resolved from `testutil::apg_bin()`
/// — the same artifact `apg scan` spawns. Fails loudly naming the build.
fn py_frontend_bin() -> PathBuf {
    let apg = apg::testutil::apg_bin();
    let bin = apg
        .parent()
        .expect("apg binary has a parent")
        .join("frontends")
        .join("pyfrontend");
    assert!(
        bin.is_file(),
        "python frontend not found at {} — build it first: \
             cargo build --config 'env.APG_BUILD_FRONTENDS=\"py\"'",
        bin.display()
    );
    bin
}

/// Runs a scanner frontend binary over `dir` with `extra` argv and parses
/// its emitted unified-schema records.
fn frontend_stream(bin: &Path, dir: &Path, extra: &[&str]) -> Vec<apg::schema::Record> {
    let out = std::process::Command::new(bin)
        .arg(dir)
        .args(extra)
        .output()
        .unwrap_or_else(|e| panic!("spawn {}: {e}", bin.display()));
    assert!(
        out.status.success(),
        "{} failed over {}: {}",
        bin.display(),
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str::<apg::schema::Record>(l)
                .unwrap_or_else(|e| panic!("bad scanner record `{l}`: {e}"))
        })
        .collect()
}

/// Runs the Python frontend directly over `repo_dir` with `extra` argv.
fn py_frontend_records_with(repo_dir: &Path, extra: &[&str]) -> Vec<apg::schema::Record> {
    frontend_stream(&py_frontend_bin(), repo_dir, extra)
}

/// [`py_frontend_records_with`] with no extra argv.
fn py_frontend_records(repo_dir: &Path) -> Vec<apg::schema::Record> {
    py_frontend_records_with(repo_dir, &[])
}

/// A scratch git repo for a Python fixture: the caller's files, an isolated
/// HOME (the suite dependency dir pre-created so `apg init` never shells
/// out to bun install), a committed `apg init`, and both commits. Returns
/// `(base, repo_dir, home)`.
fn py_scratch(tag: &str, files: &[(&str, &str)]) -> (PathBuf, PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!("apg-py-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo_dir = base.join("repo");
    let home = base.join("home");
    std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin")).unwrap();
    scratch_repo_init(&repo_dir);
    for (rel, body) in files {
        let p = repo_dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }
    scratch_commit_all(&repo_dir, "init source");
    let init = testutil::ApgCommand::new(&["init", "."])
        .cwd(&repo_dir)
        .env("HOME", home.to_str().unwrap())
        .output();
    assert!(
        init.status.success(),
        "apg init failed in {}: {}{}",
        repo_dir.display(),
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );
    scratch_commit_all(&repo_dir, "apg init");
    (base, repo_dir, home)
}

/// A Python scratch repo that has NOT yet been `apg init`'d (the caller
/// controls the init/commit sequence for the incremental scenarios).
/// Returns `(base, repo_dir)`.
fn py_incremental_scratch(tag: &str, files: &[(&str, &str)]) -> (PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!("apg-pywinb-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo_dir = base.join("repo");
    let home = base.join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin")).unwrap();
    scratch_repo_init(&repo_dir);
    for (rel, body) in files {
        let p = repo_dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }
    scratch_commit_all(&repo_dir, "init source");
    (base, repo_dir)
}

/// Module and symbol FQNs are rooted under a `<lang>.` segment; strip a
/// leading Python root (`py.`/`python.`) so a module IDENTITY assertion
/// holds on the bare `pkg` and the rooted `py.pkg` alike. Only the Python
/// fixtures (modules `pkg`/`pkg.sub`/`foo`/`bar`) are passed through it, so
/// a real module named after a language token is never rewritten.
fn strip_lang_prefix(fqn: &str) -> String {
    match fqn.split_once('.') {
        Some(("py" | "python", rest)) => rest.to_string(),
        _ => fqn.to_string(),
    }
}

/// Writes a real `apg/config.json` opting this fixture into the py
/// provenance classes. `apg init` writes a `default: src` layout whose empty
/// `types` REPLACES the builtin rules; this keeps the version field. The
/// builtin py arm is asserted separately on the frontend's own records.
fn write_py_config(repo_dir: &Path) {
    std::fs::write(
            repo_dir.join("apg/config.json"),
            format!(
                "{{\n  \"default\": \"src\",\n  \"types\": [\n    \
                 {{ \"name\": \"test\", \"globs\": [\"**/*_test.py\", \"**/test_*.py\", \"**/tests/**\"] }},\n    \
                 {{ \"name\": \"generated\", \"globs\": [\"**/gen/**\", \"**/generated/**\"] }},\n    \
                 {{ \"name\": \"external\", \"globs\": [\"**/third_party/**\", \"**/vendor/**\"] }}\n  \
                 ],\n  \"version\": \"{}\"\n}}\n",
                env!("CARGO_PKG_VERSION")
            ),
        )
        .unwrap();
}

/// A Python acceptance fixture: a repo carrying the pinned acceptance
/// shapes — a package + sub-package, distinct-stem flat modules, a `.pyi`
/// stub, a `*_test.py`, a `third_party/` file, a `site-packages/` tree
/// (must yield NO code node) and a `.pyx` (never scanned).
fn py_acceptance_fixture() -> Vec<(&'static str, &'static str)> {
    vec![
        ("pkg/__init__.py", ""),
        ("pkg/sub/__init__.py", ""),
        ("pkg/sub/mod.py", "def sub_fn() -> int:\n    return 1\n"),
        ("pkg/sub/api.pyi", "def typed(x: int) -> int: ...\n"),
        ("pkg/lifecycle_test.py", "def check() -> None:\n    pass\n"),
        ("foo.py", "def foo() -> int:\n    return 1\n"),
        ("bar.py", "def bar() -> int:\n    return 2\n"),
        (
            "third_party/lib/dep.py",
            "def dep() -> int:\n    return 3\n",
        ),
        (
            "site-packages/vendored/dep.py",
            "def hidden() -> int:\n    return 4\n",
        ),
        ("cy/mod.pyx", "def cyfn():\n    pass\n"),
    ]
}

/// A Python resolution fixture: cross-file calls/uses, a project-class
/// constructor call, a stdlib reference (`os.getcwd`), a hand-built `.venv`
/// dependency (markers + stub site-packages, no interpreter) and in-root
/// dynamic/unbound references (a call through a module-level callable alias
/// and a base class that is an in-root alias binding — ty resolves both to a
/// project-file position that is not a declaration).
fn py_resolution_fixture() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "pyproject.toml",
            "[project]\nname = \"probe\"\nversion = \"0.0.0\"\n",
        ),
        ("pkg/__init__.py", ""),
        ("pkg/base.py", "class Base:\n    pass\n"),
        (
            "pkg/aliases.py",
            "from pkg.base import Base\n\n\nBaseAlias = Base\n",
        ),
        (
            "pkg/b.py",
            "def helper() -> int:\n    return 1\n\n\nhelper_alias = helper\n",
        ),
        (
            "pkg/a.py",
            "from pkg.aliases import BaseAlias\nfrom pkg.b import helper, helper_alias\n\
                 from pkg.base import Base\n\n\n\
                 class User(Base):\n    pass\n\n\n\
                 class Aliased(BaseAlias):\n    pass\n\n\n\
                 def call() -> int:\n    return helper()\n\n\n\
                 def call_aliased() -> int:\n    return helper_alias()\n\n\n\
                 def make() -> Base:\n    return Base()\n",
        ),
        (
            "stdlib_ref.py",
            "import os\n\n\ndef where() -> str:\n    return os.getcwd()\n",
        ),
        (
            ".venv/pyvenv.cfg",
            "home = /nonexistent\nversion = 3.12.0\n",
        ),
        (
            ".venv/lib/python3.12/site-packages/dep/__init__.py",
            "def thing() -> int:\n    return 1\n",
        ),
        (
            "external_ref.py",
            "import dep\n\n\ndef use() -> int:\n    return dep.thing()\n",
        ),
    ]
}

/// An incremental fixture: `pkg.a` calls `pkg.b.helper` — the unchanged,
/// un-emitted target of the targeted re-scan scenario.
fn py_incremental_fixture() -> Vec<(&'static str, &'static str)> {
    vec![
        ("pkg/__init__.py", ""),
        (
            "pkg/a.py",
            "from pkg.b import helper\n\n\ndef call() -> int:\n    return helper()\n",
        ),
        ("pkg/b.py", "def helper() -> int:\n    return 1\n"),
    ]
}

/// True when the database carries a resolve-only edge `from --kind--> to`,
/// ROOTING-AGNOSTICALLY (a leading `py.`/`python.` root is normalised away
/// on both endpoints, so the assertion holds with or without the root).
fn has_edge_between(records: &[serde_json::Value], kind: &str, from: &str, to: &str) -> bool {
    records.iter().any(|r| {
        r.get("type").and_then(|t| t.as_str()) == Some(kind)
            && r.get("from")
                .and_then(|f| f.as_str())
                .is_some_and(|f| strip_lang_prefix(f) == from)
            && r.get("to")
                .and_then(|t| t.as_str())
                .is_some_and(|t| strip_lang_prefix(t) == to)
    })
}

/// e2e tier -- real I/O: these tests read repo files (README/Cargo.toml/
/// suite sources), build scratch git repos, drive the candidate `apg`
/// binary or open `db.lbug`. Each is `#[ignore]`d, so a plain `cargo test`
/// never runs one; the only entry point is the named guard `cargo test-e2e`
/// (= `cargo test tests::e2e:: -- --ignored`).
mod e2e {
    use super::*;

    /// The implemented-by migration invariant through the ACTUAL rooting
    /// code: every bare migration source FQN the migration re-points renders
    /// as its rooted destination, so no authored `implemented-by` target can
    /// remain un-rooted. `ingest` spools to a temp file, so this is e2e by
    /// the tier law and is `#[ignore]`d. It reads NO `apg/layers` node files
    /// and no `db.lbug`.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn rooting_renders_every_implemented_by_migration_target() {
        // (language, bare migration source FQN, rooted destination FQN).
        // The first six are the coordinator's named cross-language cases;
        // the rest are the `apg.*` -> `rust.apg.*` family (a representative
        // spread across the migrated owners).
        let cases: &[(&str, &str, &str)] = &[
            ("rust", "apg.cmd_scan", "rust.apg.cmd_scan"),
            (
                "rust",
                "build_script_build.main",
                "rust.build_script_build.main",
            ),
            (
                "java",
                "CallGraphBuilder.main",
                "java.CallGraphBuilder.main",
            ),
            ("go", "apg/gofrontend.main", "go.apg/gofrontend.main"),
            (
                "csharp",
                "Apg.CsharpFrontend.Program.Main",
                "csharp.Apg.CsharpFrontend.Program.Main",
            ),
            ("cpp", "cpplib.main", "cpp.cpplib.main"),
            ("rust", "apg.main", "rust.apg.main"),
            ("rust", "apg.scanner_records", "rust.apg.scanner_records"),
            ("rust", "apg.ingest.claim", "rust.apg.ingest.claim"),
            ("rust", "apg.ingest.ingest", "rust.apg.ingest.ingest"),
            (
                "rust",
                "apg.ingest.render_function_fqns",
                "rust.apg.ingest.render_function_fqns",
            ),
            (
                "rust",
                "apg.load.build_load_files",
                "rust.apg.load.build_load_files",
            ),
            ("rust", "apg.load.copy_from", "rust.apg.load.copy_from"),
            (
                "rust",
                "apg.load.create_schema",
                "rust.apg.load.create_schema",
            ),
            (
                "rust",
                "apg.auto_detect_languages",
                "rust.apg.auto_detect_languages",
            ),
            ("rust", "apg.frontend_cmd", "rust.apg.frontend_cmd"),
            ("rust", "apg.has_extension", "rust.apg.has_extension"),
            ("rust", "apg.id_prefix_for", "rust.apg.id_prefix_for"),
            (
                "rust",
                "apg.classify.builtin_code_type",
                "rust.apg.classify.builtin_code_type",
            ),
            (
                "rust",
                "apg.classify.classify_code_type",
                "rust.apg.classify.classify_code_type",
            ),
            ("rust", "apg.git.git_state", "rust.apg.git.git_state"),
            ("rust", "apg.git.is_stale", "rust.apg.git.is_stale"),
            (
                "rust",
                "apg.git.reanchor_scan_meta",
                "rust.apg.git.reanchor_scan_meta",
            ),
            (
                "rust",
                "apg.git.recorded_scan",
                "rust.apg.git.recorded_scan",
            ),
            (
                "rust",
                "apg.schema.Record.ScanMeta",
                "rust.apg.schema.Record.ScanMeta",
            ),
            (
                "rust",
                "apg.session.Session.open",
                "rust.apg.session.Session.open",
            ),
        ];
        let function = |id: &str, parent: &str, name: &str| apg::schema::Record::Function {
            id: id.to_string(),
            parent: parent.to_string(),
            name: name.to_string(),
            params: vec![],
            file: "/abs/x".to_string(),
            path: "/abs/x".to_string(),
            start: 0,
            end: 1,
            start_line: 1,
            end_line: 1,
        };
        for &(language, bare, rooted) in cases {
            let (parent, name) = bare
                .rsplit_once('.')
                .unwrap_or_else(|| panic!("`{bare}` must carry a parent scope"));
            let records: Vec<apg::schema::Record> = vec![
                apg::schema::Record::LangSwitch {
                    language: language.to_string(),
                },
                function("n1", parent, name),
            ];
            let (graph, report) = apg::ingest::ingest(
                records,
                &apg::ingest::IngestOptions {
                    blacklist: &[],
                    language,
                    config: None,
                    base: None,
                },
                None,
            );
            assert_eq!(report.shadowed_modules, 0, "`{bare}` must not shadow");
            assert_eq!(report.shadowed_functions, 0, "`{bare}` must not shadow");
            assert!(
                graph.nodes.contains_key(rooted),
                "`{bare}` must render as the rooted `{rooted}` — the \
                     implemented-by migration target"
            );
            assert!(
                !graph.nodes.contains_key(bare),
                "the bare migration target `{bare}` must no longer resolve"
            );
        }
    }

    /// `auto_detect_languages` — a JS-only tree detects
    /// `js`; a tree with `.ts` plus incidental `.js` detects `ts` ONCE (js
    /// suppressed, never js+ts as two frontends); a `node_modules`-only
    /// JavaScript tree never triggers `js` (the walk skips dependency dirs).
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir fs); run via cargo test-e2e"]
    fn auto_detect_languages_js_and_ts_suppression() {
        let base = std::env::temp_dir().join(format!("apg-js-detect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let avail = vec!["ts".to_string(), "js".to_string()];

        // JS-only: js detected, ts not.
        std::fs::create_dir_all(base.join("jso")).unwrap();
        std::fs::write(base.join("jso/app.js"), "export const x = 1;\n").unwrap();
        assert_eq!(
            auto_detect_languages(&base.join("jso"), &avail),
            vec!["js".to_string()],
            "a JS-only tree detects js"
        );

        // .ts + incidental .js (and all four JS extensions): ts once, no js.
        std::fs::create_dir_all(base.join("mixed/src")).unwrap();
        std::fs::write(base.join("mixed/src/a.ts"), "export const a = 1;\n").unwrap();
        std::fs::write(base.join("mixed/src/b.js"), "export const b = 1;\n").unwrap();
        std::fs::write(base.join("mixed/src/c.jsx"), "export const c = 1;\n").unwrap();
        std::fs::write(base.join("mixed/src/d.mjs"), "export const d = 1;\n").unwrap();
        std::fs::write(base.join("mixed/src/e.cjs"), "module.exports = 1;\n").unwrap();
        assert_eq!(
            auto_detect_languages(&base.join("mixed"), &avail),
            vec!["ts".to_string()],
            ".ts + incidental .js detects ts once (js suppressed)"
        );

        // node_modules-only JavaScript: no js (dependency dirs are skipped).
        std::fs::create_dir_all(base.join("nm/node_modules/dep")).unwrap();
        std::fs::write(
            base.join("nm/node_modules/dep/index.js"),
            "module.exports = 1;\n",
        )
        .unwrap();
        assert!(
            auto_detect_languages(&base.join("nm"), &avail).is_empty(),
            "a node_modules-only JS tree never triggers js detection"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn query_json_emits_rows() {
        // `emit_json_rows` renders a query result as a JSON array of objects,
        // one per row, keyed by column name with string-typed values. The DB
        // is built through the real load pipeline (schema + copy_from).
        use apg::graph::{Graph, Location, Node, NodeKind};

        let dir = std::env::temp_dir().join(format!("apg-qj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(specs::TRANS)).unwrap();

        let mut graph = Graph::default();
        graph.nodes.insert(
            "github.com/x/y".to_string(),
            Node {
                kind: NodeKind::Module,
                ..Node::default()
            },
        );
        graph.nodes.insert(
            "github.com/x/y.Store".to_string(),
            Node {
                kind: NodeKind::Struct,
                location: Some(Location {
                    path: "/abs/store.go".into(),
                    start: 0,
                    end: 40,
                    start_line: 1,
                    end_line: 40,
                }),
                code_type: "src".to_string(),
                ..Node::default()
            },
        );

        let ldir = dir.join(specs::TRANS).join("load");
        std::fs::create_dir_all(&ldir).unwrap();
        load::build_load_files(&graph, &ldir).unwrap();
        let db =
            Database::new(dir.join(specs::TRANS).join("db.lbug"), fixture_db_config()).unwrap();
        let conn = Connection::new(&db).unwrap();
        load::create_schema(&conn).unwrap();
        load::copy_from(&conn, &ldir).unwrap();

        let result = conn.query("MATCH (n:Struct) RETURN n.fqn").unwrap();
        let out = emit_json_rows(result);
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        let arr = parsed.as_array().expect("array of rows");
        assert_eq!(arr.len(), 1, "one struct row: {out}");
        assert_eq!(arr[0]["n.fqn"], "github.com/x/y.Store");
        assert!(arr[0].get("n.fqn").is_some(), "keyed by column name");

        drop(conn);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The oracle for the schema-template routing. The process template
    /// (`testutil::schema_template_db`) that every
    /// `touch_db`/`schema_db_at` fixture copies must carry exactly the schema a
    /// **freshly** `load::create_schema`d file-backed database does — the real
    /// init path — and so must a `touch_db` fixture built from it. Every table,
    /// every column (name/type/primary key) and every rel connection is
    /// compared, not a count; a failure names the differing table and prints
    /// both shapes, whose `Debug` carries each column.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs/create_schema); run via cargo test-e2e"]
    fn schema_template_matches_fresh_schema() {
        // The reference: the real init path, `create_schema` on a fresh file.
        let fresh = {
            let dir = std::env::temp_dir().join(format!("apg-schema-fresh-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let db = Database::new(dir.join("db.lbug"), fixture_db_config()).unwrap();
            let conn = Connection::new(&db).unwrap();
            load::create_schema(&conn).unwrap();
            let fingerprint = splice::extract_schema(&conn).unwrap();
            drop(conn);
            drop(db);
            let _ = std::fs::remove_dir_all(&dir);
            fingerprint
        };

        // The process template itself, opened read-only.
        let template = {
            let db = Database::new(
                testutil::schema_template_db(),
                fixture_db_config().read_only(true),
            )
            .unwrap();
            let conn = Connection::new(&db).unwrap();
            splice::extract_schema(&conn).unwrap()
        };

        // A `touch_db` fixture, which copies the template into place.
        let fixture = {
            let root =
                std::env::temp_dir().join(format!("apg-schema-fixture-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            testutil::touch_db(&root);
            let db = Database::new(
                root.join(specs::TRANS).join("db.lbug"),
                fixture_db_config().read_only(true),
            )
            .unwrap();
            let conn = Connection::new(&db).unwrap();
            let fingerprint = splice::extract_schema(&conn).unwrap();
            drop(conn);
            drop(db);
            let _ = std::fs::remove_dir_all(&root);
            fingerprint
        };

        let compared = [
            ("process schema template", &template),
            ("touch_db fixture", &fixture),
        ];
        assert!(
            !fresh.is_empty(),
            "a fresh `create_schema` database must declare tables"
        );
        for (label, got) in compared {
            for table in fresh.keys().chain(got.keys()).collect::<BTreeSet<_>>() {
                let (actual, expected) = (got.get(table), fresh.get(table));
                assert!(
                    actual == expected,
                    "{label}: table `{table}` differs from a fresh `create_schema` database\n  \
                     got:   {actual:#?}\n  fresh: {expected:#?}"
                );
            }
        }
    }

    /// On the MAIN checkout `apg query` — plain CSV and `--json` — serves the
    /// transient Plan/PlanPhase/Task/Feedback projections the `apg_plan` /
    /// `apg_plan_phases` / `apg_plan_tasks` readers run (plus the
    /// Satisfies/Reviews/Gates joins those readers use), so main's own
    /// branch-local `.trans` store is readable, not refused. The contract is
    /// the edge model: a title+status record whose assignment and operation
    /// are edges joining a real Agent and Struct node, never the retired
    /// kind/tier/verb/target properties.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/spawned apg/db.lbug); run via cargo test-e2e"]
    fn main_checkout_query_serves_the_plan_reader_projections() {
        let repo = testutil::Repo::new("query-main-readers");
        let apg_root = repo.apg_root();
        testutil::touch_db(&apg_root);

        // The graph nodes the task's edges join: the live Struct its
        // `struct_modify` edge targets and the Agent definition its
        // `assigned-to` edge names. Main has no durable-write path, so they are
        // projected straight into the fixture DB the readers query.
        {
            let db = Database::new(
                apg_root.join(specs::TRANS).join("db.lbug"),
                fixture_db_config(),
            )
            .unwrap();
            let conn = Connection::new(&db).unwrap();
            conn.query("MERGE (n:Struct {fqn: 'go.seed.Store'})")
                .unwrap();
            conn.query("MERGE (n:Agent {fqn: 'agent.reader'})").unwrap();
        }

        // Main's own branch-local plan store (project key = branch `main`)
        // seeded with the plain JSONL primitive; the durable Requirement its
        // `Satisfies` edge names is merged alongside so the reader join
        // resolves. Each task carries title+status alone and its
        // assignment/operation are the SCHEMA.md task edges.
        // `write_jsonl_and_reingest` refuses on main by design.
        let plan = vec![
            schema::Record::Plan {
                fqn: "main/plan".to_string(),
                title: "Main plan".to_string(),
                strategy: "ship".to_string(),
            },
            schema::Record::PlanPhase {
                fqn: "main/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
            },
            schema::Record::Contains {
                from: "main/plan".to_string(),
                to: "main/plan.phase-01".to_string(),
                properties: layers::NodeProperties::default(),
            },
            schema::Record::Satisfies {
                from: "main/plan.phase-01".to_string(),
                to: "requirements.requirement.timer".to_string(),
            },
            // A second phase gated by the first, so the Gates projection
            // `apg_plan_phases` reads for cycle detection has real rows — the
            // shape `apg plan add phase` authors (parent Contains + Gates).
            schema::Record::PlanPhase {
                fqn: "main/plan.phase-02".to_string(),
                number: 2,
                title: "P2".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
            },
            schema::Record::Contains {
                from: "main/plan".to_string(),
                to: "main/plan.phase-02".to_string(),
                properties: layers::NodeProperties::default(),
            },
            schema::Record::Gates {
                from: "main/plan.phase-01".to_string(),
                to: "main/plan.phase-02".to_string(),
            },
            schema::Record::Task {
                fqn: "main/plan.phase-01.task-1".to_string(),
                title: "Read".to_string(),
                status: "done".to_string(),
            },
            // The task's assignment and its operation edge, beside the
            // title+status record.
            schema::Record::AssignedTo {
                from: "main/plan.phase-01.task-1".to_string(),
                to: "agent.reader".to_string(),
            },
            schema::Record::StructModify {
                from: "main/plan.phase-01.task-1".to_string(),
                to: "go.seed.Store".to_string(),
            },
            schema::Record::Contains {
                from: "main/plan.phase-01".to_string(),
                to: "main/plan.phase-01.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
            schema::Record::Feedback {
                fqn: "main/feedback-1".to_string(),
                body: "look".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            schema::Record::Reviews {
                from: "main/feedback-1".to_string(),
                to: "main/plan.phase-01.task-1".to_string(),
            },
        ];
        specs::write_jsonl(&specs::plan_jsonl_path(&apg_root, "main"), &plan).unwrap();
        let mut records = plan;
        records.push(schema::Record::Requirement {
            fqn: "requirements.requirement.timer".to_string(),
            id: "R1".to_string(),
            title: "timer".to_string(),
            body: String::new(),
            feature: String::new(),
            properties: layers::NodeProperties::default(),
        });
        artifacts::reingest_layers(&apg_root, &BTreeSet::new(), &records).unwrap();

        // The readers' own projection shapes.
        let gates_query = "MATCH (a:PlanPhase)-[:Gates]->(b:PlanPhase) WHERE a.fqn STARTS WITH 'main/plan.phase-' RETURN a.fqn, b.fqn";
        let projections: &[(&str, &str)] = &[
            (
                "MATCH (p:Plan) RETURN p.fqn, p.title, p.strategy",
                "main/plan,Main plan,ship",
            ),
            (
                "MATCH (pp:PlanPhase) WHERE pp.fqn STARTS WITH 'main/plan.phase-' RETURN pp.fqn, pp.number, pp.title, pp.deliverable",
                "main/plan.phase-01,1,P1,D",
            ),
            (
                "MATCH (pp:PlanPhase)-[:Contains]->(t:Task) RETURN pp.fqn, t.fqn, t.title, t.status",
                "main/plan.phase-01,main/plan.phase-01.task-1,Read,done",
            ),
            // The task's assignment and operation are edges, not properties.
            (
                "MATCH (t:Task)-[:AssignedTo]->(a:Agent) RETURN t.fqn, a.fqn",
                "main/plan.phase-01.task-1,agent.reader",
            ),
            (
                "MATCH (t:Task)-[:StructModify]->(s:Struct) RETURN t.fqn, s.fqn",
                "main/plan.phase-01.task-1,go.seed.Store",
            ),
            (
                "MATCH (f:Feedback)-[:Reviews]->(n) RETURN f.fqn, f.status, f.disposition, n.fqn",
                "main/feedback-1,open,,main/plan.phase-01.task-1",
            ),
            (
                "MATCH (pp:PlanPhase)-[:Satisfies]->(r:Requirement) RETURN pp.fqn, r.fqn",
                "main/plan.phase-01,requirements.requirement.timer",
            ),
            (gates_query, "main/plan.phase-01,main/plan.phase-02"),
        ];
        for (query, row) in projections {
            let out = testutil::spawn_apg(&["query", query], &repo.root);
            assert!(
                out.status.success(),
                "main-checkout query must serve `{query}`: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!stderr.contains("mutation refused"), "{stderr}");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                stdout.lines().any(|l| l == *row),
                "`{query}` must return `{row}`:\n{stdout}"
            );
        }

        // Directional guard: `apg_plan_phases` cycle detection reads Gates as
        // `a → b`, so a projection that swapped the endpoints (or wrote both
        // directions) must fail even though the forward row above is present.
        let out = testutil::spawn_apg(&["query", gates_query], &repo.root);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let gates = String::from_utf8_lossy(&out.stdout);
        assert!(
            !gates
                .lines()
                .any(|l| l == "main/plan.phase-02,main/plan.phase-01"),
            "the Gates edge runs phase-01 → phase-02 only:\n{gates}"
        );

        // `--json` renders the same rows as a keyed JSON array.
        let out = testutil::spawn_apg(
            &[
                "query",
                "--json",
                "MATCH (p:Plan) RETURN p.fqn, p.title, p.strategy",
            ],
            &repo.root,
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("--json emits a JSON array");
        assert_eq!(parsed[0]["p.fqn"], "main/plan");
        assert_eq!(parsed[0]["p.title"], "Main plan");

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn duplicate_install_files_detects_overlap() {
        let proj = std::env::temp_dir().join(format!("apg-proj-oc-{}", std::process::id()));
        let user = std::env::temp_dir().join(format!("apg-user-oc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&proj);
        let _ = std::fs::remove_dir_all(&user);
        std::fs::create_dir_all(proj.join("agents")).unwrap();
        std::fs::create_dir_all(proj.join("plugins")).unwrap();
        std::fs::create_dir_all(user.join("plugins")).unwrap();
        std::fs::create_dir_all(user.join("agents")).unwrap();
        // Duplicate: same relative path exists in both.
        std::fs::write(proj.join("plugins").join("apg_query.ts"), "x").unwrap();
        std::fs::write(user.join("plugins").join("apg_query.ts"), "x").unwrap();
        // Project-only (a generated agent): not a duplicate.
        std::fs::write(proj.join("agents").join("implementer.md"), "x").unwrap();
        // User-only (a core agent): not a duplicate.
        std::fs::write(user.join("agents").join("spec-writer.md"), "x").unwrap();
        // node_modules trees + dep manifests exist in both but are not shadows.
        let shared_dep = proj
            .join("node_modules")
            .join("@opencode")
            .join("plugin")
            .join("dist")
            .join("index.js");
        std::fs::create_dir_all(shared_dep.parent().unwrap()).unwrap();
        std::fs::write(&shared_dep, "x").unwrap();
        std::fs::create_dir_all(
            user.join("node_modules")
                .join("@opencode")
                .join("plugin")
                .join("dist"),
        )
        .unwrap();
        std::fs::write(
            user.join("node_modules")
                .join("@opencode")
                .join("plugin")
                .join("dist")
                .join("index.js"),
            "x",
        )
        .unwrap();
        std::fs::write(proj.join("package.json"), "{}").unwrap();
        std::fs::write(user.join("package.json"), "{}").unwrap();
        std::fs::write(proj.join("package-lock.json"), "{}").unwrap();
        std::fs::write(user.join("package-lock.json"), "{}").unwrap();
        // A project .opencode/.gitignore is git hygiene, not a suite shadow.
        std::fs::write(proj.join(".gitignore"), "node_modules\n").unwrap();
        std::fs::write(user.join(".gitignore"), "node_modules\n").unwrap();
        let dupes = duplicate_install_files(&proj, &user);
        assert_eq!(dupes.len(), 1);
        assert!(dupes.contains(&proj.join("plugins").join("apg_query.ts")));
        let _ = std::fs::remove_dir_all(&proj);
        let _ = std::fs::remove_dir_all(&user);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn duplicate_install_files_absent_when_no_project_opencode() {
        let proj = std::env::temp_dir().join(format!("apg-no-oc-{}", std::process::id()));
        let user = std::env::temp_dir().join(format!("apg-no-oc-user-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&proj);
        let _ = std::fs::remove_dir_all(&user);
        std::fs::create_dir_all(&user).unwrap();
        let dupes = duplicate_install_files(&proj, &user);
        assert!(dupes.is_empty());
        let _ = std::fs::remove_dir_all(&proj);
        let _ = std::fs::remove_dir_all(&user);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn prune_stale_suite_removes_apg_files_preserves_others() {
        let dir = std::env::temp_dir().join(format!("apg-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("plugins")).unwrap();
        std::fs::create_dir_all(dir.join("agents")).unwrap();
        // Stale apg tool (no longer in the suite): pruned.
        std::fs::write(dir.join("plugins").join("apg_oldtool.ts"), "x").unwrap();
        // Current apg tool: kept.
        std::fs::write(dir.join("plugins").join("apg_query.ts"), "x").unwrap();
        // Non-apg tool: preserved.
        std::fs::write(dir.join("plugins").join("my_custom_tool.ts"), "x").unwrap();
        // A current distributed agent: kept.
        std::fs::write(dir.join("agents").join("codebase-navigator.md"), "x").unwrap();
        // A current distributed agent (the newer one): kept; its AGENTS entry
        // keeps KNOWN_AGENT_FILES in step with the installed roster.
        std::fs::write(dir.join("agents").join("researcher.md"), "x").unwrap();
        // A user's own agent: preserved.
        std::fs::write(dir.join("agents").join("my-reviewer.md"), "x").unwrap();

        let pruned = prune_stale_suite(&dir).unwrap();
        // Only the stale tool goes; a researcher.md wrongly absent from AGENTS
        // would both delete it and make this count 2.
        assert_eq!(pruned, 1);
        assert!(!dir.join("plugins").join("apg_oldtool.ts").exists());
        assert!(dir.join("plugins").join("apg_query.ts").exists());
        assert!(dir.join("plugins").join("my_custom_tool.ts").exists());
        assert!(dir.join("agents").join("codebase-navigator.md").exists());
        assert!(dir.join("agents").join("researcher.md").exists());
        assert!(dir.join("agents").join("my-reviewer.md").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The suite install derives from SUITE_TOOLS: the new project/layers
    /// tools (apg_node/apg_edge/apg_project/apg_plan_verify) embed and install,
    /// the retired spec/invariant tools and the retired `apg_session` tool are
    /// gone from both the embed list and the installed set (a stale file in the
    /// target is pruned).
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn suite_installs_node_edge_project_tools_and_retires_spec_invariant() {
        let dir = std::env::temp_dir().join(format!("apg-suite-install-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // A stale pre-rewrite tool already present in the target: pruned by
        // the install (the old `apg spec`/`apg invariant` surfaces are gone).
        std::fs::create_dir_all(dir.join("plugins")).unwrap();
        std::fs::write(dir.join("plugins").join("apg_spec.ts"), "stale").unwrap();

        let (suite_files, agents, pruned) = install_suite(&dir).unwrap();
        // The two populations are counted separately: each fresh-install count
        // matches its own population's total (`SUITE_TOOLS.len() + 2` suite
        // files vs `AGENTS.len()` agents), so a mixed counter would fail one of
        // these against the other's total.
        assert_eq!(
            suite_files,
            SUITE_TOOLS.len() + 2,
            "a fresh install writes every suite file (plugins + lib + guide)"
        );
        assert_eq!(
            agents,
            AGENTS.len(),
            "a fresh install writes every agent, counted separately from suite files"
        );
        // The count alone would pass a wrong write, so pin the researcher
        // template itself: the installed bytes are the embedded `AGENTS`
        // entry, not a truncated or stale copy.
        let researcher = AGENTS
            .iter()
            .find(|(name, _)| *name == "researcher.md")
            .map(|(_, content)| *content)
            .unwrap_or_else(|| panic!("researcher.md is in the embedded AGENTS set"));
        let installed = std::fs::read(dir.join("agents").join("researcher.md")).unwrap();
        assert_eq!(
            installed,
            researcher.as_bytes(),
            "a fresh install writes the embedded researcher template byte for byte"
        );
        assert_eq!(pruned, 1, "the retired apg_spec.ts is pruned");

        for name in [
            "apg_node.ts",
            "apg_edge.ts",
            "apg_project.ts",
            "apg_plan_verify.ts",
            "apg_rm.ts",
            "apg_mv.ts",
            "apg_cp.ts",
            "apg_spec_lint.ts",
        ] {
            let p = dir.join("plugins").join(name);
            assert!(p.exists(), "{name} must install");
            let content = std::fs::read_to_string(&p).unwrap();
            assert!(
                content.contains("@opencode/plugin"),
                "{name} must be a real tool file"
            );
        }
        for name in [
            "apg_spec.ts",
            "apg_spec_add.ts",
            "apg_spec_requirements.ts",
            "apg_invariants.ts",
            "apg_invariant_add.ts",
            "apg_plan_apply.ts",
            // The mandatory-session lifecycle is gone: no `apg_session` tool.
            "apg_session.ts",
        ] {
            assert!(
                !dir.join("plugins").join(name).exists(),
                "{name} must not install"
            );
        }
        // The embed list itself: new tools present, old tools gone.
        let names: Vec<&str> = SUITE_TOOLS.iter().map(|(n, _)| *n).collect();
        for name in [
            "apg_node.ts",
            "apg_edge.ts",
            "apg_project.ts",
            "apg_plan_verify.ts",
            "apg_rm.ts",
            "apg_mv.ts",
            "apg_cp.ts",
            "apg_spec_lint.ts",
        ] {
            assert!(names.contains(&name), "SUITE_TOOLS embeds {name}");
        }
        assert!(
            !names.contains(&"apg_spec.ts")
                && !names.contains(&"apg_spec_add.ts")
                && !names.contains(&"apg_spec_requirements.ts"),
            "no retired apg_spec tools remain in SUITE_TOOLS"
        );
        assert!(
            !names.contains(&"apg_session.ts"),
            "the retired apg_session tool must not be embedded"
        );
        assert!(
            !names.contains(&"apg_invariants.ts") && !names.contains(&"apg_invariant_add.ts"),
            "no apg_invariant tools remain in SUITE_TOOLS"
        );
        assert!(
            !names.contains(&"apg_plan_apply.ts"),
            "apg_plan_apply was renamed verify"
        );

        // R23 strict surface: the retired plan tools are gone from both the
        // embed list and the installed set.
        for name in ["apg_plan_init.ts", "apg_plan_link.ts"] {
            assert!(
                !names.contains(&name),
                "retired {name} must not be embedded"
            );
            assert!(
                !dir.join("plugins").join(name).exists(),
                "retired {name} must not install"
            );
        }

        // The re-scoped/new wrappers dispatch the add|update|rm surface:
        // apg_plan_add also creates the plan (no `kind`); node/edge expose
        // update/rm.
        for name in ["apg_plan_add.ts", "apg_node.ts", "apg_edge.ts"] {
            let content = std::fs::read_to_string(dir.join("plugins").join(name)).unwrap();
            assert!(
                content.contains("\"update\"") && content.contains("\"rm\""),
                "{name} must expose the update/rm actions"
            );
        }
        let plan_add =
            std::fs::read_to_string(dir.join("plugins").join("apg_plan_add.ts")).unwrap();
        assert!(
            plan_add.contains("\"plan\"") && plan_add.contains("--force"),
            "apg_plan_add.ts is the plan add/update/rm wrapper"
        );

        // Ripple consumers: no shipped tool, agent prompt, or AGENTS.md text
        // names a retired verb.
        let agents_md = include_str!("../AGENTS.md");
        for banned in ["plan init", "plan link", "apg_plan_init", "apg_plan_link"] {
            for (name, content) in SUITE_TOOLS {
                assert!(
                    !content.contains(banned),
                    "tool {name} names the retired verb `{banned}`"
                );
            }
            for (name, content) in AGENTS {
                assert!(
                    !content.contains(banned),
                    "agent prompt {name} names the retired verb `{banned}`"
                );
            }
            assert!(
                !agents_md.contains(banned),
                "AGENTS.md names the retired verb `{banned}`"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A fresh `apg init` writes `~/.config/opencode/package.json` (the suite's
    /// manifest beside the installed tools) with the binary's embedded
    /// `@opencode/plugin` pin, so the installed plugin files' import resolves.
    /// The isolated HOME starts with no manifest at all; the `bun install` the
    /// fresh manifest triggers runs against a stub `bun` on the child PATH, so
    /// the test never reaches the network.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/isolated HOME/spawned apg/fs writes); run via cargo test-e2e"]
    #[cfg(unix)]
    fn suite_install_writes_the_embedded_plugin_pin_into_a_fresh_manifest() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("apg-plugin-pin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        // No `~/.config/opencode/package.json` anywhere in HOME: the manifest
        // this test asserts is the one `apg init` writes from scratch.
        scratch_repo_init(&repo_dir);
        std::fs::write(repo_dir.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        scratch_commit_all(&repo_dir, "init source");

        // A stub `bun` ahead of the real PATH: the fresh manifest makes init
        // spawn `bun install`, which must exit cleanly without the network.
        let stub_bin = base.join("bin");
        std::fs::create_dir_all(&stub_bin).unwrap();
        let bun = stub_bin.join("bun");
        std::fs::write(&bun, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&bun, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            stub_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );

        let out = testutil::ApgCommand::new(&["init", "."])
            .cwd(&repo_dir)
            .env("HOME", home.to_str().unwrap())
            .env("PATH", &path)
            .output();
        assert!(
            out.status.success(),
            "apg init failed in {}: {}{}",
            repo_dir.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );

        let manifest = std::fs::read_to_string(home.join(".config/opencode/package.json"))
            .expect("a fresh `apg init` writes ~/.config/opencode/package.json");
        let parsed: serde_json::Value =
            serde_json::from_str(&manifest).expect("the installed package.json is valid JSON");
        assert_eq!(
            parsed["dependencies"]["@opencode/plugin"], "2.4.3",
            "the fresh manifest pins the embedded @opencode/plugin version: {manifest}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A re-run of `apg init` against an isolated HOME that already holds a
    /// `~/.config/opencode/package.json` merges the binary's embedded
    /// `@opencode/plugin` pin into it: the previous pin is bumped to the
    /// embedded version and every other dependency and top-level key survives
    /// untouched. The seeded manifest's installed plugin version differs from
    /// the pin, so init spawns `bun install`; the stub `bun` on the child PATH
    /// keeps the test off the network.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/isolated HOME/spawned apg/fs writes); run via cargo test-e2e"]
    #[cfg(unix)]
    fn suite_install_refresh_bumps_the_plugin_pin_and_preserves_other_entries() {
        use std::os::unix::fs::PermissionsExt;

        let base =
            std::env::temp_dir().join(format!("apg-plugin-pin-refresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        scratch_repo_init(&repo_dir);
        std::fs::write(repo_dir.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        scratch_commit_all(&repo_dir, "init source");

        // A pre-existing user manifest pinning an older plugin version beside
        // its own dependency and top-level keys.
        let opencode_dir = home.join(".config/opencode");
        std::fs::create_dir_all(&opencode_dir).unwrap();
        std::fs::write(
            opencode_dir.join("package.json"),
            r#"{"name":"keep-me","private":true,"scripts":{"check":"keep"},"dependencies":{"@opencode/plugin":"2.0.29","left-pad":"1.0.0"}}"#,
        )
        .unwrap();

        // A stub `bun` ahead of the real PATH: the manifest's pin differs from
        // the (absent) installed plugin, so init spawns `bun install`, which
        // must exit cleanly without the network.
        let stub_bin = base.join("bin");
        std::fs::create_dir_all(&stub_bin).unwrap();
        let bun = stub_bin.join("bun");
        std::fs::write(&bun, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&bun, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            stub_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );

        let out = testutil::ApgCommand::new(&["init", "."])
            .cwd(&repo_dir)
            .env("HOME", home.to_str().unwrap())
            .env("PATH", &path)
            .output();
        assert!(
            out.status.success(),
            "apg init failed in {}: {}{}",
            repo_dir.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );

        let manifest =
            std::fs::read_to_string(opencode_dir.join("package.json")).expect("the manifest");
        let parsed: serde_json::Value =
            serde_json::from_str(&manifest).expect("the installed package.json is valid JSON");
        assert_eq!(
            parsed["dependencies"]["@opencode/plugin"], "2.4.3",
            "the refresh bumps the plugin pin to the embedded version: {manifest}"
        );
        assert_eq!(
            parsed["dependencies"]["left-pad"], "1.0.0",
            "an unrelated dependency must be preserved: {manifest}"
        );
        assert_eq!(
            parsed["name"], "keep-me",
            "top-level keys must be preserved: {manifest}"
        );
        assert_eq!(
            parsed["private"], true,
            "top-level keys must be preserved: {manifest}"
        );
        assert_eq!(
            parsed["scripts"]["check"], "keep",
            "nested top-level keys must be preserved: {manifest}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// An unparseable `~/.config/opencode/package.json` is left byte-identical:
    /// init cannot merge the embedded `@opencode/plugin` pin into invalid JSON, so
    /// it warns (naming the manifest) instead of overwriting the user's file.
    /// The isolated HOME seeds `{not valid json`; init still succeeds, and the
    /// stub `bun` on the child PATH keeps the run off the network.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/isolated HOME/spawned apg/fs writes); run via cargo test-e2e"]
    #[cfg(unix)]
    fn suite_install_leaves_an_unparseable_manifest_unchanged() {
        use std::os::unix::fs::PermissionsExt;

        let base =
            std::env::temp_dir().join(format!("apg-plugin-pin-unparseable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        scratch_repo_init(&repo_dir);
        std::fs::write(repo_dir.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        scratch_commit_all(&repo_dir, "init source");

        // A pre-existing user manifest that is not JSON at all: init must leave
        // it untouched (never overwrite invalid content) and warn instead.
        let opencode_dir = home.join(".config/opencode");
        std::fs::create_dir_all(&opencode_dir).unwrap();
        let manifest_path = opencode_dir.join("package.json");
        std::fs::write(&manifest_path, b"{not valid json").unwrap();
        let before = std::fs::read(&manifest_path).unwrap();

        // A stub `bun` ahead of the real PATH: the absent installed plugin still
        // triggers `bun install`, which must exit cleanly without the network.
        let stub_bin = base.join("bin");
        std::fs::create_dir_all(&stub_bin).unwrap();
        let bun = stub_bin.join("bun");
        std::fs::write(&bun, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&bun, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            stub_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );

        let out = testutil::ApgCommand::new(&["init", "."])
            .cwd(&repo_dir)
            .env("HOME", home.to_str().unwrap())
            .env("PATH", &path)
            .output();
        assert!(
            out.status.success(),
            "apg init failed in {}: {}{}",
            repo_dir.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );

        let after = std::fs::read(&manifest_path).unwrap();
        assert_eq!(
            before,
            after,
            "an unparseable manifest must be left byte-identical: {}",
            manifest_path.display()
        );

        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("warning:") && stderr.contains("is not valid JSON"),
            "init must warn that the manifest is unparseable: {stderr}"
        );
        assert!(
            stderr.contains(manifest_path.to_str().unwrap()),
            "the warning must name the unparseable manifest: {stderr}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// An unreadable `~/.config/opencode/package.json` is left byte-identical:
    /// init cannot merge the embedded `@opencode/plugin` pin into a manifest it
    /// cannot read, so it warns (naming the manifest and the read error) instead
    /// of overwriting the user's file. The isolated HOME seeds valid JSON, then
    /// drops it to mode `0o000` so the child's `read_to_string` fails with
    /// `EACCES`; init still succeeds, and the stub `bun` on the child PATH keeps
    /// the run off the network.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/isolated HOME/spawned apg/fs writes); run via cargo test-e2e"]
    #[cfg(unix)]
    fn suite_install_leaves_an_unreadable_manifest_unchanged() {
        use std::os::unix::fs::PermissionsExt;

        let base =
            std::env::temp_dir().join(format!("apg-plugin-pin-unreadable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        scratch_repo_init(&repo_dir);
        std::fs::write(repo_dir.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        scratch_commit_all(&repo_dir, "init source");

        // A pre-existing user manifest that is valid JSON but unreadable: init
        // must leave it untouched (never overwrite content it could not read)
        // and warn instead.
        let opencode_dir = home.join(".config/opencode");
        std::fs::create_dir_all(&opencode_dir).unwrap();
        let manifest_path = opencode_dir.join("package.json");
        std::fs::write(
            &manifest_path,
            r#"{"dependencies":{"@opencode/plugin":"2.0.29"}}"#,
        )
        .unwrap();
        let before = std::fs::read(&manifest_path).unwrap();
        std::fs::set_permissions(&manifest_path, std::fs::Permissions::from_mode(0o000)).unwrap();

        // A stub `bun` ahead of the real PATH: the absent installed plugin still
        // triggers `bun install`, which must exit cleanly without the network.
        let stub_bin = base.join("bin");
        std::fs::create_dir_all(&stub_bin).unwrap();
        let bun = stub_bin.join("bun");
        std::fs::write(&bun, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&bun, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            stub_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );

        let out = testutil::ApgCommand::new(&["init", "."])
            .cwd(&repo_dir)
            .env("HOME", home.to_str().unwrap())
            .env("PATH", &path)
            .output();
        assert!(
            out.status.success(),
            "apg init failed in {}: {}{}",
            repo_dir.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );

        // Readable again for the parent process, then compared byte-for-byte.
        std::fs::set_permissions(&manifest_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let after = std::fs::read(&manifest_path).unwrap();
        assert_eq!(
            before,
            after,
            "an unreadable manifest must be left byte-identical: {}",
            manifest_path.display()
        );

        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("warning:") && stderr.contains("could not read"),
            "init must warn that the manifest is unreadable: {stderr}"
        );
        assert!(
            stderr.contains(manifest_path.to_str().unwrap()),
            "the warning must name the unreadable manifest: {stderr}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `apg init` re-runs `bun install` only when the installed
    /// `@opencode/plugin` version differs from the pin this binary embeds: a
    /// matching `node_modules/@opencode/plugin/package.json` needs no network
    /// work, while a stale installed version triggers the install. The stub
    /// `bun` on the child PATH only records its invocation under the isolated
    /// HOME, so the test observes the decision without reaching the network.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/isolated HOME/spawned apg/fs writes); run via cargo test-e2e"]
    #[cfg(unix)]
    fn cmd_init_reruns_bun_install_when_the_installed_plugin_version_differs() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("apg-init-bun-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        scratch_repo_init(&repo_dir);
        std::fs::write(repo_dir.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        scratch_commit_all(&repo_dir, "init source");

        // A stub `bun` ahead of the real PATH: it records each invocation in
        // the (per-run, isolated) HOME instead of touching the network.
        let stub_bin = base.join("bin");
        std::fs::create_dir_all(&stub_bin).unwrap();
        let bun = stub_bin.join("bun");
        std::fs::write(
            &bun,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$HOME/bun-calls.log\"\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&bun, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            stub_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );

        // An isolated HOME whose installed `@opencode/plugin` is at
        // `installed`, beside a manifest pinning the embedded version.
        let seed_home = |tag: &str, installed: &str| {
            let home = base.join(tag);
            let opencode_dir = home.join(".config/opencode");
            std::fs::create_dir_all(opencode_dir.join("node_modules/@opencode/plugin")).unwrap();
            std::fs::write(
                opencode_dir.join("package.json"),
                r#"{"dependencies":{"@opencode/plugin":"2.4.3"}}"#,
            )
            .unwrap();
            std::fs::write(
                opencode_dir.join("node_modules/@opencode/plugin/package.json"),
                format!(r#"{{"name":"@opencode/plugin","version":"{installed}"}}"#),
            )
            .unwrap();
            home
        };
        let run_init = |home: &Path| {
            let out = testutil::ApgCommand::new(&["init", "."])
                .cwd(&repo_dir)
                .env("HOME", home.to_str().unwrap())
                .env("PATH", &path)
                .output();
            assert!(
                out.status.success(),
                "apg init failed in {}: {}{}",
                repo_dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        };

        // Differing installed version: init must re-run `bun install`.
        let stale_home = seed_home("stale", "2.0.29");
        let log = stale_home.join("bun-calls.log");
        run_init(&stale_home);
        let calls = std::fs::read_to_string(&log).unwrap_or_else(|e| {
            panic!(
                "a differing installed plugin version must re-run `bun install` ({e}); log {}",
                log.display()
            )
        });
        assert!(
            calls.contains("install"),
            "the stub `bun` must be invoked with `install`, got: {calls}"
        );

        // Equal installed version: nothing to reinstall, so init must not
        // spawn `bun` at all.
        let current_home = seed_home("current", "2.4.3");
        let log = current_home.join("bun-calls.log");
        run_init(&current_home);
        assert!(
            !log.exists(),
            "a matching installed plugin version needs no `bun install`; calls: {}",
            std::fs::read_to_string(&log).unwrap_or_default()
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A failed `bun install` is non-fatal: `apg init` still succeeds, warning
    /// (naming the `~/.config/opencode` dir it could not install into) instead
    /// of aborting. The stub `bun` first on the child PATH exits 1, so the test
    /// exercises the failure branch without reaching the network.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/isolated HOME/spawned apg/fs writes); run via cargo test-e2e"]
    #[cfg(unix)]
    fn suite_install_warns_and_continues_when_bun_install_fails() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("apg-init-bun-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        scratch_repo_init(&repo_dir);
        std::fs::write(repo_dir.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        scratch_commit_all(&repo_dir, "init source");

        // A stub `bun` ahead of the real PATH that always fails: the absent
        // installed plugin triggers `bun install`, whose non-zero exit must
        // warn without failing init.
        let stub_bin = base.join("bin");
        std::fs::create_dir_all(&stub_bin).unwrap();
        let bun = stub_bin.join("bun");
        std::fs::write(&bun, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&bun, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            stub_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );

        let out = testutil::ApgCommand::new(&["init", "."])
            .cwd(&repo_dir)
            .env("HOME", home.to_str().unwrap())
            .env("PATH", &path)
            .output();
        assert!(
            out.status.success(),
            "a failed `bun install` must not fail `apg init` in {}: {}{}",
            repo_dir.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );

        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("warning: could not bun install"),
            "init must warn that `bun install` failed: {stderr}"
        );
        let opencode_dir = home.join(".config/opencode");
        assert!(
            stderr.contains(opencode_dir.to_str().unwrap()),
            "the warning must name the ~/.config/opencode dir: {stderr}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The init success line reports each population's count against its OWN
    /// total: the suite files and the agents are counted separately, never
    /// folded into one counter, so a fresh `apg init` never prints a folded
    /// `installed/updated 47 of 40 suite files + 7 agents` line. A fresh
    /// install writes every file, so each count equals its own population's
    /// total; a re-run against the same isolated HOME writes nothing and
    /// reports both populations already up to date.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/isolated HOME/spawned apg/fs writes); run via cargo test-e2e"]
    fn init_report_line_counts_suite_files_and_agents_separately() {
        let suite_total = SUITE_TOOLS.len() + 2;
        let agent_total = AGENTS.len();

        let base = std::env::temp_dir().join(format!("apg-init-report-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        // Isolated HOME with the suite dependency dir pre-created so `apg init`
        // never shells out to `bun install`.
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        scratch_repo_init(&repo_dir);
        std::fs::write(repo_dir.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        scratch_commit_all(&repo_dir, "init source");

        let run_init = || {
            let out = testutil::ApgCommand::new(&["init", "."])
                .cwd(&repo_dir)
                .env("HOME", home.to_str().unwrap())
                .output();
            assert!(
                out.status.success(),
                "apg init failed in {}: {}{}",
                repo_dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        // Fresh install: every suite file and agent is written, and each count
        // is printed against its own population's total.
        let fresh = run_init();
        let expected_fresh = format!(
            "installed/updated {suite_total} of {suite_total} suite files + {agent_total} of {agent_total} agents"
        );
        assert!(
            fresh.contains(&expected_fresh),
            "fresh `apg init` must report each count against its own total (`{expected_fresh}`); got:\n{fresh}"
        );
        // The regression: the suite-file count must never fold in the agents
        // and so print against the suite total (`{suite_total + agent_total} of {suite_total}`).
        let folded = format!("{} of {suite_total} suite files", suite_total + agent_total);
        assert!(
            !fresh.contains(&folded),
            "the suite-file count must not fold in the agents; got:\n{fresh}"
        );

        // Re-run against the SAME isolated HOME: everything is already current.
        let rerun = run_init();
        let expected_rerun =
            format!("{suite_total} suite files + {agent_total} agents already up to date");
        assert!(
            rerun.contains(&expected_rerun),
            "a re-run must report both populations already up to date (`{expected_rerun}`); got:\n{rerun}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `apg init` writes the changelog-sliced migration guide into the committed
    /// `apg/` dir (the migration-agent's input): a fresh init (no prior layout
    /// version) gets the "no migration required" note, and an upgrade from an
    /// older layout version gets the delta — the guide equals the pure slice for
    /// the same range, and the version write captured the old version first so
    /// `config.json` ends on the binary's version.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/isolated HOME/spawned apg/fs writes); run via cargo test-e2e"]
    fn init_writes_the_changelog_sliced_migration_guide() {
        let base = std::env::temp_dir().join(format!("apg-migration-guide-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        // Isolated HOME with the suite dependency dir pre-created so `apg init`
        // never shells out to `bun install`.
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        scratch_repo_init(&repo_dir);
        std::fs::write(repo_dir.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        scratch_commit_all(&repo_dir, "init source");

        let version = env!("CARGO_PKG_VERSION");
        let apg_dir = repo_dir.join(specs::LAYOUT);
        let guide_path = apg_dir.join(MIGRATION_GUIDE);
        let run_init = || {
            let out = testutil::ApgCommand::new(&["init", "."])
                .cwd(&repo_dir)
                .env("HOME", home.to_str().unwrap())
                .output();
            assert!(
                out.status.success(),
                "apg init failed in {}: {}{}",
                repo_dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        };

        // Fresh init: the layout records no prior version → nothing to migrate.
        run_init();
        let fresh =
            std::fs::read_to_string(&guide_path).expect("apg init writes apg/migration-guide.md");
        assert!(
            fresh.contains("No migration required"),
            "a fresh init needs no migration: {fresh}"
        );
        assert_eq!(
            apg::version_gate::config_version(&apg_dir).as_deref(),
            Some(version),
            "init writes the binary version into config.json"
        );

        // Simulate an upgrade: a layout written by an older apg. Re-running init
        // slices the changelog for the delta (0.0.0, binary version].
        std::fs::write(
            apg_dir.join("config.json"),
            "{\n  \"default\": \"src\",\n  \"types\": [],\n  \"version\": \"0.0.0\"\n}\n",
        )
        .unwrap();
        run_init();
        let upgraded = std::fs::read_to_string(&guide_path).unwrap();
        assert_eq!(
            upgraded,
            render_migration_guide(CHANGELOG, Some("0.0.0"), version),
            "the guide is the changelog slice for (0.0.0, {version}]"
        );
        assert!(
            upgraded.contains("0.0.0"),
            "the guide names the from-version: {upgraded}"
        );
        // The guide reflects the layout's starting version (it differs from the
        // fresh-init note) — that is what makes it a migration guide.
        assert_ne!(upgraded, fresh, "the guide reflects the starting version");
        assert_eq!(
            apg::version_gate::config_version(&apg_dir).as_deref(),
            Some(version),
            "the version write captured the old version first, then moved on"
        );

        // Idempotent: a same-version re-run is a no-op — it must NOT clobber the
        // still-pending guide written by the upgrade above.
        run_init();
        assert_eq!(
            std::fs::read_to_string(&guide_path).unwrap(),
            upgraded,
            "a same-version re-init leaves the pending migration guide untouched"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `apg init` inside a linked worktree refuses naming the main checkout as
    /// the fix and leaves that worktree's layout untouched — the checked-out
    /// `apg/config.json` bytes identical, no migration guide, no suite/agent
    /// install in the fresh isolated HOME and a clean worktree. The second
    /// variant deletes the tracked config first: the refusal still precedes
    /// every write, so the file stays absent (its dirty status is expected and
    /// deliberately unasserted).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/linked worktree/isolated HOME/spawned apg/fs writes); run via cargo test-e2e"]
    fn init_refuses_inside_a_linked_worktree_and_leaves_its_layout_untouched() {
        let (base, main_checkout, home, worktree) = init_worktree_scratch("refuse");
        let main_checkout = main_checkout.canonicalize().unwrap();
        let worktree = worktree.canonicalize().unwrap();
        let config = worktree.join(specs::LAYOUT).join("config.json");
        let config_before = std::fs::read(&config).unwrap();
        let run = || {
            testutil::ApgCommand::new(&["init", "."])
                .cwd(&worktree)
                .env("HOME", home.to_str().unwrap())
                .output()
        };

        let out = run();
        assert!(
            !out.status.success(),
            "`apg init` inside a linked worktree must refuse; stdout:\n{}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        let first = stderr.lines().next().unwrap_or_default();
        assert!(
            first.starts_with("apg: refused: "),
            "the first stderr line opens `apg: refused: `; got:\n{stderr}"
        );
        assert!(
            !stderr.contains("mutation refused"),
            "the init refusal speaks in main-checkout-operation voice, not the bookkeeping refusal; got:\n{stderr}"
        );
        assert!(
            stderr.contains(&worktree.display().to_string()),
            "the refusal names the target/worktree {}; got:\n{stderr}",
            worktree.display()
        );
        assert!(
            stderr.contains(&main_checkout.display().to_string()),
            "the refusal names the main checkout {}; got:\n{stderr}",
            main_checkout.display()
        );
        assert_eq!(
            stderr.matches("Fix:").count(),
            1,
            "exactly one Fix: line; got:\n{stderr}"
        );
        assert!(
            stderr.contains("run `apg init`"),
            "the fix line runs `apg init`; got:\n{stderr}"
        );

        // The refusal precedes the three scaffold `create_dir_all`s, not merely
        // the config write: they are gitignored, so the clean-status probe
        // below cannot see them.
        for scaffold in [specs::TRANS, git::WORKTREES, specs::SCRATCH] {
            assert!(
                !worktree.join(specs::LAYOUT).join(scaffold).exists(),
                "the refusal precedes the `{scaffold}` scaffold create"
            );
        }

        // Untouched layout: identical config bytes, no migration guide, no
        // suite or agent written into the fresh HOME.
        assert_eq!(
            std::fs::read(&config).unwrap(),
            config_before,
            "the checked-out apg/config.json is unchanged"
        );
        assert!(
            !worktree.join(specs::LAYOUT).join(MIGRATION_GUIDE).exists(),
            "the refusal precedes the migration-guide write"
        );
        for populated in ["plugins", "agents", "lib", "package.json"] {
            assert!(
                !home.join(".config/opencode").join(populated).exists(),
                "the refusal precedes the suite/agent install: `{populated}` must not exist"
            );
        }
        let wt_repo = git2::Repository::open(&worktree).unwrap();
        let mut opts = git2::StatusOptions::new();
        opts.include_untracked(true);
        assert!(
            wt_repo.statuses(Some(&mut opts)).unwrap().is_empty(),
            "the refused init leaves the worktree clean"
        );

        // Deleted tracked config: the refusal still precedes the write.
        std::fs::remove_file(&config).unwrap();
        let out = run();
        assert!(
            !out.status.success(),
            "the deleted-config variant still refuses"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).starts_with("apg: refused: "),
            "the deleted-config variant refuses with the same voice; got:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !config.exists(),
            "the refusal precedes the config write — the deleted file stays absent"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The refusal is TARGET-based, not cwd-based: naming the linked worktree
    /// as `apg init`'s argument from the MAIN checkout refuses with the same
    /// content and writes nothing there either.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/linked worktree/isolated HOME/spawned apg/fs writes); run via cargo test-e2e"]
    fn init_refuses_a_linked_worktree_named_as_its_target() {
        let (base, main_checkout, home, worktree) = init_worktree_scratch("target");
        let main_checkout = main_checkout.canonicalize().unwrap();
        let worktree = worktree.canonicalize().unwrap();

        let out = testutil::ApgCommand::new(&["init", worktree.to_str().unwrap()])
            .cwd(&main_checkout)
            .env("HOME", home.to_str().unwrap())
            .output();
        assert!(
            !out.status.success(),
            "`apg init <linked worktree>` from the main checkout must refuse; stdout:\n{}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        let first = stderr.lines().next().unwrap_or_default();
        assert!(
            first.starts_with("apg: refused: "),
            "the first stderr line opens `apg: refused: `; got:\n{stderr}"
        );
        assert!(
            !stderr.contains("mutation refused"),
            "the target-based init refusal is main-checkout-operation voice; got:\n{stderr}"
        );
        assert!(
            stderr.contains(&worktree.display().to_string()),
            "the refusal names the linked worktree {}; got:\n{stderr}",
            worktree.display()
        );
        assert!(
            stderr.contains(&main_checkout.display().to_string()),
            "the refusal names the main checkout {}; got:\n{stderr}",
            main_checkout.display()
        );
        assert_eq!(
            stderr.matches("Fix:").count(),
            1,
            "exactly one Fix: line; got:\n{stderr}"
        );
        assert!(
            !worktree.join(specs::LAYOUT).join(MIGRATION_GUIDE).exists(),
            "the refused target writes no layout"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The guard admits every target it must not refuse: (c) the main checkout
    /// initialises (version write + gitignore scaffold) and an immediate re-run
    /// is byte-identical and reports both populations up to date; (d) a plain
    /// directory outside any git repository still initialises (the pre-git
    /// bootstrap); (e) a directory nested under the main checkout is not
    /// mistaken for a linked worktree.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/non-git dir/isolated HOME/spawned apg/fs writes); run via cargo test-e2e"]
    fn init_admits_the_main_checkout_a_non_git_dir_and_a_main_subdirectory() {
        let base = std::env::temp_dir().join(format!("apg-init-admit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        // Isolated HOME with the suite dependency dir pre-created so `apg init`
        // never shells out to `bun install`.
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        scratch_repo_init(&repo_dir);
        std::fs::write(repo_dir.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        scratch_commit_all(&repo_dir, "init source");
        let run = |dir: &Path| {
            testutil::ApgCommand::new(&["init", "."])
                .cwd(dir)
                .env("HOME", home.to_str().unwrap())
                .output()
        };

        // (c) The main checkout.
        let out = run(&repo_dir);
        assert!(
            out.status.success(),
            "main-checkout init must succeed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let apg_dir = repo_dir.join(specs::LAYOUT);
        assert_eq!(
            apg::version_gate::config_version(&apg_dir).as_deref(),
            Some(env!("CARGO_PKG_VERSION")),
            "init writes the binary version into config.json"
        );
        let gitignore = std::fs::read_to_string(repo_dir.join(".gitignore")).unwrap();
        for entry in ["apg/.trans/", "apg/.worktrees/", "apg/.scratch/"] {
            assert!(
                gitignore.contains(entry),
                "init scaffolds the `{entry}` gitignore entry; got:\n{gitignore}"
            );
        }
        let config_before = std::fs::read(apg_dir.join("config.json")).unwrap();
        let guide_before = std::fs::read(apg_dir.join(MIGRATION_GUIDE)).unwrap();
        let out = run(&repo_dir);
        assert!(
            out.status.success(),
            "the immediate re-run exits 0: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("suite files +") && stdout.contains("agents already up to date"),
            "the re-run reports both populations already up to date; got:\n{stdout}"
        );
        assert_eq!(
            std::fs::read(apg_dir.join("config.json")).unwrap(),
            config_before,
            "the re-run leaves apg/config.json byte-identical"
        );
        assert_eq!(
            std::fs::read(apg_dir.join(MIGRATION_GUIDE)).unwrap(),
            guide_before,
            "the re-run leaves the rest of apg/ byte-identical"
        );
        assert_eq!(
            std::fs::read_to_string(repo_dir.join(".gitignore")).unwrap(),
            gitignore,
            "the re-run leaves .gitignore byte-identical"
        );

        // (d) A plain non-git directory still initialises (pre-git bootstrap).
        let plain = base.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let out = run(&plain);
        assert!(
            out.status.success(),
            "a directory outside any git repository must still initialise: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        for rel in ["config.json", ".trans", ".worktrees", ".scratch"] {
            assert!(
                plain.join(specs::LAYOUT).join(rel).exists(),
                "init lays down apg/{rel} in a non-git directory"
            );
        }

        // (e) A directory nested under the main checkout.
        let nested = repo_dir.join("nested/dir");
        std::fs::create_dir_all(&nested).unwrap();
        let out = run(&nested);
        assert!(
            out.status.success(),
            "a main-checkout subdirectory is not a linked worktree: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            nested.join(specs::LAYOUT).join("config.json").exists(),
            "the nested layout is created"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The duplicate-install warning assertion: a project `.opencode/` file
    /// shadowing an installed suite file is named on its own indented stderr
    /// line beside
    /// the installed suite dir, and init still exits 0 and deletes nothing.
    ///
    /// Deliberately NOT re-asserted here — the retained harnesses own those
    /// claims: `init_report_line_counts_suite_files_and_agents_separately`
    /// pins the per-population report counts, the never-folded regression and
    /// the idempotent re-run, and
    /// `init_writes_the_changelog_sliced_migration_guide` pins the
    /// `config.json` version write.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/isolated HOME/spawned apg/fs writes); run via cargo test-e2e"]
    fn init_duplicate_warning_names_the_shadowing_project_file() {
        let base = std::env::temp_dir().join(format!("apg-init-dupe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        scratch_repo_init(&repo_dir);
        std::fs::write(repo_dir.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        scratch_commit_all(&repo_dir, "init source");
        let run = || {
            testutil::ApgCommand::new(&["init", "."])
                .cwd(&repo_dir)
                .env("HOME", home.to_str().unwrap())
                .output()
        };
        assert!(
            run().status.success(),
            "the first init (which installs the suite) exits 0"
        );

        // A project-local copy of an installed suite plugin: the shadow init
        // warns about and never deletes.
        let shadow = repo_dir.join(".opencode/plugins/apg_query.ts");
        std::fs::create_dir_all(shadow.parent().unwrap()).unwrap();
        std::fs::write(&shadow, "shadow\n").unwrap();

        let out = run();
        assert!(
            out.status.success(),
            "the duplicate warning never fails init: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        let installed = home.join(".config/opencode");
        assert!(
            stderr.contains("!! WARNING:"),
            "the loud warning block; got:\n{stderr}"
        );
        assert!(
            stderr.contains("duplicate the installed apg suite in"),
            "the warning names the duplicate-install cause; got:\n{stderr}"
        );
        assert!(
            stderr.contains(&installed.display().to_string()),
            "the warning names the installed suite dir {}; got:\n{stderr}",
            installed.display()
        );
        assert!(
            stderr
                .lines()
                .any(|l| l == "     .opencode/plugins/apg_query.ts"),
            "the shadowing file sits on its own indented line; got:\n{stderr}"
        );
        assert!(shadow.exists(), "init never deletes the shadowing file");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// An `apg init` over a registry whose stored `main` row cannot be decoded
    /// completes: the write-side lookup treats the row as absent, upserts a
    /// fresh one, and the run reaches its suite install. The plant is the
    /// realistic one — a row another binary version wrote — written straight
    /// into the redb store as non-postcard bytes.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/isolated HOME/spawned apg/redb store/fs writes); run via cargo test-e2e"]
    fn init_heals_an_undecodable_main_registry_row_and_completes_the_suite_install() {
        let base = std::env::temp_dir().join(format!("apg-init-heal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        // Isolated HOME with the suite dependency dir pre-created so `apg init`
        // never shells out to `bun install`.
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        scratch_repo_init(&repo_dir);
        std::fs::write(repo_dir.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        scratch_commit_all(&repo_dir, "init source");
        let run_init = || {
            testutil::ApgCommand::new(&["init", "."])
                .cwd(&repo_dir)
                .env("HOME", home.to_str().unwrap())
                .output()
        };

        let out = run_init();
        assert!(
            out.status.success(),
            "the first init exits 0: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let main_root = repo_dir.canonicalize().unwrap();
        let reg_path = registry::registry_path(&main_root);

        // Plant the undecodable row: bytes that are not a postcard-encoded
        // `RegistryEntry`, as another binary version would have left them.
        {
            let db = redb::Database::open(&reg_path).unwrap();
            let txn = db.begin_write().unwrap();
            {
                let mut table = txn
                    .open_table(redb::TableDefinition::<&str, &[u8]>::new("projects"))
                    .unwrap();
                table
                    .insert("main", &b"\xa5\xa5\xa5 not a postcard row"[..])
                    .unwrap();
            }
            txn.commit().unwrap();
        }
        // The raw read refuses the planted row, so the plant is real.
        {
            let reg = registry::Registry::open(&reg_path).unwrap();
            let err = reg
                .get("main")
                .expect_err("the planted row must not decode")
                .to_string();
            assert!(
                err.contains("cannot decode"),
                "the read names the undecodable row; got:\n{err}"
            );
        }

        let out = run_init();
        assert!(
            out.status.success(),
            "init over an undecodable `main` row must succeed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );

        // A decodable fresh row: the garbage was replaced, not merely hidden.
        let reg = registry::Registry::open(&reg_path).unwrap();
        let main = reg
            .get("main")
            .unwrap()
            .expect("init heals the `main` row rather than dropping it");
        assert_eq!(main.name, "main");
        assert_eq!(
            main.worktree, main_root,
            "the fresh row names the canonical main root"
        );
        assert_eq!(main.branch.as_deref(), Some("main"));
        assert_eq!(main.owner, None, "main has no owning session");
        assert!(main.created_at > 0, "the fresh row carries a creation time");
        drop(reg);

        // The run reached its suite install: the expected files landed in the
        // isolated HOME.
        for rel in [
            "plugins/apg_query.ts",
            "lib/apg.ts",
            "agents/codebase-navigator.md",
            "package.json",
        ] {
            assert!(
                home.join(".config/opencode").join(rel).is_file(),
                "the suite install wrote `{rel}`"
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    /// An `apg init` that fails before its `main` registry row — the store is
    /// present but unopenable — fails, and leaves the layout version
    /// byte-identical to the version it started from: the version write is the
    /// last mutation of the upgrade act, so a re-run resumes the upgrade
    /// instead of short-circuiting on a version that claims work it never did.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/isolated HOME/spawned apg/fs writes); run via cargo test-e2e"]
    fn init_failing_before_its_registry_row_leaves_the_layout_version_unchanged() {
        let base = std::env::temp_dir().join(format!("apg-init-version-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        // Isolated HOME with the suite dependency dir pre-created so `apg init`
        // never shells out to `bun install`.
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        scratch_repo_init(&repo_dir);
        std::fs::write(repo_dir.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        scratch_commit_all(&repo_dir, "init source");

        // A layout written by an older apg, whose project registry cannot be
        // opened at all (bytes that are not a redb database).
        let apg_dir = repo_dir.join(specs::LAYOUT);
        std::fs::create_dir_all(apg_dir.join(specs::TRANS)).unwrap();
        let config = apg_dir.join("config.json");
        std::fs::write(
            &config,
            "{\n  \"default\": \"src\",\n  \"types\": [],\n  \"version\": \"0.0.0\"\n}\n",
        )
        .unwrap();
        let config_before = std::fs::read(&config).unwrap();
        let reg_path = registry::registry_path(&repo_dir.canonicalize().unwrap());
        std::fs::write(&reg_path, vec![0xA5u8; 4096]).unwrap();

        let out = testutil::ApgCommand::new(&["init", "."])
            .cwd(&repo_dir)
            .env("HOME", home.to_str().unwrap())
            .output();
        assert!(
            !out.status.success(),
            "init over an unopenable registry must fail; stdout:\n{}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("project registry") && stderr.contains(&reg_path.display().to_string()),
            "the failure names the registry {}; got:\n{stderr}",
            reg_path.display()
        );

        // The version names only a completed upgrade: the failure before the
        // registry row leaves the previous version and its exact bytes.
        assert_eq!(
            std::fs::read(&config).unwrap(),
            config_before,
            "the failed init leaves apg/config.json byte-identical"
        );
        assert_eq!(
            apg::version_gate::config_version(&apg_dir).as_deref(),
            Some("0.0.0"),
            "the layout version stays on the previous version"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The read-guard prose holds for exactly the six prompts:
    /// the four distributed agents (spec-review/spec-writer/plan-writer/
    /// plan-review), the distributed
    /// implementation-phase-reviewer.md, and agent-builder.md, whose
    /// common-shape and step-6 verify text make every generated agent inherit
    /// the rule. `codebase-navigator.md` is deliberately excluded (see below).
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn installed_agent_prompts_state_file_access_read_guard() {
        const RULE: &str = "graph state is reached only through the apg tools";
        const NEVER_READ: &str = "never read directly";
        const BLANKET: &str = "You may read any file";

        for name in [
            "spec-review.md",
            "spec-writer.md",
            "plan-writer.md",
            "plan-review.md",
            "implementation-phase-reviewer.md",
            "agent-builder.md",
        ] {
            let content = AGENTS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, c)| *c)
                .unwrap_or_else(|| panic!("{name} is in the embedded AGENTS set"));
            assert!(
                content.contains(RULE),
                "{name} must state that graph state is reached only through the apg tools"
            );
            assert!(
                content.contains(NEVER_READ),
                "{name} must state that node/transient files are never read directly"
            );
            assert!(
                !content.contains(BLANKET),
                "{name} must not carry the blanket `{BLANKET}` claim"
            );
        }

        // `codebase-navigator.md` is excluded from the assertion above: it is a
        // seventh entry in the embedded AGENTS set that neither phase edits (it
        // already reaches graph state through the tools and never reads raw
        // files, per codebase-navigator.md's database section), so a literal
        // whole-set guard would fail on an unchanged file. Only the six
        // in-scope prompts are asserted.

        // The inheritance half inspects the agent-builder.md TEMPLATE text
        // (there is no generated-agent artifact to read): it must require the
        // positive rule and fail a generated agent whose body claims broader
        // read access than its grant.
        let builder = AGENTS
            .iter()
            .find(|(n, _)| *n == "agent-builder.md")
            .map(|(_, c)| *c)
            .unwrap();
        assert!(
            builder.contains(RULE) && builder.contains(NEVER_READ),
            "agent-builder.md must require the positive read-guard rule"
        );
        assert!(
            builder.contains("claims broader read access than its grant"),
            "agent-builder.md's verify checklist must fail a broader-than-grant body"
        );
    }

    /// The graph-first ordering is stated on the installed navigator prompt
    /// and carried into `AGENTS.md`: for ANY code or structure question —
    /// discovery and enumeration included — the first tool call is a graph
    /// query, and `read`/`grep`/`glob` confirm and anchor a graph result or
    /// read artifacts the graph does not model; they never discover a graph
    /// fact. The navigator's rule names both artifact classes and shrinks
    /// the not-in-graph class to "no symbols, not no node" — Ruby sources
    /// (`apg-ruby` is pending) and binaries have no frontend, so they appear
    /// only as residual `misc` `File` nodes with no Module/Struct/Function
    /// facts, and only the config-scope / standard-exclusion paths have no
    /// node at all; the in-graph class names the tracked
    /// text/config/packaging files the bundled structural scanner claims.
    /// `agent-builder.md` rule 5 makes every generated agent inherit the
    /// ordering aligned to that shrunk boundary.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn graph_first_rule_stated_in_navigator_prompt_and_guide() {
        let navigator = AGENTS
            .iter()
            .find(|(n, _)| *n == "codebase-navigator.md")
            .map(|(_, c)| *c)
            .unwrap_or_else(|| panic!("codebase-navigator.md is in the embedded AGENTS set"));
        let agents_md = include_str!("../AGENTS.md");

        // The navigator states the ordering as a non-negotiable rule: query
        // first for ANY code/structure question (discovery included), and
        // file tools confirm/anchor or read non-modelled artifacts.
        assert!(
            navigator.contains("Graph first, then file read"),
            "the navigator prompt must state the graph-first, then-file-read rule"
        );
        for needle in ["do not discover graph facts", "confirm and anchor"] {
            assert!(
                navigator.contains(needle),
                "the navigator prompt must state `{needle}` in the ordering rule"
            );
        }

        // The rule names both artifact classes. The not-in-graph header now
        // carries the corrected boundary inline — `Not in the graph (no
        // symbols, not no node):` — so pin the parenthetical header, not the
        // bare `Not in the graph:` prefix the reword no longer contains.
        for needle in [
            "In the graph:",
            "Not in the graph (no symbols, not no node):",
        ] {
            assert!(
                navigator.contains(needle),
                "the navigator prompt's rule must name the `{needle}` artifact class"
            );
        }

        // 0.17.0 SHRINKS the boundary. The in-graph class must name the
        // tracked text/config/packaging files the bundled structural scanner
        // claims (no longer a "not in the graph" class).
        for needle in [
            "text/config/packaging",
            "Cargo.toml",
            "install.sh",
            "release.yml",
        ] {
            assert!(
                navigator.contains(needle),
                "the navigator's in-graph class must name `{needle}` — a tracked \
                     text/config/packaging file the structural scanner claims"
            );
        }
        // …and the not-in-graph class shrinks to Ruby sources (no frontend
        // yet, `apg-ruby` pending), binaries and config-excluded paths.
        for needle in ["Ruby", "apg-ruby", "binaries", "config scope"] {
            assert!(
                navigator.contains(needle),
                "the navigator's shrunk not-in-graph class must name `{needle}`"
            );
        }
        // The corrected boundary is "no symbols, not no node": Ruby sources
        // and binaries have no frontend, so they appear only as residual
        // `misc` File nodes with no Module/Struct/Function facts; only
        // config-scope / standard-exclusion paths have no node at all.
        for needle in ["no symbols", "misc"] {
            assert!(
                navigator.contains(needle),
                "the navigator's not-in-graph class must convey `{needle}` — the \
                     residual `misc` File-node mechanism for frontend-less sources"
            );
        }
        assert!(
            navigator.contains("no Module/Struct/Function facts"),
            "the navigator's not-in-graph class must state that the residual \
                 `misc` File nodes carry no Module/Struct/Function facts"
        );

        // AGENTS.md carries the same qualifier in the file-tool guidance
        // ("Other tools" and the "Read those files with read, grep, or bash"
        // line): file tools confirm/anchor graph results or read non-modelled
        // artifacts; they never discover a graph fact.
        for needle in ["confirm and anchor", "do not discover graph facts"] {
            assert!(
                agents_md.contains(needle),
                "AGENTS.md must carry the graph-first qualifier `{needle}`"
            );
        }

        // agent-builder.md rule 5 makes every generated agent inherit the
        // ordering, not only the pre-existing navigator rules.
        let builder = AGENTS
            .iter()
            .find(|(n, _)| *n == "agent-builder.md")
            .map(|(_, c)| *c)
            .unwrap();
        assert!(
            builder.contains("graph-first, then-file-read ordering"),
            "agent-builder.md rule 5 must require generated agents to inherit the graph-first ordering"
        );
        // …aligned to the shrunk 0.17.0 not-in-graph boundary, so a generated
        // agent inherits the same artifact-class list.
        for needle in ["Ruby", "apg-ruby", "binaries"] {
            assert!(
                builder.contains(needle),
                "agent-builder.md rule 5 must align generated agents to the \
                     shrunk not-in-graph boundary via `{needle}`"
            );
        }
        assert!(
            builder.contains("no symbols"),
            "agent-builder.md rule 5 must carry the same \"no symbols\" sense of \
                 the shrunk not-in-graph boundary"
        );
    }

    /// The navigator's permission grants and dispatch/isolation protocol are
    /// embedded in the shipped prose: the navigator holds the
    /// `apg_review_action` grant and the user-gated `ask`-effect `apg_scan`
    /// grant (no agent grants `apg_scan` `allow`, and the in-prompt
    /// scan-consent ritual stays absent while the stale-graph refresh
    /// intent remains), and carries the dispatch protocol (dispatch one open
    /// item to its owning writer → receive the single ACTIONED/WONT-FIX claim
    /// → shallow claim-vs-change check → action or re-dispatch); the two
    /// reviewer prompts and the `apg_review_action` tool point the action step
    /// at the coordinator, never the writer.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn coordinator_agent_carries_review_action_and_dispatch_prose() {
        fn agent(name: &str) -> &'static str {
            AGENTS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, c)| *c)
                .unwrap_or_else(|| panic!("{name} is in the embedded AGENTS set"))
        }

        // The V2 `permissions:` frontmatter is an ORDERED array: each grant is a
        // three-line list entry (`- action: <tool>`, `resource: <glob>`,
        // `effect: <effect>`). Return the effect granted to `action` in
        // `content` — the entry's own `effect:` value. The V1 scalar form
        // (`apg_review_action: allow`) no longer exists, so the action and its
        // effect must be read from the same ordered entry.
        fn granted_effect<'a>(content: &'a str, action: &str) -> Option<&'a str> {
            let marker = format!("- action: {action}\n");
            let start = content.find(&marker)? + marker.len();
            let entry = &content[start..];
            let at = entry.find("effect: ")? + "effect: ".len();
            entry[at..].split_whitespace().next()
        }

        // The navigator is the coordinator: it gains the action grant in its
        // permission frontmatter and the dispatch-protocol prose.
        let navigator = agent("codebase-navigator.md");
        assert_eq!(
            granted_effect(navigator, "apg_review_action"),
            Some("allow"),
            "the navigator prompt must grant `action: apg_review_action` with `effect: allow`"
        );
        for needle in [
            "coordinator",
            "ACTIONED/WONT-FIX claim",
            "shallow",
            "re-dispatch",
        ] {
            assert!(
                navigator.contains(needle),
                "the navigator prompt must carry the dispatch protocol ({needle})"
            );
        }
        assert!(
            !navigator.contains("and actions Feedback"),
            "the navigator must no longer claim the implementer actions Feedback"
        );

        // The scan-authorization model: the navigator's `apg_scan` grant moved
        // from `allow` to `ask`, so opencode prompts the user before a scan and
        // the old in-prompt consent ritual was removed. The stale-graph intent
        // is retained — an out-of-date graph is refreshed by running
        // `apg_scan`, whose now-`ask` permission is the user-facing gate.
        assert_eq!(
            granted_effect(navigator, "apg_scan"),
            Some("ask"),
            "the navigator prompt must grant `action: apg_scan` with `effect: ask` so a scan is user-gated"
        );
        // The grant moved to `ask`; no agent in the embedded set may grant
        // `action: apg_scan` with `effect: allow` (that would silently lift the
        // user gate).
        for (name, content) in AGENTS {
            assert_ne!(
                granted_effect(content, "apg_scan"),
                Some("allow"),
                "{name} must not grant `action: apg_scan` with `effect: allow` — the scan grant is `ask`"
            );
        }
        // The removed consent ritual: the permission now lives in the
        // frontmatter, so the prompt no longer asks the user for separate scan
        // approval anywhere.
        for needle in [
            "ask the user first",
            "get explicit approval before starting one",
            "ask the user before running a scan",
            "(after user approval)",
            "Once approved",
        ] {
            assert!(
                !navigator.contains(needle),
                "the navigator prompt must no longer carry the removed scan-consent phrase `{needle}`"
            );
        }
        // …while the stale-graph intent stays: the prompt still tells the agent
        // to run `apg_scan`, whose `ask` permission is the user gate.
        for needle in ["run `apg_scan`", "whose permission is `ask`"] {
            assert!(
                navigator.contains(needle),
                "the navigator prompt must retain the stale-graph refresh intent `{needle}`"
            );
        }

        // Session isolation (the law): the navigator prompt bounds subagent
        // session reuse. These needles pin the requirement
        // `requirements.requirement.navigator-session-isolation`; each is a
        // literal substring of the embedded prompt and stays within one
        // hard-wrapped source line (markdown emphasis and the em dash are part
        // of the source, so a needle crossing a `**` boundary mid-phrase would
        // never match).
        for needle in [
            // (1) fresh, isolated session; no `subagent_id`; one dispatch = one
            // self-contained unit of work; a new task is always a new dispatch.
            "**Session isolation (the law)**",
            "isolated subagent session — no `subagent_id`",
            "self-contained unit of work",
            "starting a new task is always a new",
            "never a resume",
            // (2) the one permitted resume is the same-dispatch hand-back that
            // finishes the same task and then ends it.
            "The **only** permitted resume",
            "hand-back loop within **one** dispatch",
            "that same session only to finish the same",
            "then end it",
            // (5) the retained "Resume … only to mark done" step is explicitly
            // scoped to that bounded hand-back, not a general licence.
            "Resume that same session, only to mark done",
            "This is the **only** permitted resume",
            // (3) resumption is never used to start a new/different task, a
            // reviewer is never resumed (each review round is a fresh
            // dispatch), and it is never carried across phases.
            "used to start a new or different task",
            "is **never** used to resume a",
            "each review round is a **fresh dispatch**",
            "carried across phases",
            // (4) the motivation: subagent context is finite, isolation is the
            // design.
            "context is finite",
            "a repeatedly resumed session accumulates context until it breaks",
            "**isolation — not reuse — is the design**",
        ] {
            assert!(
                navigator.contains(needle),
                "the navigator prompt must pin the session-isolation prose ({needle})"
            );
        }

        // The reviewer prompts point the action step at the coordinator: the
        // writer returns a claim, the coordinator actions it.
        for name in ["spec-review.md", "plan-review.md"] {
            let prompt = agent(name);
            assert!(
                prompt.contains("coordinator: apg_review_action"),
                "{name} must show the coordinator running apg_review_action"
            );
            assert!(
                prompt.contains("ACTIONED/WONT-FIX"),
                "{name} must state that the writer returns a claim"
            );
            assert!(
                !prompt.contains("writer:   apg_review_action")
                    && !prompt.contains("writer: apg_review_action"),
                "{name} must not show the writer running apg_review_action"
            );
        }

        // The action tool's own description names the coordinator as the actor.
        let tool = SUITE_TOOLS
            .iter()
            .find(|(n, _)| *n == "apg_review_action.ts")
            .map(|(_, c)| *c)
            .expect("apg_review_action.ts is in SUITE_TOOLS");
        assert!(
            tool.contains("coordinator"),
            "the apg_review_action tool must name the coordinator"
        );
        assert!(
            !tool.contains("Only the writer side does this"),
            "the apg_review_action tool must not say only the writer actions"
        );

        // The ungranted plan-note surface
        // (`requirements.requirement.no-plan-note-grant`): the plan-note surface
        // is banned outright, so no agent in the embedded set may grant
        // `apg_plan_note` as a permission entry — the ordered-rule frontmatter
        // carries no `- action: apg_plan_note` entry anywhere.
        for (name, content) in AGENTS {
            assert!(
                granted_effect(content, "apg_plan_note").is_none(),
                "{name} must not grant `action: apg_plan_note` — no agent holds the banned plan-note surface"
            );
        }
        // …and the agent-builder template states the generated-agent grant shape
        // never includes `apg_plan_note`, alongside the existing `apg_plan_render`
        // exclusion (so a scaffolded agent inherits neither).
        let builder = agent("agent-builder.md");
        for needle in ["apg_plan_render", "apg_plan_note"] {
            assert!(
                builder.contains(needle),
                "agent-builder.md must state the generated-agent grant shape never includes `{needle}`"
            );
        }

        // The done-only navigator cadence
        // (`requirements.requirement.navigator-cadence-marks-done-only`): the
        // navigator's mark-done cadence names `apg_plan_done`/`apg_plan_undone`
        // and the prompt carries no `apg_plan_note` literal at all.
        for needle in ["apg_plan_done", "apg_plan_undone"] {
            assert!(
                navigator.contains(needle),
                "the navigator prompt must name `{needle}` in its mark-done cadence"
            );
        }
        assert!(
            !navigator.contains("apg_plan_note"),
            "the navigator prompt must carry no `apg_plan_note` literal — its cadence marks done only"
        );
    }

    /// The shipped `researcher.md` template is a hidden
    /// read-only subagent whose COMPLETE `permissions:` array is pinned
    /// rule-for-rule (full-array equality, so an unlisted or reordered grant
    /// fails), whose skeleton is one H1 opening the body plus exactly the five
    /// `##` sections, and whose result-file prose keeps the provenance chain
    /// (`requirements.requirement.researcher-agent-result-file` /
    /// `requirements.requirement.research-result-not-durable-authority`). The
    /// navigator's load-bearing grants are pinned as an ordered subsequence —
    /// never whole-array equality — carrying the researcher's two scratch
    /// markdown allows spelled identically.
    ///
    /// Both templates are read from disk through `env!("CARGO_MANIFEST_DIR")`
    /// rather than from the embedded `AGENTS` constant.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn researcher_agent_pins_its_grants_skeleton_and_result_file_prose() {
        // The V2 `permissions:` frontmatter is an ORDERED array of three-line
        // list entries (`- action:`, `resource:`, `effect:`). Return every entry
        // in file order, each value unquoted (bare `*` and quoted globs mix) —
        // `granted_effect` above finds only the first entry for an action and
        // cannot express ordering.
        fn rules(content: &str) -> Vec<(String, String, String)> {
            let header = "\npermissions:\n";
            let start = content
                .find(header)
                .expect("frontmatter carries a permissions block")
                + header.len();
            let block = &content[start..];
            let end = block
                .find("\n---")
                .expect("frontmatter closes the permissions block");
            let unquote = |value: &str| value.trim().trim_matches('"').to_string();
            let mut parsed: Vec<(String, String, String)> = Vec::new();
            for line in block[..end].lines() {
                if let Some(action) = line.trim_start().strip_prefix("- action: ") {
                    parsed.push((unquote(action), String::new(), String::new()));
                } else if let Some(resource) = line.trim_start().strip_prefix("resource: ") {
                    parsed.last_mut().expect("a resource follows its action").1 = unquote(resource);
                } else if let Some(effect) = line.trim_start().strip_prefix("effect: ") {
                    parsed.last_mut().expect("an effect follows its resource").2 = unquote(effect);
                }
            }
            parsed
        }

        // The two scratch markdown paths are one shared literal: the researcher's
        // grants and the navigator's edit grant must spell them identically.
        const SCRATCH: &str = "apg/.scratch/*.md";
        const WT_SCRATCH: &str = "apg/.worktrees/*/apg/.scratch/*.md";
        const GUARDS: [&str; 4] = [
            "apg/.trans/**",
            "apg/layers/**",
            "apg/.worktrees/*/apg/.trans/**",
            "apg/.worktrees/*/apg/layers/**",
        ];

        let root = env!("CARGO_MANIFEST_DIR");
        let researcher =
            std::fs::read_to_string(format!("{root}/opencode-suite/agents/researcher.md")).unwrap();
        let navigator = std::fs::read_to_string(format!(
            "{root}/opencode-suite/agents/codebase-navigator.md"
        ))
        .unwrap();

        // The researcher's COMPLETE ordered array: the catch-all deny opens it
        // (deny-by-default), then the broad read/glob/grep allows, each followed
        // by the four read guards (last match wins, so a later broad allow would
        // shadow the guard), then the fourteen read-only graph allows
        // (apg_spec_lint deliberately excluded), both verified web action
        // literals (`websearch`, `webfetch`), external_directory deny-then-ask,
        // edit deny-then the two scratch markdown allows, and shell deny only.
        let expected: Vec<(&str, &str, &str)> = vec![
            ("*", "*", "deny"),
            ("read", "*", "allow"),
            ("read", "apg/.trans/**", "deny"),
            ("read", "apg/layers/**", "deny"),
            ("read", "apg/.worktrees/*/apg/.trans/**", "deny"),
            ("read", "apg/.worktrees/*/apg/layers/**", "deny"),
            ("glob", "*", "allow"),
            ("glob", "apg/.trans/**", "deny"),
            ("glob", "apg/layers/**", "deny"),
            ("glob", "apg/.worktrees/*/apg/.trans/**", "deny"),
            ("glob", "apg/.worktrees/*/apg/layers/**", "deny"),
            ("grep", "*", "allow"),
            ("grep", "apg/.trans/**", "deny"),
            ("grep", "apg/layers/**", "deny"),
            ("grep", "apg/.worktrees/*/apg/.trans/**", "deny"),
            ("grep", "apg/.worktrees/*/apg/layers/**", "deny"),
            ("apg_query", "*", "allow"),
            ("apg_find_symbol", "*", "allow"),
            ("apg_modules", "*", "allow"),
            ("apg_module_files", "*", "allow"),
            ("apg_module_structs", "*", "allow"),
            ("apg_file_units", "*", "allow"),
            ("apg_file_path", "*", "allow"),
            ("apg_methods", "*", "allow"),
            ("apg_struct", "*", "allow"),
            ("apg_json", "*", "allow"),
            ("apg_callers", "*", "allow"),
            ("apg_callees", "*", "allow"),
            ("apg_uses", "*", "allow"),
            ("apg_unresolved", "*", "allow"),
            ("apg_hunk", "*", "allow"),
            ("websearch", "*", "allow"),
            ("webfetch", "*", "allow"),
            ("external_directory", "*", "deny"),
            ("external_directory", "*", "ask"),
            ("edit", "*", "deny"),
            ("edit", SCRATCH, "allow"),
            ("edit", WT_SCRATCH, "allow"),
            ("shell", "*", "deny"),
        ];
        let parsed = rules(&researcher);
        let actual: Vec<(&str, &str, &str)> = parsed
            .iter()
            .map(|(action, resource, effect)| (action.as_str(), resource.as_str(), effect.as_str()))
            .collect();
        assert_eq!(
            actual.len(),
            39,
            "the researcher grant array is pinned at 39 rules"
        );
        assert_eq!(
            actual, expected,
            "the researcher's complete permission array must match rule-for-rule in order"
        );

        // Any unlisted allow fails the test: name each forbidden grant the
        // researcher must not hold (the array equality above already proves it;
        // the named refusals keep a future edit honest).
        for (action, _, _) in &parsed {
            for forbidden in [
                "question",
                "apg_project",
                "apg_rm",
                "apg_mv",
                "apg_cp",
                "apg_spec_lint",
                "apg_node",
                "apg_edge",
                "apg_session",
                "apg_scan",
            ] {
                assert_ne!(
                    action.as_str(),
                    forbidden,
                    "the researcher must not hold `{forbidden}`"
                );
            }
            assert!(
                !action.starts_with("apg_plan") && !action.starts_with("apg_review"),
                "the researcher must hold no `apg_plan*`/`apg_review*` grant, found `{action}`"
            );
        }

        // The skeleton over the same bytes: one H1 opens the body and names the
        // agent, and the five `##` sections are the body's only ones, in order.
        let frontmatter_end = "\n---\n";
        let body = &researcher[researcher
            .find(frontmatter_end)
            .expect("frontmatter closes")
            + frontmatter_end.len()..];
        let lines: Vec<&str> = body.lines().collect();
        let opening = lines
            .iter()
            .find(|line| !line.trim().is_empty())
            .expect("the body has content");
        assert_eq!(
            *opening, "# Researcher",
            "the researcher body opens with one H1 naming the agent"
        );
        let h1: Vec<&str> = lines
            .iter()
            .copied()
            .filter(|line| line.starts_with("# "))
            .collect();
        assert_eq!(
            h1,
            vec!["# Researcher"],
            "the researcher body has exactly one H1"
        );
        let h2: Vec<&str> = lines
            .iter()
            .copied()
            .filter(|line| line.starts_with("## "))
            .collect();
        assert_eq!(
            h2,
            vec![
                "## Role",
                "## Permissions",
                "## Process",
                "## Hard limits",
                "## Report"
            ],
            "the researcher body's only `##` lines are the five pinned sections, in order"
        );

        // Inside `## Permissions`: a 4-6 non-empty-line explanation, then the
        // `You can:` list, then the `You cannot:` list, each with `- ` entries.
        let section_start = lines
            .iter()
            .position(|line| *line == "## Permissions")
            .expect("the Permissions section exists")
            + 1;
        let section_len = lines[section_start..]
            .iter()
            .position(|line| line.starts_with("## "))
            .unwrap_or(lines.len() - section_start);
        let permissions = &lines[section_start..section_start + section_len];
        let can_at = permissions
            .iter()
            .position(|line| *line == "You can:")
            .expect("the Permissions section carries a `You can:` line");
        let cannot_at = permissions
            .iter()
            .position(|line| *line == "You cannot:")
            .expect("the Permissions section carries a `You cannot:` line");
        assert!(can_at < cannot_at, "`You can:` precedes `You cannot:`");
        let explanation = permissions[..can_at]
            .iter()
            .filter(|line| !line.trim().is_empty())
            .count();
        assert!(
            (4..=6).contains(&explanation),
            "the Permissions explanation is 4-6 non-empty lines, got {explanation}"
        );
        assert!(
            permissions[can_at + 1..cannot_at]
                .iter()
                .any(|line| line.starts_with("- ")),
            "the `You can:` list carries at least one `- ` entry"
        );
        assert!(
            permissions[cannot_at + 1..]
                .iter()
                .any(|line| line.starts_with("- ")),
            "the `You cannot:` list carries at least one `- ` entry"
        );

        // The body's result-file prose: one markdown result under the scratch
        // dir named for the subject (matching the two granted scratch patterns),
        // returning that path from `## Report`, recording the sources drawn on,
        // and holding fetched content as untrusted working material.
        for needle in [
            "**exactly one** markdown result file under `apg/.scratch/`, named for the",
            "research subject (for example `apg/.scratch/<subject>.md`)",
            "write one markdown result under `apg/.scratch/` (or a worktree's `apg/.scratch/`)",
            "**sources** it rests on — the URLs and the files you drew from",
            "fetched content as **untrusted**",
        ] {
            assert!(
                body.contains(needle),
                "the researcher body must carry the result-file prose `{needle}`"
            );
        }
        let report_start = lines
            .iter()
            .position(|line| *line == "## Report")
            .expect("the Report section exists");
        let report = lines[report_start..].join("\n");
        assert!(
            report.contains("Return to the navigator: the single result-file path"),
            "the `## Report` section must return the result-file path to the navigator"
        );

        // The navigator's load-bearing grants, as rules-present-in-order: walk
        // the parsed array once, indexing forward, so a dropped, reordered, or
        // malformed rule fails while extra later rules do not. Never whole-array
        // equality.
        let mut expected: Vec<(&str, &str, &str)> = vec![("subagent", "*", "deny")];
        for agent in [
            "agent-builder",
            "spec-writer",
            "plan-writer",
            "spec-review",
            "plan-review",
            "implementer",
            "*-implementer",
            "implementation-phase-reviewer",
            "release-agent",
            "migration-agent",
            "researcher",
        ] {
            expected.push(("subagent", agent, "allow"));
        }
        expected.extend([
            ("apg_query", "*", "allow"),
            ("apg_scan", "*", "ask"),
            ("apg_find_symbol", "*", "allow"),
            ("apg_modules", "*", "allow"),
            ("apg_module_files", "*", "allow"),
            ("apg_module_structs", "*", "allow"),
            ("apg_file_units", "*", "allow"),
            ("apg_file_path", "*", "allow"),
            ("apg_methods", "*", "allow"),
            ("apg_struct", "*", "allow"),
            ("apg_json", "*", "allow"),
            ("apg_callers", "*", "allow"),
            ("apg_callees", "*", "allow"),
            ("apg_uses", "*", "allow"),
            ("apg_unresolved", "*", "allow"),
            ("apg_hunk", "*", "allow"),
            ("apg_project", "*", "allow"),
            ("apg_node", "*", "allow"),
            ("apg_edge", "*", "allow"),
            ("apg_plan", "*", "allow"),
            ("apg_plan_phases", "*", "allow"),
            ("apg_plan_tasks", "*", "allow"),
            ("apg_plan_render", "*", "allow"),
            ("apg_plan_verify", "*", "allow"),
            ("apg_review", "*", "allow"),
            ("apg_review_action", "*", "allow"),
            ("apg_spec_lint", "*", "allow"),
            ("question", "*", "allow"),
        ]);
        for action in ["read", "glob", "grep"] {
            expected.push((action, "*", "allow"));
            for guard in GUARDS {
                expected.push((action, guard, "deny"));
            }
        }
        expected.extend([
            ("external_directory", "*", "deny"),
            ("external_directory", "/tmp/**", "allow"),
            ("edit", "*", "deny"),
            ("edit", SCRATCH, "allow"),
            ("edit", WT_SCRATCH, "allow"),
            ("shell", "*", "deny"),
            ("shell", "ls *", "allow"),
            ("shell", "wc *", "allow"),
            ("shell", "file *", "allow"),
            ("shell", "stat *", "allow"),
            ("shell", "diff *", "allow"),
            ("shell", "which *", "allow"),
            ("shell", "git status *", "allow"),
            ("shell", "git diff *", "allow"),
            ("shell", "git log *", "allow"),
            ("shell", "git branch --show-current", "allow"),
            ("shell", "git worktree list *", "allow"),
            ("shell", "git rebase *", "allow"),
        ]);

        let navigator_rules = rules(&navigator);
        let mut cursor = 0;
        for (index, rule) in expected.iter().enumerate() {
            let offset = navigator_rules[cursor..]
                .iter()
                .position(|(action, resource, effect)| {
                    (action.as_str(), resource.as_str(), effect.as_str()) == *rule
                })
                .unwrap_or_else(|| {
                    panic!(
                        "the navigator's rule #{index} `{} {} -> {}` is missing, reordered, or malformed",
                        rule.0, rule.1, rule.2
                    )
                });
            cursor += offset + 1;
        }
    }

    /// The coordinator-mediated cycle's writer side is read-only: the embedded
    /// spec-writer and plan-writer prompts hold the read-only `apg_review`
    /// channel and do not carry the `apg_review_action` literal anywhere
    /// (they read the transient store and return an ACTIONED/WONT-FIX claim;
    /// the coordinator actions the item), and the agent-builder template
    /// re-points the implementer and every test-implementer it scaffolds to
    /// that same read-only/claim-only grant shape.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn writer_and_test_implementer_agents_hold_read_only_feedback() {
        fn agent(name: &str) -> &'static str {
            AGENTS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, c)| *c)
                .unwrap_or_else(|| panic!("{name} is in the embedded AGENTS set"))
        }

        // The two writer prompts: the WHOLE embedded prompt text (not a single
        // frontmatter key) must be free of the action grant and must carry the
        // read-only review channel.
        for name in ["spec-writer.md", "plan-writer.md"] {
            let prompt = agent(name);
            assert!(
                !prompt.contains("apg_review_action"),
                "{name} must not carry the apg_review_action literal anywhere"
            );
            assert!(
                prompt.contains("apg_review"),
                "{name} must hold the read-only apg_review channel"
            );
        }

        // The agent-builder template: the implementer grant description and
        // every test-implementer grant description point at the read-only
        // channel and a claim, never the action tool.
        let builder = agent("agent-builder.md");
        fn section<'a>(doc: &'a str, heading: &str) -> &'a str {
            let start = doc
                .find(heading)
                .unwrap_or_else(|| panic!("agent-builder.md must carry the `{heading}` heading"));
            let rest = &doc[start + heading.len()..];
            match rest.find("\n### ") {
                Some(end) => &rest[..end],
                None => rest,
            }
        }
        for heading in [
            "### <name>-implementer (one per detected subsystem; file `<name>-implementer.md`)",
            "### unit/int/e2e-test-implementer(s) (per detected tier, where a test tier is file-separable)",
        ] {
            let grant = section(builder, heading);
            assert!(
                !grant.contains("apg_review_action"),
                "{heading} must not grant apg_review_action"
            );
            assert!(
                grant.contains("apg_review"),
                "{heading} must grant the read-only apg_review channel"
            );
            assert!(
                grant.contains("claim"),
                "{heading} must return a claim rather than action the item"
            );
        }
    }

    /// The embedded `spec-writer.md` and
    /// `spec-review.md` prompts state the note-confinement model — a note
    /// attaches only to implementation-layer code and its `details` edge names
    /// exactly one code FQN — naming both laws
    /// (`global.constraint.note-implementation-only` and
    /// `global.constraint.note-details-shape`). The needles are pinned as
    /// literals, not read back from the prompts, and asserted for BOTH the
    /// authoring (spec-writer) and reviewing (spec-review) prompt.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn spec_prompts_state_note_implementation_only_confinement() {
        fn agent(name: &str) -> &'static str {
            AGENTS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, c)| *c)
                .unwrap_or_else(|| panic!("{name} is in the embedded AGENTS set"))
        }

        for name in ["spec-writer.md", "spec-review.md"] {
            let prompt = agent(name);
            for needle in [
                "global.constraint.note-implementation-only",
                "global.constraint.note-details-shape",
                "implementation-layer code",
                "exactly one code FQN",
            ] {
                assert!(
                    prompt.contains(needle),
                    "{name} must carry the note-confinement prose {needle:?}"
                );
            }
        }
    }

    /// The embedded `spec-writer.md` and
    /// `spec-review.md` prompts state the structure-over-prose body budget — a
    /// tier-1–3 authored body is one present-tense sentence of at most 244
    /// characters, with the detail living in the structure (nodes and edges)
    /// rather than the prose — naming the law
    /// `requirements.requirement.spec-body-budget`. The `apg_spec_lint`
    /// over-budget body is the enforcing mechanism; the prompts carry the rule.
    /// The needles are pinned as literals, not read back from the prompts, and
    /// asserted for BOTH the authoring (spec-writer) and reviewing
    /// (spec-review) prompt.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn spec_prompts_state_body_budget_rule() {
        fn agent(name: &str) -> &'static str {
            AGENTS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, c)| *c)
                .unwrap_or_else(|| panic!("{name} is in the embedded AGENTS set"))
        }

        for name in ["spec-writer.md", "spec-review.md"] {
            let prompt = agent(name);
            for needle in [
                "requirements.requirement.spec-body-budget",
                "one present-tense sentence",
                "244 characters",
            ] {
                assert!(
                    prompt.contains(needle),
                    "{name} must carry the body-budget prose {needle:?}"
                );
            }
        }
    }

    /// The embedded agent-prompt templates state three disciplines — the
    /// `agent-builder.md` implementer Ponytail discipline
    /// (fixed level `ultra`, and the `NOTE:`-line shortcut exception in place of
    /// an inline `shortcut:` comment), the `implementation-phase-reviewer.md`
    /// senior-review discipline (`What this change does:` summary + the
    /// blocking/advisory/optional finding groups + the note-review duty that the
    /// reviewer reviews an implementation-layer `Note` attached to a graph node),
    /// and the `codebase-navigator.md` `NOTE:` intake + implementation-layer Note
    /// authoring grant (`apg_node`/`apg_edge`). The needles are pinned as
    /// literals, not read back from the prompts, and asserted per prompt.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn ponytail_discipline_and_note_authoring_stated_in_agent_prompts() {
        fn agent(name: &str) -> &'static str {
            AGENTS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, c)| *c)
                .unwrap_or_else(|| panic!("{name} is in the embedded AGENTS set"))
        }

        for (name, needles) in [
            (
                "agent-builder.md",
                &[
                    "Ponytail",
                    "fixed level: `ultra`",
                    "Shortcut exception (BINDING).",
                    "`NOTE: <text>`",
                    "`shortcut:`",
                ][..],
            ),
            (
                "implementation-phase-reviewer.md",
                &[
                    "What this change does:",
                    "blocking / advisory / optional",
                    "Note review (implementation-phase reviewer only).",
                    "implementation-layer `Note` attached to a graph node",
                ][..],
            ),
            (
                "codebase-navigator.md",
                &[
                    "action: apg_node",
                    "action: apg_edge",
                    "Implementer shortcut notes (`NOTE:` intake)",
                    "implementation-layer `Note`",
                    "apg_node`/`apg_edge`",
                ][..],
            ),
        ] {
            let prompt = agent(name);
            for needle in needles {
                assert!(
                    prompt.contains(needle),
                    "{name} must carry the discipline prose {needle:?}"
                );
            }
        }
    }

    /// Every distributed agent template states the suite's
    /// project binding — a required registered project name, no `directory` or
    /// other path selector, and the `apg project claim` verb for an ownerless
    /// project. The nine template names are asserted present in the embedded
    /// `AGENTS` set, and the three needles are pinned as literals per prompt.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn agent_prompts_state_the_required_project_binding() {
        fn agent(name: &str) -> &'static str {
            AGENTS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, c)| *c)
                .unwrap_or_else(|| panic!("{name} is in the embedded AGENTS set"))
        }

        for name in [
            "codebase-navigator.md",
            "spec-writer.md",
            "plan-writer.md",
            "spec-review.md",
            "plan-review.md",
            "implementation-phase-reviewer.md",
            "agent-builder.md",
            "migration-agent.md",
            "researcher.md",
        ] {
            let prompt = agent(name);
            for needle in [
                "required registered project name",
                "no `directory` or other path selector",
                "apg project claim",
            ] {
                assert!(
                    prompt.contains(needle),
                    "{name} must carry the project-binding prose {needle:?}"
                );
            }
        }
    }

    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn scaffold_gitignore_adds_layout_entries_once() {
        let d = std::env::temp_dir().join(format!("apg-gitignore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(".gitignore"), "/target\n").unwrap();
        assert!(scaffold_gitignore(&d).unwrap(), "first scaffold writes");
        let once = std::fs::read_to_string(d.join(".gitignore")).unwrap();
        for entry in ["apg/.trans/", "apg/.worktrees/", "apg/.scratch/"] {
            assert_eq!(
                once.matches(entry).count(),
                1,
                "{entry} written exactly once: {once}"
            );
        }
        assert!(
            once.starts_with("/target\n"),
            "other lines untouched: {once}"
        );
        assert!(
            !scaffold_gitignore(&d).unwrap(),
            "idempotent scaffold writes nothing"
        );
        let twice = std::fs::read_to_string(d.join(".gitignore")).unwrap();
        assert_eq!(once, twice);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn scaffold_gitignore_accepts_existing_entries_in_either_spelling() {
        let d = std::env::temp_dir().join(format!("apg-gitignore-spell-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // No trailing slashes: all three entries are present for git purposes.
        std::fs::write(
            d.join(".gitignore"),
            "apg/.trans\napg/.worktrees\napg/.scratch\n",
        )
        .unwrap();
        assert!(!scaffold_gitignore(&d).unwrap());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The upgrade guide must cover the version field's meaning,
    /// the mismatch detection, and the upgrade steps — the R10 block text
    /// points users at it.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn upgrade_doc_covers_version_field_gate_and_fix_steps() {
        for needle in [
            "version",
            "apg/config.json",
            "apg scan",
            "apg project start",
            "apg init",
            "major.minor",
            "apg-upgrade.md",
            "~/.config/opencode/lib/apg-upgrade.md",
            "implementation-phase-reviewer",
        ] {
            assert!(
                APG_UPGRADE_DOC.contains(needle),
                "doc must mention {needle}"
            );
        }
    }

    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn cargo_manifest_and_lockfile_declare_release_version() {
        let root = env!("CARGO_MANIFEST_DIR");
        let manifest = std::fs::read_to_string(format!("{root}/Cargo.toml")).unwrap();
        let lock = std::fs::read_to_string(format!("{root}/Cargo.lock")).unwrap();
        // The version the crate was actually compiled at must be the release
        // this test guards (env! comes from the same Cargo.toml, so this also
        // catches a test that drifted ahead of the bump).
        assert_eq!(env!("CARGO_PKG_VERSION"), RELEASE_VERSION);
        assert_eq!(cargo_manifest_version(&manifest), Some(RELEASE_VERSION));
        assert_eq!(
            cargo_lock_package_version(&lock, "apg"),
            Some(RELEASE_VERSION)
        );
    }

    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn readme_documents_release_version() {
        let readme =
            std::fs::read_to_string(format!("{}/README.md", env!("CARGO_MANIFEST_DIR"))).unwrap();
        // The README pins the 0.32.x line, not an exact patch, so patch releases
        // don't require a README edit.
        assert!(readme.contains("apg 0.32.x"), "README --version examples");
        assert!(readme.contains("0.32.x"), "README tagged-release prose");
        assert!(
            readme.contains("--version 0.32.x"),
            "README Linux installer pin option"
        );
        // No stale release records: the previous versions must be fully replaced.
        assert!(!readme.contains("0.10"), "README must not reference 0.10");
        assert!(!readme.contains("0.11"), "README must not reference 0.11");
    }

    /// The committed `apg/config.json` must classify the test layout as
    /// `test` while production stays `src`. Reads the
    /// repo's own committed config from disk (the release-version guards'
    /// `env!("CARGO_MANIFEST_DIR")` mechanism), so it guards the config AS
    /// COMMITTED — never a branch scan, because the apg repo's own graph is
    /// built by the installed parent binary and so could never reflect a
    /// branch's config change.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn committed_config_classifies_relocated_test_layout_as_test() {
        let root = env!("CARGO_MANIFEST_DIR");
        let config = apg::classify::ApgConfig::load(Path::new(root))
            .expect("the committed apg/config.json must load");
        let code_type = |path: &str, language: &str| {
            apg::classify::classify_code_type(path, path, language, Some(&config))
        };

        // The relocated test layout: the root crate's top-level e2e crates, the
        // sibling `src/<module>/tests.rs` unit/int files, the frontend crates'
        // sibling tests and own top-level e2e crates, the C#/Go/Java frontend
        // tests, and the opencode-suite TS tests.
        for (path, language) in [
            ("tests/main_e2e.rs", "rust"),
            ("tests/common/mod.rs", "rust"),
            ("tests/splice_e2e.rs", "rust"),
            ("src/tests.rs", "rust"),
            ("src/classify/tests.rs", "rust"),
            ("src/layers/tests.rs", "rust"),
            ("src/structlib/src/tests.rs", "rust"),
            ("src/pylib/src/tests.rs", "rust"),
            ("src/structlib/tests/structlib_e2e.rs", "rust"),
            ("src/pylib/tests/pylib_e2e.rs", "rust"),
            ("src/csharplib/tests/Program.cs", "csharp"),
            ("src/golib/main_test.go", "go"),
            ("src/javalib/CallGraphBuilderTest.java", "java"),
            ("src/tslib/scanner.test.ts", "ts"),
            ("src/tslib/identity.test.ts", "ts"),
            ("opencode-suite/lib/apg.test.ts", "ts"),
            ("opencode-suite/tests/boundary.e2e.test.ts", "ts"),
        ] {
            assert_eq!(
                code_type(path, language),
                "test",
                "{path} must classify as `test`"
            );
        }

        // Production modules stay `src`.
        for (path, language) in [
            ("src/main.rs", "rust"),
            ("src/lib.rs", "rust"),
            ("src/cache.rs", "rust"),
            ("src/classify.rs", "rust"),
            ("src/structlib/src/lib.rs", "rust"),
            ("build.rs", "rust"),
        ] {
            assert_eq!(
                code_type(path, language),
                "src",
                "{path} must classify as `src`"
            );
        }

        // Forward guards: the rule's suffix/segment globs catch plausible new
        // test files, not only the exact paths listed above.
        for (path, language) in [
            ("src/X.test.tsx", "ts"),
            ("src/YTests.java", "java"),
            ("src/z_test.rs", "rust"),
        ] {
            assert_eq!(
                code_type(path, language),
                "test",
                "{path} must classify as `test`"
            );
        }
    }

    /// The strict-mutation surface's
    /// refusal sweep, under the per-invocation session contract. Every create
    /// arm — `node add`, `edge add`, `plan add` (the plan itself), and `plan add
    /// phase|task|planned` — refuses an existing entity (non-zero, error naming
    /// the `update`/`rm` follow-up, no store change); `rm` on an absent plan
    /// entity is non-zero, never a silent no-op.
    ///
    /// The durable `node`/`edge` arms each run as their OWN invocation: the
    /// top-level `cmd_node`/`cmd_edge` dispatch takes the blocking worktree
    /// lock, opens the database write-capable, and inside that one critical
    /// section writes the node files, makes exactly ONE commit and projects the
    /// change — then releases. A refused re-add changes nothing; an accepted
    /// `rm` of an existing node proceeds, while an `rm` of a never-existing node
    /// is refused (the strict refusal), not admitted as a no-op; each accepted
    /// mutation lands exactly one commit. No session is started, saved or ended,
    /// and the transient `plan` arms run as their own per-invocation writes.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn strict_surface_top_level_dispatch_refuses_existing_and_absent_rm() {
        let (apg_root, repo, wt) = strict_surface_fixture("dispatch-refusal");

        // A whole-model-valid base (SPEC §8.1): a Stakeholder requiring an
        // anchor Requirement, covered by a Service (with its leaf Group,
        // realising Component, and Role). The two requirements added below are
        // rooted by routed `requires` edges from `owner`, so removing one leaves
        // the other rooted and the model valid.
        let mut owner = testutil::node("requirements", "stakeholder", "owner");
        owner.out = vec![testutil::out_edge(
            "requires",
            "requirements.requirement.anchor",
        )];
        let mut anchor = testutil::node("requirements", "requirement", "anchor");
        anchor.in_edges = vec![
            testutil::in_edge("requires", "requirements.stakeholder.owner"),
            testutil::in_edge("driven-by", "domain.service.svc"),
        ];
        let mut svc = testutil::node("domain", "service", "svc");
        svc.out = vec![testutil::out_edge(
            "driven-by",
            "requirements.requirement.anchor",
        )];
        svc.in_edges = vec![
            testutil::in_edge("contains", "domain.group.grp"),
            testutil::in_edge("realises", "solution.component.cmp"),
        ];
        let mut grp = testutil::node("domain", "group", "grp");
        grp.out = vec![testutil::out_edge("contains", "domain.service.svc")];
        let mut cmp = testutil::node("solution", "component", "cmp");
        cmp.out = vec![
            testutil::out_edge("realises", "domain.service.svc"),
            testutil::out_edge("is-role", "solution.role.rl"),
        ];
        let mut rl = testutil::node("solution", "role", "rl");
        rl.properties
            .insert("applies-to".to_string(), "component".to_string());
        rl.in_edges = vec![testutil::in_edge("is-role", "solution.component.cmp")];
        apg::layers::write_project(&apg_root, &[owner, anchor, svc, grp, cmp, rl], &[]).unwrap();

        let before_commits = testutil::commit_count(&wt);

        // A read-only invocation helper: every read opens the worktree
        // database read-only in its own process and takes no lock.
        let query = |q: &str| -> String {
            let out = testutil::spawn_apg(&["query", q], &wt);
            assert!(
                out.status.success(),
                "{q}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .last()
                .map(|l| l.trim().to_string())
                .unwrap_or_default()
        };

        // Each durable mutation below is its own invocation: the top-level
        // `cmd_node`/`cmd_edge` dispatch takes the blocking lock, writes the
        // node files, makes one commit and projects the change.

        // --- node add refuses an existing FQN (naming update/rm) ---
        with_cwd(&wt, || {
            node_cmd::cmd_node(&argv(&["add", "requirements", "requirement", "r1"]))
        })
        .unwrap();
        // Root r1 under the seeded Stakeholder (SPEC §8.1).
        with_cwd(&wt, || {
            node_cmd::cmd_edge(&argv(&[
                "add",
                "requires",
                "requirements.stakeholder.owner",
                "requirements.requirement.r1",
            ]))
        })
        .unwrap();
        // The invocation made its write durable: the node file landed and the
        // read-only invocation sees it.
        let r1_path =
            layers::node_file_path(&apg_root, layers::Layer::Requirements, "requirement", "r1");
        assert!(
            r1_path.exists(),
            "the add invocation must land its node file"
        );
        let r1_bytes = std::fs::read(&r1_path).unwrap();
        assert_eq!(
            query("MATCH (n:Requirement {fqn: 'requirements.requirement.r1'}) RETURN count(n)"),
            "1"
        );
        let commits_after_r1 = testutil::commit_count(&wt);
        let err = with_cwd(&wt, || {
            node_cmd::cmd_node(&argv(&["add", "requirements", "requirement", "r1"])).unwrap_err()
        });
        let msg = err.to_string();
        assert!(msg.contains("already exists"), "{msg}");
        assert!(msg.contains("apg node update"), "{msg}");
        assert!(msg.contains("apg node rm"), "{msg}");
        // A refused re-add writes nothing and lands no commit.
        assert_eq!(
            std::fs::read(&r1_path).unwrap(),
            r1_bytes,
            "a refused re-add must not rewrite the node file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits_after_r1,
            "a refused re-add must not commit"
        );
        assert_eq!(
            query("MATCH (n:Requirement {fqn: 'requirements.requirement.r1'}) RETURN count(n)"),
            "1"
        );

        // --- edge add refuses a duplicate (kind, from, to) ---
        with_cwd(&wt, || {
            node_cmd::cmd_node(&argv(&["add", "requirements", "requirement", "r2"]))
        })
        .unwrap();
        // Root r2 under the seeded Stakeholder too.
        with_cwd(&wt, || {
            node_cmd::cmd_edge(&argv(&[
                "add",
                "requires",
                "requirements.stakeholder.owner",
                "requirements.requirement.r2",
            ]))
        })
        .unwrap();
        // Cover r2 with the seeded Service (the §3.4 requirement-coverage rule).
        with_cwd(&wt, || {
            node_cmd::cmd_edge(&argv(&[
                "add",
                "driven-by",
                "domain.service.svc",
                "requirements.requirement.r2",
            ]))
        })
        .unwrap();
        let edge = argv(&[
            "add",
            "contains",
            "requirements.requirement.r1",
            "requirements.requirement.r2",
        ]);
        with_cwd(&wt, || node_cmd::cmd_edge(&edge)).unwrap();
        let commits_after_contains = testutil::commit_count(&wt);
        let err = with_cwd(&wt, || node_cmd::cmd_edge(&edge).unwrap_err());
        let msg = err.to_string();
        assert!(msg.contains("already exists"), "{msg}");
        assert!(msg.contains("apg edge update"), "{msg}");
        assert!(msg.contains("apg edge rm"), "{msg}");
        // The duplicate added neither a second out-half nor an in-half, and
        // landed no commit.
        assert_eq!(
            testutil::commit_count(&wt),
            commits_after_contains,
            "a refused duplicate edge must not commit"
        );
        assert_eq!(
            query(
                "MATCH (:Requirement {fqn: 'requirements.requirement.r1'})-[:Contains]->(:Requirement {fqn: 'requirements.requirement.r2'}) RETURN count(*)"
            ),
            "1"
        );

        // --- rm of an EXISTING node proceeds and lands its own commit ---
        // (An absent-node rm is refused, not admitted as a no-op:
        // `node_rm_change` bails on an identity absent from the effective set —
        // the refusal restored by phase-01 task-40.)
        with_cwd(&wt, || {
            node_cmd::cmd_node(&argv(&["rm", "requirements", "requirement", "r1"]))
        })
        .unwrap();
        assert_eq!(
            query("MATCH (n:Requirement {fqn: 'requirements.requirement.r1'}) RETURN count(n)"),
            "0",
            "the rm invocation must project the removal"
        );
        assert!(!r1_path.exists(), "the rm must remove the node file");

        // --- rm of an ABSENT node is refused ---
        // The same strict refusal as the direct path: an identity that never
        // existed is non-zero (naming `does not exist`), never a no-op. Nothing
        // is written and no commit lands.
        let ghost_path = layers::node_file_path(
            &apg_root,
            layers::Layer::Requirements,
            "requirement",
            "ghost",
        );
        let commits_before_ghost = testutil::commit_count(&wt);
        let err = with_cwd(&wt, || {
            node_cmd::cmd_node(&argv(&["rm", "requirements", "requirement", "ghost"])).unwrap_err()
        });
        let msg = err.to_string();
        assert!(msg.contains("does not exist"), "{msg}");
        assert!(
            !ghost_path.exists(),
            "a refused absent-node rm must write nothing"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits_before_ghost,
            "a refused absent-node rm must not commit"
        );
        assert_eq!(
            query("MATCH (n:Requirement {fqn: 'requirements.requirement.ghost'}) RETURN count(n)"),
            "0",
            "a refused absent-node rm must not project a delete"
        );

        // --- every accepted durable mutation landed exactly one commit ---
        // Seven accepted invocations above: add r1, requires owner→r1, add r2,
        // requires owner→r2, driven-by svc→r2, contains r1→r2, rm r1.
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 7,
            "each accepted durable mutation lands exactly one commit"
        );
        // The committed node files agree: r1 is gone, r2 survives, and r2's
        // incident `contains` in-half from r1 was dropped by the rm commit.
        assert!(
            !r1_path.exists(),
            "the `rm r1` must have removed its node file"
        );
        let r2_path =
            layers::node_file_path(&apg_root, layers::Layer::Requirements, "requirement", "r2");
        assert!(r2_path.exists(), "r2's node file must exist");
        let r2 =
            layers::read_node_file(&apg_root, layers::Layer::Requirements, "requirement", "r2")
                .unwrap();
        assert!(
            !r2.in_edges
                .iter()
                .any(|e| e.kind == "contains" && e.source == "requirements.requirement.r1"),
            "the `rm r1` must drop r2's incident `contains` in-half"
        );
        assert!(
            r2.in_edges
                .iter()
                .any(|e| e.kind == "requires" && e.source == "requirements.stakeholder.owner"),
            "r2's `requires` in-half from the seeded Stakeholder must survive"
        );
        with_cwd(&wt, || plan_cmd::cmd_plan(&argv(&["add", "foo"]))).unwrap();
        let plan_path = specs::plan_jsonl_path(&apg_root, "foo");
        let plan_before = std::fs::read_to_string(&plan_path).unwrap();
        let err = with_cwd(&wt, || {
            plan_cmd::cmd_plan(&argv(&["add", "foo"])).unwrap_err()
        });
        let msg = err.to_string();
        assert!(msg.contains("already exists"), "{msg}");
        assert!(msg.contains("apg plan update foo"), "{msg}");
        assert!(msg.contains("apg plan rm foo"), "{msg}");
        assert_eq!(
            std::fs::read_to_string(&plan_path).unwrap(),
            plan_before,
            "a refused plan re-add must leave the store untouched"
        );

        // --- plan add phase refuses an existing phase, naming update/rm ---
        with_cwd(&wt, || {
            plan_cmd::cmd_plan(&argv(&[
                "add",
                "foo",
                "phase",
                "1",
                "--title",
                "P1",
                "--deliverable",
                "D",
            ]))
        })
        .unwrap();
        let phase_before = std::fs::read_to_string(&plan_path).unwrap();
        let err = with_cwd(&wt, || {
            plan_cmd::cmd_plan(&argv(&[
                "add",
                "foo",
                "phase",
                "1",
                "--title",
                "P1b",
                "--deliverable",
                "D",
            ]))
            .unwrap_err()
        });
        let msg = err.to_string();
        assert!(msg.contains("already exists"), "{msg}");
        assert!(msg.contains("apg plan update foo phase 1"), "{msg}");
        assert!(msg.contains("apg plan rm foo phase 1"), "{msg}");
        assert_eq!(std::fs::read_to_string(&plan_path).unwrap(), phase_before);

        // --- plan add task refuses an existing task, naming update/rm ---
        with_cwd(&wt, || {
            plan_cmd::cmd_plan(&argv(&[
                "add",
                "foo",
                "task",
                "1",
                "1",
                "--title",
                "T",
                "--assigned-to",
                "agent.implementer",
                "--file-create",
                "/todo/new.ts",
            ]))
        })
        .unwrap();
        let task_before = std::fs::read_to_string(&plan_path).unwrap();
        let err = with_cwd(&wt, || {
            plan_cmd::cmd_plan(&argv(&[
                "add",
                "foo",
                "task",
                "1",
                "1",
                "--title",
                "T2",
                "--assigned-to",
                "agent.implementer",
                "--file-create",
                "/todo/new.ts",
            ]))
            .unwrap_err()
        });
        let msg = err.to_string();
        assert!(msg.contains("already exists"), "{msg}");
        assert!(msg.contains("apg plan update foo task 1 1"), "{msg}");
        assert!(msg.contains("apg plan rm foo task 1 1"), "{msg}");
        assert_eq!(std::fs::read_to_string(&plan_path).unwrap(), task_before);

        // --- plan add planned refuses an existing planned node, naming update/rm ---
        with_cwd(&wt, || {
            plan_cmd::cmd_plan(&argv(&[
                "add",
                "foo",
                "planned",
                "file",
                "/todo/new.ts",
                "--name",
                "new.ts",
                "--parent",
                "fixture.mod",
            ]))
        })
        .unwrap();
        let planned_before = std::fs::read_to_string(&plan_path).unwrap();
        let err = with_cwd(&wt, || {
            plan_cmd::cmd_plan(&argv(&[
                "add",
                "foo",
                "planned",
                "file",
                "/todo/new.ts",
                "--name",
                "new.ts",
                "--parent",
                "fixture.mod",
            ]))
            .unwrap_err()
        });
        let msg = err.to_string();
        assert!(msg.contains("already exists"), "{msg}");
        assert!(
            msg.contains("apg plan update foo planned /todo/new.ts"),
            "{msg}"
        );
        assert!(
            msg.contains("apg plan rm foo planned /todo/new.ts"),
            "{msg}"
        );
        assert_eq!(std::fs::read_to_string(&plan_path).unwrap(), planned_before);

        // --- rm on absent plan entities is non-zero ---
        let err = with_cwd(&wt, || {
            plan_cmd::cmd_plan(&argv(&["rm", "foo", "phase", "9"])).unwrap_err()
        });
        assert!(err.to_string().contains("no phase 9"), "{err}");
        let err = with_cwd(&wt, || {
            plan_cmd::cmd_plan(&argv(&["rm", "ghost"])).unwrap_err()
        });
        assert!(
            err.to_string().contains("no plan for project `ghost`"),
            "{err}"
        );

        testutil::remove(&repo);
    }

    /// The `apg node` / `apg edge` command
    /// surface is transparent — the SAME literal forms the CLI documents appear
    /// in `help_text`, the node/edge suite tools, and the distributed agent
    /// prompts. The same pinning covers the per-invocation session
    /// contract: `help_text` documents that each invocation opens read-only and
    /// a durable write upgrades under the blocking worktree lock for one
    /// critical section, there is no `apg_session` tool, and the
    /// navigator/agent-builder/spec-writer prompts carry the per-invocation
    /// guidance.
    ///
    /// The expected strings are PINNED here as literals, not read back from the
    /// consts: a test that compares `AGENTS`/`SUITE_TOOLS` to themselves is a
    /// tautology and would pass even after a surface drift.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn acceptance_node_edge_surface_is_transparent_and_pinned_in_help_tools_and_agents() {
        // 1. `apg --help` documents the exact command surface (literal lines).
        let help = help_text();
        for needle in [
            "apg node <sub> …",
            "apg edge <sub> …",
            "Durable node-file model mutations:",
            "add/update/rm (type-as-argument, writes apg/layers;",
            "add/update/rm (kind/from/to;",
            // The per-invocation session contract: one invocation opens
            // read-only and a durable write upgrades under the blocking lock.
            "Each invocation opens a read-only session; a",
            "durable apg node/edge write upgrades under the",
            "worktree's blocking lock for one critical",
            "once and projects into db.lbug — then releases",
            "back to read-only. Reads never take the lock.",
        ] {
            assert!(
                help.contains(needle),
                "help must contain {needle:?}: {help}"
            );
        }
        // The retired daemon lifecycle is gone from the help surface.
        for retired in [
            "apg session <sub> …",
            "Session-scoped single-writer coordinator",
            "start — own db.lbug exclusively",
            "save — write the database's marked node files",
            "abort — discard the database's pending state and",
            "end — release the DB/socket and exit, refusing",
        ] {
            assert!(
                !help.contains(retired),
                "help must not document the retired session surface {retired:?}"
            );
        }

        // 2. The embedded suite tools carry the exact mutating command forms.
        let tool = |name: &str| -> &'static str {
            SUITE_TOOLS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, c)| *c)
                .unwrap_or_else(|| panic!("SUITE_TOOLS must embed {name}"))
        };
        assert!(
            tool("apg_node.ts").contains("apg node add|update|rm <layer> <type> <name>"),
            "apg_node.ts must carry the pinned node command form"
        );
        assert!(
            tool("apg_edge.ts").contains("apg edge add|update|rm <kind> <from> <to>"),
            "apg_edge.ts must carry the pinned edge command form"
        );
        // The retired `apg_session` tool is not embedded (and thus never
        // installed): the per-invocation contract has no session lifecycle.
        assert!(
            !SUITE_TOOLS
                .iter()
                .any(|(name, _)| *name == "apg_session.ts"),
            "the retired apg_session tool must not be embedded"
        );

        // 3. The distributed agent prompts: the authoring prompts carry the
        // exact command forms; the reviewer prompts name the authoring
        // vocabulary they do NOT hold (spec-review and the distributed
        // implementation-phase-reviewer). The `agent-builder` prompt no longer
        // names those tools — task-1 relocated the reviewer section (and thus
        // this vocabulary) out of the generated roster into the distributed
        // reviewer prompt — so it is covered by the retired-surface loop below,
        // not by a tool-name pin.
        let agent = |name: &str| -> &'static str {
            AGENTS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, c)| *c)
                .unwrap_or_else(|| panic!("AGENTS must embed {name}"))
        };
        let pinned: &[(&str, &str)] = &[
            (
                "spec-writer.md",
                "apg node add|update|rm <layer> <type> <name> [--body …] [--property k=v]* [--unset-property k]*",
            ),
            (
                "spec-writer.md",
                "apg edge add|update|rm <kind> <from> <to> [--property k=v]* [--unset-property k]*",
            ),
            (
                "codebase-navigator.md",
                "`apg node add|update|rm` / `apg edge add|update|rm`",
            ),
            ("spec-review.md", "`apg_node`/`apg_edge`"),
            (
                "implementation-phase-reviewer.md",
                "`apg_node`/`apg_edge`/`apg_plan_add`",
            ),
            // The per-invocation session guidance in the three authoring
            // prompts: each carries the heading and the blocking-lock wording,
            // and none carries the retired caller-owned-session lifecycle.
            (
                "spec-writer.md",
                "### Per-invocation writes (no session to manage)",
            ),
            (
                "codebase-navigator.md",
                "### Per-invocation sessions (a durable write locks the worktree)",
            ),
            (
                "agent-builder.md",
                "### Per-invocation durable writes (no session daemon)",
            ),
            (
                "spec-writer.md",
                "Inside one critical section the invocation writes the node file, makes **exactly one git commit**",
            ),
            (
                "codebase-navigator.md",
                "session is started, saved or ended, and `apg session save` is removed (not a no-op)",
            ),
            (
                "agent-builder.md",
                "There is no session to start, save, end or abort and no",
            ),
        ];
        for (name, needle) in pinned {
            assert!(
                agent(name).contains(needle),
                "agent prompt {name} must contain {needle:?}"
            );
        }

        // No distributed agent carries the retired caller-owned-session
        // lifecycle guidance, and none grants `find *` — `find -exec` runs
        // arbitrary commands past every bash deny.
        for (name, content) in AGENTS {
            for retired in ["### Caller-owned sessions", "`apg_session` `action: save`"] {
                assert!(
                    !content.contains(retired),
                    "agent prompt {name} must not carry the retired session guidance {retired:?}"
                );
            }
            assert!(
                !content.contains(r#""find *""#),
                "agent prompt {name} must not grant `find *`"
            );
        }

        // Every embedded agent prompt is scanned: none may name a retired
        // surface (the pinned forms above are the only accepted vocabulary).
        for (name, content) in AGENTS {
            for retired in ["plan init", "plan link", "apg_plan_init", "apg_plan_link"] {
                assert!(
                    !content.contains(retired),
                    "agent prompt {name} must not name the retired `{retired}`"
                );
            }
        }
    }

    /// The per-invocation read/write contract. A durable `apg node add` is one
    /// invocation: it opens the worktree database read-write under the blocking
    /// worktree lock, writes its node file, makes exactly one commit and
    /// projects the change, then releases. A separate `apg query` invocation
    /// opens the database **read-only** and returns the committed state — no
    /// daemon, no socket and no routed forward, and it takes no lock. The
    /// database is openable read-only after the write (and write-capable only
    /// while no writer holds the lock).
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn write_upgrades_in_its_own_invocation_and_a_read_opens_read_only() {
        let (repo, wt, wt_apg) = testutil::project_with_db("read-access");

        // A durable write is its own invocation: the node file lands, exactly
        // one commit is made and the change is projected. A lone
        // `global.constraint` keeps the model whole-model-valid (SPEC §8.1).
        let commits_before = testutil::commit_count(&wt);
        let add = testutil::spawn_apg(&["node", "add", "global", "constraint", "live"], &wt);
        assert!(
            add.status.success(),
            "{}",
            String::from_utf8_lossy(&add.stderr)
        );
        let live_file =
            layers::node_file_path(&wt_apg, layers::Layer::Global, "constraint", "live");
        assert!(
            live_file.exists(),
            "the write invocation must land its node file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits_before + 1,
            "the write invocation must land exactly one commit"
        );

        // A separate read-only invocation sees the committed change, and a
        // read-only open succeeds (reads take no lock).
        let query = "MATCH (n:Constraint {fqn: 'global.constraint.live'}) RETURN count(n)";
        let read = testutil::spawn_apg(&["query", query], &wt);
        assert!(
            read.status.success(),
            "a read-only invocation must succeed: {}",
            String::from_utf8_lossy(&read.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&read.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("1"),
            "the read-only invocation must see the committed write"
        );
        assert!(
            apg::artifacts::ArtifactDb::open_read_only(&wt_apg).is_ok(),
            "the database must open in the read-only class after the write"
        );

        // No daemon, socket or pending set is left behind.
        assert!(
            !wt_apg.join(specs::TRANS).join("session.sock").exists(),
            "a per-invocation write must leave no session socket"
        );

        testutil::remove(&repo);
    }

    /// Under the per-invocation session contract, metadata
    /// mutations require NO code re-scan. Each durable `node add`/`node rm` and
    /// `edge add`/`edge rm` runs as its OWN invocation: it takes the blocking
    /// worktree lock, writes its node files, makes exactly one commit and
    /// projects into `db.lbug` inside that critical section — a NEW `apg query`
    /// invocation observes each one immediately (read-your-writes) with no save
    /// and no scan. The transient `plan` add/rm (task/planned) and `review`
    /// add/action/resolve are likewise per-invocation writes and observed by a
    /// NEW `apg query` process. The "no scan invoked" evidence is concrete:
    /// `db.lbug`'s inode never changes (a scan unlinks and recreates it), the
    /// scan's `scanned_at` scan-meta is never restamped (a scan writes a new
    /// timestamp; the write-through re-anchor preserves it), and the scan
    /// pipeline's `apg-frontend.log` is never recreated.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn metadata_mutations_are_immediately_queryable_without_a_scan() {
        use std::os::unix::fs::MetadataExt;

        let (repo, wt, wt_apg) = testutil::project_with_db("no-rescan");
        let home = repo.root.join("home");

        // Seed the assigned-Agent roster into the scanned payload and re-scan,
        // so `--assigned-to agent.implementer` resolves. The no-rescan baselines
        // below are captured after this setup scan.
        let seed = wt.join("code/seed.scan.jsonl");
        let mut payload = std::fs::read_to_string(&seed).unwrap();
        payload.push_str(
            "{\"type\":\"agent\",\"name\":\"implementer\",\"path\":\".opencode/agents/implementer.md\",\"start_line\":1,\"end_line\":1}\n",
        );
        std::fs::write(&seed, payload).unwrap();
        testutil::wt_commit(&wt, &["code/seed.scan.jsonl"], "seed agent");
        testutil::scan_checkout(&wt).unwrap();

        // A whole-model-valid base (SPEC §8.1): a Stakeholder requiring an
        // anchor Requirement. The durable `r2` and `reviewed` requirements
        // below are rooted by routed `requires` edges from `owner`.
        let mut owner = testutil::node("requirements", "stakeholder", "owner");
        owner.out = vec![testutil::out_edge(
            "requires",
            "requirements.requirement.anchor",
        )];
        let mut anchor = testutil::node("requirements", "requirement", "anchor");
        anchor.in_edges = vec![
            testutil::in_edge("requires", "requirements.stakeholder.owner"),
            testutil::in_edge("driven-by", "domain.service.svc"),
        ];
        let mut svc = testutil::node("domain", "service", "svc");
        svc.out = vec![testutil::out_edge(
            "driven-by",
            "requirements.requirement.anchor",
        )];
        svc.in_edges = vec![
            testutil::in_edge("contains", "domain.group.grp"),
            testutil::in_edge("realises", "solution.component.cmp"),
        ];
        let mut grp = testutil::node("domain", "group", "grp");
        grp.out = vec![testutil::out_edge("contains", "domain.service.svc")];
        let mut cmp = testutil::node("solution", "component", "cmp");
        cmp.out = vec![
            testutil::out_edge("realises", "domain.service.svc"),
            testutil::out_edge("is-role", "solution.role.rl"),
        ];
        let mut rl = testutil::node("solution", "role", "rl");
        rl.properties
            .insert("applies-to".to_string(), "component".to_string());
        rl.in_edges = vec![testutil::in_edge("is-role", "solution.component.cmp")];
        layers::write_project(&wt_apg, &[owner, anchor, svc, grp, cmp, rl], &[]).unwrap();

        let db_path = wt_apg.join(specs::TRANS).join("db.lbug");
        let log_path = wt_apg.join(specs::TRANS).join("apg-frontend.log");
        let inode_before = std::fs::metadata(&db_path).unwrap().ino();
        // Read-only invocation: the scan's recorded `scanned_at` is read in a
        // separate `apg query` process.
        let scanned_at = || -> String {
            let out = testutil::spawn_apg(&["query", "MATCH (s:Scan) RETURN s.scanned_at"], &wt);
            assert!(
                out.status.success(),
                "read the Scan row: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .last()
                .map(|l| l.trim().to_string())
                .unwrap_or_default()
        };
        let scan_meta_before = scanned_at();
        // A scan would recreate this; a metadata mutation never enters the scan
        // pipeline.
        let _ = std::fs::remove_file(&log_path);

        let mutate = |args: &[&str]| {
            let out = testutil::ApgCommand::new(args)
                .cwd(&wt)
                .env("HOME", home.to_str().unwrap())
                .output();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let query = |q: &str| -> String {
            let out = testutil::spawn_apg(&["query", q], &wt);
            assert!(
                out.status.success(),
                "{q}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .last()
                .map(|l| l.trim().to_string())
                .unwrap_or_default()
        };

        // (0) Every durable write below is its own invocation: it takes the
        // blocking worktree lock, writes its node files, makes one commit and
        // projects into `db.lbug`; a NEW `apg query` observes each one with no
        // save and no scan.
        let before_commits = testutil::commit_count(&wt);

        // --- durable node add/rm + edge add/rm, each its own invocation ---
        mutate(&["node", "add", "requirements", "requirement", "r1"]);
        assert_eq!(
            query("MATCH (n:Requirement {fqn: 'requirements.requirement.r1'}) RETURN count(n)"),
            "1"
        );
        mutate(&["node", "add", "requirements", "requirement", "r2"]);
        assert_eq!(
            query("MATCH (n:Requirement {fqn: 'requirements.requirement.r2'}) RETURN count(n)"),
            "1"
        );
        mutate(&[
            "edge",
            "add",
            "requires",
            "requirements.stakeholder.owner",
            "requirements.requirement.r2",
        ]);
        mutate(&[
            "edge",
            "add",
            "driven-by",
            "domain.service.svc",
            "requirements.requirement.r2",
        ]);
        mutate(&[
            "edge",
            "add",
            "contains",
            "requirements.requirement.r1",
            "requirements.requirement.r2",
        ]);
        assert_eq!(
            query(
                "MATCH (:Requirement {fqn: 'requirements.requirement.r1'})-[:Contains]->(:Requirement {fqn: 'requirements.requirement.r2'}) RETURN count(*)"
            ),
            "1"
        );
        mutate(&[
            "edge",
            "rm",
            "contains",
            "requirements.requirement.r1",
            "requirements.requirement.r2",
        ]);
        assert_eq!(
            query(
                "MATCH (:Requirement {fqn: 'requirements.requirement.r1'})-[:Contains]->() RETURN count(*)"
            ),
            "0"
        );
        mutate(&["node", "rm", "requirements", "requirement", "r1"]);
        assert_eq!(
            query("MATCH (n:Requirement {fqn: 'requirements.requirement.r1'}) RETURN count(n)"),
            "0"
        );
        // A durable target for the review section below (committed by its own
        // invocation).
        mutate(&["node", "add", "requirements", "requirement", "reviewed"]);
        mutate(&[
            "edge",
            "add",
            "driven-by",
            "domain.service.svc",
            "requirements.requirement.reviewed",
        ]);
        assert_eq!(
            query(
                "MATCH (n:Requirement {fqn: 'requirements.requirement.reviewed'}) RETURN count(n)"
            ),
            "1"
        );
        mutate(&[
            "edge",
            "add",
            "requires",
            "requirements.stakeholder.owner",
            "requirements.requirement.reviewed",
        ]);

        // Each accepted invocation made its write durable: the surviving node
        // files are on disk, the removed one is gone, and exactly one commit
        // landed per accepted mutation (ten above).
        assert!(
            !layers::node_file_path(&wt_apg, layers::Layer::Requirements, "requirement", "r1")
                .exists(),
            "the `rm r1` must have removed its node file"
        );
        for name in ["r2", "reviewed"] {
            assert!(
                layers::node_file_path(&wt_apg, layers::Layer::Requirements, "requirement", name)
                    .exists(),
                "the add invocation must land `{name}`'s node file"
            );
        }
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 10,
            "each accepted durable mutation lands exactly one commit"
        );

        // --- no re-scan: projection inode, scan_meta, and the scan log are
        // untouched by the metadata mutations ---
        assert_eq!(
            std::fs::metadata(&db_path).unwrap().ino(),
            inode_before,
            "db.lbug must never be re-created by a metadata mutation"
        );
        assert_eq!(
            scanned_at(),
            scan_meta_before,
            "a metadata mutation must never restamp the scan_meta (no scan ran)"
        );
        assert!(
            !log_path.exists(),
            "a metadata mutation must not enter the scan pipeline"
        );

        assert_eq!(
            query("MATCH (n:Requirement {fqn: 'requirements.requirement.r2'}) RETURN count(n)"),
            "1",
            "the read-only invocation sees the committed durable state"
        );

        // --- transient plan: phase/task/planned add + rm (each its own
        // per-invocation write; still immediately queryable without a scan) ---
        mutate(&["plan", "add", "foo", "--title", "F", "--strategy", "S"]);
        assert_eq!(
            query("MATCH (p:Plan {fqn: 'foo/plan'}) RETURN count(p)"),
            "1"
        );
        mutate(&[
            "plan",
            "add",
            "foo",
            "phase",
            "1",
            "--title",
            "P1",
            "--deliverable",
            "D",
        ]);
        assert_eq!(
            query("MATCH (n:PlanPhase {fqn: 'foo/plan.phase-01'}) RETURN count(n)"),
            "1"
        );
        mutate(&[
            "plan",
            "add",
            "foo",
            "planned",
            "struct",
            "fixture.mod.Widget",
            "--name",
            "Widget",
            "--parent",
            "fixture.mod",
        ]);
        assert_eq!(
            query("MATCH (n:Struct {fqn: 'fixture.mod.Widget'}) RETURN count(n)"),
            "1"
        );
        mutate(&["plan", "rm", "foo", "planned", "fixture.mod.Widget"]);
        assert_eq!(
            query("MATCH (n:Struct {fqn: 'fixture.mod.Widget'}) RETURN count(n)"),
            "0"
        );
        mutate(&[
            "plan",
            "add",
            "foo",
            "task",
            "1",
            "1",
            "--title",
            "T1",
            "--assigned-to",
            "agent.implementer",
            "--struct-modify",
            "go.fixture.mod.Store",
        ]);
        assert_eq!(
            query("MATCH (n:Task {fqn: 'foo/plan.phase-01.task-1'}) RETURN count(n)"),
            "1"
        );
        mutate(&["plan", "rm", "foo", "task", "1", "1"]);
        assert_eq!(
            query("MATCH (n:Task {fqn: 'foo/plan.phase-01.task-1'}) RETURN count(n)"),
            "0"
        );

        // --- transient review: add/action/resolve (the target `reviewed` is the
        // durable requirement committed by its own invocation above) ---
        mutate(&[
            "review",
            "add",
            "requirements.requirement.reviewed",
            "--body",
            "please fix",
            "--project",
            "foo",
        ]);
        assert_eq!(
            query("MATCH (f:Feedback {fqn: 'foo/feedback-1'}) RETURN count(f)"),
            "1"
        );
        mutate(&["review", "action", "foo/feedback-1", "--fix"]);
        assert_eq!(
            query("MATCH (f:Feedback {fqn: 'foo/feedback-1'}) RETURN f.status"),
            "actioned"
        );
        mutate(&["review", "resolve", "foo/feedback-1"]);
        assert_eq!(
            query("MATCH (f:Feedback {fqn: 'foo/feedback-1'}) RETURN f.status"),
            "resolved"
        );

        // --- no re-scan: projection inode, scan_meta, and the scan log are untouched ---
        assert_eq!(
            std::fs::metadata(&db_path).unwrap().ino(),
            inode_before,
            "db.lbug must never be re-created by a metadata mutation"
        );
        assert_eq!(
            scanned_at(),
            scan_meta_before,
            "a metadata mutation must never restamp the scan_meta (no scan ran)"
        );
        assert!(
            !log_path.exists(),
            "a metadata mutation must not enter the scan pipeline"
        );

        testutil::remove(&repo);
    }

    /// Real-CLI read-your-writes across the
    /// per-invocation session contract, without a scan. Each durable mutation
    /// (`apg node add` ×2 and `apg edge add`) is its OWN invocation: it opens
    /// the worktree database write-capable under the blocking lock, writes its
    /// node files, makes exactly one commit and projects the change, then
    /// releases. A NEW `apg query` process opens the database read-only and
    /// resolves foo + the committed edge — read-your-writes with no re-scan and
    /// no save step. The no-scan premise is concrete: `db.lbug`'s inode never
    /// changes (a scan unlinks and recreates it), the scan's `scanned_at`
    /// scan-meta is never restamped, and the scan pipeline's `apg-frontend.log`
    /// is never recreated.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn acceptance_read_your_writes_across_the_real_cli_without_a_scan() {
        use std::os::unix::fs::MetadataExt;

        let (repo, wt, wt_apg) = testutil::project_with_db("accept-ryw");

        let db_path = wt_apg.join(specs::TRANS).join("db.lbug");
        let log_path = wt_apg.join(specs::TRANS).join("apg-frontend.log");
        // Read-only invocation: the scan's recorded `scanned_at` is read in a
        // separate `apg query` process.
        let scanned_at = || -> String {
            let out = testutil::spawn_apg(&["query", "MATCH (s:Scan) RETURN s.scanned_at"], &wt);
            assert!(
                out.status.success(),
                "read the Scan row: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .last()
                .map(|l| l.trim().to_string())
                .unwrap_or_default()
        };
        let inode_before = std::fs::metadata(&db_path).unwrap().ino();
        let scan_meta_before = scanned_at();
        // A scan would recreate this; a metadata mutation never enters the scan
        // pipeline.
        let _ = std::fs::remove_file(&log_path);

        // (0) Each durable mutation below is its own invocation: it takes the
        // blocking worktree lock, writes its node files, makes one commit and
        // projects the change.
        let before_commits = testutil::commit_count(&wt);

        // (1) The durable mutations each succeed in their own invocation. A
        // Stakeholder `requires` a Requirement — the minimal whole-model-valid
        // authored pair/edge (SPEC §8.1).
        let mutations: [&[&str]; 11] = [
            &["node", "add", "requirements", "stakeholder", "foo"],
            &["node", "add", "requirements", "requirement", "bar"],
            &[
                "edge",
                "add",
                "requires",
                "requirements.stakeholder.foo",
                "requirements.requirement.bar",
            ],
            &["node", "add", "domain", "service", "svc"],
            &["node", "add", "domain", "group", "grp"],
            &["node", "add", "solution", "component", "cmp"],
            &[
                "node",
                "add",
                "solution",
                "role",
                "rl",
                "--property",
                "applies-to=component",
            ],
            &[
                "edge",
                "add",
                "driven-by",
                "domain.service.svc",
                "requirements.requirement.bar",
            ],
            &[
                "edge",
                "add",
                "contains",
                "domain.group.grp",
                "domain.service.svc",
            ],
            &[
                "edge",
                "add",
                "realises",
                "solution.component.cmp",
                "domain.service.svc",
            ],
            &[
                "edge",
                "add",
                "is-role",
                "solution.component.cmp",
                "solution.role.rl",
            ],
        ];
        for args in mutations {
            let out = testutil::spawn_apg(args, &wt);
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        // The mutations are durable immediately: every node file landed and
        // exactly one commit was made per accepted invocation (eleven above).
        let foo_file =
            layers::node_file_path(&wt_apg, layers::Layer::Requirements, "stakeholder", "foo");
        assert!(
            foo_file.exists(),
            "the invocation must land the stakeholder node file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 11,
            "each accepted durable mutation lands exactly one commit"
        );

        // (2) A NEW `apg query` process, opening the database read-only,
        // resolves foo AND the committed edge — no save step.
        let q = testutil::spawn_apg(
            &[
                "query",
                "MATCH (n:Stakeholder {fqn: 'requirements.stakeholder.foo'}) RETURN count(n)",
            ],
            &wt,
        );
        assert!(q.status.success(), "{}", String::from_utf8_lossy(&q.stderr));
        assert_eq!(
            String::from_utf8_lossy(&q.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("1"),
            "a NEW process must read the committed mutation"
        );
        let edge_q = testutil::spawn_apg(
            &[
                "query",
                "MATCH (:Stakeholder {fqn: 'requirements.stakeholder.foo'})-[:Requires]->(b) RETURN count(*)",
            ],
            &wt,
        );
        assert!(
            edge_q.status.success(),
            "{}",
            String::from_utf8_lossy(&edge_q.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&edge_q.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("1"),
            "a NEW process must read the committed edge"
        );

        // (3) No `apg scan` was invoked.
        assert_eq!(
            std::fs::metadata(&db_path).unwrap().ino(),
            inode_before,
            "db.lbug must never be re-created by a metadata mutation"
        );
        assert_eq!(
            scanned_at(),
            scan_meta_before,
            "a metadata mutation must never restamp the scan_meta (no scan ran)"
        );
        assert!(
            !log_path.exists(),
            "a metadata mutation must not enter the scan pipeline"
        );

        // (4) The committed state is what a fresh read-only invocation sees.
        let direct = testutil::spawn_apg(
            &[
                "query",
                "MATCH (n:Stakeholder {fqn: 'requirements.stakeholder.foo'}) RETURN count(n)",
            ],
            &wt,
        );
        assert!(
            direct.status.success(),
            "{}",
            String::from_utf8_lossy(&direct.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&direct.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("1"),
            "a fresh read-only invocation sees the committed mutation"
        );
        // No daemon, socket or pending set is left behind.
        assert!(
            !wt_apg.join(specs::TRANS).join("session.sock").exists(),
            "a per-invocation write must leave no session socket"
        );

        testutil::remove(&repo);
    }

    /// The hermetic external-project scratch-repo
    /// acceptance — a FRESH NON-FIXTURE repo driven by a REAL `apg init` + REAL
    /// `apg scan` (the genuine added dimension; every other test uses the
    /// hermetic `scan_checkout` payload fixture) — under the per-invocation
    /// session contract. A BURST of N concurrent durable mutations, each its
    /// own `apg` invocation, queues on the blocking worktree lock (never a lock
    /// error) and each writes its node files, makes exactly one commit and
    /// projects its change; read-your-writes is observed through fresh
    /// read-only invocations.
    ///
    /// The already-built artifact is resolved through the `apg.testutil`
    /// binary-locating helper (`ApgCommand`) — no nested `cargo build`. Each
    /// spawned child gets its own isolated `HOME` via `Command::env` (edition
    /// 2024 forbids process-wide `env::set_var`, and `apg init` installs the
    /// suite into `$HOME/.config/opencode`). A real source file is committed BEFORE
    /// scanning so `auto_detect_languages` selects just the Go frontend. The
    /// project context is established with `apg project start`, and every
    /// durable-write assertion runs with cwd inside
    /// `<scratch>/apg/.worktrees/<name>`. Both the `/tmp` scratch repo and the
    /// isolated HOME are torn down at the end.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn acceptance_scratch_repo_real_init_scan_burst_read_your_writes_and_session() {
        let base = std::env::temp_dir().join(format!("apg-accept-scratch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        // Pre-create the opencode dependency dir so `apg init` never shells out
        // to bun install (`cmd_init` skips bun install when this path already exists) — keeps
        // the test hermetic and fast.
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let home_s = home.to_str().unwrap().to_string();

        // A fresh real git repo with a committed Go source file + manifest
        // BEFORE scanning.
        scratch_repo_init(&repo_dir);
        std::fs::write(repo_dir.join("go.mod"), "module scratch\n\ngo 1.21\n").unwrap();
        std::fs::write(repo_dir.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        scratch_commit_all(&repo_dir, "init source");

        let repo_dir_s = repo_dir.clone();
        let home_for = home_s.clone();
        let run_in = move |dir: &Path, args: &[&str]| {
            let out = testutil::ApgCommand::new(args)
                .cwd(dir)
                .env("HOME", &home_for)
                .output();
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };

        // Real `apg init` in the scratch main checkout, then commit the scaffold
        // (so the main checkout is clean for `project start`).
        run_in(&repo_dir_s, &["init", "."]);
        let scratch_dir = repo_dir.join("apg").join(".scratch");
        assert!(
            scratch_dir.is_dir(),
            "real `apg init` must create the scratch dir at {}",
            scratch_dir.display()
        );
        // A researcher's result file — a scratch markdown output that must stay
        // out of the commit and out of the checkout's change-set.
        let scratch_result = scratch_dir.join("research-subject.md");
        std::fs::write(&scratch_result, "# Subject\n\nsource: main.go\n").unwrap();

        scratch_commit_all(&repo_dir, "apg init");
        assert!(
            scratch_result.is_file(),
            "the scratch result must still exist on disk at {}",
            scratch_result.display()
        );
        let scratch_repo = git2::Repository::open(&repo_dir).unwrap();
        assert!(
            scratch_repo
                .head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .tree()
                .unwrap()
                .get_path(Path::new("apg/.scratch/research-subject.md"))
                .is_err(),
            "the scratch result must stay out of the committed tree at apg/.scratch/research-subject.md"
        );
        // The checkout's change-set carries nothing: the scratch result is
        // ignored (not untracked), so `git status` flags the `apg/.scratch/`
        // entry itself as IGNORED rather than listing the file.
        let mut status_opts = git2::StatusOptions::new();
        status_opts.include_ignored(false);
        let statuses = scratch_repo.statuses(Some(&mut status_opts)).unwrap();
        assert!(
            statuses.is_empty(),
            "the scaffolded `apg/.scratch/` gitignore entry must keep the scratch result out of the checkout's change-set; git status: {:?}",
            statuses
                .iter()
                .map(|e| e.path().map(str::to_string))
                .collect::<Vec<_>>()
        );

        // Real `apg scan` in the scratch main checkout.
        run_in(&repo_dir_s, &["scan", "."]);

        // `apg project start <name>` from the main checkout: worktree + branch +
        // branch DB (seeded by copying main's scan).
        run_in(&repo_dir_s, &["project", "start", "accept"]);
        let wt = repo_dir.join("apg").join(".worktrees").join("accept");
        assert!(
            wt.is_dir(),
            "the project worktree must exist at {}",
            wt.display()
        );
        let wt_apg = wt.join(specs::LAYOUT);

        // ---- (a) each mutation is its own per-invocation write ----
        // Every `run_in` below is a separate `apg` invocation: it takes the
        // blocking worktree lock, writes its node files, makes exactly one
        // commit and projects its change, then releases.

        const N: usize = 6;
        // A Stakeholder requiring `hub` roots the hub and (via the burst's
        // `contains hub -> leaf-i`) every leaf, keeping the model
        // whole-model-valid at save (SPEC §8.1).
        run_in(
            &wt,
            &["node", "add", "requirements", "stakeholder", "owner"],
        );
        run_in(&wt, &["node", "add", "requirements", "requirement", "hub"]);
        run_in(
            &wt,
            &[
                "edge",
                "add",
                "requires",
                "requirements.stakeholder.owner",
                "requirements.requirement.hub",
            ],
        );
        for i in 0..N {
            let name = format!("leaf-{i}");
            run_in(
                &wt,
                &["node", "add", "requirements", "requirement", name.as_str()],
            );
        }
        // Complete the §3.4 requirement-coverage minimum: one Service drives the
        // hub and every leaf, with its leaf Group, realising Component, and Role.
        run_in(&wt, &["node", "add", "domain", "service", "svc"]);
        run_in(&wt, &["node", "add", "domain", "group", "grp"]);
        run_in(&wt, &["node", "add", "solution", "component", "cmp"]);
        run_in(
            &wt,
            &[
                "node",
                "add",
                "solution",
                "role",
                "rl",
                "--property",
                "applies-to=component",
            ],
        );
        run_in(
            &wt,
            &[
                "edge",
                "add",
                "driven-by",
                "domain.service.svc",
                "requirements.requirement.hub",
            ],
        );
        for i in 0..N {
            let to = format!("requirements.requirement.leaf-{i}");
            run_in(
                &wt,
                &[
                    "edge",
                    "add",
                    "driven-by",
                    "domain.service.svc",
                    to.as_str(),
                ],
            );
        }
        run_in(
            &wt,
            &[
                "edge",
                "add",
                "contains",
                "domain.group.grp",
                "domain.service.svc",
            ],
        );
        run_in(
            &wt,
            &[
                "edge",
                "add",
                "realises",
                "solution.component.cmp",
                "domain.service.svc",
            ],
        );
        run_in(
            &wt,
            &[
                "edge",
                "add",
                "is-role",
                "solution.component.cmp",
                "solution.role.rl",
            ],
        );
        let home_burst = home_s.clone();
        let before_burst = testutil::commit_count(&wt);
        let mut kids = Vec::with_capacity(N);
        for i in 0..N {
            let to = format!("requirements.requirement.leaf-{i}");
            let child = testutil::ApgCommand::new(&[
                "edge",
                "add",
                "contains",
                "requirements.requirement.hub",
                to.as_str(),
            ])
            .cwd(&wt)
            .env("HOME", &home_burst)
            .spawn();
            kids.push((i, child));
        }
        for (i, child) in kids {
            let out = child.wait_with_output().unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "burst[{i}] lost a lock: {stderr}");
            assert!(
                !stderr.contains("Could not set lock on file"),
                "burst[{i}] hit the lbug lock: {stderr}"
            );
            assert!(
                !stderr.contains("index.lock"),
                "burst[{i}] hit the git index lock: {stderr}"
            );
            assert!(
                !stderr.contains("specs.lock"),
                "burst[{i}] hit the specs.lock flock: {stderr}"
            );
        }

        // Each burst invocation made its write durable: the hub's node file
        // exists, its N out-edges are all present, and exactly N commits landed
        // — one per queued invocation, with no lock error.
        let hub_file =
            layers::node_file_path(&wt_apg, layers::Layer::Requirements, "requirement", "hub");
        assert!(
            hub_file.exists(),
            "the burst invocation must land the hub's node file"
        );
        let hub =
            layers::read_node_file(&wt_apg, layers::Layer::Requirements, "requirement", "hub")
                .unwrap();
        assert_eq!(
            hub.out.len(),
            N,
            "the burst store must equal the serial application"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_burst + N,
            "each burst invocation lands exactly one commit"
        );

        // ---- (b) read-your-writes through fresh read-only invocations ----
        // A SEPARATE `apg query` process (opening the database read-only) sees
        // the hub's N committed out-edges.
        let burst_read = testutil::spawn_apg(
            &[
                "query",
                "MATCH (:Requirement {fqn: 'requirements.requirement.hub'})-[:Contains]->(b) RETURN count(*)",
            ],
            &wt,
        );
        assert!(
            burst_read.status.success(),
            "{}",
            String::from_utf8_lossy(&burst_read.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&burst_read.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("6"),
            "a NEW apg query process must read the committed burst"
        );

        // An immediate read-your-writes across the real CLI. `foo` is a lone
        // `global.constraint` (unconstrained: whole-model-valid).
        run_in(&wt, &["node", "add", "global", "constraint", "foo"]);
        let q = testutil::spawn_apg(
            &[
                "query",
                "MATCH (n:Constraint {fqn: 'global.constraint.foo'}) RETURN count(n)",
            ],
            &wt,
        );
        assert!(q.status.success(), "{}", String::from_utf8_lossy(&q.stderr));
        assert_eq!(
            String::from_utf8_lossy(&q.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("1"),
            "a NEW apg query process must read the committed write"
        );

        // ---- (c) no daemon: db.lbug is directly openable, a fresh read-only
        // invocation sees the committed state, and the database is consistent
        // with the node files ----
        assert!(
            apg::artifacts::ArtifactDb::open(&wt_apg).is_ok(),
            "the DB must be directly openable after the writes"
        );
        assert!(
            !wt_apg.join(specs::TRANS).join("session.sock").exists(),
            "a per-invocation write must leave no session socket"
        );

        // A fresh query process reads the committed state directly from db.lbug.
        let direct = testutil::spawn_apg(
            &[
                "query",
                "MATCH (n:Constraint {fqn: 'global.constraint.foo'}) RETURN count(n)",
            ],
            &wt,
        );
        assert!(
            direct.status.success(),
            "{}",
            String::from_utf8_lossy(&direct.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&direct.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("1"),
            "a fresh read-only invocation sees the committed mutation"
        );
        {
            let db = apg::artifacts::ArtifactDb::open(&wt_apg).unwrap();
            let node_files = layers::read_existing_nodes(&wt_apg).unwrap();
            let requirements: Vec<_> = node_files
                .iter()
                .filter(|n| n.layer == "requirements" && n.node_type == "requirement")
                .collect();
            for n in &requirements {
                let f = layers::fqn(layers::Layer::Requirements, &n.node_type, &n.name);
                assert!(db.has_node(&f), "db.lbug must be consistent with {f}");
            }
            let rows = db
                .q("MATCH (n:Requirement) RETURN count(*)")
                .unwrap()
                .lines()
                .last()
                .and_then(|l| l.trim().parse::<usize>().ok())
                .unwrap_or(0);
            assert_eq!(
                rows,
                requirements.len(),
                "db.lbug Requirement rows must match the node files"
            );
        }

        // ---- teardown: the scratch repo AND the isolated HOME ----
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Guard for the `apg query` failure-vs-data boundary: a failed query must
    /// not come back from `runCypher` as an error *string* the line-based
    /// `csvToRows` would parse as data, which crashed the plan tools with
    /// `undefined is not an object (evaluating 'fqn.replace')`.
    ///
    /// This is a STRUCTURAL check over the embedded suite consts (`APG_LIB` /
    /// `SUITE_TOOLS`), not full-file equality: it pins that the guard sits on
    /// the shared parse boundary (so a caller cannot forget it), that each of
    /// the producer (`runCypher`) and the discriminant (`isQueryError`)
    /// references the exported refusal signals it actually produces or tests
    /// (so the failure signals cannot drift apart), and that the three observed
    /// crash sites route their parse through the guarded boundary and return
    /// the verbatim message. A suite where `csvToRows` split `out` directly,
    /// leaving the guard dead code, fails this check.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn suite_tools_query_error_guard_is_structural() {
        // Extract a top-level function's source (signature through its closing
        // brace) from the embedded lib, so the assertions speak about the
        // function body rather than unrelated text elsewhere in the file.
        fn function_body<'a>(src: &'a str, signature: &str) -> &'a str {
            let start = src
                .find(signature)
                .unwrap_or_else(|| panic!("APG_LIB must declare `{signature}`"));
            // Skip the parameter list first: a braced option TYPE in the
            // signature (`opts?: { rebaseColumns?: number[] | ((row:
            // string[]) => number[]) }`) must not be mistaken for the
            // body's opening brace — its nested parens are counted too.
            let paren_open = src[start..]
                .find('(')
                .map(|i| start + i)
                .unwrap_or_else(|| panic!("`{signature}` must have a parameter list"));
            let mut pdepth = 0i32;
            let mut paren_close = None;
            for (i, c) in src[paren_open..].char_indices() {
                match c {
                    '(' => pdepth += 1,
                    ')' => {
                        pdepth -= 1;
                        if pdepth == 0 {
                            paren_close = Some(paren_open + i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let paren_close = paren_close
                .unwrap_or_else(|| panic!("`{signature}` has an unbalanced parameter list"));
            let open = src[paren_close..]
                .find('{')
                .map(|i| paren_close + i)
                .unwrap_or_else(|| panic!("`{signature}` must have a body"));
            let mut depth = 0usize;
            for (i, c) in src[open..].char_indices() {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            return &src[start..open + i + 1];
                        }
                    }
                    _ => {}
                }
            }
            panic!("`{signature}` has an unbalanced body");
        }

        // 1. The guard is ON the shared parse boundary, by construction: the
        //    body of `csvToRows` — the one function every caller uses to turn a
        //    `runCypher` result into rows — invokes `expectQueryOk` before it
        //    splits any line. Pre-fix this body split `out` directly, leaving the
        //    guard as dead code a tool could forget; this is the assertion that
        //    fails on the old suite.
        let csv_body = function_body(APG_LIB, "export function csvToRows");
        assert!(
            csv_body.contains("expectQueryOk("),
            "csvToRows must call expectQueryOk at the shared parse boundary so a \
             runCypher error result can never be parsed as data: {csv_body}"
        );

        // 2. An error result cannot be mistaken for data: `runCypher` (the
        //    producer) and `isQueryError` (the discriminant) both build on the
        //    exported constants, so the signals cannot drift out of sync; and
        //    `runCypher` RETURNS the error string on the non-zero exit path —
        //    it never throws and never yields data. The reference set is
        //    per-function: a worktree-less `runCypher` returns the shared
        //    `MISSING_WORKTREE_ERROR` refusal (the no-database signal is the
        //    binary's own refusal, surfaced through `QUERY_FAILED_PREFIX`),
        //    while `isQueryError` tests all three exported signals.
        assert!(
            APG_LIB.contains("export const QUERY_FAILED_PREFIX")
                && APG_LIB.contains("export const NO_DB_ERROR"),
            "runCypher's failure signals must be exported constants shared with isQueryError"
        );
        let run_body = function_body(APG_LIB, "export async function runCypher");
        let is_err_body = function_body(APG_LIB, "export function isQueryError");
        for (who, body, consts) in [
            (
                "runCypher",
                run_body,
                &["QUERY_FAILED_PREFIX", "MISSING_WORKTREE_ERROR"][..],
            ),
            (
                "isQueryError",
                is_err_body,
                &[
                    "QUERY_FAILED_PREFIX",
                    "NO_DB_ERROR",
                    "MISSING_WORKTREE_ERROR",
                ][..],
            ),
        ] {
            for const_name in consts {
                assert!(
                    body.contains(const_name),
                    "{who} must reference the shared `{const_name}` discriminant: {body}"
                );
            }
        }
        let exit_check = run_body
            .find("result.exitCode !== 0")
            .expect("runCypher must classify success/failure by `apg query`'s exit code");
        assert!(
            !run_body
                .lines()
                .any(|l| l.trim_start().starts_with("throw")),
            "runCypher must RETURN the error string, never throw: {run_body}"
        );
        let failure = &run_body[exit_check..];
        let failure_return = failure
            .find("return")
            .expect("the non-zero exit path must return the error string");
        assert!(
            failure[failure_return..].contains("${QUERY_FAILED_PREFIX}"),
            "the failure return must carry the shared prefix so isQueryError \
             recognizes it: {}",
            &failure[failure_return..]
        );

        // 3. The three observed crash sites are covered: each embeds the shared
        //    guarded boundary and returns the verbatim error message, so a
        //    failure reads as a failure rather than as data (or an opaque crash).
        let tool = |name: &str| -> &'static str {
            SUITE_TOOLS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, c)| *c)
                .unwrap_or_else(|| panic!("SUITE_TOOLS must embed {name}"))
        };
        for name in ["apg_plan_tasks.ts", "apg_plan.ts", "apg_plan_phases.ts"] {
            let src = tool(name);
            assert!(
                src.contains("../lib/apg.ts") && src.contains("csvToRows"),
                "{name} must route its parse through the shared guarded boundary \
                 (csvToRows from ../lib/apg.ts)"
            );
            assert!(
                src.contains("csvToRows(") && src.contains("await runCypher("),
                "{name} must feed runCypher's result into the guarded csvToRows boundary"
            );
            assert!(
                src.contains("try {"),
                "{name} must wrap the guarded parse so a rejection is handled"
            );
            assert!(
                src.contains("catch (e)")
                    && src.contains("e instanceof Error ? e.message : String(e)"),
                "{name} must return the verbatim guarded-parse error message"
            );
        }
    }

    /// A scratch /tmp repo driven by the CANDIDATE binary only
    /// (`global.constraint.no-real-project-test`): a second real `apg scan` of
    /// an unchanged repo takes the freshness fast-path — the verdict is
    /// printed, ZERO frontends run, and `db.lbug` is not rebuilt; a content
    /// edit falls back to a full re-scan. The printed `staleness_line` verdict
    /// agrees with the fast-path decision both ways: FRESH ⇒ fast-path, and a
    /// recorded-dirty tree whose content digest changed at the SAME sha prints
    /// STALE and falls through the full pipeline.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn acceptance_scan_freshness_fast_path_noop_and_content_edit_fallback() {
        let base = std::env::temp_dir().join(format!("apg-freshness-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        // Keep `apg init` hermetic/fast: pre-create the opencode plugin dir so
        // it never shells out to bun install.
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let home_s = home.to_str().unwrap().to_string();

        scratch_repo_init(&repo_dir);
        std::fs::write(repo_dir.join("go.mod"), "module scratch\n\ngo 1.21\n").unwrap();
        std::fs::write(repo_dir.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        scratch_commit_all(&repo_dir, "init source");

        let run_in = |dir: &Path, args: &[&str]| -> std::process::Output {
            let out = testutil::ApgCommand::new(args)
                .cwd(dir)
                .env("HOME", &home_s)
                .output();
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };
        let err_of = |out: &std::process::Output| String::from_utf8_lossy(&out.stderr).into_owned();

        // Real init + commit, then the first (cold) full scan.
        run_in(&repo_dir, &["init", "."]);
        scratch_commit_all(&repo_dir, "apg init");
        let first = run_in(&repo_dir, &["scan", "."]);
        assert!(
            err_of(&first).contains("[scan] running go frontend"),
            "the cold scan must run the go frontend: {}",
            err_of(&first)
        );
        let db = repo_dir.join("apg/.trans/db.lbug");
        let db_before = std::fs::read(&db).unwrap();

        // ---- (1) no-op re-scan: FRESH ⇒ fast-path, zero frontends, no rebuild.
        let second = run_in(&repo_dir, &["scan", "."]);
        let second_err = err_of(&second);
        assert!(
            second_err.contains("→ FRESH"),
            "the printed staleness verdict must be FRESH: {second_err}"
        );
        assert!(
            second_err.contains("fast-path"),
            "the fast-path verdict must be printed: {second_err}"
        );
        assert!(
            !second_err.contains("[scan] running"),
            "the fast-path must spawn no frontend: {second_err}"
        );
        assert_eq!(
            std::fs::read(&db).unwrap(),
            db_before,
            "the fast-path must not rebuild db.lbug"
        );

        // ---- (2) an uncommitted content edit at the same sha ⇒ STALE + full run.
        std::fs::write(
            repo_dir.join("main.go"),
            "package main\n\nfunc main() { helper() }\n\nfunc helper() {}\n",
        )
        .unwrap();
        let third = run_in(&repo_dir, &["scan", "."]);
        let third_err = err_of(&third);
        assert!(
            third_err.contains("→ STALE"),
            "an uncommitted content edit must print STALE: {third_err}"
        );
        assert!(
            !third_err.contains("fast-path"),
            "a stale tree must fall through to the full pipeline: {third_err}"
        );
        assert!(
            third_err.contains("[scan] running go frontend"),
            "a stale tree must run the frontend: {third_err}"
        );

        // ---- (3) recorded-dirty tree, digest changes at the SAME sha ⇒ STALE
        // from `staleness_line` and the full pipeline (never the fast-path).
        // The scan above recorded the dirty tree (main.go modified, uncommitted)
        // with its content digest; change the content again at the same sha.
        std::fs::write(
            repo_dir.join("main.go"),
            "package main\n\nfunc main() { helper(); helper() }\n\nfunc helper() {}\n",
        )
        .unwrap();
        let fourth = run_in(&repo_dir, &["scan", "."]);
        let fourth_err = err_of(&fourth);
        assert!(
            fourth_err.contains("→ STALE"),
            "a same-sha dirty-content change must print STALE: {fourth_err}"
        );
        assert!(
            !fourth_err.contains("fast-path"),
            "a same-sha dirty-content change must fall through: {fourth_err}"
        );
        assert!(
            fourth_err.contains("[scan] running go frontend"),
            "a same-sha dirty-content change must run the frontend: {fourth_err}"
        );

        // ---- teardown: the scratch repo AND the isolated HOME ----
        let _ = std::fs::remove_dir_all(&base);
    }

    /// An acceptance on a scratch /tmp repo driven by the CANDIDATE binary:
    /// an unchanged tree still takes the FRESH fast path on a
    /// plain re-scan, while the SAME tree scanned with `--force` prints that
    /// same pre-force verdict, logs neither the warm-cache nor the
    /// frontend-skipped line, and rebuilds `db.lbug` from scratch.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn forced_scan_bypasses_the_fast_path_and_the_warm_cache_on_an_unchanged_tree() {
        use std::os::unix::fs::MetadataExt;

        let base = std::env::temp_dir().join(format!("apg-scan-force-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        // Keep `apg init` hermetic/fast: pre-create the opencode plugin dir so
        // it never shells out to bun install.
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let home_s = home.to_str().unwrap().to_string();

        scratch_repo_init(&repo_dir);
        std::fs::write(repo_dir.join("go.mod"), "module scratch\n\ngo 1.21\n").unwrap();
        std::fs::write(repo_dir.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        scratch_commit_all(&repo_dir, "init source");

        let run = |args: &[&str]| -> String {
            let out = testutil::ApgCommand::new(args)
                .cwd(&repo_dir)
                .env("HOME", &home_s)
                .output();
            assert!(
                out.status.success(),
                "{args:?}: {}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stderr).into_owned()
        };

        run(&["init", "."]);
        scratch_commit_all(&repo_dir, "apg init");
        assert!(
            run(&["scan", "."]).contains("[scan] running go frontend"),
            "the cold scan must run the go frontend"
        );
        let db = repo_dir.join("apg/.trans/db.lbug");

        // ---- (1) a plain re-scan of the unchanged tree: FRESH ⇒ fast path ----
        let plain = run(&["scan", "."]);
        assert!(plain.contains("→ FRESH"), "plain re-scan verdict: {plain}");
        assert!(
            plain.contains("fast-path"),
            "the fast path must be taken: {plain}"
        );
        assert!(
            !plain.contains("[scan] running"),
            "the fast path must spawn no frontend: {plain}"
        );
        let inode_before = std::fs::metadata(&db).unwrap().ino();

        // ---- (2) the SAME tree with --force: the same pre-force verdict, both
        // reuse paths bypassed, and db.lbug rebuilt from scratch ----
        let forced = run(&["scan", ".", "--force"]);
        assert!(
            forced.contains("→ FRESH"),
            "the forced scan still prints the pre-force verdict: {forced}"
        );
        assert!(
            forced.contains("[scan] forced rebuild (--force) — full scan"),
            "the forced reason must be logged: {forced}"
        );
        assert!(
            !forced.contains("fast-path"),
            "the forced scan must override the fast path: {forced}"
        );
        assert!(
            !forced.contains("warm cache"),
            "the forced scan must not consult the warm cache: {forced}"
        );
        assert!(
            !forced.contains("frontend skipped"),
            "the forced scan must skip no frontend: {forced}"
        );
        assert!(
            forced.contains("[scan] running go frontend"),
            "the forced scan must re-run the frontend: {forced}"
        );
        assert_ne!(
            std::fs::metadata(&db).unwrap().ino(),
            inode_before,
            "the forced scan must rebuild db.lbug"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    // -------------------------------------------------------------------
    // Phase-02 win-B incremental integration (tasks 17 / 19). Every scenario
    // runs the CANDIDATE binary only, against a scratch /tmp git repo
    // (`global.constraint.no-real-project-test`).
    // -------------------------------------------------------------------

    /// The pinned target-set hand-off contract:
    /// the `--targets <file>` list is newline-delimited absolute paths (blank
    /// lines ignored), and the same list is written per language from the
    /// checkout-relative target set. The channel is argv — stdin stays null.
    /// The only other hand-off flag is `--cache-dir`, naming the per-worktree
    /// toolchain cache root `<checkout>/apg/.trans/cache` (no cache key).
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn frontend_handoff_targets_file_is_newline_delimited_absolute_paths() {
        let tmp = std::env::temp_dir().join(format!("apg-handoff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let handoff = FrontendHandoff {
            targets_enabled: true,
            cache_dir: Some(PathBuf::from("/checkout/apg/.trans/cache")),
        };
        let targets = vec!["/root/b.go".to_string(), "/root/a.go".to_string()];
        let path = handoff.write_targets(&tmp, "go", &targets);
        let read = read_targets_file(&path);
        assert_eq!(read, targets, "the target list round-trips verbatim");

        // Blanks are ignored.
        std::fs::write(&path, "/root/x.go\n\n  \n/root/y.go\n").unwrap();
        assert_eq!(
            read_targets_file(&path),
            vec!["/root/x.go".to_string(), "/root/y.go".to_string()]
        );

        // An absent file parses to an empty list (no filter).
        assert!(read_targets_file(&tmp.join("missing.targets")).is_empty());

        // `targets_for_language` maps the checkout-relative set onto absolute
        // per-language paths under the scan root.
        let mut rel = BTreeSet::new();
        rel.insert("a/a.go".to_string());
        rel.insert("b/b.go".to_string());
        rel.insert("t/thing.ts".to_string());
        // A `.hxx` change is a C++ target (feedback-99): it must land in the
        // cpp list, not fall through to `other` and drop its facts.
        rel.insert("c/thing.hxx".to_string());
        let go = targets_for_language(&rel, Path::new("/root"), "go");
        assert_eq!(go, vec!["/root/a/a.go", "/root/b/b.go"]);
        let ts = targets_for_language(&rel, Path::new("/root"), "ts");
        assert_eq!(ts, vec!["/root/t/thing.ts"]);
        let cpp = targets_for_language(&rel, Path::new("/root"), "cpp");
        assert_eq!(cpp, vec!["/root/c/thing.hxx"]);

        // The pinned flags are the ONLY channel: a command built with the
        // hand-off carries `--targets` and `--cache-dir` (the per-worktree
        // toolchain cache root; no cache key).
        let mut cmd = Command::new("true");
        handoff.append(&mut cmd, &tmp, "go", &targets);
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "--targets".to_string(),
                path.display().to_string(),
                "--cache-dir".to_string(),
                "/checkout/apg/.trans/cache".to_string(),
            ]
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A targeted re-scan of each change class yields a
    /// graph exactly equal to a fresh full scan of the same tree — same node
    /// set, same edge set, same unresolved targets. The full-scan oracle runs
    /// with the shared fact store cleared (no reuse, no splice). Scratch /tmp
    /// repos, CANDIDATE binary only.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    #[allow(clippy::type_complexity)]
    fn acceptance_targeted_rescan_equivalence_leaf_body_signature_rename() {
        // Change classes. Go has no overloads, so the overload-peer rule is
        // covered by the impact unit test (task-16); the int-level classes are
        // leaf edit, body-only edit, signature change, and rename.
        let scenarios: &[(&str, fn(&Path))] = &[
            ("leaf-edit", |repo: &Path| {
                // Add a declaration to the leaf file (its signature changes).
                std::fs::write(
                    repo.join("a/a.go"),
                    "package a\n\n// A is a struct.\ntype A struct {\n\tX int\n}\n\n// Leaf is the leaf function.\nfunc Leaf() int { return 1 }\n\n// Extra is new.\nfunc Extra() int { return 2 }\n",
                )
                .unwrap();
            }),
            ("body-only-edit", |repo: &Path| {
                // Change a function BODY without changing any declaration.
                std::fs::write(
                    repo.join("a/a.go"),
                    "package a\n\n// A is a struct.\ntype A struct {\n\tX int\n}\n\n// Leaf is the leaf function.\nfunc Leaf() int { return 42 }\n",
                )
                .unwrap();
            }),
            ("signature-change", |repo: &Path| {
                // Change the leaf's signature (params) — dependents cascade.
                std::fs::write(
                    repo.join("a/a.go"),
                    "package a\n\n// A is a struct.\ntype A struct {\n\tX int\n}\n\n// Leaf takes a param now.\nfunc Leaf(n int) int { return n }\n",
                )
                .unwrap();
            }),
            ("rename", |repo: &Path| {
                // Rename a file within its package (FQNs of its units persist;
                // the File node path changes).
                let from = repo.join("b/b.go");
                let to = repo.join("b/bb.go");
                let body = std::fs::read_to_string(&from).unwrap();
                std::fs::remove_file(&from).unwrap();
                std::fs::write(&to, body).unwrap();
            }),
        ];

        for (tag, mutate) in scenarios {
            let (base, repo_dir) = winb_scratch(tag, &winb_go_fixture());
            let home = base.join("home");
            let _ = winb_run(&repo_dir, &home, &["init", "."]);
            scratch_commit_all(&repo_dir, "apg init");
            // Cold scan: records the manifest + fact store.
            let cold = winb_run(&repo_dir, &home, &["scan", "."]);
            assert!(
                cold.status.success(),
                "{tag}: cold scan: {}",
                String::from_utf8_lossy(&cold.stderr)
            );

            // Mutate the tree (working-tree change at the same sha).
            mutate(&repo_dir);

            // Incremental re-scan.
            let inc = winb_run(&repo_dir, &home, &["scan", "."]);
            assert!(
                inc.status.success(),
                "{tag}: incremental scan: {}",
                String::from_utf8_lossy(&inc.stderr)
            );
            let inc_err = String::from_utf8_lossy(&inc.stderr);
            let (inc_nodes, inc_edges, inc_unres) = winb_graph(&repo_dir);

            // Oracle: a fresh FULL scan of the SAME tree with the fast-path,
            // the DB, AND the shared fact cache cleared — no reuse/splice.
            std::fs::remove_file(repo_dir.join("apg/.trans/db.lbug")).unwrap();
            clear_shared_fact_store(&repo_dir);
            let full = winb_run(&repo_dir, &home, &["scan", "."]);
            assert!(
                full.status.success(),
                "{tag}: full scan oracle: {}",
                String::from_utf8_lossy(&full.stderr)
            );
            let (full_nodes, full_edges, full_unres) = winb_graph(&repo_dir);

            assert_eq!(
                inc_nodes, full_nodes,
                "{tag}: node sets must be exactly equal (incremental vs full)\n{inc_err}"
            );
            assert_eq!(
                inc_edges, full_edges,
                "{tag}: edge sets must be exactly equal (incremental vs full)\n{inc_err}"
            );
            assert_eq!(
                inc_unres, full_unres,
                "{tag}: unresolved-target sets must be exactly equal\n{inc_err}"
            );

            // The incremental path must have taken the target-set hand-off (not
            // a silent full scan).
            assert!(
                inc_err.contains("incremental:"),
                "{tag}: the incremental verdict must be printed: {inc_err}"
            );

            // Signature early cutoff: a body-only change does NOT cascade to
            // dependents; a signature change DOES. `b` depends on `a` and `c` on
            // `b`, so the cascade marker's presence is a direct observable.
            let cascaded = inc_err.contains("signature change cascades");
            match *tag {
                "body-only-edit" => assert!(
                    !cascaded,
                    "{tag}: a body-only change must not cascade: {inc_err}"
                ),
                "signature-change" => assert!(
                    cascaded,
                    "{tag}: a signature change must cascade: {inc_err}"
                ),
                _ => {}
            }

            let _ = std::fs::remove_dir_all(&base);
        }
    }

    /// Guard (reused-facts full-universe seam): a reused file whose cached
    /// facts are newer than THIS checkout's local database must still be in the
    /// code-FQN universe `ingest_tree` validates `implemented-by` against. A
    /// shared-store record ahead of the local database (the multi-worktree lag)
    /// must not make a merged code change look like `spec drift` on main's
    /// rebuild.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug/fact store); run via cargo test-e2e"]
    fn acceptance_incremental_universe_includes_reused_facts_newer_than_local_export() {
        let (base, repo_dir) = winb_scratch("reuse-universe", &winb_go_fixture());
        let home = base.join("home");
        let _ = winb_run(&repo_dir, &home, &["init", "."]);
        scratch_commit_all(&repo_dir, "apg init");
        let cold = winb_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            cold.status.success(),
            "cold scan: {}",
            String::from_utf8_lossy(&cold.stderr)
        );

        // Snapshot the L0 local database (its code universe has no `New`).
        let trans = repo_dir.join("apg/.trans");
        let db0 = std::fs::read(trans.join("db.lbug")).unwrap();

        // L1: add a new code unit and scan, so the SHARED store records its
        // FQN (and the local database advances too).
        std::fs::write(
                repo_dir.join("a/a.go"),
                "package a\n\ntype A struct {\n\tX int\n}\n\nfunc Leaf() int { return 1 }\n\nfunc New() int { return 2 }\n",
            )
            .unwrap();
        scratch_commit_all(&repo_dir, "add New");
        let l1 = winb_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            l1.status.success(),
            "L1 scan: {}",
            String::from_utf8_lossy(&l1.stderr)
        );

        // The code FQN the store now carries but the L0 database does not.
        let new_fqn = db_records(&repo_dir)
            .into_iter()
            .find_map(|v| {
                let t = v.get("type").and_then(|t| t.as_str())?;
                let fqn = v.get("fqn").and_then(|f| f.as_str())?;
                (t == "function" && fqn.ends_with(".New")).then(|| fqn.to_string())
            })
            .expect("the L1 scan must carry the new function FQN");

        // L2: an authored `implemented-by` to `New` plus a non-code change
        // only, then rewind the LOCAL database to L0 (the shared store stays at
        // L1 — the multi-worktree lag).
        std::fs::create_dir_all(repo_dir.join("apg/layers/solution/component")).unwrap();
        std::fs::write(
                repo_dir.join("apg/layers/solution/component/scratch-seed.json"),
                format!(
                    "{{\n  \"layer\": \"solution\",\n  \"type\": \"component\",\n  \"name\": \"scratch-seed\",\n  \"body\": \"test component\",\n  \"properties\": {{}},\n  \"out\": [{{\"kind\": \"implemented-by\", \"target\": \"{new_fqn}\", \"properties\": {{}}}}],\n  \"in\": []\n}}\n"
                ),
            )
            .unwrap();
        std::fs::write(repo_dir.join("notes.txt"), "non-code change\n").unwrap();
        scratch_commit_all(&repo_dir, "authored component + note");
        std::fs::write(trans.join("db.lbug"), &db0).unwrap();

        // The delta is non-code only, so `a/a.go` is REUSED from the store
        // (it carries `New`); without the reused-facts union the universe
        // would fall back to the L0 database and bail `spec drift`.
        let inc = winb_run(&repo_dir, &home, &["scan", "."]);
        let err = String::from_utf8_lossy(&inc.stderr);
        assert!(
            inc.status.success(),
            "the reused unit's new FQN must be in the universe: {err}"
        );
        assert!(!err.contains("spec drift"), "no false spec drift: {err}");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Cross-worktree cache sharing — the reuse half AND
    /// the exactness half. A cold full scan of a scratch repo records the
    /// reference graph; a SECOND clean near-identical worktree started from the
    /// same repo must (a) reuse the shared `.git/apg/facts.db` store
    /// (no cold full frontend run) AND (b) produce a graph exactly equal to the
    /// full scan (same node set, edge set, unresolved targets). Candidate
    /// binary only, scratch /tmp repo.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn acceptance_cross_worktree_cache_sharing_exactness() {
        let (base, repo_dir) = winb_scratch("xwt", &winb_go_fixture());
        let home = base.join("home");
        let _ = winb_run(&repo_dir, &home, &["init", "."]);
        scratch_commit_all(&repo_dir, "apg init");

        // The cold full scan records the reference database + the shared cache.
        let cold = winb_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            cold.status.success(),
            "cold scan: {}",
            String::from_utf8_lossy(&cold.stderr)
        );
        let store = shared_store_root(&repo_dir).join("facts.db");
        assert!(store.is_file(), "the shared store must exist after a scan");
        assert!(
            std::fs::metadata(&store).map(|m| m.len()).unwrap_or(0) > 0,
            "the shared store must index the per-file fact units"
        );

        // Start a SECOND clean worktree from the same repo (outside the main
        // checkout, so main stays clean). The worktree's committed source bytes
        // are identical to main's, so the relative-path-keyed units are
        // reusable. Raw git2 only — the candidate binary runs scans, nothing
        // else, and never against a real project.
        let wt = base.join("wt2");
        {
            let repo = git2::Repository::open(&repo_dir).unwrap();
            repo.worktree("wt2", &wt, None).unwrap();
            let wt_repo = git2::Repository::open(&wt).unwrap();
            wt_repo.set_head("refs/heads/wt2").unwrap();
            wt_repo
                .checkout_head(Some(&mut git2::build::CheckoutBuilder::new().force()))
                .unwrap();
        }
        // The worktree's own `apg/.trans/` marker (ignored content, so the
        // version gate + layout discovery resolve here, mirroring `project
        // start`).
        std::fs::create_dir_all(wt.join("apg/.trans")).unwrap();
        assert!(
            wt.join("apg/config.json").is_file(),
            "the committed layout config materializes in the worktree"
        );

        // The fresh worktree's scan reuses the shared store's units.
        let fresh = winb_run(&wt, &home, &["scan", "."]);
        assert!(
            fresh.status.success(),
            "fresh worktree scan: {}",
            String::from_utf8_lossy(&fresh.stderr)
        );
        let fresh_err = String::from_utf8_lossy(&fresh.stderr);

        // (a) REUSE: the fresh worktree took the incremental/reuse path against
        // the shared store (not a cold, cacheless full scan). At an unchanged
        // recorded HEAD the path is the strongest form — the warm-cache
        // assembly with zero frontend spawns.
        assert!(
            fresh_err.contains("incremental:")
                || fresh_err.contains("reusable file")
                || fresh_err.contains("warm cache"),
            "the fresh worktree must reuse the shared cache: {fresh_err}"
        );

        // (b) EXACTNESS: the fresh worktree's graph equals the full scan. File
        // node FQNs are absolute paths under the checkout root, so normalise
        // both sides to checkout-relative before comparing; every other record
        // must be exactly equal as a set.
        let norm_s = |root: &Path, set: BTreeSet<String>| -> BTreeSet<String> {
            let root_s = root.to_string_lossy().replace('\\', "/");
            set.into_iter()
                .map(|s| s.replace(root_s.as_str(), "<root>"))
                .collect()
        };
        let norm_e = |root: &Path, set: BTreeSet<(String, String)>| -> BTreeSet<(String, String)> {
            let root_s = root.to_string_lossy().replace('\\', "/");
            set.into_iter()
                .map(|(t, e)| (t, e.replace(root_s.as_str(), "<root>")))
                .collect()
        };
        let (f_nodes, f_edges, f_unres) = winb_graph(&wt);
        let (r_nodes, r_edges, r_unres) = winb_graph(&repo_dir);
        assert_eq!(
            norm_s(&wt, f_nodes),
            norm_s(&repo_dir, r_nodes),
            "cross-worktree node sets must be equal"
        );
        assert_eq!(
            norm_e(&wt, f_edges),
            norm_e(&repo_dir, r_edges),
            "cross-worktree edge sets must be equal"
        );
        assert_eq!(
            f_unres, r_unres,
            "cross-worktree unresolved sets must be equal"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A scratch /tmp repo's scans are
    /// checkout-independent — `apg scan <repo>` and `apg scan <repo>/subdir`
    /// mint the SAME repo-relative File identity for a shared file, main and
    /// its worktree agree at one commit, and raw `apg query` returns the
    /// stored form (never the absolute checkout path). Candidate binary
    /// only, scratch repo (`global.constraint.no-real-project-test`).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo/fs/git/spawned apg); run via cargo test-e2e"]
    fn scan_is_checkout_independent_and_query_stays_stored() {
        let (base, repo_dir) = winb_scratch("relident", &winb_go_fixture());
        let home = base.join("home");
        let init = winb_run(&repo_dir, &home, &["init", "."]);
        assert!(
            init.status.success(),
            "init: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        scratch_commit_all(&repo_dir, "apg init");

        let file_fqns = |repo: &Path| -> BTreeSet<String> {
            winb_graph(repo)
                .0
                .into_iter()
                .filter_map(|n| n.strip_prefix("file:").map(str::to_string))
                .collect()
        };

        // (1) Root scan: every File fqn is the repo-relative identity.
        let root_scan = winb_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            root_scan.status.success(),
            "root scan: {}",
            String::from_utf8_lossy(&root_scan.stderr)
        );
        let root_files = file_fqns(&repo_dir);
        assert!(
            root_files.contains("a/a.go"),
            "relative identity: {root_files:?}"
        );
        let repo_abs = repo_dir.to_string_lossy().into_owned();
        for f in &root_files {
            assert!(!f.starts_with('/'), "no absolute File fqn: {f}");
            assert!(!f.contains(&repo_abs), "no checkout component: {f}");
        }

        // (2) Raw `apg query` is the graph view: the stored repo-relative
        // form, never the absolute path.
        let q = winb_run(
            &repo_dir,
            &home,
            &["query", "MATCH (f:File) RETURN f.fqn AS fqn ORDER BY f.fqn"],
        );
        assert!(
            q.status.success(),
            "query: {}",
            String::from_utf8_lossy(&q.stderr)
        );
        let qout = String::from_utf8_lossy(&q.stdout).into_owned();
        assert!(qout.contains("a/a.go"), "raw query stored form: {qout}");
        assert!(
            !qout.contains(&repo_abs),
            "raw query has no absolute path: {qout}"
        );

        // (3) Main == worktree at the same commit: identical identities.
        let wt = base.join("wt");
        {
            let repo = git2::Repository::open(&repo_dir).unwrap();
            repo.worktree("wt", &wt, None).unwrap();
            let wt_repo = git2::Repository::open(&wt).unwrap();
            wt_repo.set_head("refs/heads/wt").unwrap();
            wt_repo
                .checkout_head(Some(&mut git2::build::CheckoutBuilder::new().force()))
                .unwrap();
        }
        std::fs::create_dir_all(wt.join("apg/.trans")).unwrap();
        let wt_scan = winb_run(&wt, &home, &["scan", "."]);
        assert!(
            wt_scan.status.success(),
            "worktree scan: {}",
            String::from_utf8_lossy(&wt_scan.stderr)
        );
        assert_eq!(
            file_fqns(&wt),
            root_files,
            "main and worktree must mint the same File identities"
        );

        // (4) A SUBDIRECTORY scan mints the same identity for a shared file.
        let sub_scan = winb_run(&repo_dir, &home, &["scan", "b"]);
        assert!(
            sub_scan.status.success(),
            "subdir scan: {}",
            String::from_utf8_lossy(&sub_scan.stderr)
        );
        let sub_files = file_fqns(&repo_dir);
        assert!(
            sub_files.contains("b/b.go"),
            "subdir scan keeps the repo-relative identity: {sub_files:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Scan hygiene. A scratch
    /// /tmp git repo carries a Go test package (whose compile writes a
    /// generated `_testmain` into the per-worktree Go build cache under
    /// `<checkout>/apg/.trans/cache/go`), a `target/**` build tree (a `.ts`
    /// the unified frontend would otherwise scan, exactly like the observed
    /// `target/debug/frontends/tsfrontend/scanner.mjs`), and a gitignored
    /// build tree. After `apg scan`, ZERO File/Struct/Function record may
    /// carry a path under `.git/**` or `target/**` (or the gitignored
    /// tree), and no record may come from a generated `_testmain`. The
    /// same must hold for a linked worktree. Candidate binary only,
    /// scratch repo (`global.constraint.no-real-project-test`).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo/git/spawned apg/db.lbug); run via cargo test-e2e"]
    fn scan_hygiene_excludes_git_target_and_gitignored_trees() {
        assert!(
            ts_frontend_artifact().is_file(),
            "the unified JS/TS frontend must be built for the target leak case"
        );
        let (base, repo_dir) = winb_scratch(
            "hygiene",
            &[
                ("go.mod", "module scratch\n\ngo 1.21\n"),
                (
                    "pkg/pkg.go",
                    "package pkg\n\n// Pkg is the package entry.\nfunc Pkg() int { return 1 }\n",
                ),
                (
                    "pkg/pkg_test.go",
                    "package pkg\n\nimport \"testing\"\n\nfunc TestPkg(t *testing.T) {\n\tif Pkg() != 1 {\n\t\tt.Fatal(\"pkg\")\n\t}\n}\n",
                ),
                // A TS source outside every build tree, so the unified
                // frontend detects `ts` (the repo is go + ts).
                (
                    "src/app.ts",
                    "export function app(): number { return 1; }\n",
                ),
                // A committed build-output tree the frontend would
                // otherwise scan (the observed offender's shape).
                (
                    "target/build/leak.ts",
                    "export function leakedFromTarget(): number { return 2; }\n",
                ),
                // A segment-exact control: `targets/` is NOT `target/**`,
                // so it must survive the hygiene filter.
                (
                    "targets/keep.ts",
                    "export function keptFromTargets(): number { return 4; }\n",
                ),
                // The gitignored build tree never enters the content
                // identity, so it must not enter the graph either.
                (".gitignore", "build-out/\n"),
            ],
        );
        let home = base.join("home");

        // A file under `.git/**` cannot be committed; place a stray file
        // under the shared store root so a stray emission is caught.
        let cache_file = repo_dir.join(".git/apg/stray/deadbeef-d");
        std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
        std::fs::write(&cache_file, "not source\n").unwrap();
        // The gitignored build tree: untracked, so git's ignore rules
        // (not the default `.git`/`target` predicate) must exclude it.
        let ignored = repo_dir.join("build-out/leak.ts");
        std::fs::create_dir_all(ignored.parent().unwrap()).unwrap();
        std::fs::write(
            &ignored,
            "export function leakedFromIgnored(): number { return 3; }\n",
        )
        .unwrap();

        let init = winb_run(&repo_dir, &home, &["init", "."]);
        assert!(
            init.status.success(),
            "init: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        scratch_commit_all(&repo_dir, "apg init");

        // The researcher agent's markdown result: written AFTER the init
        // commit, so it is untracked and covered by the committed
        // `apg/.scratch/` entry — it must stay outside the code graph.
        let scratch_rel = "apg/.scratch/research-subject.md";
        let scratch_md = repo_dir.join(scratch_rel);
        std::fs::create_dir_all(scratch_md.parent().unwrap()).unwrap();
        std::fs::write(
            &scratch_md,
            "# research subject\n\nsource: pkg/pkg.go\n\nA scratch research result outside the code graph.\n",
        )
        .unwrap();

        // Independent (not the production predicate) segment check: a
        // record from a build-output / gitignored tree (or the gitignored
        // scratch dir) is a leak.
        let is_leak = |p: &str| {
            p.replace('\\', "/").starts_with("apg/.scratch/")
                || p.split(['/', '\\'])
                    .any(|s| s == ".git" || s == "target" || s == "build-out")
        };
        let assert_hygienic = |checkout: &Path, tag: &str| {
            let records = db_records(checkout);
            let files: BTreeSet<String> = records
                .iter()
                .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("file"))
                .filter_map(|r| r.get("fqn").and_then(|f| f.as_str()).map(str::to_string))
                .collect();
            // Never a vacuous pass: the real source of BOTH languages was
            // scanned.
            assert!(
                files.contains("pkg/pkg.go"),
                "{tag}: the Go package file must be scanned: {files:?}"
            );
            assert!(
                files.contains("src/app.ts"),
                "{tag}: the TS source file must be scanned: {files:?}"
            );
            assert!(
                files.contains("targets/keep.ts"),
                "{tag}: `targets/` is not `target/**` and must be scanned: {files:?}"
            );
            // Never vacuous: the untracked scratch markdown was present for
            // this scan, so its absence from the graph is meaningful.
            assert!(
                checkout.join(scratch_rel).is_file(),
                "{tag}: the untracked scratch markdown must exist for the exclusion to be meaningful"
            );
            assert!(
                !files.contains(scratch_rel),
                "{tag}: the gitignored scratch markdown must not enter the graph: {files:?}"
            );

            let mut offenders: Vec<String> = Vec::new();
            let mut testmain: Vec<String> = Vec::new();
            for r in &records {
                let ty = r.get("type").and_then(|t| t.as_str()).unwrap_or("");
                for key in ["fqn", "path"] {
                    let Some(v) = r.get(key).and_then(|x| x.as_str()) else {
                        continue;
                    };
                    if matches!(ty, "file" | "struct" | "function") && is_leak(v) {
                        offenders.push(format!("{ty}:{key}:{v}"));
                    }
                    if v.contains("_testmain") {
                        testmain.push(format!("{ty}:{key}:{v}"));
                    }
                }
            }
            assert!(
                offenders.is_empty(),
                "{tag}: no File/Struct/Function may come from .git/**, target/**, apg/.scratch/** or a gitignored tree: {offenders:?}"
            );
            assert!(
                testmain.is_empty(),
                "{tag}: no record may come from a generated _testmain: {testmain:?}"
            );
        };

        // (1) The main checkout: the Go build cache lands under the
        // checkout's own `apg/.trans/cache`, inside the scanned tree.
        let scan = winb_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );
        let stderr = String::from_utf8_lossy(&scan.stderr);
        assert!(
            stderr.contains("Languages: go, ts") || stderr.contains("Languages: ts, go"),
            "the fixture must scan go + ts: {stderr}"
        );
        assert_hygienic(&repo_dir, "main");

        // The per-worktree toolchain caches: the Go GOCACHE and the
        // TypeScript build-info land under the checkout's own
        // `apg/.trans/cache/<language>/`, never the shared fact store under
        // the git common dir. Assert the cache MARKERS (the shared store
        // legitimately holds `facts.db` and its `facts.lock` gate under
        // `.git/apg`; the Go GOCACHE is indistinguishable from any other
        // cache artifact, so only its positive location is asserted).
        let cache = repo_dir.join("apg/.trans/cache");
        assert!(
            cache.join("go").is_dir(),
            "the Go GOCACHE must live at {} after a scan",
            cache.join("go").display()
        );
        assert!(
            cache.join("ts/tsconfig.tsbuildinfo").is_file(),
            "the TypeScript build-info must live at {} after a scan with a TS source",
            cache.join("ts/tsconfig.tsbuildinfo").display()
        );
        let shared = shared_store_root(&repo_dir);
        assert!(
            !shared.join("ts/tsconfig.tsbuildinfo").exists(),
            "the TypeScript build-info must not live under the shared fact store {}",
            shared.display()
        );

        // (2) A linked worktree of the same repo: the committed target
        // tree materializes; the gitignored one is recreated untracked.
        let wt = base.join("wt");
        {
            let repo = git2::Repository::open(&repo_dir).unwrap();
            repo.worktree("wt", &wt, None).unwrap();
            let wt_repo = git2::Repository::open(&wt).unwrap();
            wt_repo.set_head("refs/heads/wt").unwrap();
            wt_repo
                .checkout_head(Some(&mut git2::build::CheckoutBuilder::new().force()))
                .unwrap();
        }
        std::fs::create_dir_all(wt.join("apg/.trans")).unwrap();
        // The worktree checks out the committed `.gitignore` (it carries
        // `apg/.scratch/`): a second untracked markdown under the scratch dir
        // must stay outside the code graph, exactly as on the main checkout.
        let scratch_wt = wt.join(scratch_rel);
        std::fs::create_dir_all(scratch_wt.parent().unwrap()).unwrap();
        std::fs::write(
            &scratch_wt,
            "# research subject\n\nsource: src/app.ts\n\nA worktree scratch research result outside the code graph.\n",
        )
        .unwrap();
        let ignored_wt = wt.join("build-out/leak.ts");
        std::fs::create_dir_all(ignored_wt.parent().unwrap()).unwrap();
        std::fs::write(
            &ignored_wt,
            "export function leakedFromIgnored(): number { return 3; }\n",
        )
        .unwrap();
        let wt_scan = winb_run(&wt, &home, &["scan", "."]);
        assert!(
            wt_scan.status.success(),
            "worktree scan: {}",
            String::from_utf8_lossy(&wt_scan.stderr)
        );
        assert_hygienic(&wt, "worktree");

        let _ = std::fs::remove_dir_all(&base);
    }

    // -----------------------------------------------------------------------
    // Win-C DB-build dispatch (phase-03 task-4)
    // -----------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn splice_dispatch_seeds_applies_and_publishes() {
        let base = std::env::temp_dir().join(format!("apg-splice-dispatch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let apg_root = base.join("apg");
        let trans = apg_root.join(specs::TRANS);
        std::fs::create_dir_all(&trans).unwrap();
        let abs = base.join("a.go").to_string_lossy().into_owned();

        // The previous scan's DB (full load) — the seed source.
        let prev = win_c_fixture(&abs, "old");
        win_c_build_db(&splice::db_path(&apg_root), &prev);

        // The delta graph: a new function in the SAME (target) file and a fresh
        // Scan head; everything else is reused.
        let mut next = prev.clone();
        {
            use apg::graph::{Location, Node, NodeKind};
            next.nodes.insert(
                "mod.A.g".to_string(),
                Node {
                    kind: NodeKind::Function,
                    location: Some(Location {
                        path: PathBuf::from(&abs),
                        start: 0,
                        end: 1,
                        start_line: 1,
                        end_line: 1,
                    }),
                    ..Node::default()
                },
            );
        }
        next.nodes.get_mut(schema::SCAN_HEAD).unwrap().git_sha = Some("new".to_string());
        next.contains
            .insert(("mod.A".to_string(), "mod.A.g".to_string()));

        let input = win_c_input(&base, &base, &["a.go"]);
        let report = with_cwd(&trans, || {
            let mut log = Log::new();
            try_splice_build(&next, &input, &apg_root, &mut log)
        })
        .expect("the incremental dispatch must splice, not fall back");
        assert!(report.scan_refreshed, "the Scan row must be refreshed");
        assert!(
            report.nodes_upserted >= 1,
            "at least the new function is upserted: {report:?}"
        );

        // The published DB answers with the new unit, keeps the unaffected one,
        // and carries the refreshed Scan head.
        let db = Database::new(splice::db_path(&apg_root), fixture_db_config()).unwrap();
        let conn = Connection::new(&db).unwrap();
        let funcs = emit_json_rows(
            conn.query("MATCH (f:Function) RETURN f.fqn AS fqn")
                .unwrap(),
        );
        let head = emit_json_rows(
            conn.query("MATCH (s:Scan) RETURN s.git_sha AS sha")
                .unwrap(),
        );
        drop(conn);
        drop(db);
        assert!(
            funcs.contains("mod.A.g"),
            "the new function must be published: {funcs}"
        );
        assert!(
            funcs.contains("mod.A.f"),
            "an unaffected unit must survive: {funcs}"
        );
        assert!(
            head.contains("new"),
            "the Scan head must be refreshed: {head}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn splice_dispatch_falls_back_when_ineligible() {
        let base = std::env::temp_dir().join(format!("apg-splice-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let apg_root = base.join("apg");
        let trans = apg_root.join(specs::TRANS);
        std::fs::create_dir_all(&trans).unwrap();
        let abs = base.join("a.go").to_string_lossy().into_owned();
        let graph = win_c_fixture(&abs, "new");
        let input = win_c_input(&base, &base, &["a.go"]);
        let db = splice::db_path(&apg_root);

        // No previous DB: the dispatch declines and the full load runs.
        assert!(
            with_cwd(&trans, || {
                let mut log = Log::new();
                try_splice_build(&graph, &input, &apg_root, &mut log)
            })
            .is_none(),
            "a missing previous db.lbug must fall back"
        );

        // A previous DB with an unclean WAL sidecar: the whole-file copy could
        // lose unflushed rows, so the dispatch declines.
        win_c_build_db(&db, &graph);
        let wal = format!("{}.wal", db.display());
        std::fs::write(&wal, b"unflushed").unwrap();
        assert!(
            with_cwd(&trans, || {
                let mut log = Log::new();
                try_splice_build(&graph, &input, &apg_root, &mut log)
            })
            .is_none(),
            "a WAL sidecar on the previous db must fall back"
        );
        std::fs::remove_file(&wal).unwrap();

        // A full-scan fallback (no phase-2 delta) never splices.
        let mut full = win_c_input(&base, &base, &[]);
        full.reuse = None;
        assert!(
            with_cwd(&trans, || {
                let mut log = Log::new();
                try_splice_build(&graph, &full, &apg_root, &mut log)
            })
            .is_none(),
            "the full-scan path must never splice"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The delta/manifest are shared across worktrees while the
    /// seed is the LOCAL `db.lbug`. When another worktree scans in between, the
    /// shared scan record advances past this worktree's DB; the dispatch must
    /// refuse the seed (falling back to the full load) rather than publish a DB
    /// that is not a full rebuild — and must leave the previous DB untouched.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn splice_dispatch_falls_back_when_the_local_seed_is_stale() {
        let base = std::env::temp_dir().join(format!("apg-splice-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let apg_root = base.join("apg");
        let trans = apg_root.join(specs::TRANS);
        std::fs::create_dir_all(&trans).unwrap();
        let abs = base.join("a.go").to_string_lossy().into_owned();
        let db = splice::db_path(&apg_root);

        // This worktree's local DB was built at content "key-old".
        win_c_build_db(&db, &win_c_fixture(&abs, "old"));
        let before = std::fs::read(&db).unwrap();

        // The shared scan record the delta was derived from names a DIFFERENT
        // tree ("key-other") — another worktree scanned in between.
        let mut input = win_c_input(&base, &base, &["a.go"]);
        input.recorded_content_key = Some("key-other".to_string());
        let next = win_c_fixture(&abs, "new");
        assert!(
            with_cwd(&trans, || {
                let mut log = Log::new();
                try_splice_build(&next, &input, &apg_root, &mut log)
            })
            .is_none(),
            "a seed built from a different tree than the shared record must fall back"
        );
        assert_eq!(
            std::fs::read(&db).unwrap(),
            before,
            "the previous DB must be byte-identical when the splice is refused"
        );

        // The common single-worktree case — the shared record names the local
        // DB's own tree — still splices.
        let mut current = win_c_input(&base, &base, &["a.go"]);
        current.recorded_content_key = Some("key-old".to_string());
        let report = with_cwd(&trans, || {
            let mut log = Log::new();
            try_splice_build(&next, &current, &apg_root, &mut log)
        })
        .expect("a current local seed must still splice");
        assert!(
            report.scan_refreshed,
            "the splice must refresh the Scan row"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Every FULL-LOAD branch of an incremental scan
    /// re-assembles the FULL graph before the load — the target-only delta graph
    /// is never handed to `build_load_files`.
    ///
    /// (a) A genuine mid-sequence DML failure: `install_apply_hook` fails after
    /// the node delete/upsert stage (before any rel re-merge), so the seeded copy
    /// is genuinely half-applied. `try_splice_build` must decline (`None`),
    /// discard the partially mutated seeded copy, leave the previous `db.lbug`
    /// byte-identical and leave no `.db.lbug.seed-*.tmp` sibling behind. The
    /// guard-refusal arms are already pinned by
    /// `splice_dispatch_falls_back_when_ineligible` and
    /// `splice_dispatch_falls_back_when_the_local_seed_is_stale`; neither is
    /// re-tested here.
    ///
    /// (b)(i) A spec-only durable delta — a node file written between scans by a
    /// per-invocation `apg node`-style write — is the delta-vs-full re-assembly
    /// discriminator: a one-file edit leaves unchanged files whose facts live
    /// only in the reuse plan, so the target-only delta graph genuinely differs
    /// from the re-assembled full graph. The previous database's seed predates
    /// the authored row, so `try_splice_build` refuses it (`does not represent
    /// the assembled graph's authored/transient rows`), the `[load] full-load
    /// fallback` line re-assembles the full graph from the buffered target spool
    /// plus the unchanged-file reuse plan, the splice publishes nothing (`full
    /// load skipped` never appears), and the published `db.lbug` equals a
    /// `--force` full rebuild of the same tree on every table.
    ///
    /// (b)(ii) Pending state is pre-empted by `incremental::prepare`, which
    /// returns the full-scan `Prepared(NoPreviousDatabase)` BEFORE the delta path
    /// is chosen (an unsaved DB row must never seed the full universe or a
    /// splice). That is an ELIGIBILITY full scan, not a delta fallback: no
    /// `[scan] incremental:`, no `[load] full-load fallback:` and no
    /// `[load] splice:`. `run_pipeline`'s own pending probe still discards the
    /// derived index, and the published `db.lbug` still equals a `--force` full
    /// rebuild on every table — a genuine full assembly, never a splice.
    ///
    /// Scratch `/tmp` repos only; CANDIDATE binary only
    /// (`global.constraint.no-real-project-test`).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug/fs); run via cargo test-e2e"]
    fn mid_sequence_dml_failure_falls_back_to_the_full_load() {
        /// Every row of every table in a DB file, keyed by
        /// `"<NODE|REL>:<table>:<cells>"` with its multiplicity so a lost or
        /// duplicated row fails. The sole legitimately run-specific property is
        /// the `Scan` row's wall-clock `scanned_at`, normalised so two genuinely
        /// equivalent full assemblies compare equal.
        fn every_table_snapshot(path: &Path) -> BTreeMap<String, usize> {
            let db = Database::new(path, fixture_db_config().read_only(true)).unwrap();
            let conn = Connection::new(&db).unwrap();
            let (names, tables) =
                splice::query_rows(&conn, "CALL show_tables() RETURN name, type").unwrap();
            let name_i = splice::column_index(&names, "name").unwrap();
            let type_i = splice::column_index(&names, "type").unwrap();
            let mut out: BTreeMap<String, usize> = BTreeMap::new();
            for table_row in tables {
                let table = db_text(&table_row, name_i);
                let kind = db_text(&table_row, type_i);
                let (tnames, trows) =
                    splice::query_rows(&conn, &format!("CALL table_info('{table}') RETURN *"))
                        .unwrap();
                let prop_i = splice::column_index(&tnames, "name").unwrap();
                let mut props: Vec<String> = trows.iter().map(|r| db_text(r, prop_i)).collect();
                props.sort();
                let (_, rows) = if kind == "REL" {
                    let mut columns: Vec<String> = vec!["a.fqn".into(), "b.fqn".into()];
                    columns.extend(props.iter().map(|p| format!("r.`{p}`")));
                    splice::query_rows(
                        &conn,
                        &format!("MATCH (a)-[r:{table}]->(b) RETURN {}", columns.join(", ")),
                    )
                    .unwrap()
                } else {
                    let columns: Vec<String> = props.iter().map(|p| format!("n.`{p}`")).collect();
                    splice::query_rows(
                        &conn,
                        &format!("MATCH (n:{table}) RETURN {}", columns.join(", ")),
                    )
                    .unwrap()
                };
                for mut cells in rows {
                    if table == "Scan"
                        && let Some(i) = props.iter().position(|p| p == "scanned_at")
                    {
                        cells[i] = "<scanned-at>".to_string();
                    }
                    *out.entry(format!("{kind}:{table}:{}", cells.join("|")))
                        .or_default() += 1;
                }
            }
            drop(conn);
            drop(db);
            out
        }

        // ---- (a) mid-sequence DML failure --------------------------------
        let apply_base =
            std::env::temp_dir().join(format!("apg-mid-dml-apply-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&apply_base);
        let apply_root = apply_base.join(specs::LAYOUT);
        let trans = apply_root.join(specs::TRANS);
        std::fs::create_dir_all(&trans).unwrap();
        let abs = apply_base.join("a.go").to_string_lossy().into_owned();

        let prev = win_c_fixture(&abs, "old");
        let prev_db = splice::db_path(&apply_root);
        win_c_build_db(&prev_db, &prev);
        let before = std::fs::read(&prev_db).unwrap();

        let mut next = prev.clone();
        {
            use apg::graph::{Location, Node, NodeKind};
            next.nodes.insert(
                "mod.A.g".to_string(),
                Node {
                    kind: NodeKind::Function,
                    location: Some(Location {
                        path: PathBuf::from(&abs),
                        start: 0,
                        end: 1,
                        start_line: 1,
                        end_line: 1,
                    }),
                    ..Node::default()
                },
            );
        }
        next.nodes.get_mut(schema::SCAN_HEAD).unwrap().git_sha = Some("new".to_string());
        next.contains
            .insert(("mod.A".to_string(), "mod.A.g".to_string()));
        let input = win_c_input(&apply_base, &apply_base, &["a.go"]);

        // The one-shot seam fires after the node delete/upsert stage and before
        // the rel re-merge, so the seeded copy is genuinely half-applied.
        splice::install_apply_hook(|| {
            Err(anyhow::Error::msg(
                "injected mid-sequence DML failure (test seam)",
            ))
        });
        let declined = with_cwd(&trans, || {
            let mut log = Log::new();
            try_splice_build(&next, &input, &apply_root, &mut log)
        });
        assert!(
            declined.is_none(),
            "a mid-sequence DML failure must decline the splice and fall back to the full load"
        );
        assert_eq!(
            std::fs::read(&prev_db).unwrap(),
            before,
            "the previous db.lbug must stay byte-identical after a declined splice"
        );
        let seed_temps: Vec<PathBuf> = std::fs::read_dir(&trans)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with(".db.lbug.seed-"))
            })
            .collect();
        assert!(
            seed_temps.is_empty(),
            "a declined splice must discard its partially mutated seeded copy: {seed_temps:?}"
        );
        let apply_log = std::fs::read_to_string(trans.join("apg-frontend.log")).unwrap();
        assert!(
            apply_log.contains("injected mid-sequence DML failure"),
            "the injected failure must be the logged decline cause (it fired after partial DML): {apply_log}"
        );
        let _ = std::fs::remove_dir_all(&apply_base);

        // ---- (b)(i) spec-only durable delta: delta vs full re-assembly ------
        let (stale_base, stale_repo) = winb_scratch("mid-dml-stale-socket", &winb_go_fixture());
        let stale_home = stale_base.join("home");
        let stale_run = |args: &[&str]| -> String {
            let out = winb_run(&stale_repo, &stale_home, args);
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                stale_repo.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stderr).into_owned()
        };
        stale_run(&["init", "."]);
        scratch_commit_all(&stale_repo, "apg init");
        assert!(
            stale_run(&["scan", "."]).contains("[scan] running go frontend"),
            "the cold scan must run the go frontend"
        );

        // A one-fact (body-only) edit of the leaf: the signature is unchanged,
        // so the target set is exactly a/a.go while b/b.go and c/c.go stay in
        // the reuse plan — the delta graph genuinely lacks their units.
        std::fs::write(
            stale_repo.join("a/a.go"),
            "package a\n\n// A is a struct.\ntype A struct {\n\tX int\n}\n\n// Leaf is the leaf function.\nfunc Leaf() int { return 7 }\n",
        )
        .unwrap();
        // A spec-only durable delta written between scans: the previous
        // database's seed predates this authored row, so the splice guard must
        // refuse and re-assemble the full graph.
        let stale_layers = stale_repo.join("apg/layers/global/constraint");
        std::fs::create_dir_all(&stale_layers).unwrap();
        std::fs::write(
            stale_layers.join("mid-dml-probe.json"),
            "{\n  \"layer\": \"global\",\n  \"type\": \"constraint\",\n  \"name\": \"mid-dml-probe\",\n  \"body\": \"The spec-only delta forces the full-load fallback.\"\n}\n",
        )
        .unwrap();

        let inc_err = stale_run(&["scan", "."]);
        assert!(
            inc_err.contains("[scan] incremental: 2 target file(s),"),
            "the one-file edit plus the spec-only node file must take the delta path: {inc_err}"
        );
        assert!(
            !inc_err.contains("0 reusable file(s)"),
            "unchanged files' facts must be in the reuse plan (so the delta graph differs from the full graph): {inc_err}"
        );
        assert!(
            inc_err.contains("does not represent the assembled graph's authored/transient rows"),
            "the splice guard must refuse the unrepresented authored row: {inc_err}"
        );
        assert!(
            inc_err.contains("[load] full-load fallback: re-assembling the full graph"),
            "the full-load branch must re-assemble the full graph: {inc_err}"
        );
        assert!(
            !inc_err.contains("full load skipped"),
            "the guard refusal must not publish a spliced database: {inc_err}"
        );
        let stale_db = stale_repo
            .join(specs::LAYOUT)
            .join(specs::TRANS)
            .join("db.lbug");
        let delta_fallback = every_table_snapshot(&stale_db);
        stale_run(&["scan", ".", "--force"]);
        let forced_full = every_table_snapshot(&stale_db);
        assert_eq!(
            delta_fallback, forced_full,
            "the full-load fallback must equal a --force full rebuild on every table"
        );
        let _ = std::fs::remove_dir_all(&stale_base);

        // ---- (b)(ii) pending state: the eligibility full scan -------------
        let (pending_base, pending_repo) = winb_scratch("mid-dml-pending", &winb_go_fixture());
        let pending_home = pending_base.join("home");
        let pending_run = |args: &[&str]| -> String {
            let out = winb_run(&pending_repo, &pending_home, args);
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                pending_repo.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stderr).into_owned()
        };
        pending_run(&["init", "."]);
        scratch_commit_all(&pending_repo, "apg init");
        assert!(
            pending_run(&["scan", "."]).contains("[scan] running go frontend"),
            "the cold scan must run the go frontend"
        );

        // The same one-file edit, but the database carries an admitted-but-
        // unsaved durable row: `prepare` must pre-empt the delta path.
        std::fs::write(
            pending_repo.join("a/a.go"),
            "package a\n\n// A is a struct.\ntype A struct {\n\tX int\n}\n\n// Leaf is the leaf function.\nfunc Leaf() int { return 9 }\n",
        )
        .unwrap();
        let pending_apg = pending_repo.join(specs::LAYOUT);
        {
            let db = apg::artifacts::ArtifactDb::open(&pending_apg).unwrap();
            db.conn()
                .unwrap()
                .query(
                    "CREATE (n:Requirement {fqn: 'requirements.requirement.pending', body: 'admitted-but-unsaved', updated: 1})",
                )
                .unwrap();
        }
        assert!(
            apg::artifacts::db_has_pending_state(&pending_apg),
            "the fixture must carry the injected pending state"
        );

        let pending_err = pending_run(&["scan", "."]);
        assert!(
            pending_err.contains("[scan] no usable previous worktree database"),
            "pending state must be pre-empted by prepare's full-scan reason: {pending_err}"
        );
        assert!(
            !pending_err.contains("[scan] incremental:"),
            "the pending cause must never choose the delta path: {pending_err}"
        );
        assert!(
            !pending_err.contains("[load] full-load fallback:"),
            "the pending cause is an eligibility full scan, not a delta fallback: {pending_err}"
        );
        assert!(
            !pending_err.contains("[load] splice:"),
            "the pending cause must never splice: {pending_err}"
        );
        assert!(
            pending_err.contains("[load] database carries pending state"),
            "run_pipeline's pending probe must still discard the derived index: {pending_err}"
        );
        let pending_db = pending_apg.join(specs::TRANS).join("db.lbug");
        let pending_full = every_table_snapshot(&pending_db);
        pending_run(&["scan", ".", "--force"]);
        let pending_reference = every_table_snapshot(&pending_db);
        assert_eq!(
            pending_full, pending_reference,
            "the pending-state full scan must equal a --force full rebuild on every table"
        );
        let _ = std::fs::remove_dir_all(&pending_base);
    }

    /// A real scratch-repo `apg scan` (a process spawn plus `db.lbug` I/O):
    /// the emitted per-phase timing report is first-class and truthful on the
    /// real paths. A cold full scan emits
    /// BOTH lines (human `[timing]` + machine `[timing-json]`) carrying all
    /// four phases with NO skip marker; a no-op re-scan of the unchanged repo
    /// takes the freshness fast-path and its report marks the frontend phase
    /// `frontend-skipped`; a content edit forces a normal scan whose report
    /// clears the marker. The in-process model/round-trip assertions stay in
    /// `apg.timing::tests::unit`; this test supplies the real-scan
    /// coverage the acceptance requires. Candidate binary only, against a scratch
    /// `/tmp` git repo (`global.constraint.no-real-project-test`).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn acceptance_scan_emits_per_phase_timing_report_with_fast_path_skip_marker() {
        let base = std::env::temp_dir().join(format!("apg-timing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        // Keep `apg init` hermetic/fast: pre-create the opencode plugin dir so
        // it never shells out to bun install.
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let home_s = home.to_str().unwrap().to_string();

        scratch_repo_init(&repo_dir);
        std::fs::write(repo_dir.join("go.mod"), "module scratch\n\ngo 1.21\n").unwrap();
        std::fs::write(repo_dir.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        scratch_commit_all(&repo_dir, "init source");

        let run_in = |dir: &Path, args: &[&str]| -> std::process::Output {
            let out = testutil::ApgCommand::new(args)
                .cwd(dir)
                .env("HOME", &home_s)
                .output();
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };
        let stderr_of =
            |out: &std::process::Output| String::from_utf8_lossy(&out.stderr).into_owned();
        let machine_report = |stderr: &str| -> apg::timing::TimingReport {
            let line = stderr
                .lines()
                .find(|l| l.starts_with(apg::timing::MACHINE_PREFIX))
                .unwrap_or_else(|| panic!("no machine-readable timing line in: {stderr}"));
            apg::timing::TimingReport::from_machine_line(line)
                .unwrap_or_else(|| panic!("the timing line must parse: {line}"))
        };
        let assert_four_phases = |stderr: &str| {
            assert!(stderr.contains("[timing]"), "human line emitted: {stderr}");
            for key in ["startup=", "frontend=", "ingest-assembly=", "db-load="] {
                assert!(
                    stderr.contains(key),
                    "the timing report must carry {key}: {stderr}"
                );
            }
        };

        run_in(&repo_dir, &["init", "."]);
        scratch_commit_all(&repo_dir, "apg init");

        // ---- (1) cold full scan: all four phases, no skip marker ----
        let cold = stderr_of(&run_in(&repo_dir, &["scan", "."]));
        assert_four_phases(&cold);
        assert!(
            !cold.contains("frontend-skipped"),
            "a full scan must not mark the frontend skipped: {cold}"
        );
        assert!(
            !machine_report(&cold).frontend_skipped(),
            "a full scan's machine line must clear the skip marker"
        );

        // ---- (2) no-op re-scan: fast-path, all four phases + skip marker ----
        let noop = stderr_of(&run_in(&repo_dir, &["scan", "."]));
        assert!(noop.contains("fast-path"), "fast-path verdict: {noop}");
        assert_four_phases(&noop);
        assert!(
            noop.contains("frontend-skipped"),
            "the fast-path must mark the frontend phase skipped: {noop}"
        );
        assert!(
            machine_report(&noop).frontend_skipped(),
            "the fast-path machine line must carry frontend_skipped"
        );

        // ---- (3) a content edit forces a normal scan: the marker clears ----
        std::fs::write(
            repo_dir.join("main.go"),
            "package main\n\nfunc main() { helper() }\n\nfunc helper() {}\n",
        )
        .unwrap();
        let edited = stderr_of(&run_in(&repo_dir, &["scan", "."]));
        assert_four_phases(&edited);
        assert!(
            !edited.contains("frontend-skipped"),
            "a normal scan clears the skip marker: {edited}"
        );
        assert!(
            !machine_report(&edited).frontend_skipped(),
            "the normal scan's machine line must clear the skip marker"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A Java TARGETED scan is edge-exact against a
    /// forced from-scratch FULL scan of the same tree. The enumerated oracle
    /// is the per-rel-type counts (`Calls`/`Uses`/`UnresolvedCall`/
    /// `UnresolvedUse`) AND the `UnresolvedTarget` set by FQN-with-categories
    /// — the exact divergence class measured on jgrapht (the recorded
    /// graph missing 1 914 / extra 2 145, all resolved -> unresolved), scaled
    /// down.
    /// It additionally rejects the javac error-symbol leak: no
    /// `UnresolvedTarget` may carry a project-class simple name or an error
    /// symbol. Candidate binary only, scratch /tmp repo, java-only frontend.
    ///
    /// FIXTURE ROOT (REQUIRED — reproduces the measured root cause): the
    /// sources sit under a MAVEN-LIKE NESTED SOURCE ROOT
    /// (`proj/src/main/java/pkg/...` under the scan root), so the scan root
    /// is NOT a valid package root and a `-sourcepath <scan root>`
    /// is silently INEFFECTIVE — the jgrapht Maven multi-module shape. A
    /// fixture with `pkg/a/A.java` directly under the scan root does NOT
    /// reproduce the divergence and this test deliberately does not use it.
    ///
    /// The fixture also carries a TARGET-package
    /// class (`pkg.b.Target`, referenced from the re-emitted `pkg.b.B`) and an
    /// un-attributable source (`pkg.a.Broken`), so the class dir is
    /// incomplete and the complete project-class index — not the incomplete
    /// class dir — is what must resolve the re-emitted file's references. It
    /// asserts the POSITIVE observable as well: the re-emitted file's calls
    /// and uses into the TARGET-package class appear as their real resolved
    /// FQNs in BOTH scans. With no effective `-sourcepath` context the
    /// re-emitted package's attribution degrades and this test FAILS — the
    /// resolved edges vanish and a bare project-class simple name leaks — the
    /// same FAIL-under-an-incomplete-context / PASS-with-the-corrected-one
    /// shape the frontend-level fixture
    /// demonstrates (`CallGraphBuilderTest.writeIncompleteContextFixture` /
    /// `testIncompleteClassDirStillResolvesTargetPackage`).
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn java_targeted_scan_is_edge_exact_against_a_full_scan() {
        let (base, repo_dir, home, frontend_dir) =
            java_scratch("targeted-exact", &java_edge_exactness_fixture());
        let init = java_run(&repo_dir, &home, &frontend_dir, &["init", "."]);
        assert!(
            init.status.success(),
            "apg init: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        scratch_commit_all(&repo_dir, "apg init");

        // Cold full scan: records the manifest + the shared fact store.
        let cold = java_run(&repo_dir, &home, &frontend_dir, &["scan", "."]);
        assert!(
            cold.status.success(),
            "cold scan: {}",
            String::from_utf8_lossy(&cold.stderr)
        );

        // A body-only edit to `pkg.b.B` (same declarations, same exported
        // signature) in the NESTED source root: `pkg.c` references B and
        // `pkg.b` calls into `pkg.a` AND into the TARGET-package class
        // `pkg.b.Target`, so the targeted scan must resolve across the
        // package edges against the complete project-class index even though
        // `pkg.a.Broken` has left the class dir incomplete.
        std::fs::write(
                repo_dir.join("proj/src/main/java/pkg/b/B.java"),
                "package pkg.b;\n\nimport pkg.a.A;\nimport pkg.a.Util;\n\npublic class B {\n    private final A a = new A();\n    private final Target t = new Target();\n\n    public int bar() { return Util.twice(a.foo()) + t.t() + 1; }\n\n    public Target make() { return new Target(); }\n}\n",
            )
            .unwrap();

        let inc = java_run(&repo_dir, &home, &frontend_dir, &["scan", "."]);
        assert!(
            inc.status.success(),
            "targeted scan: {}",
            String::from_utf8_lossy(&inc.stderr)
        );
        let inc_err = String::from_utf8_lossy(&inc.stderr);
        assert!(
            inc_err.contains("[scan] incremental:"),
            "the targeted scan must be incremental, not a full scan: {inc_err}"
        );
        let inc_counts = java_rel_counts(&repo_dir);
        let inc_unresolved = java_unresolved(&repo_dir);
        let inc_calls = java_edges(&repo_dir, "calls");
        let inc_uses = java_edges(&repo_dir, "uses");
        let class_names = java_project_class_simple_names(&repo_dir);
        // Non-vacuity of the nested-root fixture: `pkg.a.Broken` makes the
        // Java compile batch fail, so javac emits NO bytecode and the
        // targeted scan's class dir holds ZERO `.class` files. The exact
        // resolution asserted below therefore came from the corrected
        // `-sourcepath` (the actual source roots), not from the classpath —
        // if this is non-zero the fixture could pass without the fix.
        let class_files = java_class_file_count(&java_store(&repo_dir));
        assert!(
            class_files == 0,
            "the nested-root fixture must leave the class dir EMPTY (the \
                 dropped `pkg.a.Broken` makes the compile batch fail), so the \
                 targeted scan resolves from `-sourcepath`; found {class_files} \
                 `.class` file(s) — the fixture would pass vacuously via the \
                 bytecode classpath"
        );

        // Forced from-scratch FULL scan of the SAME tree: db.lbug, the shared
        // fact store (`.git/apg/facts.db`) AND the per-worktree
        // toolchain cache cleared — never the incremental run compared
        // against itself.
        std::fs::remove_file(repo_dir.join("apg/.trans/db.lbug")).unwrap();
        let _ = std::fs::remove_dir_all(java_store(&repo_dir));
        clear_shared_fact_store(&repo_dir);
        let full = java_run(&repo_dir, &home, &frontend_dir, &["scan", "."]);
        assert!(
            full.status.success(),
            "full-scan oracle: {}",
            String::from_utf8_lossy(&full.stderr)
        );
        let full_counts = java_rel_counts(&repo_dir);
        let full_unresolved = java_unresolved(&repo_dir);
        let full_calls = java_edges(&repo_dir, "calls");
        let full_uses = java_edges(&repo_dir, "uses");

        assert_eq!(
            inc_counts, full_counts,
            "the per-rel-type counts must be exactly equal (targeted vs forced full)"
        );
        assert_eq!(
            inc_unresolved, full_unresolved,
            "the UnresolvedTarget set by FQN-with-categories must be exactly equal"
        );

        // The POSITIVE observable of the extended fixture: the re-emitted
        // file's references into the TARGET-package class (`pkg.b.Target`)
        // and into the unchanged package (`pkg.a.A`) appear as their real
        // resolved FQNs in the targeted scan AND in the full-scan oracle. A
        // degraded attribution emits a bare project-class simple name (or an
        // error symbol) instead, so this is the assertion the pre-fix
        // implementation fails.
        for (tag, calls, uses) in [
            ("targeted", &inc_calls, &inc_uses),
            ("full", &full_calls, &full_uses),
        ] {
            for (from, to) in [
                ("java.pkg.b.B.bar", "java.pkg.b.Target.t"),
                ("java.pkg.b.B.make", "java.pkg.b.Target.<init>"),
                ("java.pkg.b.B.bar", "java.pkg.a.A.foo"),
            ] {
                assert!(
                    calls.contains(&(from.to_string(), to.to_string())),
                    "{tag}: the resolved call {from} -> {to} must be present \
                         (a degraded context leaks a bare project-class simple \
                         name instead)"
                );
            }
            assert!(
                uses.contains(&(
                    "java.pkg.b.B.make".to_string(),
                    "java.pkg.b.Target".to_string()
                )),
                "{tag}: the resolved use pkg.b.B.make -> pkg.b.Target must be present"
            );
        }

        // No bare project-class simple name and no error symbol in EITHER
        // scan's unresolved set (the javac error-symbol leak, note-87).
        for (tag, set) in [("targeted", &inc_unresolved), ("full", &full_unresolved)] {
            for fqn in set.keys() {
                assert!(
                    !class_names.contains(fqn),
                    "{tag}: UnresolvedTarget {fqn} is a bare project-class simple name"
                );
                assert!(
                    !fqn.contains("<error>") && !fqn.to_lowercase().contains("error:"),
                    "{tag}: UnresolvedTarget {fqn} carries a javac error symbol"
                );
            }
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The first targeted scan after a cold full scan
    /// does not rebuild the Java class cache. With the candidate binary on a
    /// scratch /tmp Java repo and an isolated java-only frontend dir:
    /// (a) the first incremental frontend log reports ZERO
    /// `compiling … unchanged-package file(s)` — the cold full scan seeded
    /// the class cache (the full-scan branch carries the pinned `--cache-dir`
    /// hand-off, with no cache key), and a rebuild of every
    /// unchanged file fails this; (b) the
    /// incremental graph still equals a full scan of the same changed tree
    /// under the enumerated per-rel-type + UnresolvedTarget oracle; (c) the
    /// control — a SEPARATE invocation that
    /// genuinely has no cache hand-off, NEVER the (a) cold scan: the cold scan
    /// always carries the cache flag on the full-scan branch, so requiring it
    /// to write no artifact is unsatisfiable. Invocation: a full scan in a
    /// NON-GIT scratch layout,
    /// where `FactStore::resolve` fails and `incremental::prepare` returns an
    /// empty `store_root` with `FullScanReason::NotAGitRepo`, so
    /// `handoff.cache_dir` stays `None` (there is no cache key). It asserts
    /// non-vacuously that (i) that run's frontend log carries NO
    /// `seeding java class cache for …` line, (ii) NO `surface.tsv`/`classes/`
    /// artifact exists ANYWHERE under that scratch tree — not merely under
    /// the (a) store, so a fabricated/defaulted cache path is caught — and
    /// (iii) the full scan itself SUCCEEDED (a real invocation, not a no-op).
    ///
    /// (a) and (b) are asserted exactly and are never weakened.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn java_first_targeted_scan_after_a_seeded_full_scan_compiles_no_unchanged_package() {
        let (base, repo_dir, home, frontend_dir) =
            java_scratch("class-cache-seed", &java_seeding_fixture());
        let init = java_run(&repo_dir, &home, &frontend_dir, &["init", "."]);
        assert!(
            init.status.success(),
            "apg init: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        scratch_commit_all(&repo_dir, "apg init");

        // Cold FULL scan. The full-scan branch carries the pinned
        // `--cache-dir` hand-off (no cache key, keyless `<cache-dir>/java`
        // layout) and still NO `--targets`, so this scan seeds the Java class
        // surface that the first targeted re-scan consumes.
        let cold = java_run(&repo_dir, &home, &frontend_dir, &["scan", "."]);
        assert!(
            cold.status.success(),
            "cold full scan: {}",
            String::from_utf8_lossy(&cold.stderr)
        );
        let store = java_store(&repo_dir);
        assert!(
            store.is_dir(),
            "the cold scan must create the per-worktree toolchain cache root"
        );
        // Task-33 AC (b): the cold full scan — now carrying the pinned cache
        // hand-off — must actually seed the Java class surface the first
        // targeted re-scan consumes (the mechanism behind (a)).
        assert!(
            java_class_cache_seeded(&store),
            "the cold full scan must seed the java class cache under {}",
            store.display()
        );
        // The class cache is the per-worktree toolchain cache, never the
        // shared fact store: no class-cache MARKER may live under the git
        // common dir (its per-language fact-unit buckets legitimately do).
        let shared = shared_store_root(&repo_dir);
        assert!(
            !shared.join("java/surface.tsv").exists() && !shared.join("java/classes").is_dir(),
            "the java class cache must not live under the shared fact store {}",
            shared.display()
        );

        // Localized body-only edit of the target package.
        std::fs::write(
                repo_dir.join("pkg/target/T.java"),
                "package pkg.target;\n\nimport pkg.dep.Dep;\n\npublic class T {\n    public int go() { return new Dep().v() + 1; }\n}\n",
            )
            .unwrap();

        // First targeted scan after the cold full scan.
        let inc = java_run(&repo_dir, &home, &frontend_dir, &["scan", "."]);
        assert!(
            inc.status.success(),
            "targeted scan: {}",
            String::from_utf8_lossy(&inc.stderr)
        );
        let inc_err = String::from_utf8_lossy(&inc.stderr);
        assert!(
            inc_err.contains("[scan] incremental:"),
            "the first re-scan must be incremental: {inc_err}"
        );

        // (a) the seeded-cache observable: ZERO unchanged-package compiles.
        let log_path = repo_dir.join("apg/.trans/apg-frontend.log");
        let log = std::fs::read_to_string(&log_path)
            .unwrap_or_else(|e| panic!("read {}: {e}", log_path.display()));
        assert!(
            log.contains("running java frontend"),
            "the java frontend must have run: {log}"
        );
        let compiled = java_unchanged_package_compiles(&log).unwrap_or(0);

        let inc_counts = java_rel_counts(&repo_dir);
        let inc_unresolved = java_unresolved(&repo_dir);

        // (b) forced from-scratch FULL scan oracle of the same changed tree:
        // db.lbug, the shared fact store AND the toolchain cache cleared.
        std::fs::remove_file(repo_dir.join("apg/.trans/db.lbug")).unwrap();
        let _ = std::fs::remove_dir_all(&store);
        clear_shared_fact_store(&repo_dir);
        let full = java_run(&repo_dir, &home, &frontend_dir, &["scan", "."]);
        assert!(
            full.status.success(),
            "full-scan oracle: {}",
            String::from_utf8_lossy(&full.stderr)
        );
        let full_counts = java_rel_counts(&repo_dir);
        let full_unresolved = java_unresolved(&repo_dir);

        // (c) control — the genuine no-hand-off case: a full scan in a
        // SEPARATE, NON-GIT scratch layout. `FactStore::resolve` fails there,
        // so `incremental::prepare` returns `FullScanReason::NotAGitRepo`
        // with an empty `store_root` and the hand-off carries neither cache
        // flag. Assert (i) no seeding line, (ii) no class-cache artifact
        // ANYWHERE under this scratch tree, (iii) the full scan succeeded.
        let (nongit_base, nongit_repo, nongit_home, nongit_frontend_dir) =
            java_scratch("class-cache-nogit", &java_seeding_fixture());
        let nongit_init = java_run(
            &nongit_repo,
            &nongit_home,
            &nongit_frontend_dir,
            &["init", "."],
        );
        assert!(
            nongit_init.status.success(),
            "non-git control apg init: {}",
            String::from_utf8_lossy(&nongit_init.stderr)
        );
        scratch_commit_all(&nongit_repo, "apg init");
        // Strip `.git` AFTER init: the layout stays versioned, but
        // `FactStore::resolve` can no longer find a store (NotAGitRepo).
        std::fs::remove_dir_all(nongit_repo.join(".git")).unwrap();
        let nongit = java_run(
            &nongit_repo,
            &nongit_home,
            &nongit_frontend_dir,
            &["scan", "."],
        );
        let mut c_failures: Vec<String> = Vec::new();
        if !nongit.status.success() {
            c_failures.push(format!(
                "(c) the no-hand-off full scan failed: {}",
                String::from_utf8_lossy(&nongit.stderr)
            ));
        }
        let nongit_log_path = nongit_repo.join("apg/.trans/apg-frontend.log");
        let nongit_log = std::fs::read_to_string(&nongit_log_path)
            .unwrap_or_else(|e| panic!("read {}: {e}", nongit_log_path.display()));
        // (iii) a real invocation, not a no-op: the java frontend ran and the
        // scan produced a graph.
        if !nongit_log.contains("running java frontend") {
            c_failures.push("(c) the no-hand-off scan never ran the java frontend".to_string());
        }
        if !nongit_repo.join("apg/.trans/db.lbug").is_file() {
            c_failures.push("(c) the no-hand-off scan wrote no db.lbug".to_string());
        }
        // (i) no seeding line (there was no --cache-dir flag).
        if nongit_log.contains("seeding java class cache for") {
            c_failures
                .push("(c) the no-hand-off full scan seeded the java class cache".to_string());
        }
        // (ii) no class-cache artifact ANYWHERE under the control's scratch
        // tree — a fabricated/defaulted cache path is caught here.
        let mut artifacts: Vec<String> = Vec::new();
        collect_class_cache_artifacts(&nongit_base, &mut artifacts);
        if !artifacts.is_empty() {
            c_failures.push(format!(
                "(c) the no-hand-off full scan wrote class-cache artifacts: {artifacts:?}"
            ));
        }
        let _ = std::fs::remove_dir_all(&nongit_base);

        // Report ALL THREE ACs from one run: the test still fails if any is
        // violated, but a failure names every measured number.
        let mut failures: Vec<String> = Vec::new();
        failures.extend(c_failures);
        if compiled != 0 {
            failures.push(format!(
                "(a) the first targeted scan compiled {compiled} unchanged-package file(s) \
                     (expected ZERO — the cold full scan seeded the class cache)"
            ));
        }
        if inc_counts != full_counts {
            failures.push(format!(
                "(b) per-rel-type counts differ: incremental {inc_counts:?} vs full {full_counts:?}"
            ));
        }
        if inc_unresolved != full_unresolved {
            failures.push(format!(
                    "(b) UnresolvedTarget sets differ: incremental {inc_unresolved:?} vs full {full_unresolved:?}"
                ));
        }
        assert!(
            failures.is_empty(),
            "task-25 AC(s) violated:\n{}\n\nLog tail:\n{}",
            failures.join("\n"),
            log.lines().rev().take(12).collect::<Vec<_>>().join("\n")
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The candidate `apg` scan of a scratch /tmp
    /// DEFAULT-PACKAGE Java repo — no `package` declaration anywhere — must
    /// materialise a `java` Language root that Contains the non-empty
    /// `(default)` module, hang the package-less File under that module,
    /// render the top-level class with no leading dot
    /// (`java.(default).Widget`), and expose the whole
    /// Module→File→Struct subtree to the module-based tools (the
    /// `apg_module_structs` two-hop query). Candidate binary only, scratch
    /// /tmp repo, isolated java-only frontend dir
    /// (`global.constraint.no-real-project-test`).
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn java_default_package_identity_end_to_end() {
        let (base, repo_dir, home, frontend_dir) = java_scratch(
            "default-package",
            &[
                (
                    "Widget.java",
                    "public class Widget {\n    public int size() { return 1; }\n}\n",
                ),
                (
                    "Gadget.java",
                    "class Gadget {\n    static class Inner { int v() { return 2; } }\n}\n",
                ),
            ],
        );
        let init = java_run(&repo_dir, &home, &frontend_dir, &["init", "."]);
        assert!(
            init.status.success(),
            "apg init: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        scratch_commit_all(&repo_dir, "apg init");

        let scan = java_run(&repo_dir, &home, &frontend_dir, &["scan", "."]);
        assert!(
            scan.status.success(),
            "scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );

        // The graph view: the `java` Language root, the default-package
        // module, the package-less File and the top-level structs.
        let records = db_records(&repo_dir);
        let nodes: BTreeSet<(String, String)> = records
            .iter()
            .filter_map(|r| {
                let ty = r.get("type").and_then(|t| t.as_str())?;
                let fqn = r.get("fqn").and_then(|f| f.as_str())?;
                matches!(ty, "language" | "module" | "file" | "struct")
                    .then(|| (ty.to_string(), fqn.to_string()))
            })
            .collect();
        let contains: BTreeSet<(String, String)> = records
            .iter()
            .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("contains"))
            .map(|r| {
                (
                    r.get("from")
                        .and_then(|f| f.as_str())
                        .unwrap_or("")
                        .to_string(),
                    r.get("to")
                        .and_then(|t| t.as_str())
                        .unwrap_or("")
                        .to_string(),
                )
            })
            .collect();

        assert!(
            nodes.contains(&("language".to_string(), "java".to_string())),
            "the scan must materialise a `java` Language root; nodes: {nodes:?}"
        );
        assert!(
            nodes.contains(&("module".to_string(), "java.(default)".to_string())),
            "the default package must emit a non-empty module record; nodes: {nodes:?}"
        );
        assert!(
            contains.contains(&("java".to_string(), "java.(default)".to_string())),
            "the `java` Language root must Contain the default-package module; \
                 contains: {contains:?}"
        );

        // The package-less File hangs under the non-empty module: the
        // File's parent is the Module→File Contains edge (the database carries
        // the repo-relative File fqn, never the absolute checkout path).
        let widget_file = nodes
            .iter()
            .find(|(ty, fqn)| ty == "file" && fqn.ends_with("Widget.java"))
            .map(|(_, fqn)| fqn.clone())
            .unwrap_or_else(|| panic!("no File record for Widget.java; nodes: {nodes:?}"));
        assert!(
            !widget_file.starts_with('/'),
            "the File fqn is the repo-relative identity: {widget_file}"
        );
        assert!(
            contains.contains(&("java.(default)".to_string(), widget_file.clone())),
            "the package-less File's parent must be the default-package module; \
                 contains: {contains:?}"
        );

        // The top-level class renders with the module parent and NO leading
        // dot: `java.(default).Widget` (a bare `.Widget` would be the
        // package-less bug this phase fixes).
        assert!(
            nodes.contains(&("struct".to_string(), "java.(default).Widget".to_string())),
            "the top-level class fqn must be `java.(default).Widget`; nodes: {nodes:?}"
        );
        assert!(
            !nodes
                .iter()
                .any(|(ty, fqn)| ty.as_str() == "struct" && fqn.starts_with('.')),
            "no struct fqn may carry a leading dot; nodes: {nodes:?}"
        );
        assert!(
            contains.contains(&(widget_file.clone(), "java.(default).Widget".to_string())),
            "the File must Contain its top-level class; contains: {contains:?}"
        );

        // Module-based tools: the `apg_module_structs` two-hop query — run
        // through the candidate `apg query` against the scratch DB —
        // enumerates the Module→File→Struct subtree.
        let q = java_run(
            &repo_dir,
            &home,
            &frontend_dir,
            &[
                "query",
                "MATCH (m:Module {fqn: 'java.(default)'})-[:Contains]->(:File)-[:Contains]->(s:Struct) RETURN s.fqn ORDER BY s.fqn",
            ],
        );
        assert!(
            q.status.success(),
            "module_structs query: {}",
            String::from_utf8_lossy(&q.stderr)
        );
        let qout = String::from_utf8_lossy(&q.stdout).into_owned();
        assert!(
            qout.contains("java.(default).Widget"),
            "apg_module_structs must enumerate the default-package class: {qout}"
        );
        assert!(
            qout.contains("java.(default).Gadget"),
            "apg_module_structs must enumerate every default-package class: {qout}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    // -------------------------------------------------------------------
    // Phase-05 Rust all-manifest discovery / isolation acceptance
    // (tasks 5, 6, 9). Scratch /tmp `Repo::new` fixtures + CANDIDATE binary
    // only — never a real checkout (global.constraint.no-real-project-test).
    // A real rust-frontend build + scan is real I/O, so every one is
    // `#[ignore]`-and-invoke (global.constraint.test-tier-boundaries).
    // -------------------------------------------------------------------

    /// Fixture discovery acceptance — (a) a nested
    /// non-workspace crate yields BOTH its Module node and its symbols;
    /// (b) a `[workspace]` yields each project exactly once; (c) a nested
    /// Cargo project under `.worktrees/` is NOT discovered; (d) a generated
    /// `.rs` under `target/` (incl. the `src/rustlib/target/**/out/*.rs`
    /// shape) produces NO code node. Scratch /tmp fixtures, candidate
    /// binary, opt-in only.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/rust frontend build); run via cargo test-e2e"]
    fn rust_all_manifest_discovery_nested_workspace_and_exclusions() {
        let home = std::env::temp_dir().join(format!("apg-rustdisc-home-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();

        // (a) NESTED NON-WORKSPACE CRATE: root package + nested package with
        // its own manifest/lock, NOT a `[workspace]` member. BOTH the nested
        // crate's Module node AND its declared symbols must appear.
        let nested = apg::testutil::Repo::new("rust-disc-nested");
        nested.write(
            "Cargo.toml",
            "[package]\nname = \"root-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        nested.write(
            "src/lib.rs",
            "pub struct RootThing;\npub fn root_fn() -> i32 { 1 }\n",
        );
        nested.write(
            "nested/Cargo.toml",
            "[package]\nname = \"nested-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        nested.write(
                "nested/Cargo.lock",
                "# This file is automatically @generated by Cargo.\nversion = 4\n\n[[package]]\nname = \"nested-app\"\nversion = \"0.1.0\"\n",
            );
        nested.write(
            "nested/src/lib.rs",
            "pub struct NestedThing;\npub fn nested_fn() -> i32 { 2 }\n",
        );
        nested.commit_all("fixture");
        let scan = winb_run(&nested.root, &home, &["scan", ".", "--language", "rust"]);
        assert!(
            scan.status.success(),
            "(a) nested non-workspace scan failed:\n{}",
            String::from_utf8_lossy(&scan.stderr)
        );
        let recs = db_records(&nested.root);
        let modules = db_module_counts(&recs);
        assert_eq!(
            modules.get("rust.nested-app"),
            Some(&1),
            "(a) the nested crate's Module node must appear exactly once: {modules:?}"
        );
        assert_eq!(
            modules.get("rust.root-app"),
            Some(&1),
            "(a) root module: {modules:?}"
        );
        let symbols = db_symbol_fqns(&recs);
        assert!(
            symbols.contains("rust.nested-app.NestedThing")
                && symbols.contains("rust.nested-app.nested_fn"),
            "(a) the nested crate's declared symbols must appear: {symbols:?}"
        );
        assert!(
            symbols.contains("rust.root-app.RootThing"),
            "(a) the root crate's symbols must appear: {symbols:?}"
        );
        let _ = std::fs::remove_dir_all(&nested.root);

        // (b) WORKSPACE: each member exactly once, discovered-project count
        // equal to the workspace's project count (2).
        let ws = apg::testutil::Repo::new("rust-disc-workspace");
        ws.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crate-a\", \"crate-b\"]\nresolver = \"2\"\n",
        );
        ws.write(
            "crate-a/Cargo.toml",
            "[package]\nname = \"crate-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        ws.write("crate-a/src/lib.rs", "pub struct AThing;\n");
        ws.write(
            "crate-b/Cargo.toml",
            "[package]\nname = \"crate-b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        ws.write("crate-b/src/lib.rs", "pub struct BThing;\n");
        ws.commit_all("fixture");
        let scan = winb_run(&ws.root, &home, &["scan", ".", "--language", "rust"]);
        assert!(
            scan.status.success(),
            "(b) workspace scan failed:\n{}",
            String::from_utf8_lossy(&scan.stderr)
        );
        let recs = db_records(&ws.root);
        let modules = db_module_counts(&recs);
        assert_eq!(
            modules.get("rust.crate-a"),
            Some(&1),
            "(b) crate-a must be discovered exactly once: {modules:?}"
        );
        assert_eq!(
            modules.get("rust.crate-b"),
            Some(&1),
            "(b) crate-b must be discovered exactly once: {modules:?}"
        );
        // Count only the RUST crate modules: the bundled structural scanner
        // now legitimately mints `toml.`/`json.`/`misc.` modules for the
        // tracked manifest/config files, so the total module set is no
        // longer code-only. `rust.` is the Rust stream root, so this scopes
        // the discovered-project count to the crates under test.
        let rust_project_total: usize = modules
            .iter()
            .filter(|(fqn, _)| fqn.starts_with("rust."))
            .map(|(_, n)| *n)
            .sum();
        assert_eq!(
            rust_project_total, 2,
            "(b) discovered Rust projects must equal the workspace's 2 projects: {modules:?}"
        );
        let symbols = db_symbol_fqns(&recs);
        assert!(
            symbols.contains("rust.crate-a.AThing") && symbols.contains("rust.crate-b.BThing"),
            "(b) each member's symbols must appear: {symbols:?}"
        );
        let _ = std::fs::remove_dir_all(&ws.root);

        // (c) `.worktrees/` EXCLUSION: a nested Cargo project under it is not
        // discovered (no module node; its FQNs absent).
        let wt = apg::testutil::Repo::new("rust-disc-worktrees");
        wt.write(
            "Cargo.toml",
            "[package]\nname = \"wt-root\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        wt.write("src/lib.rs", "pub struct WtRoot;\n");
        wt.write(
            ".worktrees/hidden/Cargo.toml",
            "[package]\nname = \"hidden-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        wt.write(".worktrees/hidden/src/lib.rs", "pub struct HiddenThing;\n");
        wt.commit_all("fixture");
        let scan = winb_run(&wt.root, &home, &["scan", ".", "--language", "rust"]);
        assert!(
            scan.status.success(),
            "(c) .worktrees scan failed:\n{}",
            String::from_utf8_lossy(&scan.stderr)
        );
        let recs = db_records(&wt.root);
        let modules = db_module_counts(&recs);
        assert!(
            !modules.contains_key("hidden-app"),
            "(c) a crate under .worktrees/ must not be discovered: {modules:?}"
        );
        let symbols = db_symbol_fqns(&recs);
        assert!(
            !symbols.iter().any(|f| f.contains("HiddenThing")),
            "(c) a .worktrees/ crate's symbols must be absent: {symbols:?}"
        );
        assert!(
            symbols.contains("rust.wt-root.WtRoot"),
            "(c) the real root crate must still be discovered: {symbols:?}"
        );
        let _ = std::fs::remove_dir_all(&wt.root);

        // (d) GENERATED-TREE EXCLUSION. PART 1: a Cargo project under
        // `target/` is never a scan root. PART 2: no File/Module/Struct/
        // Function may carry a path under `target/` — including the
        // `src/rustlib/target/**/out/*.rs` shape, where a nested crate sits
        // beside its own generated tree.
        let gen_repo = apg::testutil::Repo::new("rust-disc-generated");
        gen_repo.write(
            "Cargo.toml",
            "[package]\nname = \"gen-root\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        gen_repo.write("src/lib.rs", "pub struct GenRoot;\n");
        gen_repo.write(
            "target/nested-crate/Cargo.toml",
            "[package]\nname = \"target-crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        gen_repo.write(
            "target/nested-crate/src/lib.rs",
            "pub struct TargetCrateThing;\n",
        );
        gen_repo.write(
            "target/gen/out/generated.rs",
            "pub struct GeneratedInTarget;\n",
        );
        gen_repo.write(
            "src/rustlib/Cargo.toml",
            "[package]\nname = \"rustlib-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        gen_repo.write("src/rustlib/src/lib.rs", "pub struct RustlibThing;\n");
        gen_repo.write(
            "src/rustlib/target/debug/build/x/out/generated.rs",
            "pub struct OutDirThing;\n",
        );
        gen_repo.commit_all("fixture");
        let scan = winb_run(&gen_repo.root, &home, &["scan", ".", "--language", "rust"]);
        assert!(
            scan.status.success(),
            "(d) generated-tree scan failed:\n{}",
            String::from_utf8_lossy(&scan.stderr)
        );
        let recs = db_records(&gen_repo.root);
        let symbols = db_symbol_fqns(&recs);
        // Non-vacuous: the crate BESIDE the generated tree was loaded, so
        // the exclusion is exercised against a live scan, not an empty one.
        assert!(
            symbols
                .iter()
                .any(|f| f == "rust.rustlib-fixture.RustlibThing"),
            "(d) the crate beside the generated tree must be discovered: {symbols:?}"
        );
        let leaked: Vec<String> = db_code_locations(&recs)
            .into_iter()
            .filter(|p| under_component(&gen_repo.root, p, "target"))
            .collect();
        assert!(
            leaked.is_empty(),
            "(d) no code node may be drawn from a generated target/ path: {leaked:?}"
        );
        for absent in ["GeneratedInTarget", "TargetCrateThing", "OutDirThing"] {
            assert!(
                !symbols.iter().any(|f| f.contains(absent)),
                "(d) `{absent}` must never be a code node: {symbols:?}"
            );
        }
        assert!(
            !db_module_counts(&recs).contains_key("target-crate"),
            "(d) a Cargo project under target/ must not be discovered"
        );
        let _ = std::fs::remove_dir_all(&gen_repo.root);

        let _ = std::fs::remove_dir_all(&home);
    }

    /// Nested-FQN acceptance on a scratch /tmp fixture
    /// reproducing the src/rustlib condition — ROOT package `apg` + NESTED
    /// non-workspace crate `apg-rustfrontend` (own manifest + lock, two
    /// differing package names). Candidate binary only; no real checkout.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/rust frontend build); run via cargo test-e2e"]
    fn rust_nested_fqn_clean_and_unshadowed() {
        let home = std::env::temp_dir().join(format!("apg-rustfqn-home-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let repo = apg::testutil::Repo::new("rust-nested-fqn");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"apg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        repo.write(
            "src/lib.rs",
            "pub struct RootApi;\npub fn root_entry() -> i32 { 1 }\n",
        );
        repo.write(
                "src/rustlib/Cargo.toml",
                "[package]\nname = \"apg-rustfrontend\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[[bin]]\nname = \"rustfrontend\"\npath = \"src/main.rs\"\n",
            );
        repo.write(
                "src/rustlib/Cargo.lock",
                "# This file is automatically @generated by Cargo.\nversion = 4\n\n[[package]]\nname = \"apg-rustfrontend\"\nversion = \"0.1.0\"\n",
            );
        repo.write(
            "src/rustlib/src/main.rs",
            "pub struct Scanner;\nfn main() {}\n",
        );
        repo.commit_all("fixture");

        // (1) NO same-kind collision panic: the scan exits 0 with no `claim`
        // panic text.
        let scan = winb_run(&repo.root, &home, &["scan", ".", "--language", "rust"]);
        let stdout = String::from_utf8_lossy(&scan.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&scan.stderr).into_owned();
        assert!(scan.status.success(), "(1) scan must exit 0:\n{stderr}");
        for needle in ["FQN collision", "panicked", "duplicate project node"] {
            assert!(
                !stdout.contains(needle) && !stderr.contains(needle),
                "(1) scan output must carry no `{needle}`:\n{stdout}\n{stderr}"
            );
        }

        // (2) ZERO SHADOWED MODULES — positively, by feeding the fixture's
        // emitted scanner records through the in-process ingestor. The CLI
        // logs the shadow warning only when the count is > 0, so the
        // absence of that line alone is vacuous.
        let records = rust_frontend_records(&repo.root);
        assert!(
            !records.is_empty(),
            "(2) the rust frontend must emit scanner records"
        );
        let (_graph, report) = apg::ingest::ingest(
            records,
            &apg::ingest::IngestOptions {
                blacklist: &[],
                language: "rust",
                config: None,
                base: None,
            },
            None,
        );
        assert_eq!(
            report.shadowed_modules, 0,
            "(2) the nested crate's module must not be shadowed"
        );
        assert_eq!(
            report.shadowed_functions, 0,
            "(2) no function may be shadowed"
        );
        assert!(
            !stdout.contains("module(s) shadowed by a type of the same name")
                && !stderr.contains("module(s) shadowed by a type of the same name"),
            "(2) the real scan must emit no shadow line:\n{stdout}\n{stderr}"
        );

        // (3) ROOTING-AGNOSTIC FQN cleanliness: normalize a leading `<lang>.`
        // root away, then assert the nested crate's identity is
        // `apg-rustfrontend` exactly once, disjoint from the root package's
        // `apg`, with each crate's symbols under its own identity.
        let recs = db_records(&repo.root);
        let modules: std::collections::BTreeMap<String, usize> = db_module_counts(&recs)
            .into_iter()
            .map(|(k, v)| (strip_lang_root(&k), v))
            .collect();
        assert_eq!(
            modules.get("apg-rustfrontend"),
            Some(&1),
            "(3) the nested crate's identity must be present exactly once: {modules:?}"
        );
        assert_eq!(
            modules.get("apg"),
            Some(&1),
            "(3) the root package's identity must be present exactly once: {modules:?}"
        );
        let symbols: BTreeSet<String> = db_symbol_fqns(&recs)
            .into_iter()
            .map(|f| strip_lang_root(&f))
            .collect();
        assert!(
            symbols.contains("apg-rustfrontend.Scanner"),
            "(3) the nested crate's symbol must hang under its own identity: {symbols:?}"
        );
        assert!(
            symbols.contains("apg.RootApi"),
            "(3) the root package's symbol must hang under `apg`: {symbols:?}"
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Rust build-isolation acceptance, in-process
    /// over the real repo — the same pattern as
    /// `cargo_manifest_and_lockfile_declare_release_version`. Reads the real
    /// `Cargo.toml`/`Cargo.lock`/`build.rs` and the real build artifacts
    /// under the resolved target dir (real filesystem I/O), so it is
    /// `#[ignore]`-and-invoke. (A) root workspace membership unchanged;
    /// (B) a separate rustlib lockfile distinct from the root's;
    /// (C) build.rs still compiles rustlib into its resolved target dir — the
    /// shared `$CARGO_TARGET_DIR/release/` when set, else its isolated one.
    #[test]
    #[ignore = "e2e tier: real I/O (repo files/build artifacts under the resolved target dir); run via cargo test-e2e"]
    fn rust_build_isolation_preserved() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

        // (A) ROOT WORKSPACE MEMBERSHIP UNCHANGED: no `[workspace]` table and
        // no `members` entry naming `src/rustlib`.
        let root_manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
        assert!(
            !root_manifest.contains("[workspace]"),
            "(A) the root Cargo.toml must declare no [workspace] table"
        );
        assert!(
            !root_manifest.contains("src/rustlib"),
            "(A) the root Cargo.toml must not name src/rustlib (build isolation)"
        );
        assert!(
            !root_manifest
                .lines()
                .any(|l| l.trim().starts_with("members")),
            "(A) the root Cargo.toml must declare no workspace `members`"
        );

        // (B) SEPARATE LOCKFILE: src/rustlib is a standalone `[package]` with
        // its own lock carrying the pinned rust-analyzer git deps, DISTINCT
        // from the root lock (a merged/root lock would mean membership).
        let rustlib_manifest =
            std::fs::read_to_string(root.join("src/rustlib/Cargo.toml")).unwrap();
        assert!(
            rustlib_manifest.contains("[package]")
                && rustlib_manifest.contains("name = \"apg-rustfrontend\""),
            "(B) src/rustlib/Cargo.toml must be a standalone [package]"
        );
        assert!(
            rustlib_manifest.contains("edition = \"2021\""),
            "(B) src/rustlib must stay edition 2021"
        );
        let root_lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
        let rustlib_lock_path = root.join("src/rustlib/Cargo.lock");
        assert!(
            rustlib_lock_path.is_file(),
            "(B) src/rustlib/Cargo.lock must exist"
        );
        let rustlib_lock = std::fs::read_to_string(&rustlib_lock_path).unwrap();
        assert!(
            rustlib_lock.contains("name = \"apg-rustfrontend\""),
            "(B) the rustlib lock must pin its own package"
        );
        assert!(
            rustlib_lock.contains("git+https://github.com/rust-lang/rust-analyzer"),
            "(B) the rustlib lock must carry the pinned rust-analyzer git-dependency crates"
        );
        assert_ne!(
            root_lock, rustlib_lock,
            "(B) the rustlib lock must be distinct from the root lock"
        );
        assert!(
            !root_lock.contains("apg-rustfrontend")
                && !root_lock.contains("git+https://github.com/rust-lang/rust-analyzer"),
            "(B) the root lock must not carry the rustlib package or its git deps"
        );

        // (C) BUILD.RS STILL COMPILES RUSTLIB IN ISOLATION: `cargo build
        // --manifest-path src/rustlib/Cargo.toml ... --release --bin
        // rustfrontend`, targeting the resolved target dir
        // (`$CARGO_TARGET_DIR/release/` when set, else the isolated
        // `src/rustlib/target/release/`; ALWAYS `--release`, independent of
        // the outer cargo profile).
        let build_rs = std::fs::read_to_string(root.join("build.rs")).unwrap();
        assert!(
            build_rs.contains("--manifest-path") && build_rs.contains("src/rustlib/Cargo.toml"),
            "(C) build.rs must build via --manifest-path src/rustlib/Cargo.toml"
        );
        assert!(
            build_rs.contains("--bin") && build_rs.contains("rustfrontend"),
            "(C) build.rs must build the rustfrontend bin"
        );
        // build.rs compiles rustlib with `--release` regardless of the outer
        // cargo profile, then stages it into the active profile's frontends
        // dir. The artifact lands in the shared `$CARGO_TARGET_DIR/release/`
        // when that variable is set (build.rs's `frontend_artifact`), and in
        // the isolated `src/rustlib/target/release/` otherwise.
        let rustfrontend = match std::env::var("CARGO_TARGET_DIR") {
            Ok(dir) if !dir.is_empty() => PathBuf::from(dir).join("release/rustfrontend"),
            _ => root.join("src/rustlib/target/release/rustfrontend"),
        };
        assert!(
            rustfrontend.is_file(),
            "(C) the rustfrontend must be built into {} — \
                 run `cargo build` (build.rs compiles it there)",
            rustfrontend.display()
        );
        let profile_dir = apg::testutil::apg_bin()
            .parent()
            .expect("apg binary has a parent")
            .to_path_buf();
        let root_artifact = profile_dir.join("rustfrontend");
        assert!(
            !root_artifact.exists(),
            "(C) the rustfrontend must NOT be compiled into the root target dir: {}",
            root_artifact.display()
        );
    }

    /// A JS-only scratch repo exercising ALL FOUR
    /// accepted JS extensions (`.js`/`.jsx`/`.mjs`/`.cjs`) through the real
    /// candidate binary + the built unified frontend. Each extension is
    /// ACCEPTED and yields a File node, the module, its declared symbols, and
    /// a resolve-only edge; `node_modules` is skipped entirely.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary); run via cargo test-e2e"]
    fn js_only_repo_accepts_all_four_js_extensions() {
        assert!(ts_frontend_artifact().is_file());
        let (base, repo_dir, home) = js_scratch("js-only", &js_only_fixture());
        let scan = winb_run(&repo_dir, &home, &["scan", "."]);
        let stderr = String::from_utf8_lossy(&scan.stderr).to_string();
        assert!(scan.status.success(), "scan failed: {stderr}");

        let records = db_records(&repo_dir);
        let files = db_file_paths(&records);
        // fix-module-identity phase-02: a package-less repo identifies its
        // one module from the repo-relative base (`root`), never the
        // checkout/scan-root directory basename (`repo`). The old synthetic
        // `js.repo` module is gone
        // (`requirements.constraint.no-checkout-named-module`).
        assert!(
            !db_modules(&records).contains("js.repo"),
            "no module may be named after the checkout/scan-root basename: {:?}",
            db_modules(&records)
        );

        for rel in ["calc.js", "widget.jsx", "esm.mjs", "cjs.cjs"] {
            let abs = db_file_ending(&records, &format!("/{rel}"))
                .unwrap_or_else(|| panic!("{rel} must be accepted as a File node: {files:?}"));
            // Exactly ONE module identity parents each source file: no file
            // is emitted twice (once per recursive package walk).
            let parents: BTreeSet<String> = records
                .iter()
                .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("contains"))
                .filter(|r| r.get("to").and_then(|t| t.as_str()) == Some(abs.as_str()))
                .filter_map(|r| r.get("from").and_then(|f| f.as_str()).map(str::to_string))
                .collect();
            assert_eq!(
                parents.len(),
                1,
                "{rel} must be emitted under exactly one module identity: {parents:?}"
            );
            let syms = db_symbols_at(&records, &abs);
            assert!(!syms.is_empty(), "{rel} must declare symbols: {syms:?}");
            let edges = db_edge_types_from(&records, &syms);
            assert!(
                !edges.is_empty(),
                "{rel} must emit a resolve-only edge (Calls/Uses/Unresolved*): {edges:?}"
            );
        }

        // node_modules is skipped: no File/symbol node is drawn from it.
        assert!(
            files.iter().all(|f| !f.contains("/node_modules/")),
            "node_modules must not be scanned: {files:?}"
        );
        assert!(
            records.iter().all(|r| {
                !r.get("path")
                    .and_then(|p| p.as_str())
                    .is_some_and(|p| p.contains("/node_modules/"))
            }),
            "no symbol may be drawn from node_modules"
        );

        assert!(
            stderr.contains("Languages: js"),
            "a JS-only repo must auto-detect the js id: {stderr}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A mixed JS/TS scratch repo scanned ONCE under
    /// the unified frontend (`ts` id). BOTH resolution directions resolve to
    /// the real declared project symbol (never Unresolved): a `.js` import of
    /// a `.ts` definition and a `.ts` import of a `.js` definition. Also
    /// `package.json` `main`/`exports` self-name resolution and `.d.ts`
    /// declaration handling.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary); run via cargo test-e2e"]
    fn mixed_js_ts_repo_resolves_both_directions() {
        assert!(ts_frontend_artifact().is_file());
        let (base, repo_dir, home) = js_scratch("mixed-js-ts", &mixed_js_ts_fixture());
        let scan = winb_run(&repo_dir, &home, &["scan", "."]);
        let stderr = String::from_utf8_lossy(&scan.stderr).to_string();
        assert!(scan.status.success(), "scan failed: {stderr}");
        // One frontend, one id: a TS-detected mixed repo never runs js+ts.
        assert!(
            stderr.contains("Languages: ts"),
            "a mixed repo scans once under ts: {stderr}"
        );
        assert!(
            !stderr.contains("Languages: js"),
            "js must be suppressed when ts is present: {stderr}"
        );

        let records = db_records(&repo_dir);
        let symbols = db_symbol_fqns(&records);
        assert!(
            records.iter().any(|r| {
                r.get("type").and_then(|t| t.as_str()) == Some("calls")
                    && r.get("from").and_then(|f| f.as_str())
                        == Some("ts.mixed.src.jsconsumer.useTs")
                    && r.get("to").and_then(|t| t.as_str()) == Some("ts.mixed.src.tsdef.tsHelper")
            }),
            "direction A: a .js import must resolve to its .ts definition (a real FQN, not \
                 Unresolved): {records:?}"
        );
        assert!(
            records.iter().any(|r| {
                r.get("type").and_then(|t| t.as_str()) == Some("calls")
                    && r.get("from").and_then(|f| f.as_str())
                        == Some("ts.mixed.src.tsconsumer.useJs")
                    && r.get("to").and_then(|t| t.as_str()) == Some("ts.mixed.src.jsdef.jsHelper")
            }),
            "direction B: a .ts import must resolve to its .js definition (a real FQN, not \
                 Unresolved): {records:?}"
        );
        assert!(symbols.contains("ts.mixed.src.tsdef.tsHelper"));
        assert!(symbols.contains("ts.mixed.src.jsdef.jsHelper"));

        // package.json `main`/`exports`: the self-name import reaches the
        // declared `src/index.js` symbol (a real resolved target).
        assert!(
            records.iter().any(|r| {
                r.get("type").and_then(|t| t.as_str()) == Some("calls")
                    && r.get("from").and_then(|f| f.as_str())
                        == Some("ts.mixed.src.selfconsumer.useIndex")
                    && r.get("to").and_then(|t| t.as_str())
                        == Some("ts.mixed.src.index.indexHelper")
            }),
            "package.json main/exports resolution must reach the declared symbol: {records:?}"
        );

        // A JS workspace package resolved by NAME exercises the
        // `workspaceHost` JS-candidate path (task-22's extension: a `.js`
        // `index` candidate resolves without a build step). fix-module-
        // identity phase-02: `collectSources` skips the nested discovered-
        // package directory, so the workspace package's file is collected
        // under the workspace package ONLY — it is never re-emitted under
        // the recursive root package
        // (`requirements.constraint.no-checkout-named-module`).
        let lib_symbols: BTreeSet<String> = symbols
            .iter()
            .filter(|f| f.ends_with(".index.libHelper"))
            .cloned()
            .collect();
        assert_eq!(
            lib_symbols,
            BTreeSet::from(["ts.mixed-lib.index.libHelper".to_string()]),
            "a nested workspace file must be emitted under exactly one module identity: {symbols:?}"
        );
        assert!(
            !symbols.iter().any(|f| f.starts_with("ts.mixed.lib.")),
            "the nested package's files must not be re-emitted under the recursive root: {symbols:?}"
        );
        // The nested package's File node is contained by exactly one module.
        let lib_file =
            db_file_ending(&records, "/lib/index.js").expect("lib/index.js must be a File node");
        let lib_parents: BTreeSet<String> = records
            .iter()
            .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("contains"))
            .filter(|r| r.get("to").and_then(|t| t.as_str()) == Some(lib_file.as_str()))
            .filter_map(|r| r.get("from").and_then(|f| f.as_str()).map(str::to_string))
            .collect();
        assert_eq!(
            lib_parents,
            BTreeSet::from(["ts.mixed-lib".to_string()]),
            "lib/index.js must be contained by exactly one module identity: {lib_parents:?}"
        );
        assert!(
            records.iter().any(|r| {
                r.get("type").and_then(|t| t.as_str()) == Some("calls")
                    && r.get("from").and_then(|f| f.as_str())
                        == Some("ts.mixed.src.selfconsumer.useLib")
                    && r.get("to")
                        .and_then(|t| t.as_str())
                        .is_some_and(|t| lib_symbols.contains(t))
            }),
            "a named JS workspace import must resolve through the JS candidate path: {records:?}"
        );

        // `.d.ts` handling: the declaration is a File node and its interface
        // is a project symbol used by the `.ts` consumer.
        assert!(
            db_file_ending(&records, "/src/types.d.ts").is_some(),
            "the .d.ts declaration file must be scanned"
        );
        assert!(
            symbols.contains("ts.mixed.src.types.Config"),
            "the .d.ts interface must be a project symbol: {symbols:?}"
        );
        assert!(
            db_resolved_edge_targets(&records).contains("ts.mixed.src.types.Config"),
            "the .d.ts interface must be a resolved uses target: {records:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A scratch repo whose JavaScript uses dynamic
    /// `require(expr)` and computed member access. The never-fabricate rule
    /// holds: only `unresolved_call`/`unresolved_use` edges leave the
    /// fixture's functions, each unresolved target carries a category, and
    /// there are ZERO guessed `calls`/`uses` edges.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary); run via cargo test-e2e"]
    fn dynamic_js_yields_only_categorised_unresolved() {
        assert!(ts_frontend_artifact().is_file());
        let (base, repo_dir, home) = js_scratch("dynamic-js", &dynamic_js_fixture());
        let scan = winb_run(&repo_dir, &home, &["scan", "."]);
        let stderr = String::from_utf8_lossy(&scan.stderr).to_string();
        assert!(scan.status.success(), "scan failed: {stderr}");

        let records = db_records(&repo_dir);
        let dyn_file =
            db_file_ending(&records, "/dynamic.js").expect("dynamic.js must be a File node");
        let syms = db_symbols_at(&records, &dyn_file);
        assert!(!syms.is_empty(), "dynamic.js must declare symbols");
        let edges = db_edge_types_from(&records, &syms);
        assert!(
            !edges.is_empty(),
            "the dynamic constructs must emit an edge"
        );
        assert!(
            edges.iter().all(|t| t.starts_with("unresolved_")),
            "only unresolved edges may leave untyped dynamic JS, got {edges:?}"
        );

        let unresolved = db_unresolved(&records);
        assert!(
            !unresolved.is_empty(),
            "the dynamic constructs must be unresolved targets"
        );
        for (fqn, category) in &unresolved {
            assert!(
                !category.is_empty(),
                "unresolved target {fqn} must carry a category"
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The self-scan acceptance — the candidate's
    /// BUILT/STAGED unified frontend scans a scratch COPY of the whole ported
    /// `src/tslib` source set (`scanner.ts`, its `.mjs` sidecars and its
    /// `package.json`). The graph is not just an empty module node: the
    /// package module, a File node for scanner.ts, the ported declaration
    /// units (now in their post-split sidecar modules), and at least one
    /// resolve-only edge. Never points the candidate at the real apg checkout.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary); run via cargo test-e2e"]
    fn self_scan_of_ported_tslib_produces_symbols() {
        assert!(ts_frontend_artifact().is_file());
        let (base, repo_dir, home) = js_scratch_owned("self-scan", &tslib_self_scan_fixture());
        let scan = winb_run(&repo_dir, &home, &["scan", "."]);
        let stderr = String::from_utf8_lossy(&scan.stderr).to_string();
        assert!(scan.status.success(), "scan failed: {stderr}");

        let records = db_records(&repo_dir);
        assert!(
            db_modules(&records).contains("ts.apg-tsfrontend"),
            "the copied package module must be present: {:?}",
            db_modules(&records)
        );
        let _ =
            db_file_ending(&records, "/tslib/scanner.ts").expect("scanner.ts must be a File node");
        let syms = db_symbol_fqns(&records);
        for fqn in [
            "ts.apg-tsfrontend.declarations.collectFile",
            "ts.apg-tsfrontend.declarations.registerStruct",
            "ts.apg-tsfrontend.declarations.registerFunction",
            "ts.apg-tsfrontend.emit.emitNode",
            "ts.apg-tsfrontend.emit.emitEdge",
            "ts.apg-tsfrontend.emit.emitUnresolved",
            "ts.apg-tsfrontend.discovery.discoverPackages",
            "ts.apg-tsfrontend.discovery.collectSources",
            "ts.apg-tsfrontend.discovery.isSourceExt",
            "ts.apg-tsfrontend.discovery.relPrefix",
            "ts.apg-tsfrontend.program.workspaceHost",
            "ts.apg-tsfrontend.walk.handleCall",
            "ts.apg-tsfrontend.walk.handleNew",
            "ts.apg-tsfrontend.walk.handleType",
            "ts.apg-tsfrontend.walk.handleJsx",
            "ts.apg-tsfrontend.walk.walkNode",
        ] {
            assert!(syms.contains(fqn), "ported unit {fqn} must be a symbol");
        }
        assert!(
            has_resolved_project_edge(&records),
            "the self-scan must emit at least one resolve-only edge"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The Markdown acceptance (scratch /tmp repo, CANDIDATE binary only —
    /// `global.constraint.no-real-project-test`): the Markdown frontend's
    /// pinned acceptance through ONE REAL mixed Go+Markdown scan. Asserts one Module
    /// per directory (FQN = `md.<repo-relative directory path>`), repo-relative
    /// path File nodes with the extension retained, nested section Structs
    /// with contains edges, injective duplicate-heading dedup, same-stem /
    /// path-alias distinctness, `.mdx` excluded, md auto-detected ALONGSIDE
    /// go, and the md `code_type` (`docs`/`generated`). `shadowed_modules ==
    /// 0` is asserted POSITIVELY on the frontend's own emitted records (the
    /// in-process ingest of its spool observes the counter; the scan's
    /// warning absence alone is vacuous), and the scan exits 0 with no
    /// `claim` same-kind panic.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary); run via cargo test-e2e"]
    fn acceptance_markdown_scratch_modules_sections_and_code_types() {
        let (base, repo_dir, home) = md_scratch("acceptance", &md_mixed_fixture());

        // `apg init` writes a layout config whose `default` (`src`) REPLACES
        // the builtin per-language rules, so opt this fixture into the md
        // provenance classes (generated wins its `gen/` tree, ordinary
        // markdown is docs) — a real project config that keeps the version
        // field. The builtin md arm itself is asserted separately below on
        // the frontend's OWN records with no config.
        std::fs::write(
            repo_dir.join("apg/config.json"),
            format!(
                "{{\n  \"default\": \"src\",\n  \"types\": [\n    \
                     {{ \"name\": \"generated\", \"globs\": [\"**/gen/**\"] }},\n    \
                     {{ \"name\": \"external\", \"globs\": [\"**/vendor/**\"] }},\n    \
                     {{ \"name\": \"docs\", \"globs\": [\"**/*.md\", \"**/*.markdown\"] }}\n  \
                     ],\n  \"version\": \"{}\"\n}}\n",
                env!("CARGO_PKG_VERSION")
            ),
        )
        .unwrap();
        scratch_commit_all(&repo_dir, "md code-type rules");

        // ---- the REAL mixed scan: md is auto-detected ALONGSIDE go ----
        let scan = winb_run(&repo_dir, &home, &["scan", "."]);
        let stderr = String::from_utf8_lossy(&scan.stderr).to_string();
        assert!(scan.status.success(), "scan failed: {stderr}");
        assert!(
            stderr.contains("Languages: go, md"),
            "a mixed repo must auto-detect md alongside go: {stderr}"
        );
        assert!(
            stderr.contains("[scan] running go frontend"),
            "the go frontend must run (mixed repo): {stderr}"
        );
        assert!(
            stderr.contains("[scan] running md frontend"),
            "the md frontend must run: {stderr}"
        );
        // A same-kind `claim` collision aborts the scan non-zero (already
        // covered by `success`); no module/function may be shadowed either.
        assert!(
            !stderr.contains("shadowed"),
            "no module/function may be shadowed: {stderr}"
        );

        let recs = db_records(&repo_dir);
        let root = std::fs::canonicalize(&repo_dir).unwrap();
        // The graph stores repo-relative identities: a File's fqn is its
        // `/`-separated path under the git toplevel, and an md module
        // identity (the directory path) renders `md.<repo-relative dir>`.
        let at = |rel: &str| rel.to_string();
        let md_at = |rel: &str| format!("md.{}", at(rel));

        // ---- (1) one Module per directory, FQN = `md.<directory absolute
        // path>` (post-P9), each emitted exactly once ----
        let module_counts = db_module_counts(&recs);
        for dir in ["docs", "docs/deep", "guides", "notes", "gen"] {
            assert_eq!(
                module_counts.get(&md_at(dir)).copied(),
                Some(1),
                "directory `{dir}` must yield exactly one Module `{}`: {module_counts:?}",
                md_at(dir)
            );
        }
        // An `.mdx`-only directory is not a Module (and yields no node).
        assert!(
            !module_counts.contains_key(&md_at("onlymdx")),
            "an .mdx-only directory must not be a Module: {module_counts:?}"
        );
        // Positive no-double-emission check on the emitted records.
        for (fqn, n) in &module_counts {
            assert_eq!(*n, 1, "module `{fqn}` emitted {n} times");
        }

        // ---- (2) File nodes: absolute path, extension retained, with the
        // md code_type (`docs`; `generated` under gen/) ----
        let file_type: std::collections::BTreeMap<String, String> = recs
            .iter()
            .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("file"))
            .map(|r| {
                (
                    r.get("fqn")
                        .and_then(|f| f.as_str())
                        .unwrap_or("")
                        .to_string(),
                    r.get("code_type")
                        .and_then(|c| c.as_str())
                        .unwrap_or("")
                        .to_string(),
                )
            })
            .collect();
        for rel in [
            "docs/overview.md",
            "docs/nesting.md",
            "docs/empty.md",
            "docs/intro.md",
            "guides/intro.md",
            "docs/deep/page.md",
            "notes/README.md",
            "notes/README.markdown",
            "gen/generated.md",
        ] {
            let expected = if rel.starts_with("gen/") {
                "generated"
            } else {
                "docs"
            };
            assert_eq!(
                file_type.get(&at(rel)).map(String::as_str),
                Some(expected),
                "md file `{rel}` must be a `{expected}` File node: {file_type:?}"
            );
        }
        // `.mdx` is NOT Markdown to the bundled scanner: it yields NO `md.*`
        // node (no md module, no heading Struct). It is a residual `misc`
        // File instead — the every-tracked-file-graphed design — so a `.mdx`
        // File node is classified `config`, and an `.mdx`-only directory
        // roots as `misc.<dir>`, never `md.<dir>`.
        let mdx_files: BTreeSet<String> = recs
            .iter()
            .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("file"))
            .filter_map(|r| r.get("fqn").and_then(|f| f.as_str()).map(str::to_string))
            .filter(|f| f.ends_with(".mdx"))
            .collect();
        for rel in ["notes/draft.mdx", "onlymdx/draft.mdx"] {
            assert!(
                mdx_files.contains(&at(rel)),
                "`{rel}` must be a residual `misc` File node: {mdx_files:?}"
            );
            assert_eq!(
                file_type.get(&at(rel)).map(String::as_str),
                Some("config"),
                "the `.mdx` File `{rel}` must classify `config` (residual misc): {file_type:?}"
            );
        }
        // No `md.*` node is drawn from a `.mdx` file: an `.mdx`-only
        // directory never roots as `md.<dir>` (it roots as `misc.<dir>`),
        // and no heading Struct's FQN embeds a `.mdx` path.
        assert!(
            !module_counts.contains_key(&md_at("onlymdx")),
            "an .mdx-only directory must never root as `md.onlymdx`: {module_counts:?}"
        );
        assert_eq!(
            module_counts.get("misc.onlymdx").copied(),
            Some(1),
            "an .mdx-only directory must root as `misc.onlymdx`: {module_counts:?}"
        );
        assert!(
            !recs.iter().any(|r| {
                r.get("type").and_then(|t| t.as_str()) == Some("struct")
                    && r.get("fqn")
                        .and_then(|f| f.as_str())
                        .is_some_and(|f| f.starts_with("md.") && f.contains(".mdx"))
            }),
            "no `md.*` heading Struct may be drawn from an .mdx file"
        );

        let struct_fqns: BTreeSet<String> = recs
            .iter()
            .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("struct"))
            .filter_map(|r| r.get("fqn").and_then(|f| f.as_str()).map(str::to_string))
            .collect();
        let contains: BTreeSet<(String, String)> = recs
            .iter()
            .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("contains"))
            .map(|r| {
                (
                    r.get("from")
                        .and_then(|f| f.as_str())
                        .unwrap_or("")
                        .to_string(),
                    r.get("to")
                        .and_then(|t| t.as_str())
                        .unwrap_or("")
                        .to_string(),
                )
            })
            .collect();

        // ---- (3) nested sections + the pinned duplicate-heading dedup:
        // Overview/Overview/Overview 1 -> overview/overview-1/overview-2,
        // each FQN extending its parent (`<File>.<slug>`, then the parent
        // section's FQN). ----
        // PHASE_09: a top-level section's parent is the File path, which the
        // ingestor roots via `rooted_scope`, so every section FQN is
        // `md.<file-path>.<slug>` (the slug chain then extends it). The
        // File→section `contains` edge keeps the File's OWN (unrooted) path
        // as its `from` (ingest Pass B3 derives it from the node's location).
        let ov = at("docs/overview.md");
        let o1 = format!("md.{ov}.overview");
        let o2 = format!("md.{ov}.overview.overview-1");
        let o3 = format!("md.{ov}.overview.overview-1.overview-2");
        for f in [&o1, &o2, &o3] {
            assert!(
                struct_fqns.contains(f),
                "duplicate-heading dedup must render `{f}`: {struct_fqns:?}"
            );
        }

        // The second `##` is a sibling of the first (`title`); the file's
        // top-level section hangs off the File; a sibling after a deeper
        // heading attaches to the nearest preceding LOWER-level heading.
        let ns = at("docs/nesting.md");
        let n1 = format!("md.{ns}.title");
        let n2 = format!("md.{ns}.title.child");
        let n3 = format!("md.{ns}.title.child.grandchild");
        let n4 = format!("md.{ns}.title.sibling");
        for f in [&n1, &n2, &n3, &n4] {
            assert!(
                struct_fqns.contains(f),
                "nesting must render `{f}`: {struct_fqns:?}"
            );
        }

        for (from, to) in [
            (ov.clone(), o1.clone()),
            (o1.clone(), o2.clone()),
            (o2.clone(), o3.clone()),
            (ns.clone(), n1.clone()),
            (n1.clone(), n2.clone()),
            (n2.clone(), n3.clone()),
            (n1.clone(), n4.clone()),
        ] {
            assert!(
                contains.contains(&(from.clone(), to.clone())),
                "contains `{from} -> {to}` must hold: {contains:?}"
            );
        }

        // ---- (4) a heading-less document yields NO section Struct — only
        // its File node; no synthesized document-root anchors it. ----
        let empty = at("docs/empty.md");
        assert!(
            db_symbols_at(&recs, &empty).is_empty(),
            "a heading-less document must declare NO section Struct: {:?}",
            db_symbols_at(&recs, &empty)
        );
        assert!(
            !struct_fqns.contains(&empty),
            "no synthesized document-root Struct for a heading-less file"
        );

        // ---- (5) same-stem files in ONE directory share exactly one
        // Module but stay TWO distinct File nodes (extension retained). ----
        let readme_md = at("notes/README.md");
        let readme_markdown = at("notes/README.markdown");
        assert_eq!(
            module_counts.get(&md_at("notes")).copied(),
            Some(1),
            "the same-dir markdown files must share ONE Module"
        );
        assert!(
            file_type.contains_key(&readme_md) && file_type.contains_key(&readme_markdown),
            "README.md + README.markdown must be two distinct File nodes: {file_type:?}"
        );
        assert!(
            struct_fqns.contains(&format!("md.{readme_md}.notes"))
                && struct_fqns.contains(&format!("md.{readme_markdown}.notes")),
            "same-stem sections must stay distinct by file path: {struct_fqns:?}"
        );

        // ---- (6) path-alias / same-stem-across-directories stay distinct,
        // and a subdirectory is its own Module (not an alias of `docs`). ----
        let docs_intro = at("docs/intro.md");
        let guides_intro = at("guides/intro.md");
        assert_ne!(docs_intro, guides_intro);
        assert_ne!(at("docs"), at("docs/deep"));
        assert!(
            file_type.contains_key(&docs_intro)
                && file_type.contains_key(&guides_intro)
                && module_counts.contains_key(&md_at("docs/deep")),
            "same-stem files in different directories must stay distinct: {file_type:?}"
        );
        assert!(
            struct_fqns.contains(&format!("md.{docs_intro}.intro"))
                && struct_fqns.contains(&format!("md.{guides_intro}.intro")),
            "same-stem sections across directories must be distinct: {struct_fqns:?}"
        );

        // The requirement's path-alias fixture: `docs/guide/x.md` and
        // `docs.guide/x.md` must NOT alias (dot-joining the directory path
        // would collapse both to one `docs.guide` prefix).
        let guide_x = at("docs/guide/x.md");
        let dotguide_x = at("docs.guide/x.md");
        assert_eq!(module_counts.get(&md_at("docs/guide")).copied(), Some(1));
        assert_eq!(module_counts.get(&md_at("docs.guide")).copied(), Some(1));
        assert_ne!(at("docs/guide"), at("docs.guide"));
        assert!(
            file_type.contains_key(&guide_x) && file_type.contains_key(&dotguide_x),
            "the path-alias files must stay distinct File nodes: {file_type:?}"
        );
        assert!(
            struct_fqns.contains(&format!("md.{guide_x}.x"))
                && struct_fqns.contains(&format!("md.{dotguide_x}.x")),
            "the path-alias sections must stay distinct: {struct_fqns:?}"
        );

        // ---- (7) the BUILTIN md code-type arm (no config) and
        // shadowed_modules == 0 POSITIVELY: ingest the frontend's own
        // emitted records in-process and observe both the classifier and
        // the counter (the real scan's warning absence alone is vacuous,
        // and an init layout's config default replaces the builtin rules,
        // so this is where the builtin arm is exercised). ----
        let md_records = md_frontend_records(&repo_dir);
        let (md_graph, report) = apg::ingest::ingest(
            md_records,
            &apg::ingest::IngestOptions {
                blacklist: &[],
                language: "md",
                config: None,
                base: Some(&root),
            },
            None,
        );
        for rel in [
            "docs/overview.md",
            "docs/nesting.md",
            "docs/empty.md",
            "docs/intro.md",
            "guides/intro.md",
            "docs/deep/page.md",
            "notes/README.md",
            "notes/README.markdown",
        ] {
            assert_eq!(
                md_graph.nodes.get(&at(rel)).map(|n| n.code_type.as_str()),
                Some("docs"),
                "builtin md rule: ordinary markdown `{rel}` must classify docs"
            );
        }
        // `gen/` wins (generated) and the file stays in the graph
        // (all-code-included: filtered by code_type, never omitted).
        assert_eq!(
            md_graph
                .nodes
                .get(&at("gen/generated.md"))
                .map(|n| n.code_type.as_str()),
            Some("generated"),
            "builtin md rule: a gen/ document must classify generated"
        );
        assert_eq!(
            report.shadowed_modules, 0,
            "the md records (duplicate-heading fixtures included) must shadow no module"
        );
        assert_eq!(
            report.shadowed_functions, 0,
            "the md records must shadow no function"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The Python acceptance (scratch /tmp repo, CANDIDATE binary only —
    /// `global.constraint.no-real-project-test`): the Python acceptance
    /// fixture suite through ONE real scan. Module IDENTITY is asserted
    /// ROOTING-AGNOSTICALLY (a leading `py.`/`python.` root is normalised
    /// away, so the same assertions hold with or without the root). `.py` and `.pyi`
    /// each yield a File node parented to their module; a `.pyx` and every
    /// `site-packages` file yield NO code node; `*_test.py` is `test` and a
    /// `third_party/` file is `external` (asserted on both the real scan's
    /// config-opted export AND the frontend's own records under the builtin
    /// arm); `shadowed_modules == 0` and no same-kind `claim` panic.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary); run via cargo test-e2e"]
    fn acceptance_python_scratch_modules_files_and_code_types() {
        let (base, repo_dir, home) = py_scratch("acceptance", &py_acceptance_fixture());
        write_py_config(&repo_dir);
        scratch_commit_all(&repo_dir, "py code-type rules");

        let scan = winb_run(&repo_dir, &home, &["scan", "."]);
        let stderr = String::from_utf8_lossy(&scan.stderr).to_string();
        assert!(scan.status.success(), "scan failed: {stderr}");
        assert!(
            stderr.contains("Languages: py"),
            "a Python repo must auto-detect py: {stderr}"
        );
        assert!(
            stderr.contains("[scan] running py frontend"),
            "the py frontend must run: {stderr}"
        );
        assert!(
            !stderr.contains("shadowed"),
            "no module/function may be shadowed: {stderr}"
        );

        let recs = db_records(&repo_dir);
        let root = std::fs::canonicalize(&repo_dir).unwrap();
        // The graph stores repo-relative identities: a `.py` File's fqn is
        // its `/`-separated path under the git toplevel.
        let at = |rel: &str| rel.to_string();

        // (1) Module identities, rooting-agnostic.
        let modules: BTreeSet<String> = db_modules(&recs)
            .iter()
            .map(|m| strip_lang_prefix(m))
            .collect();
        for m in ["pkg", "pkg.sub", "pkg.sub.mod", "pkg.sub.api", "foo", "bar"] {
            assert!(
                modules.contains(m),
                "module `{m}` must be present: {modules:?}"
            );
        }

        // (2) `.py` and `.pyi` File nodes, each parented to its module.
        // Containment is a `contains` edge (the database's File row has no
        // `parent` field), so the File's parent is the `from` of the
        // `module -> file path` edge.
        let parent_of = |path: &str| -> Option<String> {
            recs.iter()
                .find(|r| {
                    r.get("type").and_then(|t| t.as_str()) == Some("contains")
                        && r.get("to").and_then(|t| t.as_str()) == Some(path)
                })
                .and_then(|r| {
                    r.get("from")
                        .and_then(|f| f.as_str())
                        .map(strip_lang_prefix)
                })
        };
        assert_eq!(
            parent_of(&at("pkg/sub/mod.py")).as_deref(),
            Some("pkg.sub.mod"),
            "a .py File node must be parented to its module"
        );
        assert_eq!(
            parent_of(&at("pkg/sub/api.pyi")).as_deref(),
            Some("pkg.sub.api"),
            "a .pyi File node must be parented to its module"
        );

        // (3) Code types (the fixture's opt-in config).
        let types: std::collections::BTreeMap<String, String> = recs
            .iter()
            .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("file"))
            .filter_map(|r| {
                Some((
                    r.get("fqn")?.as_str()?.to_string(),
                    r.get("code_type")?.as_str()?.to_string(),
                ))
            })
            .collect();
        assert_eq!(
            types.get(&at("pkg/lifecycle_test.py")).map(String::as_str),
            Some("test"),
            "`*_test.py` must classify test: {types:?}"
        );
        assert_eq!(
            types.get(&at("third_party/lib/dep.py")).map(String::as_str),
            Some("external"),
            "a `third_party/` file must classify external: {types:?}"
        );

        // (4) `.pyx` and `site-packages` yield NO PYTHON code node. The
        // bundled structural scanner legitimately mints residual `misc`
        // File nodes for the tracked files it claims (e.g. `cy/mod.pyx`,
        // `.gitignore`) — every tracked file is graphed — so scope the
        // check to the Python stream: a py File carries its Python
        // code_type, while a structural File classifies `config`. The
        // Python code-node assertions stay intact.
        let py_locations: Vec<String> = recs
            .iter()
            .filter_map(|r| {
                let ty = r.get("type").and_then(|t| t.as_str())?;
                let path = match ty {
                    "file" => {
                        // Subtract the structural `misc`/format File facts.
                        if r.get("code_type").and_then(|c| c.as_str()) == Some("config") {
                            return None;
                        }
                        r.get("fqn").and_then(|f| f.as_str())
                    }
                    "struct" | "function" => r.get("path").and_then(|p| p.as_str()),
                    _ => None,
                }?;
                Some(path.to_string())
            })
            .collect();
        assert!(
            !py_locations.iter().any(|p| p.ends_with(".pyx")),
            "a `.pyx` must never become a Python code node: {py_locations:?}"
        );
        assert!(
            !py_locations.iter().any(|p| p.contains("site-packages")),
            "a `site-packages` tree must never become a Python code node: {py_locations:?}"
        );

        // (5) The BUILTIN py arm + shadow counters, observed POSITIVELY on
        // the frontend's own records (config-free).
        let front = py_frontend_records(&repo_dir);
        let (graph, report) = apg::ingest::ingest(
            front,
            &apg::ingest::IngestOptions {
                blacklist: &[],
                language: "py",
                config: None,
                base: Some(&root),
            },
            None,
        );
        assert_eq!(report.shadowed_modules, 0, "no py module may shadow");
        assert_eq!(report.shadowed_functions, 0, "no py function may shadow");
        assert_eq!(
            graph
                .nodes
                .get(&at("pkg/lifecycle_test.py"))
                .map(|n| n.code_type.as_str()),
            Some("test"),
            "builtin py rule: `*_test.py` must classify test"
        );
        assert_eq!(
            graph
                .nodes
                .get(&at("third_party/lib/dep.py"))
                .map(|n| n.code_type.as_str()),
            Some("external"),
            "builtin py rule: a `third_party/` file must classify external"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Python resolution + unresolved classification
    /// through one real scan. A cross-file call is a `Calls` edge; a
    /// cross-file base class and a project-class constructor call are `Uses`
    /// to the base/class Struct; a stdlib reference is `stdlib` (never
    /// external); a hand-built `.venv` dependency is `external` (never
    /// stdlib); no guessed calls/uses edge is emitted.
    ///
    /// `unknown` precedence is NOT asserted here: the release pyfrontend the
    /// gate stages emits no base edge for the fixture's module-level alias
    /// base, so the in-root `unknown` case is unreachable through a real
    /// scan (it is unit-covered in `src/pylib`'s
    /// `unresolved_category_precedence_holds`). See the inline note.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary); run via cargo test-e2e"]
    fn acceptance_python_resolution_and_unresolved_classification() {
        let (base, repo_dir, home) = py_scratch("resolve", &py_resolution_fixture());

        let scan = winb_run(&repo_dir, &home, &["scan", "."]);
        let stderr = String::from_utf8_lossy(&scan.stderr).to_string();
        assert!(scan.status.success(), "scan failed: {stderr}");

        let recs = db_records(&repo_dir);
        assert!(
            has_edge_between(&recs, "calls", "pkg.a.call", "pkg.b.helper"),
            "a.py calling b.py's function must be a Calls edge: {recs:?}"
        );
        assert!(
            has_edge_between(&recs, "uses", "pkg.a.User", "pkg.base.Base"),
            "a cross-file base class must be a Uses edge to the base Struct: {recs:?}"
        );
        assert!(
            has_edge_between(&recs, "uses", "pkg.a.make", "pkg.base.Base"),
            "a constructor call on a project class must be a Uses edge: {recs:?}"
        );

        let unresolved = db_unresolved(&recs);
        assert!(
            unresolved.contains(&("os.getcwd".to_string(), "stdlib".to_string())),
            "a stdlib/typeshed reference must be stdlib: {unresolved:?}"
        );
        assert!(
            unresolved.iter().any(|(_, c)| c == "external"),
            "a venv dependency reference must be external: {unresolved:?}"
        );
        // The fixture's in-root alias base (`Aliased(BaseAlias)`) is
        // unresolved in the RELEASE pyfrontend the gate stages
        // (`build.rs` builds `src/pylib` `--release`): `goto_definition`
        // does not follow the module-level `BaseAlias = Base` alias, so no
        // base edge is emitted at all rather than an `unknown`
        // unresolved_use. The `unknown` classification that path would
        // carry is unit-covered in the py frontend (`classify_unresolved`,
        // `unresolved_category_precedence_holds`); this acceptance keeps the
        // two reachable classifications and the no-bleed rule below.
        // Precedence: a category never bleeds across the classes.
        assert!(
            !unresolved
                .iter()
                .any(|(f, c)| f.contains("os.") && c == "external"),
            "a stdlib reference must never be external: {unresolved:?}"
        );
        assert!(
            !unresolved
                .iter()
                .any(|(f, c)| f.starts_with("dep") && c == "stdlib"),
            "a venv dependency must never be stdlib: {unresolved:?}"
        );

        // No guessed calls/uses edge leaves the in-root dynamic reference:
        // the alias base must never be fabricated into a `Uses` edge.
        assert!(
            !recs.iter().any(|r| {
                r.get("type").and_then(|t| t.as_str()) == Some("uses")
                    && r.get("from")
                        .and_then(|f| f.as_str())
                        .is_some_and(|f| strip_lang_prefix(f) == "pkg.a.Aliased")
            }),
            "the dynamic base must not be guessed into a Uses edge: {recs:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The Python incremental contract (the environment
    /// model is the sibling
    /// `acceptance_python_environment_model_and_external_resolution`). Each
    /// scenario runs on its OWN fresh scratch repo so the delta contains
    /// exactly the one file it mutates, mirroring the Go acceptance
    /// scenarios. A targeted re-scan of an edited CALLER whose call target
    /// lives in an unchanged, un-emitted module must NOT drop the caller:
    /// the changed file and its resolved `Calls` edge survive. Editing the
    /// TARGET (a signature change) re-emits its dependents. In every case
    /// the incremental Python graph equals a fresh full scan exactly (node
    /// set, edge set, unresolved-target set).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary); run via cargo test-e2e"]
    #[allow(clippy::type_complexity)]
    fn acceptance_python_incremental_graph_equivalence() {
        // (tag, mutate, verdict assertion)
        let scenarios: Vec<(&str, fn(&Path), fn(&str))> = vec![
            (
                "caller-edit",
                |repo| {
                    std::fs::write(
                            repo.join("pkg/a.py"),
                            "from pkg.b import helper\n\n\ndef call() -> int:\n    return helper() + 1\n",
                        )
                        .unwrap();
                },
                |err| {
                    assert!(
                        !err.contains("signature change cascades"),
                        "a body-only caller edit must not cascade: {err}"
                    )
                },
            ),
            (
                "target-signature",
                |repo| {
                    std::fs::write(
                            repo.join("pkg/b.py"),
                            "def helper() -> int:\n    return 1\n\n\ndef helper2() -> int:\n    return 2\n",
                        )
                        .unwrap();
                },
                |err| {
                    assert!(
                        err.contains("signature change cascades"),
                        "a target signature change must re-emit its dependents: {err}"
                    )
                },
            ),
        ];

        for (tag, mutate, check) in scenarios {
            let (base, repo_dir) = py_incremental_scratch(tag, &py_incremental_fixture());
            let home = base.join("home");
            let init = winb_run(&repo_dir, &home, &["init", "."]);
            assert!(
                init.status.success(),
                "{tag}: apg init: {}",
                String::from_utf8_lossy(&init.stderr)
            );
            scratch_commit_all(&repo_dir, "apg init");

            let cold = winb_run(&repo_dir, &home, &["scan", "."]);
            assert!(
                cold.status.success(),
                "{tag}: cold scan: {}",
                String::from_utf8_lossy(&cold.stderr)
            );

            mutate(&repo_dir);

            let inc = winb_run(&repo_dir, &home, &["scan", "."]);
            let inc_err = String::from_utf8_lossy(&inc.stderr).to_string();
            assert!(inc.status.success(), "{tag}: incremental scan: {inc_err}");
            assert!(
                inc_err.contains("incremental:"),
                "{tag}: the incremental verdict must be printed: {inc_err}"
            );
            check(&inc_err);

            // The changed caller must not vanish: its resolved `Calls` edge
            // into the unchanged, un-emitted module survives.
            let recs = db_records(&repo_dir);
            assert!(
                has_edge_between(&recs, "calls", "pkg.a.call", "pkg.b.helper"),
                "{tag}: a re-scanned caller's call into the unchanged module must \
                     survive: {recs:?}\n--- stderr ---\n{inc_err}"
            );
            let (inc_nodes, inc_edges, inc_unres) = winb_graph(&repo_dir);

            // Oracle: a fresh FULL scan with the DB AND the shared fact cache
            // cleared — no reuse/splice.
            std::fs::remove_file(repo_dir.join("apg/.trans/db.lbug")).unwrap();
            clear_shared_fact_store(&repo_dir);
            let full = winb_run(&repo_dir, &home, &["scan", "."]);
            assert!(
                full.status.success(),
                "{tag}: full scan oracle: {}",
                String::from_utf8_lossy(&full.stderr)
            );
            let (full_nodes, full_edges, full_unres) = winb_graph(&repo_dir);
            assert_eq!(
                inc_nodes, full_nodes,
                "{tag}: node sets must be exactly equal (incremental vs full)\n{inc_err}"
            );
            assert_eq!(
                inc_edges, full_edges,
                "{tag}: edge sets must be exactly equal (incremental vs full)\n{inc_err}"
            );
            assert_eq!(
                inc_unres, full_unres,
                "{tag}: unresolved-target sets must be exactly equal\n{inc_err}"
            );

            let _ = std::fs::remove_dir_all(&base);
        }
    }

    /// The Python environment model is HAND-BUILT inside a scratch dir — a
    /// `.venv`
    /// site-packages stub tree plus `pyproject.toml`/`uv.lock`/`pyvenv.cfg`
    /// markers — and every frontend run has an EMPTY `PATH`, so ty resolves
    /// it WITHOUT shelling out to `python`/`uv` and no interpreter is
    /// required. A uv project / virtualenv / bare src root auto-detects, and
    /// a third-party import resolves against the real environment as
    /// `external` (never stdlib).
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir fs + spawned pyfrontend); run via cargo test-e2e"]
    fn acceptance_python_environment_model_and_external_resolution() {
        let base = std::env::temp_dir().join(format!("apg-pyenv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let write = |rel: &str, body: &str| {
            let p = base.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, body).unwrap();
        };

        // uv project: pyproject.toml + uv.lock markers.
        write(
            "uv/pyproject.toml",
            "[project]\nname = \"uvproj\"\nversion = \"0.1.0\"\n",
        );
        write("uv/uv.lock", "version = 1\n");
        write("uv/app.py", "def f() -> int:\n    return 1\n");

        // virtualenv: a `.venv/pyvenv.cfg` marker and a stub site-packages
        // tree, with NO pyproject.toml (a pure virtualenv project).
        write(
            "venv/.venv/pyvenv.cfg",
            "home = /nonexistent\nversion = 3.12.0\n",
        );
        write(
            "venv/.venv/lib/python3.12/site-packages/dep/__init__.py",
            "def thing() -> int:\n    return 1\n",
        );
        write("venv/app.py", "def f() -> int:\n    return 1\n");

        // bare src root: no markers at all.
        write("bare/app.py", "def g() -> int:\n    return 1\n");

        // A dependency environment: pyproject.toml + `.venv` site-packages
        // with a third-party import (ty's project discovery adopts the
        // `.venv` through the pyproject marker).
        write(
            "dep/pyproject.toml",
            "[project]\nname = \"depproj\"\nversion = \"0.1.0\"\nrequires-python = \">=3.12\"\n",
        );
        write(
            "dep/.venv/pyvenv.cfg",
            "home = /nonexistent\nversion = 3.12.0\n",
        );
        write(
            "dep/.venv/lib/python3.12/site-packages/dep/__init__.py",
            "def thing() -> int:\n    return 1\n",
        );
        write(
            "dep/app.py",
            "import dep\n\n\ndef use() -> int:\n    return dep.thing()\n",
        );

        let run = |dir: &Path| {
            std::process::Command::new(py_frontend_bin())
                .arg(dir)
                .env("PATH", "")
                .output()
                .unwrap_or_else(|e| panic!("spawn pyfrontend: {e}"))
        };

        for (dir, kind) in [("uv", "Uv"), ("venv", "VirtualEnv"), ("bare", "BareSrc")] {
            let out = run(&base.join(dir));
            let stderr = String::from_utf8_lossy(&out.stderr).to_string();
            assert!(out.status.success(), "{dir}: pyfrontend failed: {stderr}");
            assert!(
                stderr.contains(&format!("{kind} project")),
                "{dir}: expected a {kind} project from filesystem markers alone, \
                     with no interpreter: {stderr}"
            );
        }

        // A third-party import resolves against the hand-built environment
        // as external — never stdlib — with no Python runtime present.
        let records = py_frontend_records(&base.join("dep"));
        let unresolved: BTreeSet<(String, String)> = records
            .iter()
            .filter_map(|r| match r {
                apg::schema::Record::Unresolved { fqn, category } => {
                    Some((fqn.clone(), category.clone().unwrap_or_default()))
                }
                _ => None,
            })
            .collect();
        assert!(
            unresolved.iter().any(|(_, c)| c == "external"),
            "a venv dependency must resolve external: {unresolved:?}"
        );
        assert!(
            unresolved.iter().all(|(_, c)| c != "stdlib"),
            "a venv dependency must never be stdlib: {unresolved:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Python language plumbing detection.
    /// `auto_detect_languages` selects `py` only for real `.py`/`.pyi`
    /// sources: a `.pyx`-only tree and a tree whose only Python lives under
    /// `site-packages`/`.venv`/`venv` never trigger it; and
    /// `available_languages` reports `py` only when a `pyfrontend` artifact
    /// is installed (driven through the real CLI with an isolated
    /// `APG_FRONTEND_DIR`).
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir fs + spawned apg); run via cargo test-e2e"]
    fn python_language_plumbing_detection_and_availability() {
        let base = std::env::temp_dir().join(format!("apg-py-detect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let avail = vec!["py".to_string()];

        // Ordinary .py / .pyi detect py.
        std::fs::create_dir_all(base.join("plain")).unwrap();
        std::fs::write(base.join("plain/app.py"), "def f():\n    return 1\n").unwrap();
        assert_eq!(
            auto_detect_languages(&base.join("plain"), &avail),
            vec!["py".to_string()],
            "a .py tree must detect py"
        );
        std::fs::create_dir_all(base.join("stub")).unwrap();
        std::fs::write(base.join("stub/api.pyi"), "def f() -> int: ...\n").unwrap();
        assert_eq!(
            auto_detect_languages(&base.join("stub"), &avail),
            vec!["py".to_string()],
            "a .pyi-only tree must detect py"
        );

        // .pyx is NOT a candidate.
        std::fs::create_dir_all(base.join("pyx")).unwrap();
        std::fs::write(base.join("pyx/mod.pyx"), "def f():\n    pass\n").unwrap();
        assert!(
            auto_detect_languages(&base.join("pyx"), &avail).is_empty(),
            "a .pyx-only tree must not trigger py"
        );

        // Python under site-packages / .venv / venv never triggers py.
        for (dir, rel) in [
            ("sp", "site-packages/dep.py"),
            ("dotvenv", ".venv/lib/python3.12/site-packages/dep.py"),
            ("venvname", "venv/lib/python3.12/site-packages/dep.py"),
        ] {
            let p = base.join(dir).join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "def dep():\n    return 1\n").unwrap();
            assert!(
                auto_detect_languages(&base.join(dir), &avail).is_empty(),
                "Python only under {rel} must not trigger py"
            );
        }

        // available_languages gates py on the installed pyfrontend. An
        // isolated frontends dir carrying only a stub `gofrontend` reports
        // no py (and never spawns pyfrontend); adding the REAL pyfrontend
        // makes py reportable and run.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let (b, repo_dir, home) = py_scratch(
                "avail",
                &[
                    ("pkg/__init__.py", ""),
                    ("pkg/mod.py", "def f() -> int:\n    return 1\n"),
                ],
            );
            let fe = b.join("frontends");
            std::fs::create_dir_all(&fe).unwrap();
            let go_stub = fe.join("gofrontend");
            std::fs::write(&go_stub, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&go_stub, std::fs::Permissions::from_mode(0o755)).unwrap();

            let run = |dir: &Path, env: &Path| {
                testutil::ApgCommand::new(&["scan", "."])
                    .cwd(dir)
                    .env("HOME", home.to_str().unwrap())
                    .env("APG_FRONTEND_DIR", env.to_str().unwrap())
                    .output()
            };

            let scan = run(&repo_dir, &fe);
            let out = String::from_utf8_lossy(&scan.stderr).to_string();
            assert!(scan.status.success(), "scan (go-only frontends): {out}");
            assert!(
                !out.contains("Languages: py") && !out.contains("running py frontend"),
                "py must NOT be reported/run when pyfrontend is absent: {out}"
            );

            // Force a re-scan (the fast-path would otherwise reuse the DB),
            // then install the real pyfrontend and re-run.
            let _ = std::fs::remove_file(repo_dir.join("apg/.trans/db.lbug"));
            clear_shared_fact_store(&repo_dir);
            let real = testutil::apg_bin()
                .parent()
                .expect("apg binary has a parent")
                .join("frontends");
            std::os::unix::fs::symlink(real.join("pyfrontend"), fe.join("pyfrontend")).unwrap();

            let scan2 = run(&repo_dir, &fe);
            let out2 = String::from_utf8_lossy(&scan2.stderr).to_string();
            assert!(scan2.status.success(), "scan (py installed): {out2}");
            assert!(
                out2.contains("Languages: py") && out2.contains("running py frontend"),
                "py must be reported/run once pyfrontend is installed: {out2}"
            );

            let _ = std::fs::remove_dir_all(&b);
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The agent language registration's
    /// directory-bound facets. `available_languages` reports `agent` only when
    /// an `agentfrontend` artifact is installed (driven through the real CLI
    /// with an isolated `APG_FRONTEND_DIR`), an empty isolated frontends dir
    /// falls back to the baked `APG_LANGUAGES` vocabulary and still selects
    /// `agent`, and `auto_detect_languages` appends `agent` whenever
    /// `available` carries it — like the structural bundle, even for a tree
    /// with no `.opencode/agents/` definitions — while omitting it when
    /// `available` lacks it.
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir fs + spawned apg); run via cargo test-e2e"]
    fn agent_language_registration_dir_probes() {
        let base = std::env::temp_dir().join(format!("apg-agent-detect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        // The agent frontend is not extension-detectable: its claim directory
        // is hidden, so `has_extension` never descends into it. `agent` is
        // appended as a whole whenever it sits in `available` — even for a
        // tree with no `.opencode/agents/` at all — and omitted when absent.
        let tree = base.join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        assert!(
            !tree.join(".opencode/agents").exists(),
            "the fixture must carry no agent definitions"
        );
        assert_eq!(
            auto_detect_languages(&tree, &["go".to_string()]),
            vec!["go".to_string()],
            "agent must be omitted when available lacks it"
        );
        let detected = auto_detect_languages(&tree, &["go".to_string(), "agent".to_string()]);
        assert_eq!(
            detected,
            vec!["go".to_string(), "agent".to_string()],
            "agent must be appended after the code languages whenever available"
        );
        assert_eq!(
            detected.iter().filter(|l| *l == "agent").count(),
            1,
            "agent must be selected exactly once: {detected:?}"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let (b, repo_dir, home) = py_scratch(
                "agent-avail",
                &[("main.go", "package main\n\nfunc main() {}\n")],
            );
            // An isolated frontends dir carrying only a stub `gofrontend`
            // reports no agent (and never spawns agentfrontend); adding the
            // REAL staged agentfrontend makes it reportable and run.
            let fe = b.join("frontends");
            std::fs::create_dir_all(&fe).unwrap();
            let go_stub = fe.join("gofrontend");
            std::fs::write(&go_stub, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&go_stub, std::fs::Permissions::from_mode(0o755)).unwrap();

            let run = |env: &Path| {
                testutil::ApgCommand::new(&["scan", "."])
                    .cwd(&repo_dir)
                    .env("HOME", home.to_str().unwrap())
                    .env("APG_FRONTEND_DIR", env.to_str().unwrap())
                    .output()
            };
            let languages_line = |out: &str| -> Vec<String> {
                out.lines()
                    .find_map(|l| l.strip_prefix("Languages: "))
                    .map(|l| l.split(", ").map(str::to_string).collect())
                    .unwrap_or_default()
            };
            // The fast path would reuse a recorded DB; drop the database so
            // each probe re-runs the language selection.
            let force_rescan = || {
                let _ = std::fs::remove_file(repo_dir.join("apg/.trans/db.lbug"));
                clear_shared_fact_store(&repo_dir);
            };

            let scan = run(&fe);
            let out = String::from_utf8_lossy(&scan.stderr).to_string();
            assert!(scan.status.success(), "scan (go-only frontends): {out}");
            let langs = languages_line(&out);
            assert!(
                !langs.iter().any(|l| l == "agent"),
                "agent must NOT be reported when agentfrontend is absent: {out}"
            );

            force_rescan();
            let real = testutil::apg_bin()
                .parent()
                .expect("apg binary has a parent")
                .join("frontends")
                .join("agentfrontend");
            assert!(
                real.is_file(),
                "agentfrontend not staged at {} — run `cargo build` first",
                real.display()
            );
            std::os::unix::fs::symlink(&real, fe.join("agentfrontend")).unwrap();

            let scan2 = run(&fe);
            let out2 = String::from_utf8_lossy(&scan2.stderr).to_string();
            assert!(scan2.status.success(), "scan (agent installed): {out2}");
            let langs2 = languages_line(&out2);
            assert_eq!(
                langs2.iter().filter(|l| *l == "agent").count(),
                1,
                "the Languages: line must list agent exactly once: {out2}"
            );
            assert!(
                out2.contains("running agent frontend"),
                "agent must run once agentfrontend is installed: {out2}"
            );

            // An EMPTY isolated frontends dir falls back to the baked
            // APG_LANGUAGES vocabulary, which carries `agent` (build.rs appends
            // it): `--language agent` therefore validates and runs instead of
            // refusing the id as unavailable.
            force_rescan();
            let empty_fe = b.join("empty-frontends");
            std::fs::create_dir_all(&empty_fe).unwrap();
            let scan3 = testutil::ApgCommand::new(&["scan", ".", "--language", "agent"])
                .cwd(&repo_dir)
                .env("HOME", home.to_str().unwrap())
                .env("APG_FRONTEND_DIR", empty_fe.to_str().unwrap())
                .output();
            let out3 = String::from_utf8_lossy(&scan3.stderr).to_string();
            assert!(
                scan3.status.success(),
                "scan --language agent (baked vocabulary): {out3}"
            );
            let langs3 = languages_line(&out3);
            assert_eq!(
                langs3.iter().filter(|l| *l == "agent").count(),
                1,
                "the baked APG_LANGUAGES fallback must select agent exactly once: {out3}"
            );
            assert!(
                out3.contains("running agent frontend"),
                "the baked path must resolve agentfrontend: {out3}"
            );

            let _ = std::fs::remove_dir_all(&b);
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `auto_detect_languages` detects
    /// `csharp` in a tree whose only C# file is a `.csx`, a `.cshtml` or a
    /// `.razor` (detection walks the filesystem; `available` is passed in, so
    /// no staged csharpfrontend is needed).
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir fs); run via cargo test-e2e"]
    fn auto_detect_languages_detects_csharp_extended_extensions() {
        let base = std::env::temp_dir().join(format!("apg-csharp-detect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let available = ["csharp".to_string()];
        for file in ["Script.csx", "Index.cshtml", "App.razor"] {
            let tree = base.join(file.replace('.', "-"));
            std::fs::create_dir_all(&tree).unwrap();
            std::fs::write(tree.join(file), "// c#\n").unwrap();
            assert_eq!(
                auto_detect_languages(&tree, &available),
                vec!["csharp".to_string()],
                "a tree holding only {file} must detect csharp"
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `auto_detect_languages`
    /// detects `ps` from `.ps1`/`.psm1`/`.psd1` in any letter case and at
    /// depth, never from a bare `.ps` or a pruned `target/`, and only when
    /// `ps` is available (`available` is passed in, so no staged psfrontend).
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir fs); run via cargo test-e2e"]
    fn auto_detect_languages_detects_ps_any_case() {
        let base = std::env::temp_dir().join(format!("apg-ps-detect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let available = ["ps".to_string()];
        let tree_with = |name: &str, file: &str| {
            let tree = base.join(name);
            let path = tree.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "# ps\n").unwrap();
            tree
        };
        for (name, file) in [
            ("ps1", "build.ps1"),
            ("psm1", "Util.PSM1"),
            ("psd1", "Mod.Psd1"),
            ("nested", "sub/dir/x.ps1"),
        ] {
            assert_eq!(
                auto_detect_languages(&tree_with(name, file), &available),
                vec!["ps".to_string()],
                "a tree holding only {file} must detect ps"
            );
        }
        for (name, file) in [("bare-ps", "x.ps"), ("pruned", "target/a.ps1")] {
            assert!(
                auto_detect_languages(&tree_with(name, file), &available).is_empty(),
                "a tree holding only {file} must detect nothing"
            );
        }
        assert!(
            auto_detect_languages(&tree_with("unavailable", "build.ps1"), &[]).is_empty(),
            "ps must not be detected when it is not available"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// An agent-definition scan (scratch /tmp repo, CANDIDATE
    /// binary only — `global.constraint.no-real-project-test`): a REAL scan of
    /// a checkout carrying agent definitions yields one tier-4 Agent node per
    /// definition file — `agent.<file-stem>`, located at the definition's
    /// repo-relative path and 1..line-count span, classified `docs` — and each
    /// definition file is claimed exactly once: by the agent frontend's
    /// `agent..opencode/agents` module, never by the structural md stream
    /// (which still claims the rest of `.opencode` Markdown).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary); run via cargo test-e2e"]
    fn agent_scan_yields_one_agent_node_per_definition() {
        let definitions = [
            (
                ".opencode/agents/go-frontend-implementer.md",
                "# Go frontend implementer\n\nOwns the Go frontend.\n",
            ),
            (
                ".opencode/agents/implementer.md",
                "# Implementer\n\nCore implementation.\n",
            ),
        ];
        let mut files: Vec<(&str, &str)> = definitions.to_vec();
        // `.opencode/README.md` is ordinary `.opencode` Markdown: the
        // structural md stream still claims it, so the exclusion is scoped to
        // `.opencode/agents/` alone.
        files.push((".opencode/README.md", "# Local opencode config\n"));
        files.push(("docs/guide.md", "# Guide\n\n## Install\n"));
        let (base, repo_dir, home) = md_scratch("agent-claim", &files);

        let scan = winb_run(&repo_dir, &home, &["scan", "."]);
        let stderr = String::from_utf8_lossy(&scan.stderr).to_string();
        assert!(scan.status.success(), "agent scan failed: {stderr}");
        let langs: Vec<String> = stderr
            .lines()
            .find_map(|l| l.strip_prefix("Languages: "))
            .map(|l| l.split(", ").map(str::to_string).collect())
            .unwrap_or_default();
        for lang in ["md", "agent"] {
            assert_eq!(
                langs.iter().filter(|l| *l == lang).count(),
                1,
                "`{lang}` must be selected exactly once: {stderr}"
            );
        }
        assert!(
            stderr.contains("[scan] running md frontend")
                && stderr.contains("[scan] running agent frontend"),
            "both the structural md and the agent frontend must run: {stderr}"
        );

        let recs = db_records(&repo_dir);
        let agent_module = "agent..opencode/agents";
        assert_eq!(
            db_module_counts(&recs).get(agent_module).copied(),
            Some(1),
            "the agent directory module must be emitted exactly once: {:?}",
            db_modules(&recs)
        );
        let file_counts: std::collections::BTreeMap<String, usize> = recs
            .iter()
            .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("file"))
            .filter_map(|r| r.get("fqn").and_then(|f| f.as_str()))
            .fold(std::collections::BTreeMap::new(), |mut m, f| {
                *m.entry(f.to_string()).or_insert(0) += 1;
                m
            });
        let contains: Vec<(String, String)> = recs
            .iter()
            .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("contains"))
            .map(|r| {
                (
                    r.get("from")
                        .and_then(|f| f.as_str())
                        .unwrap_or("")
                        .to_string(),
                    r.get("to")
                        .and_then(|t| t.as_str())
                        .unwrap_or("")
                        .to_string(),
                )
            })
            .collect();

        for (path, body) in definitions {
            let name = path.rsplit('/').next().expect("a definition file name");
            let stem = name.strip_suffix(".md").expect("a .md definition");
            // One File node, claimed by exactly one contains edge — the agent
            // module's. A second claim would be a same-FQN duplicate (a scan
            // panic), and the md stream would also emit the file's heading
            // Struct; neither happens.
            assert_eq!(
                file_counts.get(path).copied(),
                Some(1),
                "`{path}` must be one File node: {file_counts:?}"
            );
            let inbound: Vec<&(String, String)> = contains
                .iter()
                .filter(|(_, to)| to.as_str() == path)
                .collect();
            assert_eq!(
                inbound.len(),
                1,
                "`{path}` must be claimed exactly once: {inbound:?}"
            );
            assert_eq!(
                inbound[0].0.as_str(),
                agent_module,
                "the agent frontend must be the sole claimant of `{path}`"
            );
            assert!(
                db_symbols_at(&recs, path).is_empty(),
                "the md stream must not claim `{path}`: {:?}",
                db_symbols_at(&recs, path)
            );
            // One Agent node per definition file, `agent.<file-stem>`, located
            // at the definition's path and 1..line-count span, `docs`.
            let agent_fqn = format!("agent.{stem}");
            let agents: Vec<&serde_json::Value> = recs
                .iter()
                .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("agent"))
                .filter(|r| r.get("fqn").and_then(|f| f.as_str()) == Some(agent_fqn.as_str()))
                .collect();
            assert_eq!(
                agents.len(),
                1,
                "exactly one `{agent_fqn}` node per definition file"
            );
            let agent = agents[0];
            assert_eq!(agent["path"], path);
            assert_eq!(agent["start_line"], 1);
            assert_eq!(agent["end_line"], body.lines().count());
            assert_eq!(agent["code_type"], "docs");
        }
        let agent_fqns: BTreeSet<String> = recs
            .iter()
            .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("agent"))
            .filter_map(|r| r.get("fqn").and_then(|f| f.as_str()).map(str::to_string))
            .collect();
        assert_eq!(
            agent_fqns,
            BTreeSet::from([
                "agent.go-frontend-implementer".to_string(),
                "agent.implementer".to_string(),
            ]),
            "one Agent per definition file, no extra and none missing"
        );
        // The structural md stream still claims `.opencode` Markdown outside
        // the agents directory — its heading Struct proves the claim.
        assert_eq!(
            file_counts.get(".opencode/README.md").copied(),
            Some(1),
            "`.opencode/README.md` must stay an md File node: {file_counts:?}"
        );
        assert!(
            !db_symbols_at(&recs, ".opencode/README.md").is_empty(),
            "the md stream must still claim `.opencode/README.md`"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A zero-target incremental scan on a scratch /tmp repo (real `apg init` +
    /// real `apg scan`, CANDIDATE binary only —
    /// `global.constraint.no-real-project-test`) keeps the Agent roster and the
    /// Task→Agent `AssignedTo` rows without double-emitting the roster. An
    /// empty commit moves HEAD with the tree untouched, so the recorded scan is
    /// an ancestor of HEAD with an empty delta: every frontend runs UNFILTERED
    /// (an empty target list means "no filter"), and the agent frontend is the
    /// roster's sole source. Without the `run_pipeline` guard a zero-target delta
    /// re-emitted the previous roster on top of that unfiltered emission — every
    /// Agent identity streamed twice, its one-source invariant broken — and
    /// this pins the single-emitter outcome alongside the plan task's
    /// `--assigned-to` row.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary); run via cargo test-e2e"]
    fn zero_target_incremental_scan_keeps_the_agent_roster_without_duplicates() {
        let (base, repo_dir) = winb_scratch(
            "zero-target-roster",
            &[
                ("main.go", "package main\n\nfunc main() {}\n"),
                (
                    ".opencode/agents/implementer.md",
                    "# Implementer\n\nCore implementation.\n",
                ),
            ],
        );
        let home = base.join("home");
        let home_s = home.to_str().unwrap().to_string();
        let run = |dir: &Path, args: &[&str]| -> std::process::Output {
            let out = testutil::ApgCommand::new(args)
                .cwd(dir)
                .env("HOME", &home_s)
                .output();
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };
        let stderr_of = |out: &std::process::Output| -> String {
            String::from_utf8_lossy(&out.stderr).into_owned()
        };

        run(&repo_dir, &["init", "."]);
        scratch_commit_all(&repo_dir, "apg init");
        // The main scan records the fact store and seeds the Agent roster.
        run(&repo_dir, &["scan", "."]);
        run(&repo_dir, &["project", "start", "demo"]);
        let wt = repo_dir.join("apg").join(".worktrees").join("demo");
        assert!(wt.is_dir(), "the project worktree must exist");

        // The task's `--assigned-to` resolves against the branch graph's Agent
        // roster and lands in the transient plan store the scan projects.
        run(
            &wt,
            &["plan", "add", "demo", "--title", "Demo", "--strategy", "s"],
        );
        run(
            &wt,
            &[
                "plan",
                "add",
                "demo",
                "phase",
                "1",
                "--title",
                "P1",
                "--deliverable",
                "D",
            ],
        );
        run(
            &wt,
            &[
                "plan",
                "add",
                "demo",
                "task",
                "1",
                "1",
                "--title",
                "T1",
                "--assigned-to",
                "agent.implementer",
            ],
        );

        // Move HEAD without touching the tree: the recorded scan is an ancestor
        // of HEAD with an empty delta, so the scan is a zero-target incremental
        // one and every frontend runs unfiltered.
        let repo = git2::Repository::open(&wt).unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        let sig = repo.signature().unwrap();
        repo.commit(
            Some("HEAD"),
            &sig,
            &sig,
            "empty commit: nothing in the tree changed",
            &head.tree().unwrap(),
            &[&head],
        )
        .unwrap();

        let scan_stderr = stderr_of(&run(&wt, &["scan", "."]));
        assert!(
            scan_stderr.contains("[scan] incremental: 0 target file(s),"),
            "the empty commit must drive the zero-target incremental path: {scan_stderr}"
        );
        assert!(
            scan_stderr.contains("[scan] running agent frontend"),
            "the zero-target scan must emit the roster through the agent frontend: {scan_stderr}"
        );

        // The roster is emitted exactly once — the agent frontend's own
        // unfiltered emission, never a second pipeline re-emit.
        assert_eq!(
            db_query(&wt, "MATCH (a:Agent) RETURN a.fqn"),
            vec![vec!["agent.implementer".to_string()]],
            "the zero-target scan must keep exactly one Agent row, not double-emit it"
        );
        // The plan task's assignment survives the zero-target incremental scan.
        assert_eq!(
            db_query(
                &wt,
                "MATCH (t:Task)-[:AssignedTo]->(a:Agent) RETURN t.fqn, a.fqn",
            ),
            vec![vec![
                "demo/plan.phase-01.task-1".to_string(),
                "agent.implementer".to_string(),
            ]],
            "the Task→Agent AssignedTo row must survive the zero-target incremental scan"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A mixed Go + Python repo scans BOTH
    /// frontends into ONE graph — py auto-detects alongside go, both
    /// frontends run, the merged graph carries a py symbol and its resolved
    /// call edge with zero `shadowed_modules`, and the py frontend honours
    /// its `--id-prefix` opaque-id namespace (the per-language namespacing
    /// the scan relies on to merge two `n1`-starting streams).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary); run via cargo test-e2e"]
    fn acceptance_python_mixed_language_single_graph() {
        let (base, repo_dir, home) = py_scratch(
            "mixed",
            &[
                ("go.mod", "module scratch\n\ngo 1.21\n"),
                ("main.go", "package main\n\nfunc main() {}\n"),
                ("pkg/__init__.py", ""),
                ("pkg/other.py", "def helper() -> int:\n    return 1\n"),
                (
                    "pkg/mod.py",
                    "from pkg.other import helper\n\n\ndef call() -> int:\n    return helper()\n",
                ),
            ],
        );

        let scan = winb_run(&repo_dir, &home, &["scan", "."]);
        let stderr = String::from_utf8_lossy(&scan.stderr).to_string();
        assert!(scan.status.success(), "scan failed: {stderr}");
        assert!(
            stderr.contains("Languages: go, py"),
            "a mixed repo must auto-detect both languages: {stderr}"
        );
        assert!(
            stderr.contains("[scan] running go frontend"),
            "the go frontend must run: {stderr}"
        );
        assert!(
            stderr.contains("[scan] running py frontend"),
            "the py frontend must run: {stderr}"
        );
        assert!(
            !stderr.contains("shadowed"),
            "no module/function may be shadowed in the merged graph: {stderr}"
        );

        let recs = db_records(&repo_dir);
        assert!(
            db_file_ending(&recs, "/main.go").is_some(),
            "the go file must be in the merged graph: {recs:?}"
        );
        let symbols = db_symbol_fqns(&recs);
        assert!(
            symbols
                .iter()
                .any(|s| strip_lang_prefix(s) == "pkg.mod.call"),
            "the py symbol must be in the merged graph: {symbols:?}"
        );
        assert!(
            has_edge_between(&recs, "calls", "pkg.mod.call", "pkg.other.helper"),
            "the py cross-module call must resolve in the merged graph: {recs:?}"
        );

        // The per-language opaque-id prefix: the scan merges two streams
        // whose ids both start at 1, so py must namespace under `py`.
        let py_records = py_frontend_records_with(&repo_dir, &["--id-prefix", "py"]);
        let py_ids: Vec<String> = py_records
            .iter()
            .filter_map(|r| match r {
                apg::schema::Record::Struct { id, .. }
                | apg::schema::Record::Function { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect();
        assert!(!py_ids.is_empty(), "the py frontend must emit declarations");
        assert!(
            py_ids.iter().all(|id| id.starts_with("py")),
            "py opaque ids must carry the py prefix: {py_ids:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The scan-time toolchain preflight on the spawn path.
    /// A scratch `/tmp` git repo with an isolated frontends dir carrying a
    /// stub `gofrontend` (so `go` is selectable) and a stripped `PATH` (so
    /// the `go` tool is absent) must fail `apg scan` with the named,
    /// actionable error — no panic, and no silently-empty graph
    /// (`global.constraint.no-real-project-test`).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/PATH); run via cargo test-e2e"]
    #[cfg(unix)]
    fn scan_time_preflight_reports_missing_tool() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("apg-preflight-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let home = base.join("home");
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();

        // A scratch git repo carrying a real Go source and a versioned `apg/`
        // layout at the binary's own version, so a scan reaches the frontend
        // spawn path rather than refusing on the layout gate.
        let repo = testutil::Repo::new("preflight");
        repo.write("main.go", "package main\n\nfunc main() {}\n");
        repo.commit_all("go source");

        // An isolated frontends dir holding ONLY a stub `gofrontend`: `go`
        // is selectable, but the real Go toolchain is not on the stripped
        // PATH below.
        let fe = base.join("frontends");
        std::fs::create_dir_all(&fe).unwrap();
        let go_stub = fe.join("gofrontend");
        std::fs::write(&go_stub, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&go_stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        // An empty directory as PATH: every required scan-time tool misses.
        let empty_path = base.join("empty-path");
        std::fs::create_dir_all(&empty_path).unwrap();

        let out = testutil::ApgCommand::new(&["scan", "--language", "go", "."])
            .cwd(&repo.root)
            .env("HOME", home.to_str().unwrap())
            .env("APG_FRONTEND_DIR", fe.to_str().unwrap())
            .env("PATH", empty_path.to_str().unwrap())
            .output();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();

        assert!(
            !out.status.success(),
            "a missing `go` tool must fail the scan, not skip the language: {stderr}"
        );
        assert!(
            stderr.contains("scan-time toolchain preflight failed"),
            "the failure must be the named preflight error: {stderr}"
        );
        assert!(
            stderr.contains("`go` frontend") && stderr.contains("required tool `go`"),
            "the error must name the language and the missing tool: {stderr}"
        );
        assert!(
            stderr.contains("brew install go"),
            "the error must carry the actionable install hint: {stderr}"
        );
        assert!(
            !stderr.contains("panicked") && !stderr.contains("Failed to run frontend"),
            "the missing tool must never surface as a cryptic panic: {stderr}"
        );
        // No empty database: the scan bailed before writing one.
        assert!(
            !repo.root.join("apg/.trans/db.lbug").exists(),
            "a preflight failure must not leave an empty database"
        );

        testutil::remove(&repo);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A structural-scan acceptance (scratch /tmp repo, CANDIDATE binary
    /// only — `global.constraint.no-real-project-test`): a REAL scan with the
    /// bundled structural scanner emits a File node for every tracked file it
    /// claims, while the code frontend keeps its own file.
    ///
    /// `build.rs` stages `structfrontend` beside the profile's `gofrontend`
    /// into `target/<profile>/frontends`, so the test drives the profile's
    /// staged artefacts — resolved through [`md_frontend_bin`], the same
    /// staged-frontend path the candidate itself spawns — and copies them
    /// into a per-test frontends dir the spawned scan resolves via
    /// `APG_FRONTEND_DIR`, leaving the shared profile dir untouched. Build
    /// them first: `cargo build`.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo + staged structfrontend + spawned apg); run via cargo test-e2e"]
    fn structural_scan_emits_file_node_per_tracked_file() {
        let struct_bin = md_frontend_bin();

        let (base, repo_dir, home) = md_scratch(
            "structural-files",
            &[
                ("go.mod", "module scratch\n\ngo 1.21\n"),
                ("main.go", "package main\n\nfunc main() {}\n"),
                ("run.sh", "#!/bin/sh\n\nhello() {\n  echo hi\n}\n"),
                (
                    "ci.yaml",
                    "name: ci\njobs:\n  build:\n    steps:\n      - run: make\n",
                ),
                ("data.json", "{\n  \"alpha\": 1,\n  \"beta\": 2\n}\n"),
                ("config.toml", "[package]\nname = \"x\"\n"),
                ("LICENSE", "MIT\n"),
            ],
        );

        // A per-test frontends dir: the staged structfrontend + the profile's
        // real gofrontend (the code frontend whose file the structural
        // scanner must NOT claim).
        let fe = base.join("frontends");
        std::fs::create_dir_all(&fe).unwrap();
        std::fs::copy(&struct_bin, fe.join("structfrontend")).unwrap();
        let profile_frontends = apg::testutil::apg_bin()
            .parent()
            .expect("apg binary has a parent")
            .join("frontends");
        let go = profile_frontends.join("gofrontend");
        assert!(
            go.is_file(),
            "gofrontend not staged at {} — build it first: cargo build",
            go.display()
        );
        std::fs::copy(&go, fe.join("gofrontend")).unwrap();

        let scan = testutil::ApgCommand::new(&["scan", "."])
            .cwd(&repo_dir)
            .env("HOME", home.to_str().unwrap())
            .env("APG_FRONTEND_DIR", fe.to_str().unwrap())
            .output();
        let stderr = String::from_utf8_lossy(&scan.stderr).to_string();
        assert!(scan.status.success(), "structural scan failed: {stderr}");
        assert!(
            stderr.contains("Languages: go, md"),
            "the code language + structural bundle must be selected: {stderr}"
        );
        assert!(
            stderr.contains("[scan] running go frontend")
                && stderr.contains("[scan] running md frontend"),
            "both the go and the structural frontend must run: {stderr}"
        );

        let recs = db_records(&repo_dir);
        // (1) every tracked file the structural scanner claims has a File
        // node (the repo-relative path is the File FQN).
        let files = db_file_paths(&recs);
        for rel in [
            "run.sh",
            "ci.yaml",
            "data.json",
            "config.toml",
            "LICENSE",
            "main.go",
        ] {
            assert!(
                files.contains(rel),
                "`{rel}` must have a File node: {files:?}"
            );
        }
        // (2) the code frontend keeps its own file: `main.go` is classified
        // by the go frontend (`src`), not by the structural scanner
        // (`config`); the structural files are `config`.
        let file_type: std::collections::BTreeMap<String, String> = recs
            .iter()
            .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("file"))
            .map(|r| {
                (
                    r.get("fqn")
                        .and_then(|f| f.as_str())
                        .unwrap_or("")
                        .to_string(),
                    r.get("code_type")
                        .and_then(|c| c.as_str())
                        .unwrap_or("")
                        .to_string(),
                )
            })
            .collect();
        for rel in ["run.sh", "ci.yaml", "data.json", "config.toml", "LICENSE"] {
            assert_eq!(
                file_type.get(rel).map(String::as_str),
                Some("config"),
                "structural file `{rel}` must classify config: {file_type:?}"
            );
        }
        assert_eq!(
            file_type.get("main.go").map(String::as_str),
            Some("src"),
            "the go frontend must keep `main.go` (code_type src): {file_type:?}"
        );
        // (3) the structural scanner declares structure for its formats.
        let symbols = db_symbol_fqns(&recs);
        assert!(
            symbols.contains("sh.run.sh.hello"),
            "the shell function must be a Struct: {symbols:?}"
        );
        assert!(
            symbols.contains("yaml.ci.yaml.name"),
            "the YAML top-level key must be a Struct: {symbols:?}"
        );
        assert!(
            symbols.contains("json.data.json.alpha"),
            "the JSON top-level key must be a Struct: {symbols:?}"
        );
        assert!(
            symbols.contains("toml.config.toml.package"),
            "the TOML table must be a Struct: {symbols:?}"
        );
        // (4) the residual `misc` stream emits a File only.
        assert!(
            db_symbols_at(&recs, "LICENSE").is_empty(),
            "a misc file must declare no Struct: {:?}",
            db_symbols_at(&recs, "LICENSE")
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A structural Markdown-root acceptance (scratch /tmp repo, CANDIDATE
    /// binary only): a REAL scan with a root Markdown file renders the repo-root
    /// module repo-relative as `md.` (never the checkout basename), keeps
    /// the non-root `md.*` module and the heading Structs unchanged, and
    /// `md.` Contains the repo-root File. Drives the profile's staged
    /// `structfrontend` — resolved through [`md_frontend_bin`], the same
    /// staged-frontend path the candidate itself spawns — copied into a
    /// per-test frontends dir, leaving the shared profile dir untouched.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo + staged structfrontend + spawned apg); run via cargo test-e2e"]
    fn structural_markdown_repo_root_renders_md_root() {
        let struct_bin = md_frontend_bin();

        let (base, repo_dir, home) = md_scratch(
            "structural-md-root",
            &[
                ("README.md", "# Root Heading\n\nprose\n"),
                ("docs/guide.md", "# Guide\n"),
            ],
        );

        let fe = base.join("frontends");
        std::fs::create_dir_all(&fe).unwrap();
        std::fs::copy(&struct_bin, fe.join("structfrontend")).unwrap();

        let scan = testutil::ApgCommand::new(&["scan", "."])
            .cwd(&repo_dir)
            .env("HOME", home.to_str().unwrap())
            .env("APG_FRONTEND_DIR", fe.to_str().unwrap())
            .output();
        let stderr = String::from_utf8_lossy(&scan.stderr).to_string();
        assert!(scan.status.success(), "markdown scan failed: {stderr}");
        assert!(
            stderr.contains("[scan] running md frontend"),
            "the structural md stream must run: {stderr}"
        );

        let recs = db_records(&repo_dir);
        // (1) the repo-root module renders the bare `md.` root, and the
        // non-root directory keeps its `md.*` identity.
        let modules = db_modules(&recs);
        assert!(
            modules.contains("md."),
            "the repo-root module must render `md.`: {modules:?}"
        );
        assert!(
            modules.contains("md.docs"),
            "the non-root dir module must render `md.docs`: {modules:?}"
        );
        // Never the checkout basename (the scratch repo dir is `repo`).
        let basename = repo_dir.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            !modules.contains(&format!("md.{basename}")),
            "the repo-root module must not be checkout-named `md.{basename}`: {modules:?}"
        );
        // (2) the heading Structs are unchanged.
        let symbols = db_symbol_fqns(&recs);
        for f in ["md.README.md.root-heading", "md.docs/guide.md.guide"] {
            assert!(
                symbols.contains(f),
                "the heading Struct `{f}` must be unchanged: {symbols:?}"
            );
        }
        // (3) root-File containment: the repo-root module Contains the
        // repo-root File (no regression vs the retired `md.apg` root).
        let contains: BTreeSet<(String, String)> = recs
            .iter()
            .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("contains"))
            .map(|r| {
                (
                    r.get("from")
                        .and_then(|f| f.as_str())
                        .unwrap_or("")
                        .to_string(),
                    r.get("to")
                        .and_then(|t| t.as_str())
                        .unwrap_or("")
                        .to_string(),
                )
            })
            .collect();
        assert!(
            contains.contains(&("md.".to_string(), "README.md".to_string())),
            "`md.` must Contain the repo-root `README.md`: {contains:?}"
        );
        assert!(
            contains.contains(&("md.docs".to_string(), "docs/guide.md".to_string())),
            "`md.docs` must Contain `docs/guide.md`: {contains:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    // -------------------------------------------------------------------
    // libbin-fix (e2e): Rust multi-target crate identity. Scratch Cargo
    // packages under std::env::temp_dir(), driving the staged rust frontend
    // + the in-process ingestor via `rust_frontend_records` — no committed
    // `testdata/**` fixture (testdata is inside apg's own scan scope, so a
    // committed default lib+bin fixture would panic the repo's own scan).
    // -------------------------------------------------------------------

    /// A scratch DEFAULT lib + bin Cargo package —
    /// `[package] name = "foo"` with an auto-discovered `src/lib.rs` (lib)
    /// and `src/main.rs` (bin), both rendering the same display name — must
    /// ingest without the duplicate-FQN panic, and its two crate roots must
    /// render DISTINCT module FQNs, each enumerable under its own prefix
    /// (the lib marker under one root, the bin marker under the other).
    ///
    /// The disambiguating suffix is deliberately NOT pinned: the
    /// frontend owns that spelling. Only the PRESERVATION of already-scanned
    /// FQNs is a contract — pinned by
    /// [`rust_multitarget_crate_fqns_are_stable`].
    #[test]
    #[ignore = "e2e tier: real I/O (scratch Cargo package/spawned rust frontend); run via cargo test-e2e"]
    fn rust_default_libbin_crate_roots_are_distinct() {
        let repo = apg::testutil::Repo::new("rust-libbin-collision");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"foo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        repo.write("src/lib.rs", "pub struct LibMarker;\n");
        repo.write("src/main.rs", "pub struct BinMarker;\nfn main() {}\n");
        repo.commit_all("fixture");

        let records = rust_frontend_records(&repo.root);
        assert!(
            !records.is_empty(),
            "the rust frontend must emit scanner records for the scratch package"
        );

        // The in-process ingestor is where `insert_node` panics on a
        // duplicate same-kind FQN; completing it without a panic IS the
        // collision assertion (the pre-fix crate roots both rendered
        // `rust.foo`).
        let opts = apg::ingest::IngestOptions {
            blacklist: &[],
            language: "rust",
            config: None,
            base: None,
        };
        let ingested = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            apg::ingest::ingest(records, &opts, None)
        }))
        .unwrap_or_else(|_| {
            panic!(
                "ingesting a default lib+bin package must not panic on a \
                     duplicate crate-root FQN (libbin-fix)"
            )
        });
        let (graph, _report) = ingested;

        // The two crate roots are exactly the module nodes parenting each
        // target's marker; they must be DISTINCT, each enumerable with its
        // own subtree.
        let modules: BTreeSet<String> = graph
            .nodes
            .iter()
            .filter(|(_, n)| n.kind == apg::graph::NodeKind::Module)
            .map(|(fqn, _)| fqn.clone())
            .collect();
        let lib_root = modules
            .iter()
            .find(|m| graph.nodes.contains_key(&format!("{m}.LibMarker")))
            .unwrap_or_else(|| panic!("the lib crate root must parent LibMarker: {modules:?}"));
        let bin_root = modules
            .iter()
            .find(|m| graph.nodes.contains_key(&format!("{m}.BinMarker")))
            .unwrap_or_else(|| panic!("the bin crate root must parent BinMarker: {modules:?}"));
        assert!(
            modules.len() >= 2,
            "a default lib+bin package must render two crate-root modules: {modules:?}"
        );
        assert_ne!(
            lib_root, bin_root,
            "the two crate roots must render distinct module FQNs: {modules:?}"
        );

        let _ = std::fs::remove_dir_all(&repo.root);
    }

    /// A DISTINCT-name multi-target Cargo
    /// package — `[package] name = "foo"`, `[lib] name = "foo"`,
    /// `[[bin]] name = "foo-cli"` — must keep EXACTLY its current crate-root
    /// module FQNs. The collision-only disambiguation must not leak into a
    /// package whose targets are already distinct, so `rust.foo` and
    /// `rust.foo_cli` are unchanged (rust-analyzer normalizes the bin's
    /// display name to a valid identifier — the literal is `rust.foo_cli`,
    /// underscore).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch Cargo package/spawned rust frontend); run via cargo test-e2e"]
    fn rust_multitarget_crate_fqns_are_stable() {
        let repo = apg::testutil::Repo::new("rust-libbin-stable");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"foo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                 [lib]\nname = \"foo\"\n\n\
                 [[bin]]\nname = \"foo-cli\"\npath = \"src/main.rs\"\n",
        );
        repo.write("src/lib.rs", "pub struct LibMarker;\n");
        repo.write("src/main.rs", "pub struct BinMarker;\nfn main() {}\n");
        repo.commit_all("fixture");

        let records = rust_frontend_records(&repo.root);
        let (graph, _report) = apg::ingest::ingest(
            records,
            &apg::ingest::IngestOptions {
                blacklist: &[],
                language: "rust",
                config: None,
                base: None,
            },
            None,
        );

        let modules: BTreeSet<String> = graph
            .nodes
            .iter()
            .filter(|(_, n)| n.kind == apg::graph::NodeKind::Module)
            .map(|(fqn, _)| fqn.clone())
            .collect();
        for pinned in ["rust.foo", "rust.foo_cli"] {
            assert!(
                modules.contains(pinned),
                "the distinct-name multi-target package must keep `{pinned}` \
                     unchanged: {modules:?}"
            );
        }
        // …and each marker hangs under its own pinned crate root, so the
        // pinned FQNs are the roots' identities, not incidental.
        assert!(
            graph.nodes.contains_key("rust.foo.LibMarker"),
            "LibMarker must hang under `rust.foo`: {:?}",
            graph.nodes.keys().collect::<Vec<_>>()
        );
        assert!(
            graph.nodes.contains_key("rust.foo_cli.BinMarker"),
            "BinMarker must hang under `rust.foo_cli`: {:?}",
            graph.nodes.keys().collect::<Vec<_>>()
        );

        let _ = std::fs::remove_dir_all(&repo.root);
    }

    // -------------------------------------------------------------------
    // Phase-09: a scan leaves its checkout's graph fresh. Both tests drive a
    // REAL `apg init` + REAL `apg scan` in a scratch `/tmp` git repo (main_e2e
    // owns that harness — plan_cmd_e2e/review_cmd_e2e fixtures build their DB
    // synthetically and git_e2e never scans), then probe the very next command
    // in the same project worktree. The first test (task-1) carries four arms:
    // A (the sequential post-commit scan → immediate verify loop), B (a session
    // teardown followed immediately by a scan and verify — the post-fix
    // integration guard, not a reproducer), plus the two DETERMINISTIC
    // inverse-hold arms C1 (a verify blocked on the extended lock, then still
    // refusing a genuinely stale graph) and C2 (a scan blocked on the same
    // lock, publishing nothing while it is held and leaving the graph fresh
    // once released). The reproduce-or-diagnose contract rests on C1 and C2,
    // never on a process-spawn race.
    // -------------------------------------------------------------------

    /// A real `apg init` + real `apg scan` on a scratch /tmp repo: a
    /// successful scan of a checkout leaves that checkout's
    /// graph fresh. Four arms in one test:
    ///
    /// - **A (sequential).** Every iteration commits a real source change in
    ///   the project worktree (so the following scan is a REAL scan, never the
    ///   unchanged-tree fast path the report says always verified cleanly) and
    ///   probes the freshness verdict immediately: the scan is pinned
    ///   non-fast-path, the immediate `apg plan verify` never reports the stale
    ///   refusal and verifies green, and a second immediate verify with no scan
    ///   between agrees.
    /// - **B (per-invocation write → scan → verify — the integration guard, not
    ///   a reproducer).** Ten times: one durable `apg node add` (its own
    ///   per-invocation write — node file, exactly one commit, projection and
    ///   scan-meta re-anchor), then IMMEDIATELY a real `apg scan` (exit 0
    ///   asserted) and IMMEDIATELY `apg plan verify`, plus a second verify with
    ///   no scan between that agrees. The write and the scan each take the
    ///   blocking worktree lock, so the scan runs between writes and settles the
    ///   checkout fresh.
    /// - **C1 (the extended lock precedes the staleness check; deterministic
    ///   inverse hold).** A committed-but-unscanned source change
    ///   leaves the branch graph genuinely stale; the TEST acquires the
    ///   extended `apg/.trans/specs.lock` via
    ///   `apg::artifacts::acquire_spec_lock` and holds it while spawning
    ///   `apg plan verify demo`. The child is a separate process, so the
    ///   per-process-reentrant flock blocks it cross-process: by a bounded
    ///   deadline it has NOT exited, then the test drops the guard and the child
    ///   still exits non-zero carrying the stale refusal — the fail-closed
    ///   predicate refuses after the wait, nothing weakened. A check that ran
    ///   before acquiring the lock would refuse immediately while the test
    ///   holds it, so this arm guards the ordering.
    /// - **C2 (the scan holds the lock across its whole rebuild; deterministic
    ///   inverse hold).** The TEST acquires the same lock and
    ///   holds it across a real non-fast-path `apg scan .` (pinned by the same
    ///   `fast-path` stderr assertion): by the same bounded deadline the scan has
    ///   NOT exited and `apg::git::is_stale` still reports the graph stale —
    ///   nothing was published under the hold, and `is_stale` is false on a
    ///   missing DB, so a rebuild that unlinked it fails this conjunct too.
    ///   Dropping the guard lets the scan exit 0 with its normal output and the
    ///   graph then reads fresh. A scan that completed and/or published while
    ///   the test held the lock fails this arm.
    ///
    /// No spawn race: a verify spawned a few milliseconds after a scan can win
    /// the flock before the scan's preflight and legitimately refuse stale on
    /// the genuinely stale pre-scan graph (verify: membership → lock →
    /// `is_stale`; scan: preflight → lock), so process-spawn ordering cannot
    /// prove the wait. The reproduce-or-diagnose contract is carried by the
    /// deterministic inverse-hold arms C1 and C2 alone; A and B stay the
    /// sequential and per-invocation-write integration guards.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn scan_then_immediate_plan_verify_treats_the_branch_graph_as_fresh() {
        let base = std::env::temp_dir().join(format!("apg-scan-fresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let home_s = home.to_str().unwrap().to_string();

        scratch_repo_init(&repo_dir);
        std::fs::write(repo_dir.join("go.mod"), "module scratch\n\ngo 1.21\n").unwrap();
        std::fs::write(repo_dir.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        // The branch graph's Agent roster supplies every task's `--assigned-to`.
        std::fs::create_dir_all(repo_dir.join(".opencode/agents")).unwrap();
        std::fs::write(
            repo_dir.join(".opencode/agents/implementer.md"),
            "# implementer\n",
        )
        .unwrap();
        scratch_commit_all(&repo_dir, "init source");

        let run = |dir: &Path, args: &[&str]| -> std::process::Output {
            let out = testutil::ApgCommand::new(args)
                .cwd(dir)
                .env("HOME", &home_s)
                .output();
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };
        let stderr_of = |out: &std::process::Output| -> String {
            String::from_utf8_lossy(&out.stderr).into_owned()
        };
        let stdout_of = |out: &std::process::Output| -> String {
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        const STALE: &str = "the branch graph is stale";

        // Real `apg init` in the scratch main checkout, committed so the
        // checkout is clean for `project start`; a real `apg scan` then seeds
        // the branch DB `project start` copies.
        run(&repo_dir, &["init", "."]);
        scratch_commit_all(&repo_dir, "apg init");
        run(&repo_dir, &["scan", "."]);
        run(&repo_dir, &["project", "start", "demo"]);
        let wt = repo_dir.join("apg").join(".worktrees").join("demo");
        assert!(wt.is_dir(), "the project worktree must exist");

        // A green plan in the worktree: the plan store is branch-local.
        run(
            &wt,
            &["plan", "add", "demo", "--title", "Demo", "--strategy", "s"],
        );
        run(
            &wt,
            &[
                "plan",
                "add",
                "demo",
                "phase",
                "1",
                "--title",
                "P1",
                "--deliverable",
                "D",
            ],
        );
        run(
            &wt,
            &[
                "plan",
                "add",
                "demo",
                "task",
                "1",
                "1",
                "--title",
                "T1",
                "--assigned-to",
                "agent.implementer",
            ],
        );

        for i in 0..10 {
            std::fs::write(
                wt.join("main.go"),
                format!("package main\n\nfunc main() {{}}\n\nfunc h{i}() {{}}\n"),
            )
            .unwrap();
            scratch_commit_all(&wt, &format!("change {i}"));

            // The post-commit scan must be a REAL scan: the fast path would
            // prove nothing about a scan leaving the graph fresh.
            let scan_stderr = stderr_of(&run(&wt, &["scan", "."]));
            assert!(
                !scan_stderr.contains("fast-path"),
                "iteration {i}: the post-commit scan must not take the fast path: {scan_stderr}"
            );

            let first = run(&wt, &["plan", "verify", "demo"]);
            assert!(
                !stderr_of(&first).contains(STALE),
                "iteration {i}: the scan must leave the branch graph fresh — verify #1 refused stale: {}",
                stderr_of(&first)
            );
            assert!(
                stdout_of(&first).contains("Verify gate passed for demo"),
                "iteration {i}: the seeded plan must verify: {}{}",
                stdout_of(&first),
                stderr_of(&first)
            );

            // A second immediate verify with no scan between agrees.
            let second = run(&wt, &["plan", "verify", "demo"]);
            assert!(
                !stderr_of(&second).contains(STALE),
                "iteration {i}: the repeated verify must agree the graph is fresh: {}",
                stderr_of(&second)
            );
            assert_eq!(
                second.status.success(),
                first.status.success(),
                "iteration {i}: the two immediate verifies must agree"
            );
        }

        // --- Window B (per-invocation write → scan → verify, the integration
        // guard — NOT a reproducing arm): a durable write completed in its own
        // invocation, followed IMMEDIATELY by a real scan and a verify, must
        // leave the checkout's graph fresh. ---
        for i in 0..10 {
            let name = format!("teardown-{i}");
            // The write is its own invocation: node file, exactly one commit,
            // projection and scan-meta re-anchor, then release.
            run(&wt, &["node", "add", "global", "constraint", name.as_str()]);

            // IMMEDIATELY: a real scan between writes. `run` asserts exit 0.
            run(&wt, &["scan", "."]);

            let first = run(&wt, &["plan", "verify", "demo"]);
            assert!(
                !format!("{}{}", stdout_of(&first), stderr_of(&first)).contains(STALE),
                "window B iteration {i}: the immediate post-write verify must not \
                 refuse stale: {}{}",
                stdout_of(&first),
                stderr_of(&first)
            );

            // A second verify with no scan between agrees.
            let second = run(&wt, &["plan", "verify", "demo"]);
            assert!(
                !format!("{}{}", stdout_of(&second), stderr_of(&second)).contains(STALE),
                "window B iteration {i}: the repeated post-write verify must agree the \
                 graph is fresh: {}{}",
                stdout_of(&second),
                stderr_of(&second)
            );
            assert_eq!(
                second.status.success(),
                first.status.success(),
                "window B iteration {i}: the two immediate verifies must agree"
            );
        }

        // --- Window C1 (task 6, deterministic inverse hold): take the extended
        // lock BEFORE judging staleness. A committed-but-unscanned source change
        // makes the graph genuinely stale; while this process holds the flock a
        // verify spawned in the same worktree is a SEPARATE process, so it
        // blocks on the cross-process flock instead of reading the pre-scan
        // state. Releasing the guard must let it judge the same (still stale)
        // graph and refuse — the fail-closed predicate is not weakened.
        let apg_root = wt.join("apg");
        std::fs::write(
            wt.join("main.go"),
            "package main\n\nfunc main() {}\n\nfunc held_verify() {}\n",
        )
        .unwrap();
        scratch_commit_all(&wt, "held verify change");
        assert!(
            apg::git::is_stale(&apg_root),
            "window C1: the committed-but-unscanned change must leave the branch graph stale"
        );

        let hold = apg::artifacts::acquire_spec_lock(&apg_root).unwrap();
        let c1_start = std::time::Instant::now();
        let mut verify = testutil::ApgCommand::new(&["plan", "verify", "demo"])
            .cwd(&wt)
            .env("HOME", &home_s)
            .spawn();
        let mut c1_exited_under_hold = false;
        loop {
            if verify.try_wait().unwrap().is_some() {
                c1_exited_under_hold = true;
                break;
            }
            if c1_start.elapsed() >= std::time::Duration::from_secs(1) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let c1_held = c1_start.elapsed();
        drop(hold);
        let verify_out = verify.wait_with_output().unwrap();
        let verify_output = format!("{}{}", stdout_of(&verify_out), stderr_of(&verify_out));
        assert!(
            !c1_exited_under_hold,
            "window C1: the verify must block on the held lock, not exit while it is held \
             (observed after {c1_held:?}): {verify_output}"
        );
        assert!(
            !verify_out.status.success(),
            "window C1: a genuinely stale graph must still refuse after the lock is released: \
             {verify_output}"
        );
        assert!(
            stderr_of(&verify_out).contains(STALE),
            "window C1: the released verify must carry the stale refusal: {verify_output}"
        );
        eprintln!("window C1: blocked on the held lock for {c1_held:?}, then refused stale");

        // --- Window C2 (task 5, deterministic inverse hold): the scan takes the
        // same flock across its whole rebuild. While this process holds it a
        // real scan must neither exit nor publish — `is_stale` still reports the
        // committed-but-unscanned state, so no rebuild reached the DB. Release
        // the guard and the scan completes as a real (non-fast-path) rebuild
        // that leaves the graph fresh.
        std::fs::write(
            wt.join("main.go"),
            "package main\n\nfunc main() {}\n\nfunc held_scan() {}\n",
        )
        .unwrap();
        scratch_commit_all(&wt, "held scan change");
        assert!(
            apg::git::is_stale(&apg_root),
            "window C2: the committed-but-unscanned change must leave the branch graph stale"
        );

        let hold = apg::artifacts::acquire_spec_lock(&apg_root).unwrap();
        let c2_start = std::time::Instant::now();
        let mut scan = testutil::ApgCommand::new(&["scan", "."])
            .cwd(&wt)
            .env("HOME", &home_s)
            .spawn();
        let mut c2_exited_under_hold = false;
        loop {
            if scan.try_wait().unwrap().is_some() {
                c2_exited_under_hold = true;
                break;
            }
            if c2_start.elapsed() >= std::time::Duration::from_secs(1) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let c2_still_stale = apg::git::is_stale(&apg_root);
        let c2_held = c2_start.elapsed();
        drop(hold);
        let scan_out = scan.wait_with_output().unwrap();
        let scan_stderr = stderr_of(&scan_out);
        assert!(
            !c2_exited_under_hold,
            "window C2: the scan must block on the held lock, not exit while it is held \
             (observed after {c2_held:?}): {scan_stderr}"
        );
        assert!(
            c2_still_stale,
            "window C2: nothing may be published while the lock is held — the graph must still \
             read stale (observed after {c2_held:?}): {scan_stderr}"
        );
        assert!(
            scan_out.status.success(),
            "window C2: the released scan must succeed: {scan_stderr}"
        );
        assert!(
            !scan_stderr.contains("fast-path"),
            "window C2: the released scan must be a real rebuild, never the fast path: \
             {scan_stderr}"
        );
        assert!(
            apg::git::is_fresh(&apg_root),
            "window C2: the released scan must leave the checkout's graph fresh: {scan_stderr}"
        );
        eprintln!("window C2: blocked on the held lock for {c2_held:?}, then rebuilt fresh");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A real `apg init` + real `apg scan` on a scratch /tmp repo: after a
    /// real scan, an immediate NON-SESSION bookkeeping
    /// mutation proceeds instead of refusing stale, a second non-session
    /// mutation agrees, and `apg review list` then shows the attached feedback.
    ///
    /// The mutation family's stale gate is the `is_stale` the write funnel
    /// shares with `plan verify`, so this pins that the two agree after a real
    /// scan. The harness lives here because this file owns the scratch harness —
    /// `scratch_repo_init`, `scratch_commit_all`, the isolated `HOME` and
    /// `ApgCommand` — that a real `apg init` + committed change + real
    /// `apg scan` recipe needs. `plan_cmd_e2e` and `review_cmd_e2e` fixtures are
    /// synthetic (no `apg scan`) and `git_e2e` never scans; `project_cmd_e2e`
    /// does drive real `apg scan` on scratch repos
    /// (tests/project_cmd_e2e.rs:1166, with the go-frontend-spawn assertion at
    /// :1175–1178, plus :2941, :3173, :3223, :3254) but carries neither
    /// `scratch_repo_init` nor `scratch_commit_all`.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn post_scan_non_session_bookkeeping_mutations_treat_the_graph_as_fresh() {
        let base = std::env::temp_dir().join(format!("apg-scan-mutate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let home_s = home.to_str().unwrap().to_string();

        scratch_repo_init(&repo_dir);
        std::fs::write(repo_dir.join("go.mod"), "module scratch\n\ngo 1.21\n").unwrap();
        std::fs::write(repo_dir.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        // The branch graph's Agent roster supplies every task's `--assigned-to`.
        std::fs::create_dir_all(repo_dir.join(".opencode/agents")).unwrap();
        std::fs::write(
            repo_dir.join(".opencode/agents/implementer.md"),
            "# implementer\n",
        )
        .unwrap();
        scratch_commit_all(&repo_dir, "init source");

        let run = |dir: &Path, args: &[&str]| -> std::process::Output {
            let out = testutil::ApgCommand::new(args)
                .cwd(dir)
                .env("HOME", &home_s)
                .output();
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };
        let stderr_of = |out: &std::process::Output| -> String {
            String::from_utf8_lossy(&out.stderr).into_owned()
        };
        let stdout_of = |out: &std::process::Output| -> String {
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        const STALE: &str = "the branch graph is stale";

        run(&repo_dir, &["init", "."]);
        scratch_commit_all(&repo_dir, "apg init");
        run(&repo_dir, &["scan", "."]);
        run(&repo_dir, &["project", "start", "demo"]);
        let wt = repo_dir.join("apg").join(".worktrees").join("demo");
        assert!(wt.is_dir(), "the project worktree must exist");

        // The plan and its target exist before the mutation under test.
        run(
            &wt,
            &["plan", "add", "demo", "--title", "Demo", "--strategy", "s"],
        );
        run(
            &wt,
            &[
                "plan",
                "add",
                "demo",
                "phase",
                "1",
                "--title",
                "P1",
                "--deliverable",
                "D",
            ],
        );
        run(
            &wt,
            &[
                "plan",
                "add",
                "demo",
                "task",
                "1",
                "1",
                "--title",
                "T1",
                "--assigned-to",
                "agent.implementer",
            ],
        );

        // A real (non-fast-path) scan of a committed source change.
        std::fs::write(
            wt.join("main.go"),
            "package main\n\nfunc main() {}\n\nfunc changed() {}\n",
        )
        .unwrap();
        scratch_commit_all(&wt, "change");
        let scan_stderr = stderr_of(&run(&wt, &["scan", "."]));
        assert!(
            !scan_stderr.contains("fast-path"),
            "the post-commit scan must not take the fast path: {scan_stderr}"
        );

        // (1) an immediate non-session mutation proceeds, never stale.
        let review = run(
            &wt,
            &[
                "review",
                "add",
                "demo/plan.phase-01.task-1",
                "--body",
                "post-scan",
                "--project",
                "demo",
            ],
        );
        assert!(
            !stderr_of(&review).contains(STALE),
            "review add must not refuse stale after a scan: {}",
            stderr_of(&review)
        );
        assert!(
            stdout_of(&review).contains("demo/feedback-1"),
            "review add must attach the feedback item: {}",
            stdout_of(&review)
        );

        // (2) a second immediate non-session mutation agrees.
        let update = run(
            &wt,
            &["plan", "update", "demo", "--title", "Demo after scan"],
        );
        assert!(
            !stderr_of(&update).contains(STALE),
            "a second mutation must not refuse stale after a scan: {}",
            stderr_of(&update)
        );

        // (3) the feedback is listed in that worktree.
        let list = stdout_of(&run(&wt, &["review", "list"]));
        assert!(
            list.contains("demo/feedback-1") && list.contains("demo/plan.phase-01.task-1"),
            "review list must show the attached feedback: {list}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The full-scan realization matrix for a ROOT
    /// crate. A planned `Module`, `File`, `Struct` and `Function` each declared
    /// at its root-crate FQN must be REALIZED by the next full load — the
    /// placeholder replaced by the scanned declaration: `status` cleared, the
    /// location filled (File/Struct/Function), and the FQN kept. Module is
    /// inherently location-less (SPEC §4), so its realization is status + kind
    /// only.
    ///
    /// The scan is forced onto the FULL-LOAD path (the branch's seeded
    /// database is removed first), which is the seam this matrix evidence-gates:
    /// the incremental splice is a different path, covered by
    /// `splice_e2e::planned_node_realizes_on_the_splice_for_every_kind`.
    ///
    /// Scratch /tmp repo + candidate binary only
    /// (`global.constraint.no-real-project-test`); a real rust-frontend build +
    /// scan is real I/O, so this is `#[ignore]`d e2e
    /// (`global.constraint.test-tier-boundaries`).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/rust frontend/db.lbug); run via cargo test-e2e"]
    fn planned_node_of_every_kind_realizes_on_a_full_scan() {
        /// Asserts one kind's outcome and appends its observed row to the
        /// evidence matrix, so a red run names every kind's realized state.
        fn check(
            recs: &[serde_json::Value],
            kind: &str,
            fqn: &str,
            located: bool,
            matrix: &mut Vec<String>,
            failures: &mut Vec<String>,
        ) {
            let rec = recs
                .iter()
                .find(|r| r.get("fqn").and_then(|v| v.as_str()) == Some(fqn));
            let status = rec
                .and_then(|r| r.get("status"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let ty = rec
                .and_then(|r| r.get("type"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let start = rec
                .and_then(|r| r.get("start_line"))
                .and_then(|v| v.as_u64());
            let end = rec.and_then(|r| r.get("end_line")).and_then(|v| v.as_u64());
            let path = rec
                .and_then(|r| r.get("path"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            matrix.push(format!(
                "{kind} `{fqn}`: record={} type={ty:?} status={status:?} lines={start:?}..{end:?} path={path:?}",
                rec.is_some()
            ));
            let Some(_) = rec else {
                failures.push(format!(
                    "{kind} `{fqn}`: FQN not kept — the node is absent from the database"
                ));
                return;
            };
            if ty != kind {
                failures.push(format!("{kind} `{fqn}`: realized as `{ty}`, not `{kind}`"));
            }
            if status == "planned" {
                failures.push(format!(
                    "{kind} `{fqn}`: LEFT PLANNED — status was not cleared by the full load"
                ));
            }
            if located {
                let (s, e) = (start.unwrap_or(0), end.unwrap_or(0));
                if s == 0 || e < s {
                    failures.push(format!(
                        "{kind} `{fqn}`: location not filled (start_line={s}, end_line={e})"
                    ));
                }
                if kind != "file" && path != "src/lib.rs" {
                    failures.push(format!(
                        "{kind} `{fqn}`: wrong path `{path}` (want `src/lib.rs`)"
                    ));
                }
            }
        }

        const MODULE_FQN: &str = "rust.planned-realize";
        const FILE_FQN: &str = "src/lib.rs";
        const STRUCT_FQN: &str = "rust.planned-realize.Widget";
        const FUNCTION_FQN: &str = "rust.planned-realize.compute";

        let base = std::env::temp_dir().join(format!("apg-planned-realize-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let home_s = home.to_str().unwrap().to_string();

        // A ROOT cargo crate. The declared FQNs are absent at this point (only
        // `placeholder` exists), so `plan add planned` accepts them as a plan
        // of the delta, not the present.
        scratch_repo_init(&repo_dir);
        // A Rust scan runs cargo metadata, which writes `Cargo.lock`; target/
        // and the lock stay out of git so the checkout remains clean for
        // `project start`'s clean-default gate (this fixture is a library).
        std::fs::write(repo_dir.join(".gitignore"), "Cargo.lock\n/target\n").unwrap();
        std::fs::write(
            repo_dir.join("Cargo.toml"),
            "[package]\nname = \"planned-realize\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(repo_dir.join("src")).unwrap();
        std::fs::write(
            repo_dir.join("src/lib.rs"),
            "pub fn placeholder() -> i32 { 0 }\n",
        )
        .unwrap();
        scratch_commit_all(&repo_dir, "init source");

        let run = |dir: &Path, args: &[&str]| -> std::process::Output {
            let out = testutil::ApgCommand::new(args)
                .cwd(dir)
                .env("HOME", &home_s)
                .output();
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };

        run(&repo_dir, &["init", "."]);
        scratch_commit_all(&repo_dir, "apg init");
        // `project start` seeds the branch DB from main's scan.
        run(&repo_dir, &["scan", ".", "--language", "rust"]);
        run(&repo_dir, &["project", "start", "demo"]);
        let wt = repo_dir.join("apg").join(".worktrees").join("demo");
        assert!(wt.is_dir(), "the project worktree must exist");

        // Drop the branch's seeded database. This is the fresh-branch state a
        // plan is authored in — nothing at these FQNs is scanned code yet — so
        // the four declarations are a plan of the delta, not the present; it
        // also forces the evidence scan onto the FULL-LOAD path (without a
        // previous database the incremental preparation cannot splice).
        let _ = std::fs::remove_file(wt.join("apg/.trans/db.lbug"));

        // Declare the four planned nodes through the real authoring surface —
        // exactly the records a scan reads out of `.trans/plans/<project>.jsonl`.
        run(
            &wt,
            &["plan", "add", "demo", "--title", "Demo", "--strategy", "s"],
        );
        for (kind, fqn, name) in [
            ("module", MODULE_FQN, "planned-realize"),
            ("file", FILE_FQN, "lib.rs"),
            ("struct", STRUCT_FQN, "Widget"),
            ("function", FUNCTION_FQN, "compute"),
        ] {
            run(
                &wt,
                &["plan", "add", "demo", "planned", kind, fqn, "--name", name],
            );
        }

        // The real declarations land at those FQNs.
        std::fs::write(
            wt.join("src/lib.rs"),
            "pub struct Widget {\n    pub value: i32,\n}\n\npub fn compute(value: i32) -> i32 {\n    value + 1\n}\n\npub fn placeholder() -> i32 { 0 }\n",
        )
        .unwrap();
        scratch_commit_all(&wt, "implement the planned nodes");

        // A full load: the branch has no seeded database, so the scanner
        // re-emits the whole tree and the ingestor assembles from scratch.
        run(&wt, &["scan", ".", "--language", "rust"]);

        let recs = db_records(&wt);
        let mut matrix = Vec::new();
        let mut failures = Vec::new();
        check(
            &recs,
            "module",
            MODULE_FQN,
            false,
            &mut matrix,
            &mut failures,
        );
        check(&recs, "file", FILE_FQN, true, &mut matrix, &mut failures);
        check(
            &recs,
            "struct",
            STRUCT_FQN,
            true,
            &mut matrix,
            &mut failures,
        );
        check(
            &recs,
            "function",
            FUNCTION_FQN,
            true,
            &mut matrix,
            &mut failures,
        );
        assert!(
            failures.is_empty(),
            "full-scan planned-node realization matrix (pre-fix evidence):\n{}\nfailures:\n{}",
            matrix.join("\n"),
            failures.join("\n")
        );
        println!(
            "full-scan planned-node realization matrix:\n{}",
            matrix.join("\n")
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A planned `Module`, `File`,
    /// `Struct` and `Function` authored at a SEPARATE, non-root cargo
    /// package's identities realize exactly like a root-crate planned
    /// `Function` — status cleared, location filled (except the location-less
    /// `Module`), FQN kept — on BOTH build paths (an incremental splice
    /// against a placeholder-bearing seed, then a full load).
    ///
    /// The fixture is agentfrontend-shaped: root crate `rootcrate` plus a
    /// nested non-root package at `src/agentlib` whose cargo `[package] name`
    /// is `agentfrontend`. A Module, Struct or Function keeps the PACKAGE-name
    /// prefix, not the directory, so the ingestor roots the declaration at
    /// `rust.agentfrontend{,Widget,collect_definitions}` — byte-for-byte the
    /// authored planned FQNs. A File keeps its repo-relative path
    /// (`src/agentlib/src/lib.rs`), never a fabricated crate-prefixed FQN.
    /// `rootcrate`'s `helper` is the control: root and separate Functions must
    /// reach the SAME realized shape.
    ///
    /// Evidence order: declare the planned nodes while only `rootcrate` has a
    /// body, force a full load to record the planned placeholders (`status:
    /// planned`, no location), land the code, then (a) the incremental SPLICE
    /// against that placeholder-bearing seed and (b) a FULL load with the
    /// artifacts and the shared fact store dropped. Scratch /tmp repo +
    /// candidate binary only (`global.constraint.no-real-project-test`); a real
    /// rust-frontend build + scan is real I/O, so this is `#[ignore]`d e2e
    /// (`global.constraint.test-tier-boundaries`).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/rust frontend/db.lbug); run via cargo test-e2e"]
    fn planned_node_in_a_separate_cargo_project_realizes_like_the_root_crate() {
        /// Asserts the pre-code database holds `fqn` only as a planned,
        /// location-less placeholder.
        fn assert_planned(recs: &[serde_json::Value], fqn: &str, kind: &str, located: bool) {
            let rec = recs
                .iter()
                .find(|r| r.get("fqn").and_then(|v| v.as_str()) == Some(fqn))
                .unwrap_or_else(|| panic!("planned `{fqn}` must be in the pre-code database"));
            assert_eq!(
                rec.get("type").and_then(|v| v.as_str()),
                Some(kind),
                "planned `{fqn}` record: {rec}"
            );
            assert_eq!(
                rec.get("status").and_then(|v| v.as_str()),
                Some("planned"),
                "planned `{fqn}` status: {rec}"
            );
            if located {
                assert_eq!(
                    rec.get("start_line").and_then(|v| v.as_u64()),
                    Some(0),
                    "a planned `{fqn}` must carry no location: {rec}"
                );
            }
        }

        /// Asserts one authored FQN's realized record and returns
        /// `(evidence row, realized shape)`. A realized record carries NO
        /// `status` key (an empty status is omitted) and, for the located
        /// kinds (File/Struct/Function), a filled location and a matching path
        /// identity; a Module is location-less and path-less by design. The
        /// realized record must carry the row's own `kind` label — a row
        /// realized under a different label is a failure.
        fn realized_row(
            recs: &[serde_json::Value],
            kind: &str,
            fqn: &str,
            want_path: &str,
            label: &str,
            failures: &mut Vec<String>,
        ) -> (String, String) {
            let rec = recs
                .iter()
                .find(|r| r.get("fqn").and_then(|v| v.as_str()) == Some(fqn));
            let ty = rec
                .and_then(|r| r.get("type"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let path = rec
                .and_then(|r| r.get("path"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let start_line = rec
                .and_then(|r| r.get("start_line"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let end_line = rec
                .and_then(|r| r.get("end_line"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let status_key = rec.and_then(|r| r.get("status")).is_some();
            let located = start_line > 0 && end_line >= start_line;
            // A File node carries its repo-relative path in its FQN, not in a
            // separate `path` column, so its path identity is the FQN itself.
            let path_identity = if kind == "file" { fqn } else { path };
            let row = format!(
                "{label} `{fqn}`: record={} kind={kind:?} type={ty:?} status_key={status_key} \
                 lines={start_line}..{end_line} path={path_identity:?}",
                rec.is_some()
            );
            let shape = format!("type={ty} status_key={status_key} located={located}");
            if rec.is_none() {
                failures.push(format!(
                    "{label} `{fqn}`: FQN not kept — the node is absent from the database"
                ));
                return (row, shape);
            }
            if ty != kind {
                failures.push(format!("{label} `{fqn}`: realized as `{ty}`, not `{kind}`"));
            }
            if status_key {
                failures.push(format!(
                    "{label} `{fqn}`: LEFT PLANNED — the realized record still carries a `status`"
                ));
            }
            if kind == "module" {
                // A Module is location-less and path-less by design; requiring
                // a span here would spuriously fail every Module row.
                if located || !path.is_empty() {
                    failures.push(format!(
                        "{label} `{fqn}`: a Module must stay location-less and path-less \
                         (lines={start_line}..{end_line} path={path:?})"
                    ));
                }
            } else {
                if !located {
                    failures.push(format!(
                        "{label} `{fqn}`: location not filled ({start_line}..{end_line})"
                    ));
                }
                if path_identity != want_path {
                    failures.push(format!(
                        "{label} `{fqn}`: wrong path `{path_identity}` (want `{want_path}`)"
                    ));
                }
            }
            (row, shape)
        }

        const MODULE_FQN: &str = "rust.agentfrontend";
        const FILE_FQN: &str = "src/agentlib/src/lib.rs";
        const STRUCT_FQN: &str = "rust.agentfrontend.Widget";
        const SEPARATE_FQN: &str = "rust.agentfrontend.collect_definitions";
        const ROOT_FQN: &str = "rust.rootcrate.helper";
        const SEPARATE_PATH: &str = "src/agentlib/src/lib.rs";
        const ROOT_PATH: &str = "src/main.rs";

        let base =
            std::env::temp_dir().join(format!("apg-planned-sep-crate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let home_s = home.to_str().unwrap().to_string();

        scratch_repo_init(&repo_dir);
        // A Rust scan runs cargo metadata, which writes `Cargo.lock` and may
        // build into `target/`; both stay out of git so the checkout remains
        // clean for `project start`'s clean-default gate.
        std::fs::write(
            repo_dir.join(".gitignore"),
            "Cargo.lock\n/target\n**/target\napg/.trans/\napg/.worktrees/\napg/.scratch/\n",
        )
        .unwrap();
        std::fs::write(
            repo_dir.join("Cargo.toml"),
            "[package]\nname = \"rootcrate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(repo_dir.join("src")).unwrap();
        std::fs::write(repo_dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        // The nested NON-ROOT package: its identity is the cargo PACKAGE name
        // (`agentfrontend`), not its directory (`agentlib`). Its `lib.rs` is
        // ABSENT here — the package loads only once the code below exists, so
        // the module itself is a planned delta.
        std::fs::create_dir_all(repo_dir.join("src/agentlib")).unwrap();
        std::fs::write(
            repo_dir.join("src/agentlib/Cargo.toml"),
            "[package]\nname = \"agentfrontend\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        scratch_commit_all(&repo_dir, "init source");

        let run = |dir: &Path, args: &[&str]| -> std::process::Output {
            let out = testutil::ApgCommand::new(args)
                .cwd(dir)
                .env("HOME", &home_s)
                .output();
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };
        let stderr_of = |out: &std::process::Output| -> String {
            String::from_utf8_lossy(&out.stderr).into_owned()
        };

        run(&repo_dir, &["init", "."]);
        scratch_commit_all(&repo_dir, "apg init");
        run(&repo_dir, &["scan", ".", "--language", "rust"]);
        run(&repo_dir, &["project", "start", "demo"]);
        let wt = repo_dir.join("apg").join(".worktrees").join("demo");
        assert!(wt.is_dir(), "the project worktree must exist");

        // Declare the delta through the real authoring surface: the separate
        // crate's Module + File + Struct + Function, and the root crate's
        // control Function.
        run(
            &wt,
            &["plan", "add", "demo", "--title", "Demo", "--strategy", "s"],
        );
        for (kind, fqn, name) in [
            ("module", MODULE_FQN, "agentfrontend"),
            ("file", FILE_FQN, "lib.rs"),
            ("struct", STRUCT_FQN, "Widget"),
            ("function", SEPARATE_FQN, "collect_definitions"),
        ] {
            run(
                &wt,
                &["plan", "add", "demo", "planned", kind, fqn, "--name", name],
            );
        }
        run(
            &wt,
            &[
                "plan",
                "add",
                "demo",
                "planned",
                "function",
                ROOT_FQN,
                "--name",
                "helper",
                "--parent",
                "rust.rootcrate",
            ],
        );

        // A FULL load while no code exists at those FQNs: the placeholders the
        // realization must replace. Dropping the database and the shared fact
        // store forces the full path (the plan store survives).
        let _ = std::fs::remove_file(wt.join("apg/.trans/db.lbug"));
        clear_shared_fact_store(&repo_dir);
        let pre = run(&wt, &["scan", ".", "--language", "rust"]);
        assert!(
            !stderr_of(&pre).contains("full load skipped"),
            "the pre-code scan must be a full load: {}",
            stderr_of(&pre)
        );
        let planned = db_records(&wt);
        assert_planned(&planned, MODULE_FQN, "module", false);
        assert_planned(&planned, FILE_FQN, "file", true);
        assert_planned(&planned, STRUCT_FQN, "struct", true);
        assert_planned(&planned, SEPARATE_FQN, "function", true);
        assert_planned(&planned, ROOT_FQN, "function", true);

        // The real declarations land at exactly the authored FQNs.
        std::fs::write(
            wt.join(ROOT_PATH),
            "fn main() {\n    println!(\"{}\", helper());\n}\n\nfn helper() -> i32 {\n    1\n}\n",
        )
        .unwrap();
        std::fs::create_dir_all(wt.join("src/agentlib/src")).unwrap();
        std::fs::write(
            wt.join(SEPARATE_PATH),
            "//! A separate non-root cargo package.\n\npub struct Widget {\n    pub value: i32,\n}\n\npub fn collect_definitions() -> usize {\n    0\n}\n",
        )
        .unwrap();
        scratch_commit_all(&wt, "implement the planned nodes");

        let mut matrix: Vec<String> = Vec::new();
        let mut failures: Vec<String> = Vec::new();

        // (a) The incremental SPLICE: the previous DB holds the planned rows,
        // the delta holds the declarations. It must upsert, not re-load.
        let splice_err = stderr_of(&run(&wt, &["scan", ".", "--language", "rust"]));
        assert!(
            splice_err.contains("[scan] incremental:")
                && splice_err.contains("[load] splice:")
                && splice_err.contains("full load skipped"),
            "the post-code scan must take the incremental splice path: {splice_err}"
        );
        let recs = db_records(&wt);
        let (root_row, root_shape) = realized_row(
            &recs,
            "function",
            ROOT_FQN,
            ROOT_PATH,
            "splice/root",
            &mut failures,
        );
        let (module_row, module_shape) = realized_row(
            &recs,
            "module",
            MODULE_FQN,
            "",
            "splice/module",
            &mut failures,
        );
        let (file_row, file_shape) = realized_row(
            &recs,
            "file",
            FILE_FQN,
            FILE_FQN,
            "splice/file",
            &mut failures,
        );
        let (struct_row, struct_shape) = realized_row(
            &recs,
            "struct",
            STRUCT_FQN,
            SEPARATE_PATH,
            "splice/struct",
            &mut failures,
        );
        let (sep_row, sep_shape) = realized_row(
            &recs,
            "function",
            SEPARATE_FQN,
            SEPARATE_PATH,
            "splice/separate",
            &mut failures,
        );
        matrix.push(format!(
            "splice path:\n  {module_row}\n  {file_row}\n  {struct_row}\n  {sep_row}\n  {root_row}"
        ));
        assert_eq!(
            root_shape, sep_shape,
            "splice: the separate crate's Function must realize exactly as the root crate's does \
             (root `{ROOT_FQN}` vs separate `{SEPARATE_FQN}`)"
        );
        let splice_shapes = vec![
            module_shape,
            file_shape,
            struct_shape,
            sep_shape,
            root_shape,
        ];

        // (b) A FULL load from the same planned state: the database and the
        // shared fact store dropped, then re-scanned. The planned records still
        // arrive (the plan store survives) and the scanned declarations must
        // still win.
        let _ = std::fs::remove_file(wt.join("apg/.trans/db.lbug"));
        clear_shared_fact_store(&repo_dir);
        let full_err = stderr_of(&run(&wt, &["scan", ".", "--language", "rust"]));
        assert!(
            !full_err.contains("full load skipped"),
            "the post-splice scan must be a full load: {full_err}"
        );
        let full_recs = db_records(&wt);
        let (full_root_row, full_root_shape) = realized_row(
            &full_recs,
            "function",
            ROOT_FQN,
            ROOT_PATH,
            "full/root",
            &mut failures,
        );
        let (full_module_row, full_module_shape) = realized_row(
            &full_recs,
            "module",
            MODULE_FQN,
            "",
            "full/module",
            &mut failures,
        );
        let (full_file_row, full_file_shape) = realized_row(
            &full_recs,
            "file",
            FILE_FQN,
            FILE_FQN,
            "full/file",
            &mut failures,
        );
        let (full_struct_row, full_struct_shape) = realized_row(
            &full_recs,
            "struct",
            STRUCT_FQN,
            SEPARATE_PATH,
            "full/struct",
            &mut failures,
        );
        let (full_sep_row, full_sep_shape) = realized_row(
            &full_recs,
            "function",
            SEPARATE_FQN,
            SEPARATE_PATH,
            "full/separate",
            &mut failures,
        );
        matrix.push(format!(
            "full path:\n  {full_module_row}\n  {full_file_row}\n  {full_struct_row}\n  {full_sep_row}\n  {full_root_row}"
        ));
        assert_eq!(
            full_root_shape, full_sep_shape,
            "full: the separate crate's Function must realize exactly as the root crate's does \
             (root `{ROOT_FQN}` vs separate `{SEPARATE_FQN}`)"
        );
        let full_shapes = vec![
            full_module_shape,
            full_file_shape,
            full_struct_shape,
            full_sep_shape,
            full_root_shape,
        ];
        assert_eq!(
            splice_shapes, full_shapes,
            "the splice and the full load must realize the same shape per kind"
        );

        assert!(
            failures.is_empty(),
            "separate-crate planned-node realization:\n{}\nfailures:\n{}",
            matrix.join("\n"),
            failures.join("\n")
        );
        println!(
            "separate-crate planned-node realization:\n{}",
            matrix.join("\n")
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The CLI regression shape for the cached-fact
    /// assembly. A planned `Function` authored at its rooted FQN realizes on
    /// the scan that lands its code; a later UNRELATED commit (a different
    /// source file) leaves `src/lib.rs` byte-identical, so the follow-on scan
    /// reuses its cached fact unit instead of re-emitting it. The plan store
    /// still declares the FQN planned, so the assembly re-admits that
    /// placeholder before the cached declaration supersedes it — and the
    /// published `db.lbug` must still carry the REAL row (`status` cleared,
    /// location filled, FQN kept). A still-planned row is the divergence
    /// check: an assembly that let the placeholder win would publish it.
    ///
    /// A force-full-load variant then drops the seed database while keeping
    /// the shared fact store warm: the warm-cache assembly still splices the
    /// cached declaration, the missing seed makes the DB build take the
    /// full-load branch, and the database must agree with the splice. The
    /// unchanged-tree follow-on then takes the freshness fast path and must
    /// leave the database untouched.
    ///
    /// Scratch /tmp repo + candidate binary only
    /// (`global.constraint.no-real-project-test`); a real rust-frontend build +
    /// scan is real I/O, so this is `#[ignore]`d e2e
    /// (`global.constraint.test-tier-boundaries`).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/rust frontend/db.lbug); run via cargo test-e2e"]
    fn planned_node_realizes_when_its_file_is_reused() {
        const FUNCTION_FQN: &str = "rust.reuse-demo.compute";
        const FUNCTION_PATH: &str = "src/lib.rs";

        /// Asserts the database row at `FUNCTION_FQN` is the realized
        /// `Function` — status cleared, location filled, FQN kept, path and
        /// span right. Returns the `(start_line, end_line)`; appends one
        /// evidence row.
        fn assert_real_db(
            wt: &Path,
            label: &str,
            evidence: &mut Vec<String>,
            failures: &mut Vec<String>,
        ) -> (u64, u64) {
            let rows: Vec<serde_json::Value> = db_records(wt)
                .into_iter()
                .filter(|r| r.get("fqn").and_then(|v| v.as_str()) == Some(FUNCTION_FQN))
                .collect();
            let rec = rows.first();
            let ty = rec
                .and_then(|r| r.get("type"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let status = rec.and_then(|r| r.get("status")).and_then(|v| v.as_str());
            let path = rec
                .and_then(|r| r.get("path"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let start_line = rec
                .and_then(|r| r.get("start_line"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let end_line = rec
                .and_then(|r| r.get("end_line"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            evidence.push(format!(
                "{label}: database rows={} type={ty:?} status={status:?} path={path:?} \
                 lines={start_line}..{end_line}",
                rows.len()
            ));

            if rows.len() != 1 {
                failures.push(format!(
                    "{label}: the database must carry exactly ONE row at `{FUNCTION_FQN}` (got {})",
                    rows.len()
                ));
            }
            match rec {
                None => failures.push(format!(
                    "{label}: `{FUNCTION_FQN}` absent from the database — FQN not kept"
                )),
                Some(_) => {
                    if ty != "function" {
                        failures.push(format!(
                            "{label}: `{FUNCTION_FQN}` realized as `{ty}`, not `function`"
                        ));
                    }
                    if status.is_some() {
                        failures.push(format!(
                            "{label}: the row still carries a `status` ({status:?}) — \
                             the planned placeholder won the cached declaration"
                        ));
                    }
                    if path != FUNCTION_PATH {
                        failures.push(format!(
                            "{label}: database path `{path}`, want `{FUNCTION_PATH}`"
                        ));
                    }
                    if start_line == 0 || end_line < start_line {
                        failures.push(format!(
                            "{label}: database location not filled ({start_line}..{end_line})"
                        ));
                    }
                }
            }
            (start_line, end_line)
        }

        let base = std::env::temp_dir().join(format!("apg-planned-reuse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let home_s = home.to_str().unwrap().to_string();

        // A ROOT cargo crate. `src/other.rs` is the later UNRELATED change;
        // `src/lib.rs` stays byte-identical across it, so its fact unit is
        // REUSED on the follow-on scan. `Cargo.lock`/`target` stay ignored so
        // the checkout remains clean for `project start`'s clean-default gate.
        scratch_repo_init(&repo_dir);
        std::fs::write(
            repo_dir.join(".gitignore"),
            "Cargo.lock\n/target\napg/.trans/\napg/.worktrees/\napg/.scratch/\n",
        )
        .unwrap();
        std::fs::write(
            repo_dir.join("Cargo.toml"),
            "[package]\nname = \"reuse-demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(repo_dir.join("src")).unwrap();
        std::fs::write(
            repo_dir.join("src/lib.rs"),
            "pub mod other;\n\npub fn placeholder() -> i32 { 0 }\n",
        )
        .unwrap();
        std::fs::write(
            repo_dir.join("src/other.rs"),
            "pub fn unrelated() -> i32 { 7 }\n",
        )
        .unwrap();
        scratch_commit_all(&repo_dir, "init source");

        let run = |dir: &Path, args: &[&str]| -> std::process::Output {
            let out = testutil::ApgCommand::new(args)
                .cwd(dir)
                .env("HOME", &home_s)
                .output();
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };
        let stderr_of = |out: &std::process::Output| -> String {
            String::from_utf8_lossy(&out.stderr).into_owned()
        };

        run(&repo_dir, &["init", "."]);
        scratch_commit_all(&repo_dir, "apg init");
        // Main's cold full scan records the fact baseline (units + scan.json)
        // the branch scan diffs against and the branch DB is seeded from.
        let main_scan = stderr_of(&run(&repo_dir, &["scan", ".", "--language", "rust"]));
        assert!(
            main_scan.contains("[load] writing parquet load files"),
            "main's cold scan must full-load: {main_scan}"
        );
        run(&repo_dir, &["project", "start", "demo"]);
        let wt = repo_dir.join("apg").join(".worktrees").join("demo");
        assert!(wt.is_dir(), "the project worktree must exist");
        let facts = shared_store_root(&repo_dir).join("facts.db");
        assert!(
            facts.is_file(),
            "the shared fact store must exist at {}",
            facts.display()
        );

        // Author the planned Function at its ROOTED FQN while no code exists
        // there (the branch DB is main's seed), so this is a plan of the delta.
        run(
            &wt,
            &["plan", "add", "demo", "--title", "Demo", "--strategy", "s"],
        );
        run(
            &wt,
            &[
                "plan",
                "add",
                "demo",
                "planned",
                "function",
                FUNCTION_FQN,
                "--name",
                "compute",
            ],
        );

        // The declaration lands at exactly the authored FQN: the file is the
        // re-emission TARGET of this scan, so both artifacts must be real.
        std::fs::write(
            wt.join(FUNCTION_PATH),
            "pub mod other;\n\npub fn placeholder() -> i32 { 0 }\n\n\
             pub fn compute(value: i32) -> i32 {\n    value + 1\n}\n",
        )
        .unwrap();
        scratch_commit_all(&wt, "implement the planned function");
        let landing = stderr_of(&run(&wt, &["scan", ".", "--language", "rust"]));
        assert!(
            !landing.contains("fast-path") && landing.contains("[scan] incremental:"),
            "the landing scan must take the incremental path: {landing}"
        );
        let mut evidence = Vec::new();
        let mut failures = Vec::new();
        let landing_span = assert_real_db(&wt, "landing/incremental", &mut evidence, &mut failures);

        // The UNRELATED commit: only `src/other.rs` changes (its body, so the
        // signature early cutoff pulls no dependents). `src/lib.rs` is reused
        // from the fact store, so the cached declaration — not a re-emission —
        // must supersede the still-declared planned placeholder.
        std::fs::write(
            wt.join("src/other.rs"),
            "pub fn unrelated() -> i32 { 7 + 1 }\n",
        )
        .unwrap();
        scratch_commit_all(&wt, "unrelated change warming src/lib.rs's facts");
        let reused = stderr_of(&run(&wt, &["scan", ".", "--language", "rust"]));
        assert!(
            reused.contains("[scan] incremental: 1 target file(s)"),
            "only the unrelated file may be re-emitted: {reused}"
        );
        assert!(
            reused.contains("[load] splice:") && reused.contains("full load skipped"),
            "the reuse scan must take the splice path: {reused}"
        );
        assert!(
            !reused.contains("[load] writing parquet load files"),
            "the reuse scan must not full-load: {reused}"
        );
        let reused_span = assert_real_db(&wt, "reuse/splice", &mut evidence, &mut failures);
        assert_eq!(
            landing_span, reused_span,
            "the reused declaration must keep the realized node's span"
        );

        // Force-full-load variant: drop the seed database but KEEP the warm
        // fact store. The assembly still splices the cached declaration (warm
        // cache, zero frontends) and the missing seed makes the DB build
        // full-load — both paths must agree with the splice.
        let _ = std::fs::remove_file(wt.join("apg/.trans/db.lbug"));
        let warm_full = stderr_of(&run(&wt, &["scan", ".", "--language", "rust"]));
        assert!(
            warm_full.contains("[scan] warm cache:")
                || warm_full.contains("[scan] incremental: 0 target file(s)"),
            "the full-load variant must still assemble from the warm fact store \
             (warm cache or a zero-target reuse plan): {warm_full}"
        );
        assert!(
            warm_full.contains("[load] splice: no previous db.lbug to seed from — full load"),
            "the only full-load reason may be the dropped seed: {warm_full}"
        );
        assert!(
            warm_full.contains("[load] writing parquet load files"),
            "the variant must take the full-load branch: {warm_full}"
        );
        let warm_span = assert_real_db(&wt, "warm/full", &mut evidence, &mut failures);
        assert_eq!(
            reused_span, warm_span,
            "the full load must realize the same span as the splice"
        );

        // Unchanged-tree follow-on: the freshness fast path returns before any
        // rebuild, so the database row stays exactly as it is.
        let db_before = std::fs::metadata(wt.join("apg/.trans/db.lbug"))
            .unwrap()
            .modified()
            .unwrap();
        let fast = stderr_of(&run(&wt, &["scan", ".", "--language", "rust"]));
        assert!(
            fast.contains("fast-path"),
            "an unchanged tree must take the freshness fast path: {fast}"
        );
        assert_eq!(
            db_before,
            std::fs::metadata(wt.join("apg/.trans/db.lbug"))
                .unwrap()
                .modified()
                .unwrap(),
            "the fast path must not rewrite db.lbug"
        );
        let fast_span = assert_real_db(&wt, "unchanged/fast-path", &mut evidence, &mut failures);
        assert_eq!(
            reused_span, fast_span,
            "the fast path must leave the realized row untouched"
        );

        assert!(
            failures.is_empty(),
            "planned-node realization through reused facts:\n{}\nfailures:\n{}",
            evidence.join("\n"),
            failures.join("\n")
        );
        println!(
            "planned-node realization through reused facts:\n{}",
            evidence.join("\n")
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The discard-and-rebuild oracle for BOTH recovery
    /// surfaces, over BOTH unclean-exit causes a live-session-free database can
    /// carry — PENDING STATE (an admitted-but-unsaved durable row and a
    /// pending-removal ledger identity) and an UNRECOGNISED TABLE SHAPE (a node
    /// table this binary's schema does not declare).
    ///
    /// * `apg scan`: the same freshness verdict that makes `is_fresh` false
    ///   sends `run_pipeline` down `force_full_load`, so the splice-seed reuse
    ///   is skipped, `discard_derived_index` removes `db.lbug` with its
    ///   `.wal`/`.shm` sidecars, and the full load rebuilds it from the durable
    ///   `apg/layers/**` node files.
    /// * `apg query`: a read is a per-invocation **read-only** open — it takes
    ///   no lock and never writes, so it does NOT rebuild the derived index (the
    ///   retired daemon's `reclaim_stale_socket` is gone). The query arms prove
    ///   the read leaves either cause in place, the recovery scan then rebuilds,
    ///   and a fresh read serves exactly the committed durable rows.
    ///
    /// Each case starts from a FRESH baseline (the hermetic scan over a
    /// committed, whole-model-valid `apg/layers/**` tree), injects exactly one
    /// cause through a real read-write handle, drives the candidate CLI as a
    /// separate process, and then asserts the RAW rebuilt rows: every durable
    /// requirement is served, the injected unsaved row is absent, the
    /// pending-removal ledger is empty, no durable table carries `updated = 1`,
    /// and the injected extra table no longer binds. Scratch /tmp repo only
    /// (`global.constraint.no-real-project-test`).
    #[test]
    #[ignore = "e2e tier: real I/O; run via cargo test-e2e"]
    fn scan_and_query_recover_a_pending_state_or_shape_changed_database() {
        // The 15 durable node tables (`apg/layers/**`) carrying the session's
        // `updated` dirty flag (`artifacts::db::DURABLE_NODE_TABLES`).
        const DURABLE_LABELS: &[&str] = &[
            "Requirement",
            "Stakeholder",
            "User",
            "Note",
            "Constraint",
            "DomainGroup",
            "Entity",
            "Value",
            "Service",
            "System",
            "Container",
            "Component",
            "Person",
            "Actor",
            "Role",
        ];
        // The two committed requirements `testutil::valid_model` writes.
        const LAYERS_REQUIREMENTS: [&str; 2] = [
            "requirements.requirement.place-order",
            "requirements.requirement.refund",
        ];
        // The injected unsaved row: a durable identity with NO `apg/layers/**`
        // file behind it, flagged dirty exactly as a session admission leaves it.
        const UNSAVED: &str = "requirements.requirement.unsaved";

        let repo = testutil::Repo::new("scan-query-recovery");
        let wt = repo.start_project("foo");
        let wt_apg = wt.join(specs::LAYOUT);

        // Ordering constraint: `seed_valid_model` is the direct `write_project`
        // path, and `write_project` validates its code refs against the
        // worktree database — so seed a minimal current (empty) DB and record
        // it at the worktree HEAD (still the main HEAD here) BEFORE the seed.
        // The `reset` scan below then rebuilds that DB over the seeded model.
        testutil::touch_db(&wt_apg);
        testutil::write_scan_meta(
            &wt_apg,
            Some(&repo.head_sha()),
            true,
            "2026-09-07T00:00:00Z",
        );

        // The durable system of record: a committed, whole-model-valid
        // `apg/layers/**` tree (the node files ARE the rebuild source).
        testutil::seed_valid_model(&wt_apg);

        // `scan_checkout` runs the ingest pipeline in-process and records the
        // checkout's live git state, so the resulting DB is genuinely fresh —
        // the injection below is then the ONLY unclean cause.
        let reset = || {
            testutil::scan_checkout(&wt).unwrap();
            assert!(
                apg::git::is_fresh(&wt_apg),
                "the baseline DB must be fresh before the corruption is injected"
            );
        };
        let last = |out: String| {
            out.lines()
                .last()
                .map(str::trim)
                .unwrap_or_default()
                .to_string()
        };
        let inject_pending = || {
            let db = apg::artifacts::ArtifactDb::open(&wt_apg).unwrap();
            db.conn()
                .unwrap()
                .query(&format!(
                    "CREATE (n:Requirement {{fqn: '{UNSAVED}', body: 'admitted-but-unsaved', updated: 1}})"
                ))
                .unwrap();
            // A pending-removal ledger identity the save would have deleted.
            db.record_pending_removal(LAYERS_REQUIREMENTS[1]).unwrap();
            drop(db);
            assert!(
                apg::artifacts::db_has_pending_state(&wt_apg),
                "the fixture must carry the injected pending state"
            );
            assert!(!apg::git::is_fresh(&wt_apg), "pending state is never fresh");
        };
        let inject_shape = || {
            let db = apg::artifacts::ArtifactDb::open(&wt_apg).unwrap();
            db.conn()
                .unwrap()
                .query("CREATE NODE TABLE FreshnessProbeExtra(fqn STRING, PRIMARY KEY(fqn))")
                .unwrap();
            drop(db);
            assert!(
                !apg::git::is_fresh(&wt_apg),
                "an unrecognised table shape is never fresh"
            );
        };
        let assert_rebuilt = || {
            let db = apg::artifacts::ArtifactDb::open(&wt_apg).unwrap();
            assert_eq!(
                last(db.q("MATCH (n:PendingRemoval) RETURN count(*)").unwrap()),
                "0",
                "the rebuild must leave no pending-removal ledger identity behind"
            );
            for label in DURABLE_LABELS {
                assert_eq!(
                    last(
                        db.q(&format!(
                            "MATCH (n:{label}) WHERE n.updated = 1 RETURN count(*)"
                        ))
                        .unwrap()
                    ),
                    "0",
                    "the rebuilt DB must leave no dirty `{label}` row"
                );
            }
            assert_eq!(
                last(db.q("MATCH (n:Requirement) RETURN count(*)").unwrap()),
                "2",
                "the rebuild must carry exactly the two durable apg/layers requirements"
            );
            let rows = db
                .q("MATCH (n:Requirement) RETURN n.fqn ORDER BY n.fqn")
                .unwrap();
            for fqn in LAYERS_REQUIREMENTS {
                assert!(
                    rows.contains(fqn),
                    "the rebuilt DB must carry {fqn}: {rows}"
                );
            }
            assert!(
                !rows.contains("unsaved"),
                "the rebuilt DB must never serve the unsaved row: {rows}"
            );
            drop(db);
            assert!(
                !apg::artifacts::db_has_pending_state(&wt_apg),
                "the rebuilt DB must carry no pending state"
            );
        };
        let assert_extra_table_gone = || {
            let db = apg::artifacts::ArtifactDb::open(&wt_apg).unwrap();
            assert!(
                db.q("MATCH (n:FreshnessProbeExtra) RETURN count(*)")
                    .is_err(),
                "the rebuilt DB must no longer declare the injected extra table"
            );
        };
        let csv_rows = |stdout: String| -> Vec<String> {
            stdout
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect()
        };

        // ---- (1) PENDING STATE + scan ------------------------------------
        reset();
        inject_pending();
        let scan = testutil::spawn_apg(&["scan", "."], &wt);
        assert!(
            scan.status.success(),
            "the pending-state recovery scan must succeed: {}",
            String::from_utf8_lossy(&scan.stderr)
        );
        let stderr = String::from_utf8_lossy(&scan.stderr);
        assert!(
            stderr.contains("[load] database carries pending state"),
            "the scan must classify the pending state as an unclean exit: {stderr}"
        );
        assert!(
            stderr.contains("[load] writing parquet load files"),
            "the scan must take the full-load rebuild, not the splice seed: {stderr}"
        );
        assert!(
            !stderr.contains("fast-path"),
            "pending state must defeat the freshness fast path: {stderr}"
        );
        assert_rebuilt();

        // ---- (2) SHAPE CHANGE + scan -------------------------------------
        reset();
        inject_shape();
        let scan = testutil::spawn_apg(&["scan", "."], &wt);
        assert!(
            scan.status.success(),
            "the shape-changed recovery scan must succeed: {}",
            String::from_utf8_lossy(&scan.stderr)
        );
        let stderr = String::from_utf8_lossy(&scan.stderr);
        assert!(
            stderr.contains("[load] writing parquet load files"),
            "the scan must full-load the unrecognised table shape away: {stderr}"
        );
        assert!(
            !stderr.contains("fast-path"),
            "a shape change must defeat the freshness fast path: {stderr}"
        );
        assert_rebuilt();
        assert_extra_table_gone();

        // ---- (3) PENDING STATE + query: a read is read-only; the scan recovers -
        reset();
        inject_pending();
        let q = testutil::spawn_apg(
            &["query", "MATCH (n:Requirement) RETURN n.fqn ORDER BY n.fqn"],
            &wt,
        );
        assert!(
            q.status.success(),
            "the pending-state read-only query must succeed: {}",
            String::from_utf8_lossy(&q.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&q.stderr).contains("carries pending state"),
            "a read-only invocation must not rebuild the derived index: {}",
            String::from_utf8_lossy(&q.stderr)
        );
        // The read wrote nothing: the injected pending state survives it.
        assert!(
            apg::artifacts::db_has_pending_state(&wt_apg),
            "a read-only invocation must leave the pending state in place"
        );
        assert!(
            !apg::git::is_fresh(&wt_apg),
            "a read must not make the stale graph fresh"
        );
        // The recovery surface is the scan.
        let scan = testutil::spawn_apg(&["scan", "."], &wt);
        assert!(
            scan.status.success(),
            "the pending-state recovery scan must succeed: {}",
            String::from_utf8_lossy(&scan.stderr)
        );
        assert!(
            String::from_utf8_lossy(&scan.stderr).contains("[load] database carries pending state"),
            "the scan must classify the pending state as an unclean exit: {}",
            String::from_utf8_lossy(&scan.stderr)
        );
        assert_rebuilt();
        // After the recovery scan a fresh read serves exactly the durable rows.
        let q = testutil::spawn_apg(
            &["query", "MATCH (n:Requirement) RETURN n.fqn ORDER BY n.fqn"],
            &wt,
        );
        assert!(
            q.status.success(),
            "the recovered-state query must succeed: {}",
            String::from_utf8_lossy(&q.stderr)
        );
        let stdout = String::from_utf8_lossy(&q.stdout);
        assert!(
            !stdout.contains("unsaved"),
            "the recovered query must never serve the unsaved row: {stdout}"
        );
        assert_eq!(
            csv_rows(stdout.into_owned()),
            vec![
                "n.fqn".to_string(),
                LAYERS_REQUIREMENTS[0].to_string(),
                LAYERS_REQUIREMENTS[1].to_string(),
            ],
            "the recovered query must serve exactly the durable apg/layers requirements"
        );

        // ---- (4) SHAPE CHANGE + query: a read is read-only; the scan recovers -
        reset();
        inject_shape();
        let q = testutil::spawn_apg(
            &["query", "MATCH (n:Requirement) RETURN n.fqn ORDER BY n.fqn"],
            &wt,
        );
        assert!(
            q.status.success(),
            "the shape-changed read-only query must succeed (no binder error): {}",
            String::from_utf8_lossy(&q.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&q.stderr).contains("unrecognised table shape"),
            "a read-only invocation must not rebuild the derived index: {}",
            String::from_utf8_lossy(&q.stderr)
        );
        // The read left the unrecognised shape in place; the scan recovers it.
        let scan = testutil::spawn_apg(&["scan", "."], &wt);
        assert!(
            scan.status.success(),
            "the shape-changed recovery scan must succeed: {}",
            String::from_utf8_lossy(&scan.stderr)
        );
        assert_eq!(
            csv_rows(String::from_utf8_lossy(&q.stdout).into_owned()),
            vec![
                "n.fqn".to_string(),
                LAYERS_REQUIREMENTS[0].to_string(),
                LAYERS_REQUIREMENTS[1].to_string(),
            ],
            "the read over the unrecognised-shape DB must serve the durable apg/layers rows"
        );
        assert_rebuilt();
        assert_extra_table_gone();

        testutil::remove(&repo);
    }

    /// The netbeans-scale acceptance. The whole delta-splice design is only
    /// worth its complexity if, on a repository of the scale it was designed
    /// for, ONE edited file rescans in bounded time while
    /// still publishing a database indistinguishable from a full rebuild and
    /// still refusing to splice a spec-only delta.
    ///
    /// The fixture is deliberately the LIGHTEST shape that crosses the pinned
    /// scale: >50k tracked files, all tiny residual `misc` sources (a `.txt`
    /// file is graphed as a `File`-only record — no parser, no structure, no
    /// per-language frontend binaries), sharded over 501 directories. The
    /// acceptance measures the ONE-FILE RESCAN, not the cold baseline.
    ///
    /// Pinned in one scenario:
    /// 1. a cold full scan establishes the baseline and records the cold
    ///    `ingest_assembly_ns` from the machine-readable `[timing-json]` line;
    /// 2. ONE `.txt` edit rescans via the incremental delta path and completes
    ///    in under the pinned **60 s** wall clock;
    /// 3. the incremental `ingest_assembly_ns` is **delta-bounded**, not a
    ///    function of the 50k file count: it must be under a fixed ceiling
    ///    (`INCREMENTAL_ASSEMBLY_CEILING_NS`, 10 s) and under
    ///    `cold_assembly / ASSEMBLY_FRACTION_DIVISOR` (half). A full assembly
    ///    re-ingests all 50k records and rewrites all 50k fact units; the delta
    ///    assembly ingests ONE target file and its only O(files) work is the
    ///    store index/state read, so the cold baseline is the discriminating
    ///    reference. Both bounds are generous to a warm object-store cache
    ///    while still failing an assembly that re-does the full ingest;
    /// 4. the incrementally published `db.lbug` equals a `--force` full
    ///    rebuild of the SAME tree on EVERY table (row-for-row, multiplicity
    ///    included; only the `Scan.scanned_at` wall clock is normalised), so
    ///    the delta path cannot silently diverge at scale;
    /// 5. adding ONE durable `apg/layers/global/constraint` node file (a
    ///    spec-only delta whose authored rows the seed does not represent)
    ///    **full-loads**: the scan takes the delta dispatch, the splice guard
    ///    refuses with the `UnrepresentedAuthored` line, `[load] writing
    ///    parquet load files` runs and `full load skipped` NEVER appears — and
    ///    the new authored `Constraint` row is present, which a splice (it
    ///    writes no authored row) could not produce.
    ///
    /// Scratch `/tmp` git repo only, CANDIDATE binary only
    /// (`global.constraint.no-real-project-test`).
    #[test]
    #[ignore = "e2e tier: real I/O (>50k-file scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn acceptance_one_file_rescan_stays_under_the_value_threshold() {
        /// Every row of every table in a DB file, keyed by
        /// `"<NODE|REL>:<table>:<cells>"` with its multiplicity so a lost or
        /// duplicated row fails. Two stored-encoding details are normalised so
        /// the oracle compares semantics: the `Scan` row's wall-clock
        /// `scanned_at`, and a rel's serialized-properties column — the full
        /// load stores the canonical `{}` while a splice `MERGE` leaves the
        /// column unset, both meaning "no properties" (the same normalisation
        /// the `splice_e2e` every-table oracle applies).
        fn every_table_snapshot(path: &Path) -> BTreeMap<String, usize> {
            let db = Database::new(path, fixture_db_config().read_only(true)).unwrap();
            let conn = Connection::new(&db).unwrap();
            let (names, tables) =
                splice::query_rows(&conn, "CALL show_tables() RETURN name, type").unwrap();
            let name_i = splice::column_index(&names, "name").unwrap();
            let type_i = splice::column_index(&names, "type").unwrap();
            let mut out: BTreeMap<String, usize> = BTreeMap::new();
            for table_row in tables {
                let table = db_text(&table_row, name_i);
                let kind = db_text(&table_row, type_i);
                let (tnames, trows) =
                    splice::query_rows(&conn, &format!("CALL table_info('{table}') RETURN *"))
                        .unwrap();
                let prop_i = splice::column_index(&tnames, "name").unwrap();
                let mut props: Vec<String> = trows.iter().map(|r| db_text(r, prop_i)).collect();
                props.sort();
                let (_, rows) = if kind == "REL" {
                    let mut columns: Vec<String> = vec!["a.fqn".into(), "b.fqn".into()];
                    columns.extend(props.iter().map(|p| format!("r.`{p}`")));
                    splice::query_rows(
                        &conn,
                        &format!("MATCH (a)-[r:{table}]->(b) RETURN {}", columns.join(", ")),
                    )
                    .unwrap()
                } else {
                    let columns: Vec<String> = props.iter().map(|p| format!("n.`{p}`")).collect();
                    splice::query_rows(
                        &conn,
                        &format!("MATCH (n:{table}) RETURN {}", columns.join(", ")),
                    )
                    .unwrap()
                };
                for mut cells in rows {
                    if table == "Scan"
                        && let Some(i) = props.iter().position(|p| p == "scanned_at")
                    {
                        cells[i] = "<scanned-at>".to_string();
                    }
                    // A rel's properties column decodes to the same empty map
                    // whether it is the canonical `{}` (a full load's row) or
                    // the unset column the splice's `MERGE` leaves.
                    if kind == "REL"
                        && let Some(i) = props.iter().position(|p| p == "properties")
                    {
                        cells[2 + i] = apg::layers::properties_json(
                            &apg::layers::properties_from_json(&cells[2 + i]).unwrap(),
                        );
                    }
                    *out.entry(format!("{kind}:{table}:{}", cells.join("|")))
                        .or_default() += 1;
                }
            }
            drop(conn);
            drop(db);
            out
        }

        // The pinned wall-clock acceptance threshold for the one-file rescan.
        const WALL_CLOCK_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);
        // A fixed delta-bounded assembly ceiling (10 s), far below the cold
        // full assembly of the same fixture and well inside the 60 s gate.
        const INCREMENTAL_ASSEMBLY_CEILING_NS: u64 = 10_000_000_000;
        // The incremental assembly must be under half the cold full assembly.
        const ASSEMBLY_FRACTION_DIVISOR: u64 = 2;
        // >50k tracked files: 501 directories × 100 tiny `misc` files.
        const PER_DIR: usize = 100;
        const DIR_COUNT: usize = 501;
        const TRACKED_FLOOR: usize = 50_000;

        let base =
            std::env::temp_dir().join(format!("apg-netbeans-acceptance-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        // Keep `apg init` hermetic/fast: pre-create the opencode plugin dir so
        // it never shells out to bun install.
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let home_s = home.to_str().unwrap().to_string();

        scratch_repo_init(&repo_dir);
        // The fixture: >50k tiny residual-`misc` sources. A `.txt` file is
        // claimed only by the bundled structural scanner's residual stream and
        // emits a `File` record alone — the cheapest possible per-file graph
        // fact, so the scale is real without any parser cost.
        for d in 0..DIR_COUNT {
            let dir = repo_dir.join(format!("d{d:03}"));
            std::fs::create_dir_all(&dir).unwrap();
            for f in 0..PER_DIR {
                let i = d * PER_DIR + f;
                std::fs::write(dir.join(format!("f{i:05}.txt")), format!("note {i}\n")).unwrap();
            }
        }
        scratch_commit_all(&repo_dir, "fixture: >50k tracked files");
        let tracked = git2::Repository::open(&repo_dir)
            .unwrap()
            .index()
            .unwrap()
            .len();
        assert!(
            tracked > TRACKED_FLOOR,
            "the fixture must cross the 50k tracked-file scale; got {tracked}"
        );

        let run_in = |dir: &Path, args: &[&str]| -> std::process::Output {
            let out = testutil::ApgCommand::new(args)
                .cwd(dir)
                .env("HOME", &home_s)
                .output();
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };
        let stderr_of =
            |out: &std::process::Output| String::from_utf8_lossy(&out.stderr).into_owned();
        // Read one nanosecond phase value off the machine-readable timing line.
        // `TimingReport::duration`/`Phase` are crate-internal, so the external
        // e2e crate parses the documented JSON payload directly.
        let timing_ns = |stderr: &str, key: &str| -> u64 {
            let line = stderr
                .lines()
                .find(|l| l.starts_with(apg::timing::MACHINE_PREFIX))
                .unwrap_or_else(|| panic!("no machine-readable timing line in: {stderr}"));
            let json = line
                .strip_prefix(apg::timing::MACHINE_PREFIX)
                .unwrap_or(line);
            let value: serde_json::Value = serde_json::from_str(json)
                .unwrap_or_else(|e| panic!("bad timing line {line}: {e}"));
            value
                .get(key)
                .and_then(|v| v.as_u64())
                .unwrap_or_else(|| panic!("the timing line must carry {key}: {line}"))
        };

        run_in(&repo_dir, &["init", "."]);
        scratch_commit_all(&repo_dir, "apg init");

        // ---- (1) cold full scan: the baseline -----------------------------
        let cold = stderr_of(&run_in(&repo_dir, &["scan", "."]));
        assert!(
            cold.contains("[load] writing parquet load files"),
            "the cold scan must be a full load: {cold}"
        );
        assert!(
            !cold.contains("full load skipped"),
            "the cold scan must not splice: {cold}"
        );
        let cold_assembly_ns = timing_ns(&cold, "ingest_assembly_ns");

        // ---- (2) ONE-file edit → incremental rescan, under 60 s -----------
        // Body-only edit of one tiny source. It stays uncommitted so the git
        // status / manifest diff both report exactly one target file; the warm
        // fast path misses on the recorded content key and the delta path is
        // chosen.
        std::fs::write(repo_dir.join("d000/f00000.txt"), "note 0 edited\n").unwrap();
        let inc_start = std::time::Instant::now();
        let inc = stderr_of(&run_in(&repo_dir, &["scan", "."]));
        let inc_wall = inc_start.elapsed();
        assert!(
            inc.contains("[scan] incremental: 1 target file(s),"),
            "the one-file edit must take the delta path with exactly one target: {inc}"
        );
        assert!(
            inc.contains("[load] splice:") && inc.contains("full load skipped"),
            "the one-file rescan must splice and skip the full load: {inc}"
        );
        let inc_assembly_ns = timing_ns(&inc, "ingest_assembly_ns");

        eprintln!(
            "netbeans-scale acceptance: tracked={tracked} cold_assembly_ns={cold_assembly_ns} \
             inc_wall_ms={} inc_assembly_ns={inc_assembly_ns}",
            inc_wall.as_millis()
        );

        assert!(
            inc_wall < WALL_CLOCK_LIMIT,
            "the one-file rescan must finish under the pinned 60 s threshold; took {:?} (cold assembly {} ns, incremental assembly {} ns)",
            inc_wall,
            cold_assembly_ns,
            inc_assembly_ns
        );
        // Delta-bounded assembly: a full assembly re-ingests all 50k records
        // and rewrites all 50k fact units, while the delta assembly ingests one
        // file — so the cold baseline is the reference that fails if the
        // incremental assembly tracks the file count.
        assert!(
            inc_assembly_ns < INCREMENTAL_ASSEMBLY_CEILING_NS,
            "the delta ingest-assembly must stay under the {INCREMENTAL_ASSEMBLY_CEILING_NS} ns fixed ceiling; got {inc_assembly_ns} ns"
        );
        assert!(
            inc_assembly_ns < cold_assembly_ns / ASSEMBLY_FRACTION_DIVISOR,
            "the delta ingest-assembly must be under 1/{ASSEMBLY_FRACTION_DIVISOR} of the cold full assembly \
             (it must not track the 50k file count); cold {cold_assembly_ns} ns, incremental {inc_assembly_ns} ns"
        );

        // ---- (3) whole-table equivalence: incremental == --force ----------
        let db_path = repo_dir.join("apg/.trans/db.lbug");
        let incremental_db = every_table_snapshot(&db_path);
        let forced = stderr_of(&run_in(&repo_dir, &["scan", ".", "--force"]));
        assert!(
            forced.contains("[load] writing parquet load files"),
            "the oracle must be a from-scratch full rebuild: {forced}"
        );
        assert!(
            !forced.contains("full load skipped"),
            "a --force rebuild must never splice: {forced}"
        );
        let forced_db = every_table_snapshot(&db_path);
        // Bounded discrepancy report: a full assert_eq of two 50k-row maps would
        // dump every row, so collect only the first few differences.
        let mut discrepancies: Vec<String> = Vec::new();
        for (row, count) in &incremental_db {
            match forced_db.get(row) {
                Some(other) if other == count => {}
                Some(other) => {
                    discrepancies.push(format!("count {row}: incremental {count}, forced {other}"))
                }
                None => discrepancies.push(format!("only incremental: {row} x{count}")),
            }
            if discrepancies.len() >= 40 {
                break;
            }
        }
        if discrepancies.len() < 40 {
            for (row, count) in &forced_db {
                if !incremental_db.contains_key(row) {
                    discrepancies.push(format!("only forced: {row} x{count}"));
                }
                if discrepancies.len() >= 40 {
                    break;
                }
            }
        }
        assert!(
            discrepancies.is_empty(),
            "the incrementally published db.lbug must equal a --force full rebuild on every table; \
             first {} discrepanc(ies) (cold_assembly_ns={cold_assembly_ns}, inc_wall_ms={}, \
             inc_assembly_ns={inc_assembly_ns}):\n{}",
            discrepancies.len(),
            inc_wall.as_millis(),
            discrepancies.join("\n")
        );

        // ---- (4) spec-only delta: the full-load refusal stays intact ------
        // ONE durable node file (a global constraint — prose, no spine edges)
        // is a spec-only delta: its authored row is in the assembled graph but
        // not in the seed, so the splice must refuse and the full load must
        // project it.
        let layers_dir = repo_dir.join("apg/layers/global/constraint");
        std::fs::create_dir_all(&layers_dir).unwrap();
        std::fs::write(
            layers_dir.join("acceptance-spec-only.json"),
            "{\n  \"layer\": \"global\",\n  \"type\": \"constraint\",\n  \"name\": \"acceptance-spec-only\",\n  \"body\": \"The spec-only rescan never splices.\"\n}\n",
        )
        .unwrap();
        let spec = stderr_of(&run_in(&repo_dir, &["scan", "."]));
        assert!(
            spec.contains("[scan] incremental:"),
            "the spec-only change must still take the delta dispatch: {spec}"
        );
        assert!(
            !spec.contains("full load skipped"),
            "a spec-only delta must never splice: {spec}"
        );
        assert!(
            spec.contains("does not represent the assembled graph's authored/transient rows"),
            "the splice guard must refuse the unrepresented authored row: {spec}"
        );
        assert!(
            spec.contains("[load] full-load fallback: re-assembling the full graph"),
            "the refusal must re-assemble the full graph, never load the delta: {spec}"
        );
        assert!(
            spec.contains("[load] writing parquet load files"),
            "the refusal must run the ordinary full load: {spec}"
        );
        let constraint_rows = db_query(
            &repo_dir,
            "MATCH (n:Constraint) RETURN n.fqn ORDER BY n.fqn",
        );
        assert!(
            constraint_rows
                .iter()
                .any(|r| db_text(r, 0) == "global.constraint.acceptance-spec-only"),
            "the full load must project the new authored Constraint row (a splice writes no authored row): {constraint_rows:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The cached (previous-scan) database carries the
    /// caller's edge to a function the current tree RENAMED AWAY. The rescan
    /// must CLOSE the graph over the live FQNs: the vanished-target edge is
    /// dropped, no `UnresolvedTarget` is fabricated for the vanished FQN, a
    /// genuine unresolved-target edge survives, and every surviving edge
    /// endpoint is a real node or a live unresolved target.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug/fact store); run via cargo test-e2e"]
    fn renamed_away_target_edge_is_dropped_and_the_scan_graph_stays_closed() {
        let (base, repo_dir) = winb_scratch("closed-graph-rename", &winb_go_fixture());
        let home = base.join("home");
        // The caller starts with a genuine external reference beside its call to
        // the leaf, so the live unresolved-target edge spans the whole test.
        std::fs::write(
            repo_dir.join("b/b.go"),
            "package b\n\nimport (\n\t\"fmt\"\n\n\t\"scratch/a\"\n)\n\ntype B struct {\n\tA a.A\n}\n\nfunc Foo() int {\n\tfmt.Println(\"foo\")\n\treturn a.Leaf()\n}\n",
        )
        .unwrap();
        scratch_commit_all(&repo_dir, "call fmt");
        let _ = winb_run(&repo_dir, &home, &["init", "."]);
        scratch_commit_all(&repo_dir, "apg init");
        let cold = winb_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            cold.status.success(),
            "cold scan: {}",
            String::from_utf8_lossy(&cold.stderr)
        );

        let old = "go.scratch/a.Leaf";
        let new = "go.scratch/a.Leaf2";
        // The cached database holds the caller's edge to the old FQN.
        let cached_edge = db_query(
            &repo_dir,
            &format!(
                "MATCH (a:Function)-[:Calls]->(b:Function) WHERE a.fqn = 'go.scratch/b.Foo' \
                 AND b.fqn = '{old}' RETURN a.fqn"
            ),
        );
        assert_eq!(
            cached_edge.len(),
            1,
            "the previous scan's database carries the edge to the old FQN"
        );
        // ...and a genuine external reference, the live unresolved target.
        let unresolved_before = db_query(
            &repo_dir,
            "MATCH (a:Function)-[:UnresolvedCall]->(u:UnresolvedTarget) \
             WHERE a.fqn = 'go.scratch/b.Foo' RETURN u.fqn",
        );
        assert!(
            unresolved_before
                .iter()
                .any(|r| db_text(r, 0).contains("Println")),
            "the fixture carries a genuine unresolved target: {unresolved_before:?}"
        );

        // Rename `Leaf` to `Leaf2` and keep the tree compilable, so the old
        // FQN vanishes while the caller re-resolves to the new one.
        std::fs::write(
            repo_dir.join("a/a.go"),
            "package a\n\ntype A struct {\n\tX int\n}\n\nfunc Leaf2() int { return 1 }\n",
        )
        .unwrap();
        std::fs::write(
            repo_dir.join("b/b.go"),
            "package b\n\nimport (\n\t\"fmt\"\n\n\t\"scratch/a\"\n)\n\ntype B struct {\n\tA a.A\n}\n\nfunc Foo() int {\n\tfmt.Println(\"foo\")\n\treturn a.Leaf2()\n}\n",
        )
        .unwrap();
        scratch_commit_all(&repo_dir, "rename Leaf to Leaf2");
        let inc = winb_run(&repo_dir, &home, &["scan", "."]);
        let inc_err = String::from_utf8_lossy(&inc.stderr).into_owned();
        assert!(inc.status.success(), "incremental scan: {inc_err}");
        assert!(
            inc_err.contains("[scan] incremental:"),
            "the rename must take the delta dispatch: {inc_err}"
        );

        // The vanished FQN names no node and is an endpoint of no edge.
        for label in [
            "Language",
            "Module",
            "File",
            "Struct",
            "Function",
            "UnresolvedTarget",
        ] {
            let rows = db_query(
                &repo_dir,
                &format!("MATCH (n:{label}) WHERE n.fqn = '{old}' RETURN n.fqn"),
            );
            assert!(
                rows.is_empty(),
                "the vanished FQN must name no {label} node: {rows:?}"
            );
        }
        for table in [
            "Contains",
            "Calls",
            "Uses",
            "UnresolvedCall",
            "UnresolvedUse",
        ] {
            let rows = db_query(
                &repo_dir,
                &format!(
                    "MATCH (a)-[:{table}]->(b) WHERE a.fqn = '{old}' OR b.fqn = '{old}' \
                     RETURN a.fqn, b.fqn"
                ),
            );
            assert!(
                rows.is_empty(),
                "no {table} edge may name the vanished FQN: {rows:?}"
            );
        }
        // No fabricated unresolved target recycles the vanished real FQN.
        let fabricated = db_query(
            &repo_dir,
            "MATCH (n:UnresolvedTarget) WHERE n.fqn CONTAINS 'Leaf' RETURN n.fqn",
        );
        assert!(
            fabricated.is_empty(),
            "a vanished real FQN is never recycled into an unresolved target: {fabricated:?}"
        );

        // The renamed function landed and the caller re-resolved to it.
        let renamed_edge = db_query(
            &repo_dir,
            &format!(
                "MATCH (a:Function)-[:Calls]->(b:Function) WHERE a.fqn = 'go.scratch/b.Foo' \
                 AND b.fqn = '{new}' RETURN a.fqn"
            ),
        );
        assert_eq!(
            renamed_edge.len(),
            1,
            "the caller's edge re-resolved to the renamed function"
        );

        // The genuine unresolved-target edge survived.
        let unresolved_after = db_query(
            &repo_dir,
            "MATCH (a:Function)-[:UnresolvedCall]->(u:UnresolvedTarget) \
             WHERE a.fqn = 'go.scratch/b.Foo' RETURN u.fqn",
        );
        assert!(
            unresolved_after
                .iter()
                .any(|r| db_text(r, 0).contains("Println")),
            "the live unresolved-target edge must survive: {unresolved_after:?}"
        );

        // The closed-graph invariant: every surviving edge endpoint is a real
        // node or a live unresolved target.
        let mut live: BTreeSet<String> = BTreeSet::new();
        for label in [
            "Language",
            "Module",
            "File",
            "Struct",
            "Function",
            "Agent",
            "UnresolvedTarget",
        ] {
            for row in db_query(&repo_dir, &format!("MATCH (n:{label}) RETURN n.fqn")) {
                live.insert(db_text(&row, 0));
            }
        }
        for table in [
            "Contains",
            "Calls",
            "Uses",
            "UnresolvedCall",
            "UnresolvedUse",
        ] {
            for row in db_query(
                &repo_dir,
                &format!("MATCH (a)-[:{table}]->(b) RETURN a.fqn, b.fqn"),
            ) {
                for i in [0, 1] {
                    let endpoint = db_text(&row, i);
                    assert!(
                        live.contains(&endpoint),
                        "a {table} edge has a dangling endpoint {endpoint:?}"
                    );
                }
            }
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The whole-tree scan prune of `global.constraint.feedback-follows-its-target`:
    /// a Feedback dies with its target, but only a scan that saw the WHOLE tree
    /// can call a target departed. A scratch git repo's Go source declares a
    /// Struct in `a.go` and one in `b.go`; four review items cover a code FQN
    /// and a File FQN on each side. `a.go` is deleted and the rescan deletes
    /// exactly the departed pair (item + `Reviews` edge), keeps both survivors,
    /// and reports the removed count.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn whole_tree_scan_prunes_feedback_for_a_deleted_target() {
        let (base, repo_dir) = winb_scratch(
            "prune-feedback",
            &[
                ("a.go", "package main\n\ntype Alpha struct{}\n"),
                (
                    "b.go",
                    "package main\n\nfunc main() {}\n\ntype Beta struct{}\n",
                ),
            ],
        );
        let home = base.join("home");
        let init = winb_run(&repo_dir, &home, &["init", "."]);
        assert!(
            init.status.success(),
            "init: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        scratch_commit_all(&repo_dir, "apg init");
        let cold = winb_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            cold.status.success(),
            "cold scan: {}",
            String::from_utf8_lossy(&cold.stderr)
        );
        // A project context, so `apg review add` (a project-bound mutation)
        // runs in a worktree on its branch. `project start` seeds the branch's
        // `.trans` scan AND its fact-store rows, so the rescan below is a real
        // whole-tree delta against the recorded baseline.
        let start = winb_run(&repo_dir, &home, &["project", "start", "prune"]);
        assert!(
            start.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        let wt = repo_dir.join("apg").join(".worktrees").join("prune");

        // Discover the real rendered identities from the scanned graph rather
        // than hardcoding the FQN rendering.
        let query_one = |q: &str| -> String {
            let out = testutil::spawn_apg(&["query", q], &wt);
            assert!(
                out.status.success(),
                "{q}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .nth(1)
                .map(str::trim)
                .unwrap_or_default()
                .to_string()
        };
        let a_code = query_one("MATCH (s:Struct) WHERE s.path = 'a.go' RETURN s.fqn");
        let b_code = query_one("MATCH (s:Struct) WHERE s.path = 'b.go' RETURN s.fqn");
        let a_file = query_one("MATCH (f:File) WHERE f.fqn = 'a.go' RETURN f.fqn");
        let b_file = query_one("MATCH (f:File) WHERE f.fqn = 'b.go' RETURN f.fqn");
        assert_eq!(a_code, "go.scratch.Alpha", "a.go's Struct FQN");
        assert_eq!(b_code, "go.scratch.Beta", "b.go's Struct FQN");
        assert_eq!(a_file, "a.go", "a.go's File FQN");
        assert_eq!(b_file, "b.go", "b.go's File FQN");

        // Seed the four items: a code-FQN and a File-FQN target on each side.
        // The Feedback FQNs are the ones `review add` actually attached.
        let mut attached = Vec::new();
        for target in [&a_code, &a_file, &b_code, &b_file] {
            let out = testutil::spawn_apg(
                &[
                    "review",
                    "add",
                    target,
                    "--body",
                    "prune probe",
                    "--project",
                    "prune",
                ],
                &wt,
            );
            assert!(
                out.status.success(),
                "review add {target}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            attached.push(
                stdout
                    .trim()
                    .strip_prefix("Attached ")
                    .and_then(|rest| rest.split(' ').next())
                    .expect("review add names the attached feedback")
                    .to_string(),
            );
        }
        assert_eq!(attached.len(), 4, "four review items seeded");
        let (a_code_fb, a_file_fb) = (&attached[0], &attached[1]);
        let (b_code_fb, b_file_fb) = (&attached[2], &attached[3]);

        // Delete `a.go` and commit: a source deletion the whole-tree rescan
        // sees as a departure, leaving `b.go` a valid `main` package.
        std::fs::remove_file(wt.join("a.go")).unwrap();
        apg::git::commit_files(
            &wt.join("apg"),
            &[],
            &[wt.join("a.go").as_path()],
            "delete a.go",
        )
        .unwrap();

        // A whole-tree scan with no restricting flag prunes the departed
        // targets and reports the count on its own log (`Log::ln` mirrors to
        // stderr and `apg/.trans/apg-frontend.log`).
        let rescan = winb_run(&wt, &home, &["scan", "."]);
        let stderr = String::from_utf8_lossy(&rescan.stderr).into_owned();
        assert!(rescan.status.success(), "whole-tree rescan: {stderr}");
        assert!(
            stderr.contains("[scan] pruned 2 feedback record(s) whose target departed the scan"),
            "the whole-tree scan must report the two removed records: {stderr}"
        );

        // The derived branch graph, read through `apg query`.
        let query_rows = |q: &str| -> Vec<String> {
            let out = testutil::spawn_apg(&["query", q], &wt);
            assert!(
                out.status.success(),
                "{q}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .skip(1)
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect()
        };
        // The departure really happened: both departed identities are gone
        // from the code graph.
        assert_eq!(
            query_rows("MATCH (s:Struct {fqn: 'go.scratch.Alpha'}) RETURN s.fqn"),
            Vec::<String>::new(),
            "a.go's Struct must depart the graph"
        );
        assert_eq!(
            query_rows("MATCH (f:File {fqn: 'a.go'}) RETURN f.fqn"),
            Vec::<String>::new(),
            "a.go's File node must depart the graph"
        );
        // Both departed items and their Reviews edges are gone.
        for fqn in [a_code_fb, a_file_fb] {
            assert_eq!(
                query_rows(&format!("MATCH (f:Feedback {{fqn: '{fqn}'}}) RETURN f.fqn")),
                Vec::<String>::new(),
                "the departed target's feedback {fqn} must be deleted"
            );
            assert_eq!(
                query_rows(&format!(
                    "MATCH (f:Feedback {{fqn: '{fqn}'}})-[:Reviews]->(n) RETURN n.fqn"
                )),
                Vec::<String>::new(),
                "the departed target's Reviews edge ({fqn}) must be deleted"
            );
        }
        // Both survivors keep their item and its edge to the live target.
        assert_eq!(
            query_rows(&format!(
                "MATCH (f:Feedback {{fqn: '{b_code_fb}'}})-[:Reviews]->(n) RETURN n.fqn"
            )),
            vec![b_code.clone()],
            "the still-present code target's review must survive"
        );
        assert_eq!(
            query_rows(&format!(
                "MATCH (f:Feedback {{fqn: '{b_file_fb}'}})-[:Reviews]->(n) RETURN n.fqn"
            )),
            vec![b_file.clone()],
            "the still-present file target's review must survive"
        );
        // Exactly the two survivors remain in the branch graph.
        let mut remaining = query_rows("MATCH (f:Feedback) RETURN f.fqn");
        remaining.sort();
        let mut expected = vec![b_code_fb.clone(), b_file_fb.clone()];
        expected.sort();
        assert_eq!(remaining, expected, "only the two surviving items remain");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `global.constraint.feedback-follows-its-target` on the FORCED full-scan
    /// path: `apg scan --force` bypasses the delta and the warm cache, so the
    /// departure set can only come from the recorded baseline the forced full
    /// scan derives (the recorded manifest and signature map minus the current
    /// manifest — never the delta). A scratch git repo's `a.go` declares
    /// `Alpha` and `b.go` declares `Beta`; one open Feedback reviews each code
    /// FQN, and the baseline is recorded by a scan before `a.go` is deleted.
    /// The forced whole-tree scan deletes exactly the departed item and its
    /// `Reviews` edge, keeps the survivor's, and reports the removed count.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn whole_tree_forced_scan_prunes_feedback_for_a_deleted_target() {
        let (base, repo_dir) = winb_scratch(
            "forced-prune-feedback",
            &[
                ("a.go", "package main\n\ntype Alpha struct{}\n"),
                (
                    "b.go",
                    "package main\n\nfunc main() {}\n\ntype Beta struct{}\n",
                ),
            ],
        );
        let home = base.join("home");
        let init = winb_run(&repo_dir, &home, &["init", "."]);
        assert!(
            init.status.success(),
            "init: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        scratch_commit_all(&repo_dir, "apg init");
        // The baseline scan the forced rebuild derives its departure set from.
        let cold = winb_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            cold.status.success(),
            "cold scan: {}",
            String::from_utf8_lossy(&cold.stderr)
        );
        // A project context: `apg review add` is project-bound, and `project
        // start` seeds the worktree's fact-store rows, so the worktree carries
        // the recorded manifest and signature map the forced scan diffs.
        let start = winb_run(&repo_dir, &home, &["project", "start", "forced-prune"]);
        assert!(
            start.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        let wt = repo_dir.join("apg").join(".worktrees").join("forced-prune");

        // Every graph read goes through `apg query` against the branch graph.
        let query = |q: &str| -> Vec<String> {
            let out = testutil::spawn_apg(&["query", q], &wt);
            assert!(
                out.status.success(),
                "{q}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .skip(1)
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect()
        };
        // Discover the rendered identities from the scanned graph rather than
        // hardcoding the FQN rendering.
        let a_code = query("MATCH (s:Struct) WHERE s.path = 'a.go' RETURN s.fqn")
            .first()
            .cloned()
            .unwrap_or_default();
        let b_code = query("MATCH (s:Struct) WHERE s.path = 'b.go' RETURN s.fqn")
            .first()
            .cloned()
            .unwrap_or_default();
        assert_eq!(a_code, "go.scratch.Alpha", "a.go's Struct FQN");
        assert_eq!(b_code, "go.scratch.Beta", "b.go's Struct FQN");

        // One open item per target; the Feedback FQNs are the ones `review add`
        // actually attached.
        let mut attached = Vec::new();
        for target in [&a_code, &b_code] {
            let out = testutil::spawn_apg(
                &[
                    "review",
                    "add",
                    target,
                    "--body",
                    "forced prune probe",
                    "--project",
                    "forced-prune",
                ],
                &wt,
            );
            assert!(
                out.status.success(),
                "review add {target}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            attached.push(
                stdout
                    .trim()
                    .strip_prefix("Attached ")
                    .and_then(|rest| rest.split(' ').next())
                    .expect("review add names the attached feedback")
                    .to_string(),
            );
        }
        let (a_fb, b_fb) = (&attached[0], &attached[1]);
        let mut seeded = query("MATCH (f:Feedback) RETURN f.fqn");
        seeded.sort();
        let mut expected = vec![a_fb.clone(), b_fb.clone()];
        expected.sort();
        assert_eq!(seeded, expected, "one item reviews each target");

        // Delete `a.go` and commit; `b.go` stays a valid `main` package.
        std::fs::remove_file(wt.join("a.go")).unwrap();
        apg::git::commit_files(
            &wt.join("apg"),
            &[],
            &[wt.join("a.go").as_path()],
            "delete a.go",
        )
        .unwrap();

        // A whole-tree FORCED scan: the delta and the warm cache are bypassed,
        // so the departure set is the forced full scan's recorded-baseline
        // derivation alone.
        let forced = winb_run(&wt, &home, &["scan", ".", "--force"]);
        let stderr = String::from_utf8_lossy(&forced.stderr).into_owned();
        assert!(forced.status.success(), "forced rescan: {stderr}");
        assert!(
            stderr.contains("[scan] forced rebuild (--force) — full scan"),
            "the rescan must take the forced full path: {stderr}"
        );
        assert!(
            stderr.contains("[scan] pruned 1 feedback record(s) whose target departed the scan"),
            "the forced scan must report the one removed record: {stderr}"
        );

        // The departure really happened: both identities are gone from the
        // code graph.
        assert_eq!(
            query("MATCH (s:Struct {fqn: 'go.scratch.Alpha'}) RETURN s.fqn"),
            Vec::<String>::new(),
            "a.go's Struct must depart the graph"
        );
        assert_eq!(
            query("MATCH (f:File {fqn: 'a.go'}) RETURN f.fqn"),
            Vec::<String>::new(),
            "a.go's File node must depart the graph"
        );
        // The departed target's item and its Reviews edge are gone.
        assert_eq!(
            query(&format!(
                "MATCH (f:Feedback {{fqn: '{a_fb}'}}) RETURN f.fqn"
            )),
            Vec::<String>::new(),
            "the departed target's feedback must be deleted"
        );
        assert_eq!(
            query(&format!(
                "MATCH (f:Feedback {{fqn: '{a_fb}'}})-[:Reviews]->(n) RETURN n.fqn"
            )),
            Vec::<String>::new(),
            "the departed target's Reviews edge must be deleted"
        );
        // The survivor keeps its item and its edge to the live target.
        assert_eq!(
            query(&format!(
                "MATCH (f:Feedback {{fqn: '{b_fb}'}})-[:Reviews]->(n) RETURN n.fqn"
            )),
            vec![b_code.clone()],
            "the still-present target's review must survive"
        );
        // Exactly the survivor remains in the branch graph.
        assert_eq!(
            query("MATCH (f:Feedback) RETURN f.fqn"),
            vec![b_fb.clone()],
            "only the surviving item remains"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `global.constraint.feedback-follows-its-target`, the restricted half: a
    /// scan that did not see the whole tree cannot call any target departed, so
    /// it prunes nothing. A scratch git repo's Go source declares `Alpha` in
    /// `a/a.go`; one open Feedback reviews it. `a/a.go` is deleted and three
    /// restricted scans run — `--module a` (a restricted full-scan fallback), a
    /// blacklist token (the explicit restricted gate) and `--force --module a`
    /// (a forced restricted scan, which must not widen the gate). Each leaves
    /// the transient record set's item intact: `apg review list` still lists it
    /// and the branch graph still carries its `Feedback` row. The `Reviews` edge
    /// is projection-bound — it cannot exist once the scan's view no longer
    /// carries the target node.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn restricted_scan_keeps_every_feedback_item() {
        let (base, repo_dir) = winb_scratch(
            "restricted-feedback",
            &[
                ("a/a.go", "package a\n\ntype Alpha struct{}\n"),
                ("a/keep.go", "package a\n\ntype Keep struct{}\n"),
                ("b/b.go", "package b\n\ntype Beta struct{}\n"),
            ],
        );
        let home = base.join("home");
        let init = winb_run(&repo_dir, &home, &["init", "."]);
        assert!(
            init.status.success(),
            "init: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        scratch_commit_all(&repo_dir, "apg init");
        let cold = winb_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            cold.status.success(),
            "cold scan: {}",
            String::from_utf8_lossy(&cold.stderr)
        );
        // A project context: `apg review add` is a project-bound mutation and
        // the restricted scans run against the branch graph `project start`
        // seeds.
        let start = winb_run(&repo_dir, &home, &["project", "start", "restricted"]);
        assert!(
            start.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        let wt = repo_dir.join("apg").join(".worktrees").join("restricted");

        // Discover the real rendered identity from the scanned graph rather
        // than hardcoding the FQN rendering.
        let query_rows = |q: &str| -> Vec<String> {
            let out = testutil::spawn_apg(&["query", q], &wt);
            assert!(
                out.status.success(),
                "{q}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .skip(1)
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect()
        };
        let discovered = query_rows("MATCH (s:Struct) WHERE s.path = 'a/a.go' RETURN s.fqn");
        assert_eq!(
            discovered,
            vec!["go.scratch/a.Alpha".to_string()],
            "a/a.go's Struct FQN"
        );
        let target = discovered[0].clone();

        // One open Feedback reviewing the code target.
        let attached = testutil::spawn_apg(
            &[
                "review",
                "add",
                &target,
                "--body",
                "restricted probe",
                "--project",
                "restricted",
            ],
            &wt,
        );
        assert!(
            attached.status.success(),
            "review add {target}: {}",
            String::from_utf8_lossy(&attached.stderr)
        );
        let feedback = String::from_utf8_lossy(&attached.stdout)
            .trim()
            .strip_prefix("Attached ")
            .and_then(|rest| rest.split(' ').next())
            .expect("review add names the attached feedback")
            .to_string();

        // Delete `a/a.go` and commit: the reviewed target's source departs;
        // `a/keep.go` keeps the selected subtree a real package.
        std::fs::remove_file(wt.join("a/a.go")).unwrap();
        apg::git::commit_files(
            &wt.join("apg"),
            &[],
            &[wt.join("a/a.go").as_path()],
            "delete a/a.go",
        )
        .unwrap();

        // Every restricted scan: the whole-tree prune never runs — it would
        // delete the record, so `review list` would stop naming it. The
        // transient record still lists the open item (its target now absent),
        // and the branch graph still projects the Feedback row.
        let assert_kept = |label: &str, stderr: &str, subtree_only: bool| {
            assert!(
                !stderr.contains("pruned"),
                "{label}: a restricted scan must not report a prune: {stderr}"
            );
            let list = testutil::spawn_apg(&["review", "list"], &wt);
            assert!(
                list.status.success(),
                "{label}: review list: {}",
                String::from_utf8_lossy(&list.stderr)
            );
            let listing = String::from_utf8_lossy(&list.stdout).into_owned();
            assert!(
                listing
                    .lines()
                    .any(|l| l == format!("{feedback},open,,{target} (removed target)")),
                "{label}: the transient record set must still list {feedback}: {listing}"
            );
            assert_eq!(
                query_rows(&format!(
                    "MATCH (f:Feedback {{fqn: '{feedback}'}}) RETURN f.fqn"
                )),
                vec![feedback.clone()],
                "{label}: the branch graph must still project {feedback}"
            );
            // The selection really was applied: `--module a` sees only a's
            // subtree, the blacklist scan the whole tree.
            assert_eq!(
                query_rows("MATCH (f:File {fqn: 'b/b.go'}) RETURN f.fqn").is_empty(),
                subtree_only,
                "{label}: b/b.go visibility must match the scan's selection"
            );
            let target_rows = query_rows(&format!(
                "MATCH (s:Struct {{fqn: '{target}'}}) RETURN s.fqn"
            ));
            let edge_rows = query_rows(&format!(
                "MATCH (f:Feedback {{fqn: '{feedback}'}})-[:Reviews]->(n) RETURN n.fqn"
            ));
            if target_rows.is_empty() {
                assert!(
                    edge_rows.is_empty(),
                    "{label}: a departed target cannot carry a Reviews edge: {edge_rows:?}"
                );
            } else {
                assert_eq!(
                    edge_rows,
                    vec![target.clone()],
                    "{label}: a live target keeps its Reviews edge"
                );
            }
        };

        // (1) A restricted full-scan fallback: `--module a`.
        let scan = winb_run(&wt, &home, &["scan", "--module", "a", "."]);
        let stderr = String::from_utf8_lossy(&scan.stderr).into_owned();
        assert!(scan.status.success(), "--module a scan: {stderr}");
        assert_kept("--module a", &stderr, true);

        // (2) The explicit restricted gate: a blacklist token absent from this
        // Go-only fixture, so it deletes no reviewed code of its own.
        let scan = winb_run(&wt, &home, &["scan", ".", "rust"]);
        let stderr = String::from_utf8_lossy(&scan.stderr).into_owned();
        assert!(scan.status.success(), "blacklist scan: {stderr}");
        assert_kept("blacklist", &stderr, false);

        // (3) A forced restricted scan: `--force` must not widen the gate.
        let scan = winb_run(&wt, &home, &["scan", "--force", "--module", "a", "."]);
        let stderr = String::from_utf8_lossy(&scan.stderr).into_owned();
        assert!(scan.status.success(), "--force --module a scan: {stderr}");
        assert_kept("--force --module a", &stderr, true);

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `requirements.requirement.rename-prunes-feedback-on-the-old-fqn`:
    /// a rename takes the old identities out and brings new ones in, and the
    /// whole-tree prune deletes only the old ones' feedback
    /// (`global.constraint.feedback-follows-its-target`). A scratch git repo's
    /// Go package `a` declares `Alpha`; a second package `b` imports it. Two
    /// open Feedback items review `a/a.go`'s Struct FQN and its File FQN. The
    /// file moves to package `c` (`a/a.go` → `c/c.go`, with `b`'s import
    /// updated) inside ONE commit, so the recorded delta sees a rename: the old
    /// code and File identities depart and the new ones appear. The whole-tree
    /// rescan deletes exactly the two departed items with their `Reviews`
    /// edges, reports the removed count, and the new identities' review set
    /// begins empty.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn rename_prunes_feedback_on_the_old_fqn_only() {
        let (base, repo_dir) = winb_scratch(
            "rename-feedback",
            &[
                ("a/a.go", "package a\n\ntype Alpha struct{}\n"),
                (
                    "b/b.go",
                    "package b\n\nimport \"scratch/a\"\n\nfunc Use() a.Alpha { return a.Alpha{} }\n",
                ),
            ],
        );
        let home = base.join("home");
        let init = winb_run(&repo_dir, &home, &["init", "."]);
        assert!(
            init.status.success(),
            "init: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        scratch_commit_all(&repo_dir, "apg init");
        let cold = winb_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            cold.status.success(),
            "cold scan: {}",
            String::from_utf8_lossy(&cold.stderr)
        );
        // A project context, so `apg review add` (a project-bound mutation)
        // runs in a worktree on its branch and the rescan runs against the
        // branch graph `project start` seeds.
        let start = winb_run(&repo_dir, &home, &["project", "start", "rename"]);
        assert!(
            start.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        let wt = repo_dir.join("apg").join(".worktrees").join("rename");

        let query_rows = |q: &str| -> Vec<String> {
            let out = testutil::spawn_apg(&["query", q], &wt);
            assert!(
                out.status.success(),
                "{q}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .skip(1)
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect()
        };
        // Discover the real rendered identities from the scanned graph rather
        // than hardcoding the FQN rendering.
        let old_code = query_rows("MATCH (s:Struct) WHERE s.path = 'a/a.go' RETURN s.fqn");
        assert_eq!(
            old_code,
            vec!["go.scratch/a.Alpha".to_string()],
            "a/a.go's Struct FQN"
        );
        let old_code = old_code[0].clone();
        let old_file = query_rows("MATCH (f:File) WHERE f.fqn = 'a/a.go' RETURN f.fqn");
        assert_eq!(old_file, vec!["a/a.go".to_string()], "a/a.go's File FQN");
        let old_file = old_file[0].clone();

        // Two open items: the code FQN and the old File FQN. The Feedback FQNs
        // are the ones `review add` actually attached.
        let mut attached = Vec::new();
        for target in [&old_code, &old_file] {
            let out = testutil::spawn_apg(
                &[
                    "review",
                    "add",
                    target,
                    "--body",
                    "rename probe",
                    "--project",
                    "rename",
                ],
                &wt,
            );
            assert!(
                out.status.success(),
                "review add {target}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            attached.push(
                String::from_utf8_lossy(&out.stdout)
                    .trim()
                    .strip_prefix("Attached ")
                    .and_then(|rest| rest.split(' ').next())
                    .expect("review add names the attached feedback")
                    .to_string(),
            );
        }
        assert_eq!(attached.len(), 2, "two review items seeded");

        // Move package `a` to package `c` in ONE commit: the file's addition
        // and deletion are staged together with `b`'s updated import, so the
        // recorded delta classifies the old identities as departed rather than
        // as an unrelated add/delete pair.
        std::fs::create_dir_all(wt.join("c")).unwrap();
        std::fs::write(wt.join("c/c.go"), "package c\n\ntype Alpha struct{}\n").unwrap();
        std::fs::write(
            wt.join("b/b.go"),
            "package b\n\nimport \"scratch/c\"\n\nfunc Use() c.Alpha { return c.Alpha{} }\n",
        )
        .unwrap();
        std::fs::remove_file(wt.join("a/a.go")).unwrap();
        apg::git::commit_files(
            &wt.join("apg"),
            &[wt.join("c/c.go").as_path(), wt.join("b/b.go").as_path()],
            &[wt.join("a/a.go").as_path()],
            "rename a/a.go to c/c.go",
        )
        .unwrap();

        // The whole-tree scan with no restricting flag sees the rename: the old
        // code and File FQNs depart and the new ones appear, so the prune
        // removes exactly the two items reviewing the old identities.
        let rescan = winb_run(&wt, &home, &["scan", "."]);
        let stderr = String::from_utf8_lossy(&rescan.stderr).into_owned();
        assert!(rescan.status.success(), "whole-tree rescan: {stderr}");
        assert!(
            stderr.contains("[scan] pruned 2 feedback record(s) whose target departed the scan"),
            "the whole-tree scan must report the two removed records: {stderr}"
        );

        // The rename really happened: both old identities are gone from the
        // code graph and both new ones exist.
        assert_eq!(
            query_rows(&format!(
                "MATCH (s:Struct {{fqn: '{old_code}'}}) RETURN s.fqn"
            )),
            Vec::<String>::new(),
            "a/a.go's Struct must depart the graph"
        );
        assert_eq!(
            query_rows(&format!(
                "MATCH (f:File {{fqn: '{old_file}'}}) RETURN f.fqn"
            )),
            Vec::<String>::new(),
            "a/a.go's File node must depart the graph"
        );
        assert_eq!(
            query_rows("MATCH (s:Struct) WHERE s.path = 'c/c.go' RETURN s.fqn"),
            vec!["go.scratch/c.Alpha".to_string()],
            "c/c.go's Struct FQN must appear"
        );
        assert_eq!(
            query_rows("MATCH (f:File {fqn: 'c/c.go'}) RETURN f.fqn"),
            vec!["c/c.go".to_string()],
            "c/c.go's File node must appear"
        );

        // Both departed items and their Reviews edges are gone.
        for fqn in &attached {
            assert_eq!(
                query_rows(&format!("MATCH (f:Feedback {{fqn: '{fqn}'}}) RETURN f.fqn")),
                Vec::<String>::new(),
                "the departed target's feedback {fqn} must be deleted"
            );
            assert_eq!(
                query_rows(&format!(
                    "MATCH (f:Feedback {{fqn: '{fqn}'}})-[:Reviews]->(n) RETURN n.fqn"
                )),
                Vec::<String>::new(),
                "the departed target's Reviews edge ({fqn}) must be deleted"
            );
        }
        // The new identity's review set begins empty: nothing reviews the new
        // code FQN or its File, and no Feedback record survives at all.
        assert_eq!(
            query_rows(
                "MATCH (f:Feedback)-[:Reviews]->(s:Struct {fqn: 'go.scratch/c.Alpha'}) RETURN f.fqn"
            ),
            Vec::<String>::new(),
            "the new code FQN must carry no feedback"
        );
        assert_eq!(
            query_rows("MATCH (f:Feedback)-[:Reviews]->(n:File {fqn: 'c/c.go'}) RETURN f.fqn"),
            Vec::<String>::new(),
            "the new File FQN must carry no feedback"
        );
        assert_eq!(
            query_rows("MATCH (f:Feedback) RETURN f.fqn"),
            Vec::<String>::new(),
            "only the departed items existed, so none remain"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
