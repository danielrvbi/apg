//! The delta-application half of the splice: apply the
//! **target-only delta graph** to the seeded copy as DML only — upsert the
//! re-emitted units, detach the disappeared ones, lifecycle the shared
//! `UnresolvedTarget` rows, and refresh the single `Scan` row.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use lbug::Connection;

use crate::graph::{Graph, NodeKind};
use crate::load;
use crate::schema::SCAN_HEAD;

use super::seed::{SeededDb, cell, cypher_escape, query_rows};

// ---------------------------------------------------------------------------
// Delta application
// ---------------------------------------------------------------------------
//
// The seeded DB is the previous scan's `db.lbug`, whole-file copied and opened
// read-write by the seed. The delta application applies **only the delta** as
// DML: the re-emitted
// target units are upserted in place, the units whose FQN disappears are
// detached, the shared `UnresolvedTarget` rows are lifecycle-managed by
// reference, and the single `Scan` row (SCAN_HEAD) is refreshed. No parquet
// build and no `COPY`: every unaffected row survives byte-for-byte from the
// seed, which is what makes a spliced DB equal a full rebuild
// (`domain.constraint.db-splice-equivalence`).
//
// ## The input is the target-only delta graph
//
// `graph` is the **target-only delta graph** (`ingest::ingest_delta`'s output:
// the re-emitted target files' units, the ingested `scan_meta`/authored/
// transient rows, and the cross-cut rels whose far endpoint lives only in the
// seed). It carries no unaffected code unit — those rows exist ONLY in the
// seeded copy, which is what makes the splice a delta application rather than a
// second assembly. The splicer selects the **delta rows** from it:
//
// * a Struct/Function/Agent is a delta unit when its location path is in
//   `targets`;
// * a File is a delta unit when its FQN is in `targets`;
// * a Module is re-upserted when the target set reaches a File in its SEED
//   subtree (or the seed has no row for it, or a planned placeholder heals),
//   never blindly — see step 1;
// * an UnresolvedTarget is inserted only when a delta edge first references it.
//
// The delta graph has no unaffected endpoint to offer, so a target unit's edge
// to an **unaffected** unit is kept dangling by `ingest::finalize_delta_graph`
// and landed here against the seed: `endpoint_label` reads the far endpoint's
// row (and label) from the seeded DB, and `pair_allowed` applies the same
// declared-pair rule a full load does. The seeded copy supplies every unchanged
// row — node and rel — the delta graph never mentions.
//
// ## Scheme (upsert in place + replace outgoing rels)
//
// For a **persisting** FQN (body-only or signature change):
//   1. delete every rel it AUTHORS (outgoing Calls/Uses/UnresolvedCall/
//      UnresolvedUse/Contains) — delete-before-insert holds for rels;
//   2. UPSERT the node in place (`MERGE … SET`, the `ArtifactDb::merge_node`
//      pattern) — never a node delete, so INCOMING Calls/Uses from units
//      OUTSIDE the re-emission target set survive untouched (a body-only change
//      re-emits only the changed file, so its callers are not in the delta);
//   3. MERGE its new outgoing rels from the delta (the `ArtifactDb::merge_edge`
//      rel-upsert pattern).
//
// For a **disappearing** FQN (removed file/module, or an overload re-suffix
// retiring an old FQN): delete its authored rels, then `DETACH DELETE` the
// node. The silent incoming-edge drop is safe ONLY here: a disappearing
// exported symbol is a signature change, so the reverse-dependency closure put
// every referrer in the re-emission target set, and their replacement outgoing
// rels are merged **before** the `DETACH DELETE` runs. No edge a full rebuild
// keeps is lost. DETACH-DELETEing a persisting FQN is forbidden.
//
// ## Authored/transient seed assumption
//
// The seed already holds the CURRENT authored/transient tables (Requirement/
// Entity/Note/Constraint/Plan/PlanPhase/Task/Feedback and their rels) by
// write-through: every durable/transient mutation synchronously projects into
// `db.lbug`. The splice writes no authored row — `graph` carries the ingested
// authored/transient records only so the seed-equivalence digest can judge them
// (see `splice::seed_checked`), never as insert candidates — so a planned node
// can never be re-marked over a realized one. A missing/incompatible previous
// DB falls back to the full load.

/// The single `Scan` row (SCAN_HEAD) a spliced DB must carry. Mirrors the
/// `scan_meta` control record (`schema::Record::ScanMeta`) and the columns
/// `build_load_files` writes from a `Scan` node: `git_sha`/`git_clean` are
/// `None` outside a git repo (stored as empty strings), and `content_key` is
/// the content-identity key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanRow {
    pub git_sha: Option<String>,
    pub git_clean: Option<bool>,
    pub content_key: Option<String>,
    pub scanned_at: String,
}

/// The delta a spliced DB must apply, expressed against the seeded copy.
///
/// `graph` is the target-only delta graph (`ingest::ingest_delta`'s output — see
/// the module comment); `targets` is the FULL re-emission target set —
/// changed files ∪ reverse-dependency closure ∪ overload-group peers — and is
/// the **delete scope**; `removed_fqns` is the subtraction half of the
/// full-universe seam (`incremental::Prepared::removed_fqns`); `scan` is the new
/// SCAN_HEAD row.
pub struct SpliceDelta<'a> {
    pub graph: &'a Graph,
    pub targets: &'a BTreeSet<String>,
    pub removed_fqns: &'a BTreeSet<String>,
    pub scan: ScanRow,
}

/// What the delta application touched — logged by the pipeline and asserted by
/// the unit tests.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SpliceReport {
    /// Nodes MERGE-upserted in place (delta code units + modules + first-
    /// referenced UnresolvedTargets).
    pub nodes_upserted: u64,
    /// Nodes DETACH-DELETEd (the disappeared units).
    pub nodes_deleted: u64,
    /// Outgoing rels deleted from the delta/delete units before re-insert.
    pub edges_deleted: u64,
    /// New outgoing rels merged from the delta.
    pub edges_merged: u64,
    /// UnresolvedTarget rows GC'd after the delta rels landed.
    pub unresolved_gc: u64,
    /// Whether the SCAN_HEAD row was refreshed.
    pub scan_refreshed: bool,
    /// DML statements executed by [`apply`] — each BATCHED statement counted
    /// ONCE, never per row. The count stays a small constant rather than a
    /// number that grows with the delta's node/edge count, however large the
    /// delta is.
    pub dml_statements: u64,
}

