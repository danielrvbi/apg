use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::cache::{CacheKey, FactStore, Manifest, ScanConfigKey, worktree_id};
use crate::delta::{self, Delta, FullScanReason, ScanRecord};
use crate::graph::{Graph, NodeKind};
use crate::impact::depindex::rel;
use crate::impact::{DepIndex, OverloadIndex, SignatureMap, signatures_of_graph};

use super::language::language_of;

/// One reusable file: a fact unit to splice into the assembly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReuseFile {
    /// Absolute path in the current worktree.
    pub abs: String,
    /// Checkout-relative path (the cross-worktree identity).
    pub rel: String,
    /// The content OID of the current bytes.
    pub oid: String,
    /// The language the unit was produced as.
    pub lang: String,
}

/// The durable orchestration state persisted under the store root.
#[derive(Debug, Clone, Default)]
pub struct State {
    /// Checkout-relative forward dependency edges `(dependent, dependency)`.
    pub dep_edges_rel: Vec<(String, String)>,
    /// Checkout-relative file → exported signature set.
    pub signatures: SignatureMap,
    /// Checkout-relative overload groups.
    pub overloads: OverloadIndex,
}

/// Postcard-decodes a stored row, falling back to the type's default when the
/// row is absent or undecodable (a cache miss).
fn decode_or_default<T: serde::de::DeserializeOwned + Default>(bytes: Option<Vec<u8>>) -> T {
    bytes
        .and_then(|b| postcard::from_bytes(&b).ok())
        .unwrap_or_default()
}

impl State {
    /// Loads this worktree's state from the redb deps/signatures/overloads
    /// rows (empty when absent/unreadable).
    pub fn load(root: &Path, scan_root: &Path) -> State {
        let store = FactStore::at(root.to_path_buf()).load();
        let id = worktree_id(scan_root);
        State {
            dep_edges_rel: decode_or_default(store.deps(id)),
            signatures: decode_or_default(store.signatures(id)),
            overloads: decode_or_default(store.overloads(id)),
        }
    }

    /// Persists this worktree's state into the redb deps/signatures/overloads
    /// rows in one committed transaction.
    pub fn save(&self, root: &Path, scan_root: &Path) -> anyhow::Result<()> {
        let store = FactStore::at(root.to_path_buf()).load();
        let id = worktree_id(scan_root);
        store.put_deps(id, &postcard::to_allocvec(&self.dep_edges_rel)?)?;
        store.put_signatures(id, &postcard::to_allocvec(&self.signatures)?)?;
        store.put_overloads(id, &postcard::to_allocvec(&self.overloads)?)?;
        store.save_index()
    }

    /// Derives the state from a freshly assembled full graph, keyed
    /// checkout-relative under `root` (the scan root the graph was built for).
    pub fn from_graph(graph: &Graph, root: &Path) -> State {
        let index = DepIndex::from_graph(graph);
        State {
            dep_edges_rel: index.edges_rel(root),
            signatures: signatures_of_graph(graph, root),
            overloads: OverloadIndex::from_graph(graph, root),
        }
    }

