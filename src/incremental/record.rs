use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::cache::{CacheKey, FactStore, FileFragment, FileIndex, Manifest, ModuleScaffolding};
use crate::delta::ScanRecord;
use crate::graph::Graph;

use super::language::language_of;
use super::prepare::State;

/// Records the just-completed scan into the shared store: writes the new
/// manifest, the scan record, each file's fact unit, and the portable indexes.
///
/// `targets_rel` is the FINAL re-emission target set (checkout-relative)
/// — the SAME set that drove the frontend `--targets` hand-off and the DB
/// splice, threaded through and never re-derived. On the incremental path
/// (non-empty) only the re-emitted/target files' units are (re)written; on a
/// full scan (empty) every located file's unit is written so the shared store
/// stays complete and reusable. A target the assembled graph does not carry is
/// skipped — a stale unit would be a correctness bug, not a saving.
///
/// This function's work ends at the one record commit
/// ([`FactStore::save_index`]). The post-commit hand-off is the **scan driver's**
/// (`cmd_scan`): after `run_pipeline` returns it clears this scan's intent —
/// written before the reuse read — in its own transaction, then runs the
/// reachability collector ([`crate::cache::gc::collect`]) in the collector's
/// own, so the ingest-assembly window performs no whole-store collection. Both
/// are best-effort — the scan is already durably recorded by then.
pub fn record(
    store_root: &Path,
    cache_key: &CacheKey,
    scan_root: &Path,
    graph: &Graph,
    manifest: &Manifest,
    sha: &str,
    targets_rel: &BTreeSet<String>,
) -> anyhow::Result<()> {
    let writer_root = scan_root.to_string_lossy().into_owned();
    let mut store = FactStore::at(store_root.to_path_buf()).load();
    let id = manifest.worktree_id();
    // The delta path merges the target-only graph into the stored baseline
    // state, so read that baseline BEFORE the first write holds the store gate:
    // a second store open would contend on `facts.lock`.
    let mut delta_state = if targets_rel.is_empty() {
        None
    } else {
        Some(State::load(store_root, scan_root))
    };
    // The delta path writes only the changed refs rows, so it diffs against the
    // stored refs — read here too, before the first write holds the gate.
    let stored_refs = if targets_rel.is_empty() {
        BTreeMap::new()
    } else {
        store.refs(id)
    };

    // Per-file fact units for every located file in the assembled graph, derived
    // from ONE per-file index rather than an `O(F*(N+E))`
    // per-file graph scan.
    let index = FileIndex::build(graph);
    let full_scan = targets_rel.is_empty();
    let mut files: BTreeSet<String> = BTreeSet::new();
    for node in graph.nodes.values() {
        if let Some(loc) = &node.location {
            files.insert(loc.path.to_string_lossy().into_owned());
        }
    }
    for abs in &files {
        let rel = crate::cache::rel_path_of(scan_root, abs);
        // Target-scoped recording: with a target set in force
        // write ONLY the re-emitted/target files' units — an unchanged non-target
        // file keeps the unit a previous scan recorded. The full-scan path keeps
        // writing every located file's unit. A target path the assembled graph
        // does not carry is skipped, never written as a stale unit.
        if !full_scan && !targets_rel.contains(&rel) {
            continue;
        }
        let Some(oid) = manifest.oid(&rel) else {
            continue;
        };
        let lang = language_of(rel.as_str());
        let frag = FileFragment::from_index(&index, abs, &rel, oid, lang);
        store.put(&frag, &writer_root, cache_key)?;
    }
    // The per-file units cannot carry a language's
    // pure-intermediate modules or its `Module -> Module` hierarchy, so record
    // that scaffolding alongside them. A later partial scan that skips a
    // language replays it, keeping the assembled graph a full rebuild's
    // equal. This runs BEFORE the manifest/scan-record save, so a scaffolding
    // write failure aborts the recording and the next scan takes the full-scan
    // fallback rather than reusing an incomplete store.
    //
    // A record is addressed by the digest of the file set the writing scan
    // observed, so a changed/added/removed file or a schema/projection/config
    // bump re-addresses it. A full scan's graph is complete (spawned languages
    // emit their full scaffolding), so a language with no record for exactly
    // these inputs is written wholesale from that extraction; one already
    // recorded for these inputs is the record this scan observed, so it is
    // never rewritten from the assembly (a warm scan that ran no frontend must
    // not persist its own replay). The delta path's graph is target-only, so
    // each spawned language's extraction is merged into the record stored for
    // the PRE-delta inputs and written back under the current input digest — a
    // partially-emitting frontend (COBOL) must not lose its untouched modules,
    // while a module whose every file was re-emitted and that the delta no
    // longer carries is retired.
    let scaffolding = ModuleScaffolding::extract(graph, scan_root);
    if full_scan {
        for (lang, extracted) in &scaffolding {
            let digest = ModuleScaffolding::inputs_digest(lang, &manifest.entries);
            if store.scaffolding(lang, cache_key, &digest).is_none() {
                store.put_scaffolding(lang, extracted, cache_key, &digest)?;
            }
        }
    } else {
        for (lang, delta) in &scaffolding {
            let digest = ModuleScaffolding::inputs_digest(lang, &manifest.entries);
            let previous = ModuleScaffolding::inputs_digest(lang, &stored_refs);
            let stored = store
                .scaffolding(lang, cache_key, &previous)
                .unwrap_or_default();
            let merged = merge_scaffolding(stored.clone(), delta, targets_rel);
            // A one-file body edit merges to the stored record: writing it back
            // would re-encode an O(files) body for a no-op, so skip it.
            if merged != stored {
                store.put_scaffolding(lang, &merged, cache_key, &digest)?;
            }
        }
    }
    if full_scan {
        store.put_refs(id, &manifest.entries)?;
    } else {
        let stored = Manifest {
            root: manifest.root.clone(),
            entries: stored_refs,
        };
        let delta = stored.diff(manifest);
        let mut upserts: BTreeMap<String, String> = BTreeMap::new();
        for rel in delta.added.union(&delta.modified) {
            if let Some(oid) = manifest.entries.get(rel) {
                upserts.insert(rel.clone(), oid.clone());
            }
        }
        store.apply_refs(id, &upserts, &delta.removed)?;
    }
    store.register_worktree(id, &manifest.root)?;

    // The scan record (the next scan's baseline).
    let record = ScanRecord {
        sha: sha.to_string(),
        cache_key: cache_key.clone(),
        manifest: manifest.clone(),
        // The same content-identity key the DB `Scan` row carries (this scan's
        // `scan_meta`), so the next scan can verify its LOCAL seed against the
        // shared record before splicing.
        content_key: graph
            .nodes
            .get(crate::schema::SCAN_HEAD)
            .and_then(|n| n.content_key.clone()),
    };
    store.put_scan(id, &postcard::to_allocvec(&record)?)?;

    // The portable delta state. On the delta path the graph carries only the
    // target files' re-emitted facts, so the persisted state is merged with the
    // delta instead of re-derived from it — an unchanged file's entries
    // survive. A full scan (or the full-load fallback's re-assembled graph)
    // derives the whole state from the graph.
    let state = if full_scan {
        State::from_graph(graph, scan_root)
    } else {
        let mut state = delta_state.take().unwrap_or_default();
        state.merge_delta(graph, scan_root, targets_rel);
        state
    };
    store.put_deps(id, &postcard::to_allocvec(&state.dep_edges_rel)?)?;
    store.put_signatures(id, &postcard::to_allocvec(&state.signatures)?)?;
    store.put_overloads(id, &postcard::to_allocvec(&state.overloads)?)?;

    // ONE commit: the per-file units, scaffolding, refs/registry, the scan row
    // and the delta rows land together. The scan driver clears the intent and
    // runs the collector after `run_pipeline` returns (the hand-off stays out of
    // this commit and out of the measured ingest-assembly window).
    store.save_index()?;
    Ok(())
}