impl SeededDb {
    /// Applies `delta` to the seeded copy (the DML half) on a fresh
    /// connection. Drop the returned report; the seeded DB is then ready for
    /// the atomic publish.
    pub fn apply(&self, delta: &SpliceDelta<'_>) -> anyhow::Result<SpliceReport> {
        let conn = self.conn()?;
        apply(&conn, delta)
    }
}

// A test-only one-shot injection fired inside a delta application, after the
// node delete/upsert stage and before the edge re-merge. Tests use it to force
// a genuine mid-sequence DML failure (the seeded copy is then partially
// mutated) and assert the caller discards it and falls back to the full load.
// Compiled unconditionally — never installed outside tests,
// so it is a no-op — so the `tests/main_e2e.rs` integration crate can
// reach `install_apply_hook`.
type ApplyHook = Box<dyn FnOnce() -> anyhow::Result<()>>;

thread_local! {
    static APPLY_HOOK: std::cell::RefCell<Option<ApplyHook>> =
        const { std::cell::RefCell::new(None) };
}

pub fn install_apply_hook(hook: impl FnOnce() -> anyhow::Result<()> + 'static) {
    APPLY_HOOK.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
}

fn fire_apply_hook() -> anyhow::Result<()> {
    let hook = APPLY_HOOK.with(|cell| cell.borrow_mut().take());
    match hook {
        Some(hook) => hook(),
        None => Ok(()),
    }
}