    /// Merges a target-only `delta_graph` into this persisted state.
    ///
    /// The delta graph carries only the target files' re-emitted facts, so each
    /// target's dependency, signature and overload entries are replaced from
    /// it, while the unchanged files' entries survive untouched. A
    /// `(dependent, target)` edge from an unchanged file survives as long as the
    /// delta graph still carries that target, and is dropped only when the
    /// dependency file was deleted or renamed away.
    ///
    /// A delta edge may target a symbol that lives only in an unchanged file
    /// (the finalizer deliberately leaves such a cross-cut edge dangling), so
    /// the edge endpoints resolve through the delta graph's located nodes first
    /// and then through the pre-merge signatures — that is what keeps a target's
    /// dependency on the unchanged tree in the merged index.
    pub fn merge_delta(
        &mut self,
        delta_graph: &Graph,
        root: &Path,
        targets_rel: &BTreeSet<String>,
    ) {
        let delta_signatures = signatures_of_graph(delta_graph, root);
        let delta_overloads = OverloadIndex::from_graph(delta_graph, root);

        // FQN → declaring file for the delta's edges: the delta graph's located
        // nodes first, then the PRE-MERGE signatures so an edge whose far
        // endpoint lives only in an unchanged file still yields its dependency.
        // A target's declarations are authoritative in the delta graph, so its
        // stale pre-merge FQNs never resolve — a symbol the delta removed must
        // not resurrect a dependency through the persisted copy.
        //
        // Also the target files the delta graph still carries (a File node): a
        // target it no longer carries was deleted or renamed away.
        let mut file_of: BTreeMap<String, String> = BTreeMap::new();
        let mut carried: BTreeSet<String> = BTreeSet::new();
        for (fqn, node) in &delta_graph.nodes {
            match node.kind {
                NodeKind::File => {
                    let path = node
                        .location
                        .as_ref()
                        .map(|l| l.path.to_string_lossy().into_owned())
                        .unwrap_or_else(|| fqn.clone());
                    let path = rel(root, &path);
                    file_of.insert(fqn.clone(), path.clone());
                    carried.insert(path);
                }
                NodeKind::Struct | NodeKind::Function => {
                    if let Some(loc) = &node.location {
                        file_of.insert(fqn.clone(), rel(root, &loc.path.to_string_lossy()));
                    }
                }
                _ => {}
            }
        }
        for (file, sigs) in &self.signatures {
            if targets_rel.contains(file) {
                continue;
            }
            for sig in sigs {
                file_of
                    .entry(sig.fqn.clone())
                    .or_insert_with(|| file.clone());
            }
        }
        carried.extend(delta_signatures.keys().cloned());
        carried.extend(delta_overloads.file_scopes.keys().cloned());

        // The target files' outgoing dependencies, resolved with the augmented
        // endpoint map above (the rest of the DepIndex rule: both endpoints known,
        // no self-edge, the dependent is a target).
        let mut delta_edges: BTreeSet<(String, String)> = BTreeSet::new();
        let mut add_edge = |from: &str, to: &str| {
            let (Some(dependent), Some(dependency)) = (file_of.get(from), file_of.get(to)) else {
                return;
            };
            if dependent == dependency
                || dependent.is_empty()
                || dependency.is_empty()
                || !targets_rel.contains(dependent)
            {
                return;
            }
            delta_edges.insert((dependent.clone(), dependency.clone()));
        };
        for (from, to) in &delta_graph.calls {
            add_edge(from, to);
        }
        for (from, to) in &delta_graph.uses {
            add_edge(from, to);
        }
        for (from, to, _) in &delta_graph.unresolved_calls {
            add_edge(from, to);
        }
        for (from, to) in &delta_graph.unresolved_uses {
            add_edge(from, to);
        }
        for (from, to) in &delta_edges {
            carried.insert(from.clone());
            carried.insert(to.clone());
        }

        // Dependency edges: drop each target's own entries and the entries
        // whose dependency was deleted/renamed away, then add the delta graph's
        // (sorted, deduped exactly like `DepIndex::edges_rel`).
        let mut edges: BTreeSet<(String, String)> = self
            .dep_edges_rel
            .iter()
            .filter(|(from, to)| {
                !targets_rel.contains(from) && !(targets_rel.contains(to) && !carried.contains(to))
            })
            .cloned()
            .collect();
        edges.extend(delta_edges.iter().cloned());
        self.dep_edges_rel = edges.into_iter().collect();

        // The touched overload scopes and the retired target FQNs (the
        // pre-merge declarations the delta no longer makes), read before the
        // signature map is replaced.
        let mut touched: BTreeSet<String> = BTreeSet::new();
        let mut retired: BTreeSet<String> = BTreeSet::new();
        for target in targets_rel {
            if let Some(scopes) = self.overloads.file_scopes.get(target) {
                touched.extend(scopes.iter().cloned());
            }
            if let Some(old) = self.signatures.get(target) {
                let new = delta_signatures.get(target);
                for sig in old {
                    if sig.kind == "function" && new.is_none_or(|n| !n.contains(sig)) {
                        retired.insert(sig.fqn.clone());
                    }
                }
            }
            if let Some(scopes) = delta_overloads.file_scopes.get(target) {
                touched.extend(scopes.iter().cloned());
            }
        }

        // Signatures: replace each target's entry. A still-existing target with
        // no declarations contributes none, exactly like `signatures_of_graph`.
        self.signatures
            .retain(|path, _| !targets_rel.contains(path));
        for (path, sigs) in &delta_signatures {
            if targets_rel.contains(path) {
                self.signatures.insert(path.clone(), sigs.clone());
            }
        }

        // Overload scopes: keep every non-target member, drop the target files'
        // retired FQNs, add the delta's — sorted, so a repeated merge is
        // idempotent.
        for scope in &touched {
            let mut members: BTreeSet<String> = self
                .overloads
                .scopes
                .get(scope)
                .map(|fqns| fqns.iter().cloned().collect())
                .unwrap_or_default();
            members.retain(|fqn| !retired.contains(fqn));
            if let Some(new) = delta_overloads.scopes.get(scope) {
                members.extend(new.iter().cloned());
            }
            if members.is_empty() {
                self.overloads.scopes.remove(scope);
            } else {
                self.overloads
                    .scopes
                    .insert(scope.clone(), members.into_iter().collect());
            }
        }

        // File → scopes: replace each target's entry (again, an empty set is not
        // a `from_graph` entry, so only a delta-carried file installs one).
        for target in targets_rel {
            self.overloads.file_scopes.remove(target);
            if let Some(scopes) = delta_overloads.file_scopes.get(target) {
                self.overloads
                    .file_scopes
                    .insert(target.clone(), scopes.clone());
            }
        }
    }
}

