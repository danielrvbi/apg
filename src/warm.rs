//! Warm-cache seed preparation and the reused-fact code-FQN universes.
//!
//! A cohesive single-responsibility module: the warm verdict and the
//! reused-universe derivation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::{cache, delta, git, graph, incremental};

/// The warm-cache seed preparation, cross-worktree selection included: when
/// the shared store holds a COMPLETE
/// committed scan row whose content identity equals this checkout's tree under
/// the current cache key, build the [`incremental::Prepared`] state from that
/// row's worktree's **refs rows alone** — the row no longer embeds a manifest,
/// and nothing calls `Manifest::build`, so no full-tree walk — and return it.
/// `None` means the caller runs the ordinary `incremental::prepare`.
///
/// The row need not be this worktree's own: any committed row in the shared
/// store whose `content_key` equals this checkout's (`git_state.content_key`)
/// describes the same tree, so a fresh worktree assembles from the first such
/// row written by any worktree — building its manifest from that row's own
/// worktree id. A row recorded under a different cache key
/// cannot resolve its units under the current key and is refused. Completeness
/// is then judged without a source walk: every entry of that manifest
/// outside the tool-owned top-level `apg/` layout must have a stored fact unit
/// under the current key (the layout itself is never scanned as code, so it is
/// ignored), and every such language's stored module scaffolding must reproduce
/// every declaration its own reused units carry. A single missing
/// unit/scaffold, or a scaffold that omits a declaration, is a miss (the caller
/// falls back), so the warm path can never assemble an incomplete graph.
pub fn warm_prepared(
    project_dir: &Path,
    apg_root: &Path,
    git_state: &git::GitState,
    scan_config: &cache::ScanConfigKey,
) -> Option<incremental::Prepared> {
    let cache_key = cache::CacheKey::compute(scan_config);
    let store_root = cache::FactStore::resolve(apg_root).ok()?.root;
    let store = cache::FactStore::at(store_root.clone()).load();
    // This checkout's content identity — the same tree any committed row must
    // describe to be reusable. A checkout with no recorded identity cannot warm.
    let current = git_state.content_key.as_deref()?;
    // Any committed row describing this tree under the current key will do; the
    // first one found is rebuilt from, whichever worktree wrote it. The row
    // carries no manifest, so keep the row's worktree id to read its refs.
    let (row_id, record) = store.scans().into_iter().find_map(|(row_id, bytes)| {
        let record: delta::ScanRecord = postcard::from_bytes(&bytes).ok()?;
        (record.content_key.as_deref() == Some(current) && record.cache_key.matches(&cache_key))
            .then_some((row_id, record))
    })?;
    // The row's worktree refs rows ARE its manifest (O(files), no source walk).
    let manifest = cache::Manifest {
        root: project_dir.to_string_lossy().into_owned(),
        entries: store.refs(row_id),
    };
    let mut languages: BTreeSet<String> = BTreeSet::new();
    let mut reuse_candidates: Vec<incremental::ReuseFile> = Vec::new();
    for (rel, oid) in &manifest.entries {
        if tool_owned_layout(rel) {
            continue;
        }
        let lang = incremental::language_of(rel);
        // A source file with no stored unit means the cache is not complete
        // for this tree — fall back (conservative, never a partial assembly).
        store.candidate(lang, rel, oid, &cache_key)?;
        languages.insert(lang.to_string());
        reuse_candidates.push(incremental::ReuseFile {
            abs: incremental::absolute(project_dir, rel),
            rel: rel.clone(),
            oid: oid.clone(),
            lang: lang.to_string(),
        });
    }
    if reuse_candidates.is_empty() {
        return None;
    }
    for lang in &languages {
        // A language with no record keyed on exactly this blob-identified file
        // set cannot be reconstructed from the cache — fall back (the caller
        // runs the ordinary prepare, whose missing-record promotion runs the
        // frontend).
        let digest = cache::ModuleScaffolding::inputs_digest(lang, &manifest.entries);
        let record = store.scaffolding(lang, &cache_key, &digest)?;
        // A record that cannot reproduce every declaration its own reused units
        // carry would replay an incomplete language — fall back, so the
        // ordinary prepare reruns that language's frontend.
        let files: Vec<(String, String, String)> = reuse_candidates
            .iter()
            .filter(|f| f.lang == *lang)
            .map(|f| (f.rel.clone(), f.lang.clone(), f.oid.clone()))
            .collect();
        if !record_reproduces_language_modules(lang, &record.modules, &files, &store, &cache_key) {
            return None;
        }
    }
    // The row's refs describe this tree; `manifest.root` is already the reading
    // checkout, so the re-recorded baseline stays coherent.
    Some(incremental::Prepared {
        store_root,
        cache_key,
        full_scan: None,
        targets_rel: BTreeSet::new(),
        changed_rel: BTreeSet::new(),
        removed_fqns: BTreeSet::new(),
        departed_fqns: BTreeSet::new(),
        reuse_candidates,
        manifest,
        recorded_content_key: record.content_key.clone(),
        previous: None,
    })
}