/// Applies `delta` to the open (seeded) DB. Idempotent for a repeated identical
/// delta: an upsert re-sets the same props and a re-merge of a present rel is a
/// no-op. Runs as a sequence of DML statements; a mid-sequence failure leaves
/// the seed partially mutated, which the caller abandons via
/// `SeededDb::discard` and re-runs through the full load.
pub fn apply(conn: &Connection, delta: &SpliceDelta<'_>) -> anyhow::Result<SpliceReport> {
    let mut report = SpliceReport::default();

    // The module scope is bounded by the delta's target set: a seeded Module is
    // only re-decided (upserted or deleted) when the delta's target set covers
    // its WHOLE subtree. A partially-targeted module keeps its seed row and its
    // outgoing Contains rels to unchanged child Files/Modules — the delta's new
    // child edge still merges additively (step 6) and a removed child detaches
    // (step 7). The assembled graph cannot vouch for a module the delta never
    // touched — a skipped/emission-filtered language emits no global module
    // scaffolding, so its `Module -> Module` hierarchy and pure-intermediate
    // modules never reach the assembled graph. Deleting such a module (or
    // wiping its outgoing Contains rels) would drop rows a full rebuild keeps
    // (`domain.constraint.db-splice-equivalence`).
    let subtrees = module_file_subtrees(conn)?;
    // A module can only be *disappearing* when EVERY file under it is in the
    // delta scope: any unchanged file keeps it alive in a full rebuild.
    let fully_reached = |m: &str| {
        subtrees.get(m).is_some_and(|files| {
            !files.is_empty() && files.iter().all(|f| delta.targets.contains(f))
        })
    };

    // --- 1. Select the delta's code units from the assembled graph ---------
    //
    // Every seeded Module FQN with its planned flag, fetched ONCE (also reused
    // for the delete scope in step 2): a module the seed does not own — a
    // package/dir the previous scan did not have — is always re-decided, because
    // the seed can vouch for neither its row nor its outgoing Contains rels.
    // A `planned` placeholder is owned the same way, and a STILL-planned one is
    // NEVER re-decided or deleted: the assembled graph cannot re-emit its row or
    // its outgoing Contains rels, so re-deciding it would clear the planned
    // status and drop edges a full rebuild keeps
    // (`requirements.requirement.still-planned-node-keeps-node-and-edges`).
    // The seed-row heal is the exact complement: when the ASSEMBLED graph holds
    // the REAL declaration at the FQN, the placeholder is upserted so the DB
    // row realizes — the still-planned case above is untouched.
    let seeded_modules = seed_modules(conn)?;
    // The located-kind half of the seed's planned placeholders. A planned
    // `File`/`Struct`/`Function` row carries no location, so the path-based
    // selection below can never reach it; the seed-row heal selects it by FQN
    // when the ASSEMBLED graph holds the real declaration — the cached
    // declaration the delta application lets supersede the placeholder. Strictly
    // gated on assembled-real: a still-planned FQN with no code keeps its seed
    // row and every incident edge, and a FQN the assembled graph lacks
    // entirely is left to `removed_fqns`.
    let seeded_planned_located = seed_planned_located(conn)?;
    let healed_located = |fqn: &str, node: &crate::graph::Node, label: &'static str| {
        assembled_real(node)
            && node.location.is_some()
            && seeded_planned_located.get(fqn) == Some(&label)
    };
    let mut delta_funcs: Vec<String> = Vec::new();
    let mut delta_structs: Vec<String> = Vec::new();
    let mut delta_agents: Vec<String> = Vec::new();
    let mut delta_files: Vec<String> = Vec::new();
    let mut delta_modules: Vec<String> = Vec::new();
    // The language roots the delta's assembled graph carries (one per
    // spawned stream plus the replayed scaffolding of a skipped language).
    let mut delta_languages: Vec<String> = Vec::new();
    // FQN -> label for every node the delta owns (code units + modules).
    let mut delta_labels: HashMap<String, &'static str> = HashMap::new();
    for (fqn, node) in &delta.graph.nodes {
        match node.kind {
            NodeKind::Language => {
                // The language root is global scaffolding: upsert it
                // unconditionally (a few rows) so the spliced DB carries the
                // same Language set as a full rebuild. It never disappears on a
                // partial scan, so it is not in the delete scope.
                delta_languages.push(fqn.clone());
                delta_labels.insert(fqn.clone(), "Language");
            }
            NodeKind::Module => {
                // A module is re-decided when the delta's target set covers its
                // WHOLE SEED subtree — and only then for a REAL seed row,
                // OR when the seed has no Module row for it at all (a NEW
                // package/dir: the assembled graph is the only source of truth
                // for its node and its Contains rels). An otherwise-untouched
                // module's seed row and outgoing Contains rels are already exact,
                // and the assembled graph may not even carry them (a skipped
                // language's scaffolding) — that guard is preserved. A `planned`
                // placeholder is seed-owned even though it can never be reached:
                // unless the heal below realizes it, it keeps its row and its
                // rels verbatim. A delta File/Module added UNDER an untouched
                // module is handled additively by the `Contains` merge in step 6.
                let seed_owns_real = seeded_modules.get(fqn).is_some_and(|planned| !*planned);
                // The seed-row heal: a seeded Module placeholder whose assembled
                // node is now REAL (the cached/re-emitted declaration, not the
                // plan store's `planned` placeholder) is upserted so the DB row
                // realizes. A still-planned Module with no code keeps its
                // assembled `planned` node, so the heal gate stays closed and
                // the exclusion is unchanged.
                let healed =
                    seeded_modules.get(fqn).is_some_and(|planned| *planned) && assembled_real(node);
                if (fully_reached(fqn) && seed_owns_real)
                    || !seeded_modules.contains_key(fqn)
                    || healed
                {
                    delta_modules.push(fqn.clone());
                    delta_labels.insert(fqn.clone(), "Module");
                }
            }
            NodeKind::Struct => {
                if location_in_targets(node, delta.targets) || healed_located(fqn, node, "Struct") {
                    delta_structs.push(fqn.clone());
                    delta_labels.insert(fqn.clone(), "Struct");
                }
            }
            NodeKind::Function => {
                if location_in_targets(node, delta.targets) || healed_located(fqn, node, "Function")
                {
                    delta_funcs.push(fqn.clone());
                    delta_labels.insert(fqn.clone(), "Function");
                }
            }
            // A tier-4 Agent node is located in its definition file, so the
            // file's presence in the target set decides it exactly like a
            // Struct/Function.
            NodeKind::Agent => {
                if location_in_targets(node, delta.targets) {
                    delta_agents.push(fqn.clone());
                    delta_labels.insert(fqn.clone(), "Agent");
                }
            }
            NodeKind::File if delta.targets.contains(fqn) || healed_located(fqn, node, "File") => {
                delta_files.push(fqn.clone());
                delta_labels.insert(fqn.clone(), "File");
            }
            _ => {}
        }
    }

    // --- 2. The delete scope: seed units owned by the target set -----------
    //
    // The delete scope is the WHOLE re-emission target set, never just the
    // changed+removed files: an overload re-suffix retires the old FQN of a
    // unit in an *unchanged* peer file, and a cascaded dependent's new facts
    // can retire FQNs too. A seeded code unit whose location path is a target
    // path (or whose FQN directly names one, for a File) is therefore in scope;
    // it disappears iff the assembled graph does not re-emit it.
    // Keyed by (FQN, label): an FQN that moves to a node of another label (a
    // Function yielding to a Struct, a Struct to a Module) leaves the old-label
    // seed row in scope beside the new one, so it is detach-deleted below.
    let mut in_scope: BTreeSet<(String, &'static str)> = code_fqns_in_paths(conn, delta.targets)?;
    for (m, planned) in &seeded_modules {
        // Only a REAL module whose ENTIRE file subtree is in the delta can be
        // genuinely gone; a `planned` placeholder never disappears, and an
        // untouched module (or one with any reused file left) is left exactly as
        // the seed left it.
        if !*planned && fully_reached(m) {
            in_scope.insert((m.clone(), "Module"));
        }
    }
    for fqn in delta.removed_fqns {
        for label in db_code_labels(conn, fqn)? {
            in_scope.insert((fqn.clone(), label));
        }
    }

    // The delta graph holds one node per FQN, so `delta_labels` is exactly the
    // kept (FQN, label) pair set: a seed pair disappears iff it is not re-emitted.
    let disappearing: BTreeSet<(String, &'static str)> = in_scope
        .into_iter()
        .filter(|(fqn, label)| delta_labels.get(fqn) != Some(label))
        .collect();

    // --- 3. Delete every rel authored by a delta OR disappearing unit -------
    //
    // Bulk per (label, declared rel-set): an authored rel is deleted before its
    // node is upserted (persisting) or detached (disappearing), so the delta's
    // new rels are the only ones left. `edges_deleted` is the pre-count.
    let mut delete_funcs: BTreeSet<String> = delta_funcs.iter().cloned().collect();
    let mut delete_structs: BTreeSet<String> = delta_structs.iter().cloned().collect();
    let mut delete_files: BTreeSet<String> = delta_files.iter().cloned().collect();
    let mut delete_modules: BTreeSet<String> = delta_modules.iter().cloned().collect();
    for (fqn, label) in &disappearing {
        match *label {
            "Function" => {
                delete_funcs.insert(fqn.clone());
            }
            "Struct" => {
                delete_structs.insert(fqn.clone());
            }
            "File" => {
                delete_files.insert(fqn.clone());
            }
            "Module" => {
                delete_modules.insert(fqn.clone());
            }
            _ => {}
        }
    }
    let (deleted, stmts) =
        delete_authored_rels(conn, "Function", AUTH_RELS_FUNCTION, &delete_funcs)?;
    report.edges_deleted += deleted;
    report.dml_statements += stmts;
    let (deleted, stmts) = delete_authored_rels(conn, "Struct", AUTH_RELS_STRUCT, &delete_structs)?;
    report.edges_deleted += deleted;
    report.dml_statements += stmts;
    let (deleted, stmts) = delete_authored_rels(conn, "File", AUTH_RELS_CONTAINS, &delete_files)?;
    report.edges_deleted += deleted;
    report.dml_statements += stmts;
    let (deleted, stmts) =
        delete_authored_rels(conn, "Module", AUTH_RELS_CONTAINS, &delete_modules)?;
    report.edges_deleted += deleted;
    report.dml_statements += stmts;
    // A Language root never enters the delete scope, so its `Language -> File`
    // rel to a delta/disappearing File is dropped here (step 6 re-merges it
    // when the File still sits at the root): a File that gains or loses a
    // namespace keeps exactly a full rebuild's containment.
    if !delete_files.is_empty() {
        let pattern = format!(
            "MATCH (:Language)-[r:Contains]->(n:File) WHERE n.fqn IN [{}]",
            literal_list(&delete_files)
        );
        report.edges_deleted += count(conn, &format!("{pattern} RETURN count(*)"))? as u64;
        conn.query(&format!("{pattern} DELETE r"))?;
        report.dml_statements += 1;
    }

    // --- 4. Upsert the delta's nodes in place (batched, one statement/label) --
    //
    // Every node the pre-fix per-row helper upserted (delta_funcs, delta_structs,
    // delta_files, delta_modules, delta_unresolved) is still upserted with the
    // same properties; the DML is now grouped per label into ONE multi-row
    // `UNWIND … MERGE … SET`, so ~tens of thousands of node statements
    // become ≤5.
    for (label, fqns) in [
        ("Function", &delta_funcs),
        ("Struct", &delta_structs),
        ("Agent", &delta_agents),
        ("File", &delta_files),
        ("Module", &delta_modules),
        ("Language", &delta_languages),
    ] {
        let (rows, stmts) = upsert_node(conn, label, fqns, delta.graph)?;
        report.nodes_upserted += rows;
        report.dml_statements += stmts;
    }

    // --- 5. Insert every first-referenced UnresolvedTarget, before its edge -
    let mut delta_unresolved: BTreeSet<String> = BTreeSet::new();
    for (from, to, _) in &delta.graph.unresolved_calls {
        if delta_labels.contains_key(from)
            && delta
                .graph
                .nodes
                .get(to)
                .is_some_and(|n| n.kind == NodeKind::UnresolvedTarget)
        {
            delta_unresolved.insert(to.clone());
        }
    }
    for (from, to) in &delta.graph.unresolved_uses {
        if delta_labels.contains_key(from)
            && delta
                .graph
                .nodes
                .get(to)
                .is_some_and(|n| n.kind == NodeKind::UnresolvedTarget)
        {
            delta_unresolved.insert(to.clone());
        }
    }
    let unresolved_rows: Vec<String> = delta_unresolved.iter().cloned().collect();
    let (rows, stmts) = upsert_node(conn, "UnresolvedTarget", &unresolved_rows, delta.graph)?;
    report.nodes_upserted += rows;
    report.dml_statements += stmts;

    // --- 6. MERGE the delta's new outgoing rels (batched per rel-table pair) --
    //
    // The stage boundary above is where a test injects a failure: every node
    // delete (step 3) and upsert (steps 4-5) has landed on the seeded copy and
    // no replacement rel has been merged yet, so a failure here leaves the seed
    // genuinely half-applied — the caller's `discard` + full-load path
    // is what recovers it.
    fire_apply_hook()?;
    //
    // Resolve every delta edge exactly as the pre-fix per-row `merge` closure
    // did (the Contains additive exception, the disappearing-target skip, the
    // declared-pair guard), but COLLECT the survivors into `(table, from_label,
    // to_label)` groups and emit ONE multi-row `UNWIND … MATCH … MERGE` per
    // group — so ~tens of thousands of per-edge statements become one per
    // declared `(table, label-pair)` the delta actually uses.
    let mut resolved: HashMap<String, Option<&'static str>> = HashMap::new();
    type RelGroup =
        BTreeMap<(&'static str, &'static str, &'static str), Vec<(String, String, String)>>;
    let mut groups: RelGroup = BTreeMap::new();
    {
        let mut stage =
            |table: &'static str, from: &str, to: &str, payload: &str| -> anyhow::Result<()> {
                // The delta authors an edge when it owns the SOURCE unit.
                // `Contains` is the one exception: a seeded
                // Module the delta did NOT re-decide still authors `Module ->
                // File` / `Module -> Module` to a child the delta ADDED — a full
                // rebuild carries that edge and the seed cannot, so it must be
                // merged ADDITIVELY (nothing is deleted for that module, so its
                // pre-existing Contains rels stay untouched).
                let from_label = match delta_labels.get(from).copied() {
                    Some(label) => label,
                    None if table == "Contains" && delta_labels.contains_key(to) => {
                        match endpoint_label(conn, from, delta.graph, &mut resolved)? {
                            Some(label) => label,
                            // An unknown/unseeded source: the full load prunes it too.
                            None => return Ok(()),
                        }
                    }
                    // An edge authored outside the delta is untouched.
                    None => return Ok(()),
                };
                let to_label = endpoint_label(conn, to, delta.graph, &mut resolved)?;
                let Some(to_label) = to_label else {
                    return Ok(()); // dangling endpoint — the full load prunes it too
                };
                // An edge into a unit that is being detached would be dropped by
                // the DETACH DELETE anyway; a full rebuild prunes it as dangling.
                // Only the exact (FQN, label) pair: a new-label node at a reused
                // FQN still takes its edges.
                if disappearing.contains(&(to.to_string(), to_label)) {
                    return Ok(());
                }
                if !pair_allowed(table, from_label, to_label) {
                    return Ok(());
                }
                groups
                    .entry((table, from_label, to_label))
                    .or_default()
                    .push((from.to_string(), to.to_string(), payload.to_string()));
                Ok(())
            };
        for (from, to) in &delta.graph.contains {
            stage("Contains", from, to, "")?;
        }
        for (from, to) in &delta.graph.calls {
            stage("Calls", from, to, "")?;
        }
        for (from, to) in &delta.graph.uses {
            // Every `uses` carries its properties exactly as the full load's
            // `rel_props` renders them (an absent entry is the empty object).
            let props = delta
                .graph
                .edge_properties
                .get(&("uses", from.clone(), to.clone()))
                .map(crate::layers::properties_json)
                .unwrap_or_else(|| {
                    crate::layers::properties_json(&crate::layers::NodeProperties::new())
                });
            stage("Uses", from, to, &props)?;
        }
        for (from, to, tt) in &delta.graph.unresolved_calls {
            stage("UnresolvedCall", from, to, tt)?;
        }
        for (from, to) in &delta.graph.unresolved_uses {
            stage("UnresolvedUse", from, to, "")?;
        }
    }
    for (&(table, from_label, to_label), edges) in &groups {
        let rows = edges
            .iter()
            .map(|(from, to, payload)| {
                if table == "UnresolvedCall" {
                    format!(
                        "{{from: {}, to: {}, tt: {}}}",
                        lit(from),
                        lit(to),
                        lit(payload)
                    )
                } else if table == "Uses" {
                    format!(
                        "{{from: {}, to: {}, props: {}}}",
                        lit(from),
                        lit(to),
                        lit(payload)
                    )
                } else {
                    format!("{{from: {}, to: {}}}", lit(from), lit(to))
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        if table == "UnresolvedCall" {
            conn.query(&format!(
                "UNWIND [{rows}] AS row MATCH (a:{from_label} {{fqn: row.from}}), \
                 (b:{to_label} {{fqn: row.to}}) MERGE (a)-[r:UnresolvedCall]->(b) \
                 SET r.target_type = row.tt"
            ))?;
        } else if table == "Uses" {
            conn.query(&format!(
                "UNWIND [{rows}] AS row MATCH (a:{from_label} {{fqn: row.from}}), \
                 (b:{to_label} {{fqn: row.to}}) MERGE (a)-[r:Uses]->(b) \
                 SET r.properties = row.props"
            ))?;
        } else {
            conn.query(&format!(
                "UNWIND [{rows}] AS row MATCH (a:{from_label} {{fqn: row.from}}), \
                 (b:{to_label} {{fqn: row.to}}) MERGE (a)-[:{table}]->(b)"
            ))?;
        }
        report.edges_merged += edges.len() as u64;
        report.dml_statements += 1;
    }

    // --- 7. DETACH DELETE the disappeared units ----------------------------
    //
    // After every replacement rel has been merged (step 6): the only edges left
    // pointing at a disappearing node are stale incoming edges whose referrer
    // either re-emitted a replacement or was never in the reverse closure.
    for (label, fqns) in group_by_label(&disappearing) {
        detach_delete(conn, label, &fqns)?;
        report.nodes_deleted += fqns.len() as u64;
        report.dml_statements += 1;
    }

    // --- 8. GC the shared UnresolvedTarget rows by reference ---------------
    //
    // UnresolvedTarget is deduplicated by FQN and SHARED across units, never
    // unit-owned: after the delta rels land, a target with no surviving
    // UnresolvedCall/UnresolvedUse edge is unreferenced by ANY unit.
    report.unresolved_gc = count(
        conn,
        "MATCH (u:UnresolvedTarget) WHERE NOT (u)<-[:UnresolvedCall]-() \
         AND NOT (u)<-[:UnresolvedUse]-() RETURN count(*)",
    )? as u64;
    conn.query(
        "MATCH (u:UnresolvedTarget) WHERE NOT (u)<-[:UnresolvedCall]-() \
         AND NOT (u)<-[:UnresolvedUse]-() DETACH DELETE u",
    )?;
    report.dml_statements += 1;

    // --- 9. Refresh the single Scan row (SCAN_HEAD) ------------------------
    //
    // A full load rewrites the Scan node from the scan_meta record; the splice
    // must DELETE the seeded row and INSERT the new one, or the previous scan's
    // git state survives and the spliced DB disagrees with the Scan row a full
    // rebuild records.
    conn.query("MATCH (s:Scan) DELETE s")?;
    // The recorded module selection is the delta graph's single `Scan` node's
    // canonical `modules` string (the same value `build_load_files` writes on a
    // full load), so the re-created row carries it beside the git state.
    let modules = delta
        .graph
        .nodes
        .get(SCAN_HEAD)
        .map(|node| node.modules.as_str())
        .unwrap_or_default();
    conn.query(&format!(
        "CREATE (s:Scan {{fqn: {}, git_sha: {}, git_clean: {}, content_key: {}, scanned_at: {}, modules: {}}})",
        lit(SCAN_HEAD),
        lit(delta.scan.git_sha.as_deref().unwrap_or("")),
        lit(&delta
            .scan
            .git_clean
            .map(|c| c.to_string())
            .unwrap_or_default()),
        lit(delta.scan.content_key.as_deref().unwrap_or("")),
        lit(&delta.scan.scanned_at),
        lit(modules),
    ))?;
    report.dml_statements += 2;
    report.scan_refreshed = true;

    Ok(report)
}

/// The outgoing rel sets a code node authors, per its label. Each type is
/// declared `FROM` that label in the schema (`create_schema`), so the Cypher
/// never names an undeclared pair.
const AUTH_RELS_FUNCTION: &str = "Calls|Uses|UnresolvedCall|UnresolvedUse";
const AUTH_RELS_STRUCT: &str = "Uses|UnresolvedUse|Contains";
const AUTH_RELS_CONTAINS: &str = "Contains";

/// True when `node`'s location path is one of the delete-scope target paths.
fn location_in_targets(node: &crate::graph::Node, targets: &BTreeSet<String>) -> bool {
    node.location
        .as_ref()
        .is_some_and(|l| targets.contains(&l.path.to_string_lossy().into_owned()))
}

/// Single-quotes a value for a Cypher string literal.
fn lit(value: &str) -> String {
    format!("'{}'", cypher_escape(value))
}

/// A Cypher list literal of single-quoted strings.
fn literal_list(values: &BTreeSet<String>) -> String {
    values.iter().map(|v| lit(v)).collect::<Vec<_>>().join(", ")
}

/// Every seeded Struct/Function/Agent located in one of `targets`, plus every
/// seeded File whose FQN is a target path, with its label.
fn code_fqns_in_paths(
    conn: &Connection,
    targets: &BTreeSet<String>,
) -> anyhow::Result<BTreeSet<(String, &'static str)>> {
    let mut out = BTreeSet::new();
    if targets.is_empty() {
        return Ok(out);
    }
    let list = literal_list(targets);
    for label in ["Struct", "Function", "Agent"] {
        let (_, rows) = query_rows(
            conn,
            &format!("MATCH (n:{label}) WHERE n.path IN [{list}] RETURN n.fqn AS fqn"),
        )?;
        for row in rows {
            out.insert((cell(&row, 0), label));
        }
    }
    let (_, rows) = query_rows(
        conn,
        &format!("MATCH (n:File) WHERE n.fqn IN [{list}] RETURN n.fqn AS fqn"),
    )?;
    for row in rows {
        out.insert((cell(&row, 0), "File"));
    }
    Ok(out)
}

/// Every seeded Module FQN with whether it is a `planned` placeholder. The flag
/// keeps the two facts apart: the seed owns the Module row either way, but only
/// a real row can ever disappear from the delete scope.
fn seed_modules(conn: &Connection) -> anyhow::Result<BTreeMap<String, bool>> {
    let (_, rows) = query_rows(
        conn,
        "MATCH (n:Module) RETURN n.fqn AS fqn, n.status AS status",
    )?;
    Ok(rows
        .iter()
        .map(|r| (cell(r, 0), cell(r, 1) == "planned"))
        .collect())
}

/// Every seeded `File`/`Struct`/`Function` FQN holding a `planned` placeholder,
/// with its label. The located planned row carries no location, so the
/// path-based delta selection can never reach it; the seed-row
/// heal selects it by FQN instead — and only when the assembled graph holds the
/// real declaration.
fn seed_planned_located(conn: &Connection) -> anyhow::Result<BTreeMap<String, &'static str>> {
    let mut out = BTreeMap::new();
    for label in ["File", "Struct", "Function"] {
        let (_, rows) = query_rows(
            conn,
            &format!("MATCH (n:{label}) WHERE n.status = 'planned' RETURN n.fqn AS fqn"),
        )?;
        for row in rows {
            out.insert(cell(&row, 0), label);
        }
    }
    Ok(out)
}

/// True when the assembled node is a REAL declaration: the plan store's
/// placeholder carries `status: planned`, while a scanned or cached declaration
/// leaves the status unset (or empty).
fn assembled_real(node: &crate::graph::Node) -> bool {
    matches!(node.status.as_deref(), None | Some(""))
}

/// The File FQNs transitively contained under each seeded Module — the module's
/// whole file subtree through the `Module -> Module` hierarchy plus its direct
/// `Module -> File` children. The splicer uses it to decide whether the delta's
/// re-emission target set reaches a module's content: a module whose subtree is
/// outside the target set is untouched and must survive the splice verbatim.
fn module_file_subtrees(conn: &Connection) -> anyhow::Result<BTreeMap<String, BTreeSet<String>>> {
    let (_, rows) = query_rows(
        conn,
        "MATCH (p:Module)-[:Contains]->(c:Module) RETURN p.fqn AS p, c.fqn AS c",
    )?;
    let mut children: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in rows {
        children
            .entry(cell(&row, 0))
            .or_default()
            .push(cell(&row, 1));
    }
    let (_, rows) = query_rows(
        conn,
        "MATCH (m:Module)-[:Contains]->(f:File) RETURN m.fqn AS m, f.fqn AS f",
    )?;
    let mut direct: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for row in rows {
        direct
            .entry(cell(&row, 0))
            .or_default()
            .insert(cell(&row, 1));
    }

    // Every module that names a child or owns a file directly. A module with no
    // direct file (a pure-intermediate package node) still appears as a parent.
    let mut modules: BTreeSet<String> = children.keys().cloned().collect();
    for kids in children.values() {
        modules.extend(kids.iter().cloned());
    }
    modules.extend(direct.keys().cloned());

    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for m in &modules {
        let mut files: BTreeSet<String> = BTreeSet::new();
        let mut stack: Vec<String> = vec![m.clone()];
        let mut seen: BTreeSet<String> = BTreeSet::new();
        while let Some(cur) = stack.pop() {
            // `Contains` is acyclic, but guard the walk anyway so a malformed
            // seed can never loop.
            if !seen.insert(cur.clone()) {
                continue;
            }
            if let Some(fs) = direct.get(&cur) {
                files.extend(fs.iter().cloned());
            }
            if let Some(kids) = children.get(&cur) {
                stack.extend(kids.iter().cloned());
            }
        }
        out.insert(m.clone(), files);
    }
    Ok(out)
}

/// The label of a code node at `fqn` (the first of [`db_code_labels`]), or
/// `None`.
fn db_code_label(conn: &Connection, fqn: &str) -> anyhow::Result<Option<&'static str>> {
    Ok(db_code_labels(conn, fqn)?.into_iter().next())
}

/// Every label holding a code node at `fqn`, in Function/Struct/File/Module
/// order. Excludes `planned` placeholders on the four Implementation labels.
fn db_code_labels(conn: &Connection, fqn: &str) -> anyhow::Result<Vec<&'static str>> {
    let mut out = Vec::new();
    for label in ["Function", "Struct", "File", "Module"] {
        let n = count(
            conn,
            &format!(
                "MATCH (n:{label} {{fqn: {}}}) WHERE n.status IS NULL OR n.status <> 'planned' RETURN count(*)",
                lit(fqn)
            ),
        )?;
        if n > 0 {
            out.push(label);
        }
    }
    Ok(out)
}

/// The DB label of an edge endpoint: the assembled graph's node when present,
/// else the seeded DB (a cached/unaffected endpoint).
fn endpoint_label(
    conn: &Connection,
    fqn: &str,
    graph: &Graph,
    cache: &mut HashMap<String, Option<&'static str>>,
) -> anyhow::Result<Option<&'static str>> {
    if let Some(node) = graph.nodes.get(fqn) {
        return Ok(node_label_of(node.kind));
    }
    if let Some(hit) = cache.get(fqn) {
        return Ok(*hit);
    }
    let label = db_code_label(conn, fqn)?;
    cache.insert(fqn.to_string(), label);
    Ok(label)
}