/// The per-scan incremental preparation. `full_scan: Some(reason)` means the
/// caller MUST run the full pipeline and ignore `targets`/`reuse` — the
/// correctness fallbacks fire.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub store_root: PathBuf,
    pub cache_key: CacheKey,
    pub full_scan: Option<FullScanReason>,
    /// The re-emission target set (checkout-relative): changed files ∪ the
    /// reverse-dependency closure over the cached dep index ∪ overload peers
    /// ∪ every ps file when any ps file is targeted
    /// ([`crate::ps::widen_targets`]).
    pub targets_rel: BTreeSet<String>,
    /// The changed files (checkout-relative).
    pub changed_rel: BTreeSet<String>,
    /// FQNs that disappeared with the delta's removed/renamed-away files — the
    /// subtraction half of the full-universe seam.
    pub removed_fqns: BTreeSet<String>,
    /// The whole-tree prune's complete departure set: every code FQN and
    /// `File` FQN a whole-tree scan no longer carries (a deleted or renamed-away
    /// source file). Populated on the delta path and on every full-scan return
    /// that resolved a store; consumed only by the prune, never the shared
    /// [`Self::removed_fqns`].
    pub departed_fqns: BTreeSet<String>,
    /// The checkout-relative files that are byte-identical to the prior scan
    /// and outside the target set — the fact-reuse candidates.
    pub reuse_candidates: Vec<ReuseFile>,
    /// The current content manifest (path → blob OID), built with the prepare
    /// so the pipeline can record it without re-walking the tree.
    pub manifest: Manifest,
    /// The content-identity key of the recorded scan the delta was derived from
    /// (`ScanRecord::content_key`), captured BEFORE the completed scan
    /// overwrites this worktree's store scan row. The splice is eligible
    /// only when the LOCAL
    /// seed DB's own recorded key equals this — otherwise another worktree's
    /// scan advanced the shared state past this worktree's DB and seeding would
    /// publish a DB that is not a full rebuild (see
    /// [`crate::splice::seed_checked`]).
    pub recorded_content_key: Option<String>,
    /// The previous worktree database's snapshot — the recorded `scanned` /
    /// `planned` code universes, the code kinds, and the Agent records —
    /// captured once per scan. `None` until the scan assigns that single
    /// capture, and when the database is absent, unreadable, or carries
    /// pending state. Threaded to the pipeline's consumers (the full-universe
    /// base, splice eligibility, the seed's authored identity) so they never
    /// open a second handle.
    pub previous: Option<crate::artifacts::PreviousScan>,
}

impl Prepared {
    /// The target files re-based onto the current scan root (absolute paths for
    /// the frontend `--targets` file).
    pub fn target_abs(&self, scan_root: &Path) -> BTreeSet<String> {
        self.targets_rel
            .iter()
            .map(|rel| absolute(scan_root, rel))
            .collect()
    }
}

/// The owned reuse plan `run_pipeline` consumes: the store root, the cache key,
/// and the file units to splice. Owned (not borrowed) so the pipeline call site
/// can pass `None` on the full path.
#[derive(Debug, Clone)]
pub struct ReusePlan {
    pub store_root: PathBuf,
    pub cache_key: CacheKey,
    /// `(checkout-relative path, language, blob OID)` per reusable file.
    pub files: Vec<(String, String, String)>,
    /// The current scan root the cached units are re-based onto.
    pub reader_root: String,
    /// The languages whose frontend is skipped entirely this scan (empty target
    /// set on a partial scan). Their module scaffolding is replayed from the
    /// store into the assembled graph — the SAME per-language
    /// verdict the spawn skip uses, never re-derived.
    pub skipped_langs: BTreeSet<String>,
}