/// The code-FQN universe of the shared store's complete warm cache — the
/// full-universe seam's source when no local database exists yet (a fresh
/// worktree): every fragment's re-based code FQNs (module FQNs included) plus
/// every language's module scaffolding. The warm assembly produces exactly these
/// nodes, so authored `implemented-by` validation sees a full rebuild's universe
/// without the local `db.lbug` a full scan would have written.
pub fn warm_universe(
    store_root: &Path,
    cache_key: &cache::CacheKey,
    manifest: &cache::Manifest,
    languages: &BTreeSet<String>,
) -> BTreeSet<String> {
    let store = cache::FactStore::at(store_root.to_path_buf()).load();
    let mut out: BTreeSet<String> = BTreeSet::new();
    for (rel, oid) in &manifest.entries {
        if tool_owned_layout(rel) {
            continue;
        }
        let lang = incremental::language_of(rel);
        let Some((frag, stored_root)) = store.candidate(lang, rel, oid, cache_key) else {
            continue;
        };
        let (modules, nodes, _) = frag.project(&stored_root, "");
        out.extend(modules);
        for (fqn, node) in nodes {
            if node.status.is_none()
                && matches!(
                    node.kind,
                    graph::NodeKind::Module
                        | graph::NodeKind::Struct
                        | graph::NodeKind::Function
                        | graph::NodeKind::File
                )
            {
                out.insert(fqn);
            }
        }
    }
    for lang in languages {
        let digest = cache::ModuleScaffolding::inputs_digest(lang, &manifest.entries);
        if let Some(scaffolding) = store.scaffolding(lang, cache_key, &digest) {
            out.extend(scaffolding.modules);
        }
    }
    out
}

/// The code-FQN universe contributed by this scan's **reused** fact units: each
/// reused file's re-based fragment FQNs plus every skipped language's replayed
/// module scaffolding — exactly the code nodes the cached-fact assembly splices in
/// from the shared store (the incremental sibling of [`warm_universe`]).
///
/// The incremental full-universe seam ([`incremental::full_universe`]) derives
/// its base from THIS checkout's previous database, which can lag the shared
/// store when another worktree scanned ahead: a file that is byte-identical to
/// the shared record but newer than the local database is reused (not
/// re-emitted), so its code FQNs would drop out of the universe and falsely trip
/// `spec drift` during `implemented-by` validation. Unioning this set in closes
/// that gap.
pub fn reuse_universe(
    store_root: &Path,
    cache_key: &cache::CacheKey,
    files: &[(String, String, String)],
    scaffold_langs: &BTreeSet<String>,
) -> BTreeSet<String> {
    let store = cache::FactStore::at(store_root.to_path_buf()).load();
    let mut out: BTreeSet<String> = BTreeSet::new();
    for (rel, lang, oid) in files {
        if tool_owned_layout(rel) {
            continue;
        }
        let Some((frag, stored_root)) = store.candidate(lang, rel, oid, cache_key) else {
            continue;
        };
        let (modules, nodes, _) = frag.project(&stored_root, "");
        out.extend(modules);
        for (fqn, node) in nodes {
            if node.status.is_none()
                && matches!(
                    node.kind,
                    graph::NodeKind::Module
                        | graph::NodeKind::Struct
                        | graph::NodeKind::Function
                        | graph::NodeKind::File
                )
            {
                out.insert(fqn);
            }
        }
    }
    // The skipped language's observed file set is exactly the reused files that
    // carry its units: every one of its files is unchanged (otherwise the
    // language would have a target and its frontend would run).
    let observed: BTreeMap<String, String> = files
        .iter()
        .map(|(rel, _, oid)| (rel.clone(), oid.clone()))
        .collect();
    for lang in scaffold_langs {
        let digest = cache::ModuleScaffolding::inputs_digest(lang, &observed);
        if let Some(scaffolding) = store.scaffolding(lang, cache_key, &digest) {
            out.extend(scaffolding.modules);
        }
    }
    out
}