/// The node-table label of a code kind, or `None` for a non-code kind.
fn node_label_of(kind: NodeKind) -> Option<&'static str> {
    match kind {
        NodeKind::Module => Some("Module"),
        NodeKind::Struct => Some("Struct"),
        NodeKind::Function => Some("Function"),
        NodeKind::Agent => Some("Agent"),
        NodeKind::File => Some("File"),
        NodeKind::UnresolvedTarget => Some("UnresolvedTarget"),
        NodeKind::Language => Some("Language"),
        _ => None,
    }
}

/// The scanned **code** rel-table `(table, from, to)` triples the delta
/// re-merges. [`load::rel_table_pairs`] deliberately omits these (see its
/// `AUTHORED_REL_PAIRS` comment): it exists for the write-through merge guard,
/// which never re-merges scanned code edges — those are written by the load
/// path. The splicer is the exception: it re-emits scanned code edges as DML,
/// so it must admit the pairs the schema declares in `CREATE REL TABLE`
/// (`Calls`/`Uses`/`UnresolvedCall`/`UnresolvedUse`). The `Contains` code pairs
/// need no entry here — they already appear in `rel_table_pairs` via
/// `contains_pairs`.
pub const CODE_REL_PAIRS: [(&str, &str, &str); 7] = [
    ("Calls", "Function", "Function"),
    ("Uses", "Function", "Struct"),
    ("Uses", "Struct", "Struct"),
    ("Uses", "Struct", "File"),
    ("UnresolvedCall", "Function", "UnresolvedTarget"),
    ("UnresolvedUse", "Function", "UnresolvedTarget"),
    ("UnresolvedUse", "Struct", "UnresolvedTarget"),
];