impl ReusePlan {
    /// Builds the ingest-level [`crate::ingest::Reuse`] view from a loaded
    /// store.
    pub fn reuse<'a>(&'a self, store: &'a FactStore) -> crate::ingest::Reuse<'a> {
        crate::ingest::Reuse {
            store,
            cache_key: &self.cache_key,
            files: self.files.clone(),
            reader_root: self.reader_root.clone(),
            skipped_langs: self.skipped_langs.clone(),
        }
    }
}

/// The complete incremental input `run_pipeline` needs to (a) splice cached
/// facts into the assembly and (b) record the just-completed scan back
/// into the shared store. `None` on a caller that does not maintain the store
/// (the hermetic test harness).
#[derive(Debug, Clone)]
pub struct PipelineInput {
    /// The shared store root, or `None` when the scan is not in a git repo.
    pub store_root: Option<PathBuf>,
    pub cache_key: CacheKey,
    /// The scan root the manifest/graph were built for (absolute).
    pub scan_root: PathBuf,
    /// The current content manifest (path → blob OID).
    pub manifest: Manifest,
    /// The commit sha the scan ran at (empty when not a git repo).
    pub sha: String,
    /// The fact-reuse plan for the assembly (`None` on a full scan).
    pub reuse: Option<ReusePlan>,
    /// The assembly discriminator: `true` only when the warm-cached path
    /// completed for this scan, so `run_pipeline` keeps `ingest_with_reuse` +
    /// `splice_cached`; `false` selects the ordinary full/incremental assembly.
    pub warm: bool,
    /// The previous database's snapshot ([`Prepared::previous`]), captured once
    /// by the caller and carried here so `ingest_delta`, `finalize_delta_graph`,
    /// the universe-aware cleanup and the digest never re-open `db.lbug`.
    pub previous: Option<crate::artifacts::PreviousScan>,
    /// The FINAL re-emission target set (checkout-relative): changed
    /// files ∪ the signature-cascade reverse-dependency closure ∪ overload
    /// peers. This is the splice's delete scope and the
    /// very set that drove the frontend `--targets` hand-off — it is threaded
    /// through, never re-derived. Empty on a full-scan fallback.
    pub targets_rel: BTreeSet<String>,
    /// The code FQNs that disappeared with the delta (the subtraction half of
    /// the full-universe seam). The splice detaches them even when
    /// their file path lies outside `targets_rel`. Empty on a full-scan
    /// fallback.
    pub removed_fqns: BTreeSet<String>,
    /// The content-identity key of the recorded scan the delta was derived from
    /// (`ScanRecord::content_key`), captured before the completed scan
    /// overwrites the shared store. `None` on a full-scan fallback and on a
    /// pre-hardening record; the splice refuses a seed that does not
    /// match this key.
    pub recorded_content_key: Option<String>,
}

/// True when the scan root IS the repository identity base
/// ([`crate::git::repo_rel`]), so a scan-root-relative manifest path is also its
/// repo-relative `File` FQN.
fn scan_root_is_identity_base(scan_root: &Path) -> bool {
    std::fs::canonicalize(scan_root).is_ok_and(|root| root == crate::git::repo_rel(scan_root))
}

/// The departure set a whole-tree prune consumes, derived from a recorded
/// baseline: every FQN the recorded signature map attributes to a recorded path
/// the current manifest no longer carries, plus that path as a `File` FQN when
/// [`scan_root_is_identity_base`].
fn departed_against(
    recorded: Option<&Manifest>,
    state: &State,
    current: &Manifest,
    scan_root: &Path,
) -> BTreeSet<String> {
    let Some(recorded) = recorded else {
        return BTreeSet::new();
    };
    let file_fqn = scan_root_is_identity_base(scan_root);
    let mut departed = BTreeSet::new();
    for rel in recorded.entries.keys() {
        if current.entries.contains_key(rel) {
            continue;
        }
        if file_fqn {
            departed.insert(rel.clone());
        }
        if let Some(sigs) = state.signatures.get(rel) {
            departed.extend(sigs.iter().map(|s| s.fqn.clone()));
        }
    }
    departed
}