/// Replaces every language's stored module scaffolding with the extraction of
/// the just-completed **non-warm full scan**, under the digest of the file set
/// that scan observed, in its own store transaction.
///
/// A full scan's graph is complete (spawned languages emit their full
/// scaffolding), so a record already present for exactly these inputs is
/// written over rather than kept — the [`record`] full-scan `is_none()` guard
/// exists to protect the warm replay, not a present record from a genuine
/// full rebuild. The caller invokes this immediately before [`record`], which
/// then observes the fresh row and keeps it.
///
/// The whole replacement is one commit: a failure leaves the store's committed
/// state untouched (the held transaction never commits), so the caller skips
/// [`record`] and the next scan takes the full-scan fallback instead of
/// reusing a partially replaced baseline.
pub fn replace_scaffolding(
    store_root: &Path,
    cache_key: &CacheKey,
    scan_root: &Path,
    graph: &Graph,
    manifest: &Manifest,
) -> anyhow::Result<()> {
    let store = FactStore::at(store_root.to_path_buf()).load();
    for (lang, extracted) in &ModuleScaffolding::extract(graph, scan_root) {
        let digest = ModuleScaffolding::inputs_digest(lang, &manifest.entries);
        store.put_scaffolding(lang, extracted, cache_key, &digest)?;
    }
    store.save_index()?;
    Ok(())
}