/// Whether the schema's rel table `table` declares an edge between the two node
/// labels — [`load::rel_table_pairs`] plus the scanned code pairs
/// ([`CODE_REL_PAIRS`]) — so an undeclared pair is skipped rather than fed to a
/// binder exception.
fn pair_allowed(table: &str, from: &str, to: &str) -> bool {
    CODE_REL_PAIRS
        .iter()
        .any(|(t, a, b)| *t == table && *a == from && *b == to)
        || load::rel_table_pairs()
            .iter()
            .any(|(t, a, b)| *t == table && *a == from && *b == to)
}

/// Counts and deletes the rels the `fqns` author from `label`. Returns
/// `(deleted, statements)`: the number of rels deleted and the number of DML
/// statements executed (0 for an empty set, else the ONE batched DELETE) so
/// [`apply`] can count the statement once, never per row.
fn delete_authored_rels(
    conn: &Connection,
    label: &str,
    rels: &str,
    fqns: &BTreeSet<String>,
) -> anyhow::Result<(u64, u64)> {
    if fqns.is_empty() {
        return Ok((0, 0));
    }
    let list = literal_list(fqns);
    let n = count(
        conn,
        &format!("MATCH (n:{label})-[r:{rels}]->() WHERE n.fqn IN [{list}] RETURN count(*)"),
    )?;
    conn.query(&format!(
        "MATCH (n:{label})-[r:{rels}]->() WHERE n.fqn IN [{list}] DELETE r"
    ))?;
    Ok((n as u64, 1))
}