/// Prepares the incremental scan: computes the delta + fallbacks, the changed
/// set, the re-emission target set, the removed-FQN set, the prune's departure
/// set, and the reusable-file list.
///
/// `force` is the caller's from-scratch request (`apg scan --force`): it
/// returns the full-scan [`Prepared`] with [`FullScanReason::Forced`] and no
/// reuse candidate, so the shared fact store is never consulted for the reuse
/// decision (the recorded scan record and the delta are not read). The store
/// root is still resolved (the completed rebuild records a fresh baseline
/// there) and the current manifest is still built; the recorded manifest and
/// signature map are read only to populate [`Prepared::departed_fqns`], the
/// whole-tree prune's departure set — never a reuse decision.
///
/// The signature early cutoff uses the persisted signature map: a changed file
/// whose byte edit did not alter its exported signature does **not** pull its
/// reverse dependencies; its own facts are still re-emitted.
pub fn prepare(scan_root: &Path, apg_root: &Path, config: &ScanConfigKey, force: bool) -> Prepared {
    let cache_key = CacheKey::compute(config);
    let store_root = match FactStore::resolve(apg_root) {
        Ok(s) => s.root,
        Err(_) => {
            // Not a git repository: no store, so nothing is recorded or reused,
            // but the walked manifest still lists the tree's files (the sql
            // stream's universe).
            return Prepared {
                store_root: PathBuf::new(),
                cache_key,
                full_scan: Some(FullScanReason::NotAGitRepo),
                targets_rel: BTreeSet::new(),
                changed_rel: BTreeSet::new(),
                removed_fqns: BTreeSet::new(),
                departed_fqns: BTreeSet::new(),
                reuse_candidates: Vec::new(),
                manifest: Manifest::build(scan_root),
                recorded_content_key: None,
                previous: None,
            };
        }
    };
    if force {
        let manifest = Manifest::build(scan_root);
        let recorded = Manifest::load(&store_root, scan_root);
        let state = State::load(&store_root, scan_root);
        let departed_fqns = departed_against(recorded.as_ref(), &state, &manifest, scan_root);
        return Prepared {
            store_root,
            cache_key,
            full_scan: Some(FullScanReason::Forced),
            targets_rel: BTreeSet::new(),
            changed_rel: BTreeSet::new(),
            removed_fqns: BTreeSet::new(),
            departed_fqns,
            reuse_candidates: Vec::new(),
            manifest,
            recorded_content_key: None,
            previous: None,
        };
    }
    // The content identity the delta is derived from, captured BEFORE the
    // completed scan rewrites this worktree's store scan row: the
    // splice seeds the LOCAL db.lbug and must refuse it when its own recorded
    // key differs — another worktree scanned in between.
    let recorded_content_key = ScanRecord::load(&store_root, scan_root).and_then(|r| r.content_key);
    let plan = delta::plan(apg_root, Some(&store_root), config);
    let manifest = Manifest::build(scan_root);
    if let Some(reason) = plan.full_scan {
        // A full scan still records its manifest/facts on completion (the cold
        // baseline the next scan diffs against); only reuse is disabled. The
        // recorded manifest/signature map are read only for the prune's
        // departure set.
        let recorded = Manifest::load(&store_root, scan_root);
        let state = State::load(&store_root, scan_root);
        let departed_fqns = departed_against(recorded.as_ref(), &state, &manifest, scan_root);
        return Prepared {
            store_root,
            cache_key,
            full_scan: Some(reason),
            targets_rel: BTreeSet::new(),
            changed_rel: BTreeSet::new(),
            removed_fqns: BTreeSet::new(),
            departed_fqns,
            reuse_candidates: Vec::new(),
            manifest,
            recorded_content_key: None,
            previous: None,
        };
    }

    let recorded = Manifest::load(&store_root, scan_root);
    let manifest_delta = recorded
        .as_ref()
        .map(|m| m.diff(&manifest))
        .unwrap_or_default();
    let git_delta: Delta = plan.delta.unwrap_or_default();

    // Changed set: manifest add/modify/remove (working tree vs recorded) ∪ the
    // git delta (which also carries committed changes and renames).
    let mut changed_rel: BTreeSet<String> = manifest_delta.changed();
    changed_rel.extend(git_delta.changed());

    // Deleted files: recorded but no longer present, or removed by the delta.
    let deleted: BTreeSet<String> = manifest_delta
        .removed
        .iter()
        .chain(
            git_delta
                .removed
                .iter()
                .filter(|p| !manifest.entries.contains_key(*p)),
        )
        .cloned()
        .collect();

    let state = State::load(&store_root, scan_root);

    // Stage-1 target set: the changed files ∪ their overload peers. The
    // reverse-dependency closure is computed AFTER phase 1 by
    // [`extra_cascade_targets`], driven by the phase-1 stream's exported
    // signature delta — the signature early cutoff. This
    // function does NOT cascade on bytes alone.
    let mut targets_rel = changed_rel.clone();
    for f in &changed_rel {
        targets_rel.extend(state.overloads.peer_files(f));
    }

    // Reuse candidates: files present in the CURRENT manifest that are byte-
    // identical to the recorded OID and outside the target set. A candidate the
    // store holds no fact unit for cannot be spliced (an unchanged file's unit
    // may be reclaimed by the store's cache-miss path), so it is promoted into
    // the target set and its frontend re-emits it — the per-file completeness
    // `warm::warm_prepared` enforces. The promotion lands BEFORE the whole-
    // language widening and the full-scan decision so both see it.
    let mut reuse_candidates = Vec::new();
    if let Some(recorded) = &recorded {
        let store = FactStore::at(store_root.clone()).load();
        for (rel, oid) in &manifest.entries {
            // The tool-owned top-level `apg/` layout mirrors
            // `warm::tool_owned_layout` (private): the structural scanner prunes
            // it and the ingestor blacklists it, so it never carries a fact unit
            // and must enter neither set.
            if rel == "apg" || rel.starts_with("apg/") {
                continue;
            }
            if targets_rel.contains(rel) || deleted.contains(rel) {
                continue;
            }
            let Some(prev_oid) = recorded.oid(rel) else {
                continue; // new-but-not-changed cannot happen; be conservative
            };
            if prev_oid != oid {
                continue;
            }
            let lang = language_of(rel);
            if !store.has_unit(lang, rel, oid, &cache_key) {
                // A unit-less file is only re-emittable by a frontend this scan
                // runs (`config.languages`): when its language has no running
                // frontend it is a permanent phantom target exactly like the
                // tool-owned layout, so leave it in neither set.
                if !config.languages.iter().any(|l| l == lang) {
                    continue;
                }
                targets_rel.insert(rel.clone());
                continue;
            }
            reuse_candidates.push(ReuseFile {
                abs: absolute(scan_root, rel),
                rel: rel.clone(),
                oid: oid.clone(),
                lang: lang.to_string(),
            });
        }
    }

    // The sql stream is whole-project: any .sql/.sqlproj change re-targets
    // every tracked .sql file (a removed one stays here as delete scope).
    let sql_targets =
        crate::frontends::whole_language_targets(&targets_rel, manifest.entries.keys());
    targets_rel.extend(sql_targets);
    // The ps stream is whole-tree too: any targeted ps file re-targets every
    // ps file in the manifest, so none is reused from cached facts.
    crate::ps::widen_targets(&mut targets_rel, &manifest);

    // A language whose scaffolding record cannot reconstruct exactly its
    // observed input set cannot be replayed when its frontend is skipped: a
    // missing record leaves pass 2b inserting a `Language` root and modules
    // nothing attests, and a present record that omits a declaration its own
    // reused units carry replays an incomplete language. Promote every one of
    // its observed files into the target set so its frontend runs and re-emits
    // (and re-records) that language — the prepare-side analog of
    // `warm::warm_prepared`'s record-missing/record-incomplete fallback. Only a
    // partial scan (a non-empty target set) can skip a language — an empty
    // target set runs every frontend unfiltered — so an empty set is left
    // untouched, and the `inputs_digest` file-set spelling (language bucket,
    // tool-owned layout pruned) matches pass 2b's read.
    if !targets_rel.is_empty() {
        let store = FactStore::at(store_root.clone()).load();
        let configured: BTreeSet<&str> = config
            .languages
            .iter()
            .map(|l| crate::frontends::language_bucket(l))
            .collect();
        let with_targets: BTreeSet<&str> = targets_rel.iter().map(|rel| language_of(rel)).collect();
        let observed: BTreeSet<&str> = manifest
            .entries
            .keys()
            .filter(|rel| *rel != "apg" && !rel.starts_with("apg/"))
            .map(|rel| language_of(rel))
            .collect();
        for lang in observed {
            if !configured.contains(lang) || with_targets.contains(lang) {
                continue;
            }
            let digest = crate::cache::ModuleScaffolding::inputs_digest(lang, &manifest.entries);
            let reproducible = store
                .scaffolding(lang, &cache_key, &digest)
                .is_some_and(|record| {
                    let files: Vec<(String, String, String)> = reuse_candidates
                        .iter()
                        .filter(|f| f.lang == lang)
                        .map(|f| (f.rel.clone(), f.lang.clone(), f.oid.clone()))
                        .collect();
                    crate::warm::record_reproduces_language_modules(
                        lang,
                        &record.modules,
                        &files,
                        &store,
                        &cache_key,
                    )
                });
            if !reproducible {
                targets_rel.extend(
                    manifest
                        .entries
                        .keys()
                        .filter(|rel| {
                            *rel != "apg" && !rel.starts_with("apg/") && language_of(rel) == lang
                        })
                        .cloned(),
                );
            }
        }
    }

    // FULL-UNIVERSE SEAM: the incremental path derives the full
    // code-FQN universe from the PREVIOUS database. With a non-empty target set
    // the frontends emission-filter, so the target-only spool would shrink the
    // universe (and `validate_code_refs` would falsely bail `spec drift`) — the
    // task body pins "no usable previous database ⇒ full scan". An absent
    // `db.lbug`, an unreadable one, or one carrying pending state (a dirty row
    // or a pending-removal identity, `db_has_pending_state`'s fail-closed
    // answer) therefore full-scans: no legacy-pending or stale row may seed a splice.
    // An EMPTY target set emits every fact (no filter), so the full spool is
    // already the universe and reuse stays available.
    let previous_db = apg_root.join(crate::specs::TRANS).join("db.lbug");
    if !targets_rel.is_empty()
        && (!previous_db.exists() || crate::artifacts::db::db_has_pending_state(apg_root))
    {
        return Prepared {
            store_root,
            cache_key,
            full_scan: Some(FullScanReason::NoPreviousDatabase),
            targets_rel: BTreeSet::new(),
            changed_rel: BTreeSet::new(),
            removed_fqns: BTreeSet::new(),
            departed_fqns: departed_against(recorded.as_ref(), &state, &manifest, scan_root),
            reuse_candidates: Vec::new(),
            manifest,
            recorded_content_key: None,
            previous: None,
        };
    }

    // The widening above only EXTENDS `targets_rel`, so a widened sql/ps file
    // that the store reports complete would stay a reuse candidate as well as a
    // target. Restore the invariant the driver relies on: a target is re-emitted,
    // never spliced.
    reuse_candidates.retain(|f| !targets_rel.contains(&f.rel));

    // Removed FQNs: every FQN the recorded signature map attributes to a
    // removed/renamed-away file (the full-universe subtraction half).
    let mut removed_fqns: BTreeSet<String> = BTreeSet::new();
    for rel in &deleted {
        if let Some(sigs) = state.signatures.get(rel) {
            for s in sigs {
                removed_fqns.insert(s.fqn.clone());
            }
        }
    }
    for (old, _new) in &git_delta.renamed {
        if let Some(sigs) = state.signatures.get(old) {
            for s in sigs {
                removed_fqns.insert(s.fqn.clone());
            }
        }
    }

    // The prune's departure set: the removed FQNs plus, when the scan root IS
    // the repository identity base, each departed path as its `File` FQN (the
    // scan-root-relative path is then the repo-relative identity).
    let mut departed_fqns = removed_fqns.clone();
    if scan_root_is_identity_base(scan_root) {
        departed_fqns.extend(deleted.iter().cloned());
        departed_fqns.extend(git_delta.renamed.iter().map(|(old, _)| old.clone()));
    }

    Prepared {
        store_root,
        cache_key,
        full_scan: None,
        targets_rel,
        changed_rel,
        removed_fqns,
        departed_fqns,
        reuse_candidates,
        manifest,
        recorded_content_key,
        previous: None,
    }
}