/// Merges one language's delta extraction into its stored scaffolding.
///
/// A stored module is **retired** only when its recorded `files` list is
/// non-empty, every one of those files is a re-emitted target, and the delta no
/// longer carries the module — the target file(s) were deleted or renamed away.
/// A module with a surviving non-target file, and one whose `files` entry is
/// unknown or empty (a legacy record), is kept: an undecidable module is never
/// dropped. The delta's `modules`/`edges`/`languages`/`language_edges` are
/// unioned in and the `files` maps are unioned per module, then the record is
/// normalized exactly as [`ModuleScaffolding::extract`] — sorted, deduped, and
/// with every edge/file entry scoped to the modules it carries.
fn merge_scaffolding(
    mut stored: ModuleScaffolding,
    delta: &ModuleScaffolding,
    targets_rel: &BTreeSet<String>,
) -> ModuleScaffolding {
    let delta_modules: BTreeSet<&str> = delta.modules.iter().map(String::as_str).collect();
    let retired: BTreeSet<String> = stored
        .modules
        .iter()
        .filter(|m| {
            !delta_modules.contains(m.as_str())
                && stored.files.get(*m).is_some_and(|files| {
                    !files.is_empty() && files.iter().all(|f| targets_rel.contains(f))
                })
        })
        .cloned()
        .collect();

    stored.modules.retain(|m| !retired.contains(m));
    stored.modules.extend(delta.modules.iter().cloned());
    stored.files.retain(|m, _| !retired.contains(m));
    for (m, files) in &delta.files {
        stored
            .files
            .entry(m.clone())
            .or_default()
            .extend(files.iter().cloned());
    }
    stored
        .edges
        .retain(|(a, b)| !retired.contains(a) && !retired.contains(b));
    stored.edges.extend(delta.edges.iter().cloned());
    stored.languages.extend(delta.languages.iter().cloned());
    stored
        .language_edges
        .extend(delta.language_edges.iter().cloned());

    stored.modules.sort();
    stored.modules.dedup();
    let modules: BTreeSet<String> = stored.modules.iter().cloned().collect();
    stored.edges.sort();
    stored.edges.dedup();
    stored
        .edges
        .retain(|(a, b)| modules.contains(a) && modules.contains(b));
    stored.languages.sort();
    stored.languages.dedup();
    stored.language_edges.sort();
    stored.language_edges.dedup();
    stored
        .language_edges
        .retain(|(_, module)| modules.contains(module));
    stored.files.retain(|m, _| modules.contains(m));
    for files in stored.files.values_mut() {
        files.sort();
        files.dedup();
    }
    stored
}