/// Batched in-place node upsert (the node-DML half of the apply):
/// `MERGE (n:Label {fqn: row.fqn}) SET props` over ONE multi-row
/// `UNWIND … AS row` statement PER LABEL, in place of the pre-fix helper's one
/// `conn.query` per node. The semantics are identical to the per-row helper it
/// replaces:
///
/// * an in-place upsert (`MERGE … SET`, never a node delete) so incoming
///   Calls/Uses from units OUTSIDE the re-emission target set survive;
/// * the planned-placeholder backstop on EVERY status-bearing kind (Module,
///   Struct, Function, File): `ON CREATE` writes the row's own status, and
///   `ON MATCH` keeps an existing non-`planned` status when the row is
///   `planned`, else writes the row's status — so a realized row always clears
///   a planned placeholder and writes its own location;
/// * the per-label property set `build_load_files` writes (Module: status;
///   Struct/Function: path/start/`end`/start_line/end_line/code_type/status;
///   File: start_line/end_line/code_type/status; Agent: path/start_line/
///   end_line/code_type; UnresolvedTarget: category).
///
/// A node whose FQN is absent from `graph` is not upserted (the pre-fix guard).
/// Returns `(rows, statements)`: the row count (the caller's `nodes_upserted`
/// increment) and the DML statement count (0 for an empty group, else 1) for
/// the DML-statement counter.
fn upsert_node(
    conn: &Connection,
    label: &str,
    fqns: &[String],
    graph: &Graph,
) -> anyhow::Result<(u64, u64)> {
    // One `{…}` map literal per row; values are inlined as Cypher literals (the
    // splicer already interpolates its own delta data).
    let mut rows: Vec<String> = Vec::with_capacity(fqns.len());
    for fqn in fqns {
        let Some(node) = graph.nodes.get(fqn) else {
            continue;
        };
        let status = lit(node.status.as_deref().unwrap_or(""));
        rows.push(match node.kind {
            NodeKind::Module => format!("{{fqn: {}, status: {status}}}", lit(fqn)),
            NodeKind::Struct | NodeKind::Function => {
                let (path, start, end, sl, el) = span(node);
                // Only the Struct table carries the scanner `properties` column.
                let props = if node.kind == NodeKind::Struct {
                    format!(
                        ", props: {}",
                        lit(&crate::layers::properties_json(&node.properties))
                    )
                } else {
                    String::new()
                };
                format!(
                    "{{fqn: {}, path: {}, start: {start}, end_pos: {end}, sline: {sl}, \
                     eline: {el}, ctype: {}, status: {status}{props}}}",
                    lit(fqn),
                    lit(&path),
                    lit(&node.code_type),
                )
            }
            NodeKind::File => {
                let (_, _, _, sl, el) = span(node);
                format!(
                    "{{fqn: {}, sline: {sl}, eline: {el}, ctype: {}, status: {status}}}",
                    lit(fqn),
                    lit(&node.code_type),
                )
            }
            // The Agent table is file-shaped but carries its definition file's
            // path and has no status column (`create_schema`).
            NodeKind::Agent => {
                let (path, _, _, sl, el) = span(node);
                format!(
                    "{{fqn: {}, path: {}, sline: {sl}, eline: {el}, ctype: {}}}",
                    lit(fqn),
                    lit(&path),
                    lit(&node.code_type),
                )
            }
            NodeKind::UnresolvedTarget => format!(
                "{{fqn: {}, category: {}}}",
                lit(fqn),
                lit(node.category.as_deref().unwrap_or(""))
            ),
            NodeKind::Language => format!("{{fqn: {}}}", lit(fqn)),
            _ => continue,
        });
    }
    let Some(stmt) = upsert_statement(label, &rows) else {
        return Ok((0, 0));
    };
    conn.query(&stmt)?;
    Ok((rows.len() as u64, 1))
}