/// The signature early cutoff, applied after the phase-1
/// re-emission: given the phase-1 assembled graph and the stage-1 target set,
/// return the **additional** files the reverse-dependency closure must pull in.
///
/// A stage-1 file whose exported signature changed (compared to the stored
/// signature map) seeds the cascade; a body-only change does not. Returns
/// checkout-relative paths outside `stage1` that depend (transitively) on a
/// signature-changed file.
pub fn extra_cascade_targets(
    store_root: &Path,
    scan_root: &Path,
    phase1_graph: &Graph,
    stage1: &BTreeSet<String>,
) -> BTreeSet<String> {
    let state = State::load(store_root, scan_root);
    // The phase-1 graph's signatures, keyed checkout-relative.
    let new_sigs = signatures_of_graph(phase1_graph, scan_root);
    // Signature-changed stage-1 files: compare only the stage-1 entries (files
    // outside the stage-1 set were not re-emitted, so their signatures are
    // unchanged by definition).
    let mut changed: BTreeSet<String> = BTreeSet::new();
    for rel in stage1 {
        match (state.signatures.get(rel), new_sigs.get(rel)) {
            (None, Some(_)) => {
                changed.insert(rel.clone());
            }
            (Some(old), Some(new)) if old != new => {
                changed.insert(rel.clone());
            }
            (Some(_), None) => {
                // The file's units vanished (removed/renamed away).
                changed.insert(rel.clone());
            }
            _ => {}
        }
    }
    if changed.is_empty() {
        return BTreeSet::new();
    }
    let index = crate::impact::dep_index_rel(&state.dep_edges_rel);
    let closure = index.reverse_closure(&changed);
    closure
        .into_iter()
        .filter(|f| !stage1.contains(f))
        .collect()
}