/// True when `modules` — one language's replayed [`cache::ModuleScaffolding`] —
/// reproduces every declaration (Struct/Function/Agent) the language's
/// **reused** per-file units produce: the record is a complete cache of that
/// language, not a partial one whose modules omit a whole chain (e.g. the C#
/// file-less namespace modules). A declaration closes over the record when
///
/// - it sits directly under the language root — `root.<segment>`
///   (`agent.implementer`, a global-namespace `csharp.<Type>`), or
/// - a recorded module `M` covers it with a separator boundary: `M` ends in
///   `.`/`/`, or the next character is `.`/`/` — so `rust.apg` covers
///   `rust.apg.X` but never `rust.apgfoo.X`, and `md.` covers
///   `md.AGENTS.md.…`, or
/// - its enclosing Struct is itself a declaration that closes over the record,
///   joined by that unit's own `Struct -> Function` / `Struct -> Struct`
///   `Contains` edge — never by an FQN-prefix match (`java.JsonlWriter.jstr`
///   hangs under `java.(default).JsonlWriter`, not under `java.JsonlWriter`).
///
/// Reads the fact store, never `db.lbug`; a missing unit is a miss. Pure with
/// respect to the graph: it only inspects what the units carry.
pub fn record_reproduces_language_modules(
    root: &str,
    modules: &[String],
    files: &[(String, String, String)],
    store: &cache::FactStore,
    cache_key: &cache::CacheKey,
) -> bool {
    let mut declared: BTreeSet<String> = BTreeSet::new();
    let mut structs: BTreeSet<String> = BTreeSet::new();
    let mut contains: Vec<(String, String)> = Vec::new();
    for (rel, lang, oid) in files {
        if lang != root || tool_owned_layout(rel) {
            continue;
        }
        // A unit that cannot be read leaves a declaration unaccounted for.
        let Some((frag, stored_root)) = store.candidate(lang, rel, oid, cache_key) else {
            return false;
        };
        let (_, nodes, edges) = frag.project(&stored_root, "");
        for (fqn, node) in nodes {
            if node.status.is_some() {
                continue;
            }
            match node.kind {
                graph::NodeKind::Struct => {
                    structs.insert(fqn.clone());
                    declared.insert(fqn);
                }
                graph::NodeKind::Function | graph::NodeKind::Agent => {
                    declared.insert(fqn);
                }
                _ => {}
            }
        }
        contains.extend(
            edges
                .into_iter()
                .filter(|e| e.kind == "contains")
                .map(|e| (e.from, e.to)),
        );
    }
    // Exactly one segment under the language root.
    let under_root = |fqn: &str| {
        fqn.strip_prefix(root)
            .and_then(|rest| rest.strip_prefix('.'))
            .is_some_and(|segment| !segment.is_empty() && !segment.contains(['.', '/']))
    };
    // Covered by a recorded module with a separator boundary.
    let covered = |fqn: &str| {
        modules.iter().any(|m| {
            fqn.strip_prefix(m.as_str())
                .is_some_and(|rest| m.ends_with(['.', '/']) || rest.starts_with(['.', '/']))
        })
    };
    let mut passes: BTreeSet<String> = declared
        .iter()
        .filter(|fqn| under_root(fqn) || covered(fqn))
        .cloned()
        .collect();
    // Containment, to a fixpoint over the units' own Contains edges.
    loop {
        let before = passes.len();
        for (from, to) in &contains {
            if structs.contains(from) && declared.contains(to) && passes.contains(from) {
                passes.insert(to.clone());
            }
        }
        if passes.len() == before {
            break;
        }
    }
    declared.iter().all(|fqn| passes.contains(fqn))
}

/// True when a checkout-relative path is the tool-owned top-level `apg/` layout
/// itself or anything below it — config, layers and transient state, never
/// authored source. The structural scanner prunes that directory at the scan
/// root and the ingestor blacklists it, so such a tracked entry never carries a
/// fact unit: it must neither demand one (warm completeness) nor contribute
/// FQNs (the universes). Only the FIRST component is matched, so a source tree
/// legitimately named `apg` deeper in the repo (`src/apg/...`) is untouched.
fn tool_owned_layout(rel: &str) -> bool {
    rel == "apg" || rel.starts_with("apg/")
}