/// The batched `UNWIND … AS row MERGE … SET` statement for `label` over the
/// ready-made row maps, or `None` when there are no rows or `label` takes no
/// upsert. Every status-bearing arm (Module, Struct, Function, File) carries the
/// planned-placeholder backstop described on [`upsert_node`]: `ON CREATE` writes
/// the row's own status, `ON MATCH` keeps an existing non-`planned` status when
/// the row is `planned` and otherwise writes the row's status.
pub(super) fn upsert_statement(label: &str, rows: &[String]) -> Option<String> {
    if rows.is_empty() {
        return None;
    }
    let list = rows.join(", ");
    Some(match label {
        // The `ON MATCH` branch is the planned-placeholder backstop in batched
        // form: a `planned` row leaves a realized (non-`planned`, non-NULL)
        // Module's status untouched; every other case sets the row's status
        // (the pre-fix `MERGE … SET n.status = …`).
        "Module" => format!(
            "UNWIND [{list}] AS row MERGE (n:Module {{fqn: row.fqn}}) \
             ON CREATE SET n.status = row.status \
             ON MATCH SET n.status = CASE WHEN row.status = 'planned' \
             AND (n.status IS NULL OR n.status <> 'planned') THEN n.status ELSE row.status END"
        ),
        // The located kinds carry the same backstop alongside their location: a
        // `planned` row leaves a realized node's status untouched, while a
        // realized row writes its own cleared status and location.
        "Struct" | "Function" => {
            // The Struct table additionally carries the scanner `properties`
            // column (`upsert_node` adds `props` to each Struct row).
            let props = if label == "Struct" {
                ", n.properties = row.props"
            } else {
                ""
            };
            format!(
                "UNWIND [{list}] AS row MERGE (n:{label} {{fqn: row.fqn}}) \
                 ON CREATE SET n.path = row.path, n.start = row.start, n.`end` = row.end_pos, \
                 n.start_line = row.sline, n.end_line = row.eline, \
                 n.code_type = row.ctype, n.status = row.status{props} \
                 ON MATCH SET n.path = row.path, n.start = row.start, n.`end` = row.end_pos, \
                 n.start_line = row.sline, n.end_line = row.eline, n.code_type = row.ctype{props}, \
                 n.status = CASE WHEN row.status = 'planned' \
                 AND (n.status IS NULL OR n.status <> 'planned') THEN n.status ELSE row.status END"
            )
        }
        "File" => format!(
            "UNWIND [{list}] AS row MERGE (n:File {{fqn: row.fqn}}) \
             ON CREATE SET n.start_line = row.sline, n.end_line = row.eline, \
             n.code_type = row.ctype, n.status = row.status \
             ON MATCH SET n.start_line = row.sline, n.end_line = row.eline, \
             n.code_type = row.ctype, n.status = CASE WHEN row.status = 'planned' \
             AND (n.status IS NULL OR n.status <> 'planned') THEN n.status ELSE row.status END"
        ),
        "Agent" => format!(
            "UNWIND [{list}] AS row MERGE (n:Agent {{fqn: row.fqn}}) \
             SET n.path = row.path, n.start_line = row.sline, \
             n.end_line = row.eline, n.code_type = row.ctype"
        ),
        "UnresolvedTarget" => format!(
            "UNWIND [{list}] AS row MERGE (n:UnresolvedTarget {{fqn: row.fqn}}) \
             SET n.category = row.category"
        ),
        "Language" => format!("UNWIND [{list}] AS row MERGE (n:Language {{fqn: row.fqn}})"),
        _ => return None,
    })
}