/// The full-universe seam: the complete code-FQN universe
/// `layers::ingest_tree` validates authored `implemented-by` targets against, on
/// the incremental path. Derived from the previous database's captured scanned
/// universe MINUS the delta's removed FQNs UNION the delta's emitted real code
/// FQNs — never from the target-only spool. The base is
/// `Prepared.previous`'s snapshot, the single read `cmd_scan` took, so no file
/// under an `apg/` root is read here.
pub fn full_universe(prepared: &Prepared, emitted_fqns: &BTreeSet<String>) -> BTreeSet<String> {
    let mut universe: BTreeSet<String> = prepared
        .previous
        .as_ref()
        .map(|p| p.scanned.clone())
        .unwrap_or_default();
    for f in &prepared.removed_fqns {
        universe.remove(f);
    }
    universe.extend(emitted_fqns.iter().cloned());
    universe
}

/// Whether the delta path must union the reused facts' code FQNs
/// (`crate::warm::reuse_universe`) into [`full_universe`]. Returns `false` only
/// when (a) a previous database was captured, (b) its content key and the
/// shared record's key match under `crate::splice::seed::seed_key_matches`
/// (both present and equal), and (c) every reused file with a recorded fact
/// unit (`has_unit(lang, rel, oid)`) has its checkout-relative path — its File
/// FQN — in `previous.scanned`. These are checked in that order, and the check
/// stops at the first uncovered file. Check (c) tests the in-memory
/// `previous.scanned` seed first and only probes the store (`has_unit`) for a
/// file the local seed does not hold, so a seed that already covers every
/// reused file costs no store lookup. Otherwise it returns `true`.
///
/// `false` means the local database holds the File of every reused file that
/// has a recorded unit. Because it was built from the same tree content, it also
/// holds the code FQNs and module scaffolding those units carry. Equal content
/// keys alone are not enough: a key folds only the HEAD sha and the status
/// entries, not the scan config. A local database built with a narrower
/// `--language`/`--module`/`--exclude-path` set than the shared record's scan
/// lacks those units' FQNs, so check (c) finds them missing.
///
/// Edge cases:
/// - A reused file with no recorded unit adds nothing to `reuse_universe`, so it
///   is not checked.
/// - When the scan root is below the git toplevel, a File FQN differs from the
///   checkout-relative path, so the function returns `true` (the fail-safe
///   direction).
/// - Config that neither key includes is not detected: a different blacklist,
///   COBOL `--std`/`--copy-path`, or Rust `--no-build-scripts`.
///
/// The result only gates the `implemented-by` universe, never a graph row. No
/// filesystem, no database.
pub fn reuse_universe_needed(
    previous: Option<&crate::artifacts::PreviousScan>,
    local_seed_key: Option<&str>,
    recorded_key: Option<&str>,
    reused_files: &[(String, String, String)],
    has_unit: impl Fn(&str, &str, &str) -> bool,
) -> bool {
    let Some(previous) = previous else {
        return true;
    };
    if !crate::splice::seed::seed_key_matches(local_seed_key, recorded_key) {
        return true;
    }
    reused_files
        .iter()
        .any(|(rel, lang, oid)| !previous.scanned.contains(rel) && has_unit(lang, rel, oid))
}

/// The absolute path of a checkout-relative path.
pub fn absolute(root: &Path, rel: &str) -> String {
    if Path::new(rel).is_absolute() {
        rel.to_string()
    } else {
        root.join(rel).to_string_lossy().into_owned()
    }
}