/// The (path, start, end, start_line, end_line) location columns of a
/// Struct/Function, defaulted to empty/0 when it carries no location.
fn span(node: &crate::graph::Node) -> (String, u32, u32, u32, u32) {
    match node.location.as_ref() {
        Some(l) => (
            l.path.to_string_lossy().into_owned(),
            l.start,
            l.end,
            l.start_line,
            l.end_line,
        ),
        None => (String::new(), 0, 0, 0, 0),
    }
}

/// `DETACH DELETE`s every node of `label` in `fqns`.
fn detach_delete(conn: &Connection, label: &str, fqns: &[String]) -> anyhow::Result<()> {
    if fqns.is_empty() {
        return Ok(());
    }
    let set: BTreeSet<String> = fqns.iter().cloned().collect();
    conn.query(&format!(
        "MATCH (n:{label}) WHERE n.fqn IN [{}] DETACH DELETE n",
        literal_list(&set)
    ))?;
    Ok(())
}

/// Groups a set of (FQN, label) pairs by label.
fn group_by_label(set: &BTreeSet<(String, &'static str)>) -> Vec<(&'static str, Vec<String>)> {
    let mut groups: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    for (fqn, label) in set {
        groups.entry(label).or_default().push(fqn.clone());
    }
    groups.into_iter().collect()
}

/// Runs `RETURN count(*)` and returns the number (0 on a malformed result).
fn count(conn: &Connection, query: &str) -> anyhow::Result<i64> {
    let (_, rows) = query_rows(conn, query)?;
    Ok(rows
        .first()
        .and_then(|r| r.first())
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0))
}
