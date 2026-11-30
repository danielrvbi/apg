//! The ingest → cleanup → DB-build pipeline: `run_pipeline` (assembly, fact
//! recording, and the full-load reference) plus the splice dispatch.
//!
//! A cohesive single-responsibility module: the ingested graph, the recorded
//! facts, and the derived `db.lbug` database.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use lbug::{Connection, Database, SystemConfig};

use crate::cleanup::{CleanupOptions, cleanup};
use crate::logging::Log;
use crate::progress::Progress;
use crate::scan::temp_dir;
use crate::{cache, classify, graph, incremental, ingest, load, schema, session, splice, timing};

/// Consumes the merged scanner JSONL stream, ingests it, and loads the derived
/// `db.lbug` database (SPEC §6).
///
/// `input` carries the incremental state when the scan is incremental: the
/// cached fact units to splice into the assembly and the store to record the
/// completed scan back into. `None` on the full path (and for the hermetic test
/// harness), where assembly is spool-only.
///
/// `progress` streams one symbol per admitted code node through the whole
/// assembly (the spool and, on the incremental path, the cached-fact splice);
/// the caller supplies the emitter, or `None` for a silent assembly.
///
/// Production always opens the derived database at the engine default (see
/// [`run_pipeline_with`]); an in-process caller that needs a different
/// `SystemConfig` calls that entry point directly.
///
/// Returns the recorded phase timings, except when the shared fact store is
/// held by another writer: that named contention error is propagated so the
/// scan exits non-zero instead of silently skipping the record.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_pipeline(
    records: impl IntoIterator<Item = schema::Record>,
    blacklist: &[String],
    path_excludes: &[String],
    language: &str,
    config: Option<&classify::ApgConfig>,
    input: Option<&incremental::PipelineInput>,
    base: Option<&Path>,
    log: &mut Log,
    progress: Option<&mut Progress<'_>>,
) -> anyhow::Result<timing::PipelineTimings> {
    run_pipeline_with(
        records,
        blacklist,
        path_excludes,
        language,
        config,
        input,
        base,
        log,
        progress,
        None,
    )
}

/// [`run_pipeline`] with the derived database's engine config supplied by the
/// caller. `db_config` is applied at the full load's read-write
/// `Database::new("db.lbug", …)`; `None` is exactly `SystemConfig::default()`,
/// the engine default every production scan opens with.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_pipeline_with(
    records: impl IntoIterator<Item = schema::Record>,
    blacklist: &[String],
    path_excludes: &[String],
    language: &str,
    config: Option<&classify::ApgConfig>,
    input: Option<&incremental::PipelineInput>,
    base: Option<&Path>,
    log: &mut Log,
    progress: Option<&mut Progress<'_>>,
    db_config: Option<SystemConfig>,
) -> anyhow::Result<timing::PipelineTimings> {
    // This function owns two reported phases. Ingest-assembly
    // covers the ingestor passes, cleanup, and the fact-store recording from
    // entry to the DB dispatch below; db-load covers that dispatch (splice OR
    // parquet/Database::new/create_schema/copy_from).
    let assembly_start = std::time::Instant::now();
    // The assembly dispatch: `warm` is the cached-fact splice,
    // `delta` the target-only delta graph, and everything else the full scan.
    let warm = input.is_some_and(|i| i.warm);
    let delta = !warm && input.is_some_and(|i| i.reuse.is_some());
    // The incremental path's target-only spool, materialised here ONCE. It
    // survives the whole function because the full re-assembly fallback
    // replays it; the delta ingest only borrows it.
    let mut delta_spool: Vec<schema::Record> = Vec::new();
    let (mut graph, report) = {
        // Stream the scanner JSONL straight into the ingestor. On the WARM path
        // the target-only spool is ingested here and the unaffected files'
        // cached fact units are spliced into the SAME in-memory graph
        // The incremental path must NOT splice: the
        // unaffected facts stay in the seed `db.lbug` and land as splice DML.
        let reuse_holder;
        let reuse = match input.and_then(|i| i.reuse.as_ref()).filter(|_| warm) {
            Some(plan) => {
                reuse_holder = cache::FactStore::at(plan.store_root.clone()).load();
                Some(plan.reuse(&reuse_holder))
            }
            None => None,
        };
        let opts = ingest::IngestOptions {
            blacklist,
            language,
            config,
            base,
        };
        if warm {
            ingest::ingest_with_reuse(records, &opts, reuse.as_ref(), progress)
        } else if delta {
            delta_spool = records.into_iter().collect();
            // Re-emit the captured Agent roster: the agent frontend is skipped
            // for an unchanged `.opencode/agents/`, so without these records the
            // universe-aware cleanup below prunes every Task→Agent `AssignedTo`
            // row (the far endpoint is absent), the assembled authored digest
            // stops matching the seed's own, and `seed_checked` refuses with
            // `UnrepresentedAuthored` on every incremental scan. The tree-side
            // digest re-emits the same roster (`splice::seed`'s record stream).
            //
            // Only when the target set is NON-empty: a zero-target incremental
            // scan runs every frontend unfiltered (an empty target list means
            // "no filter"), so the agent frontend already emits the full roster
            // itself and is each Agent identity's one source. Re-emitting it
            // here would stream those identities twice; the ingestor admits a
            // same-source repeat once (dropping it), so the double-feed is
            // redundant, and the roster keeps a single emitter.
            //
            // Carry only the UNCHANGED definitions: the agent frontend re-emits
            // a CHANGED definition into the target spool, where it is already
            // that FQN's one source (a stale repeat from the same definition
            // path is withheld so it cannot be the record admitted first), and
            // emits nothing for a DELETED one (a stale record would resurrect a
            // ghost Agent the splice's disappear-by-path removal cannot
            // detach). Both cases are in `targets_rel`.
            if let Some(input) = input
                && !input.targets_rel.is_empty()
                && let Some(previous) = input.previous.as_ref()
            {
                delta_spool.extend(
                    previous
                        .agents
                        .iter()
                        .filter(|record| match record {
                            schema::Record::Agent { path, .. } => !input.targets_rel.contains(path),
                            _ => true,
                        })
                        .cloned(),
                );
            }
            ingest::ingest_delta(
                delta_spool.iter().cloned(),
                &opts,
                input.and_then(|i| i.previous.as_ref()),
                progress,
            )
        } else {
            ingest::ingest(records, &opts, progress)
        }
    };
    log.ln(&format!("Skipped {} blacklisted messages", report.skipped));
    if report.shadowed_modules > 0 {
        log.ln(&format!(
            "{} module(s) shadowed by a type of the same name (package/type collision; type wins)",
            report.shadowed_modules
        ));
    }
    if report.shadowed_functions > 0 {
        log.ln(&format!(
            "{} function(s) shadowed by a struct of the same FQN (struct wins)",
            report.shadowed_functions
        ));
    }

    // The delta graph carries only the target files' nodes, so its cleanup must
    // recognise the far endpoints that still live in the seed `db.lbug` —
    // `previous.scanned` ∪ `previous.planned`. The warm and
    // full paths' graphs are not delta-shaped, so they keep the empty universe.
    let universe: BTreeSet<String> = if delta {
        input
            .and_then(|i| i.previous.as_ref())
            .map(|previous| previous.scanned.union(&previous.planned).cloned().collect())
            .unwrap_or_default()
    } else {
        BTreeSet::new()
    };
    let cleanup_report = cleanup(
        &mut graph,
        &CleanupOptions {
            user_excludes: path_excludes.to_vec(),
            language: language.to_string(),
            universe,
        },
    );
    log.ln(&format!(
        "cleanup: removed {} nodes, {} contains, {} calls, {} uses, {} unresolved calls, {} unresolved uses, {} span violations",
        cleanup_report.nodes_removed,
        cleanup_report.contains_removed,
        cleanup_report.calls_removed,
        cleanup_report.uses_removed,
        cleanup_report.unresolved_calls_removed,
        cleanup_report.unresolved_uses_removed,
        cleanup_report.span_violations_removed,
    ));

    log.ln(&format!(
        "graph: {} nodes, {} contain edges, {} calls edges, {} uses edges, {} unresolved calls, {} unresolved uses",
        graph.nodes.len(),
        graph.contains.len(),
        graph.calls.len(),
        graph.uses.len(),
        graph.unresolved_calls.len(),
        graph.unresolved_uses.len(),
    ));

    // Record the just-assembled graph back into the shared
    // content-addressed store (manifest, scan record, per-file fact units, the
    // portable dep/signature/overload indexes). Recording is a best-effort
    // cache write — a failure downgrades the next scan to a full scan, never
    // the current graph.
    if let Some(input) = input
        && let Some(store_root) = &input.store_root
    {
        // A scan that ran every frontend (`warm == false`, no target set) holds
        // the complete scaffolding, so it REPLACES each language's record
        // immediately before `record` observes it — `record`'s full-scan
        // `is_none()` guard then keeps the fresh row. The warm path ran no
        // frontend and must not persist its replay, and the delta path's graph
        // is target-only, so neither replaces.
        if !warm
            && input.targets_rel.is_empty()
            && let Err(e) = incremental::replace_scaffolding(
                store_root,
                &input.cache_key,
                &input.scan_root,
                &graph,
                &input.manifest,
            )
        {
            // A failed replacement never commits, so recording on top of it
            // would hand the next scan a poisoned baseline: skip the whole
            // recording (contention still propagates), falling the next scan
            // back to a full scan.
            if crate::cache::store::is_contention(&e) {
                return Err(e);
            }
            log.ln(&format!(
                "[scan] scaffolding replacement skipped: {e:#} — facts not recorded"
            ));
        } else {
            match incremental::record(
                store_root,
                &input.cache_key,
                &input.scan_root,
                &graph,
                &input.manifest,
                &input.sha,
                // The SAME re-emission target set that drove the frontend
                // hand-off and the splice, threaded through — never re-derived.
                // Empty on the full-scan fallback, so `record` keeps its full-scan
                // behaviour.
                &input.targets_rel,
            ) {
                Ok(()) => log.ln("[scan] content-addressed facts recorded"),
                Err(err) if crate::cache::store::is_contention(&err) => return Err(err),
                Err(e) => log.ln(&format!("[scan] fact recording skipped: {e:#}")),
            }
        }
    }

    // Ingest-assembly ends here; the DB build dispatch below is the db-load
    // phase.
    let ingest_assembly = assembly_start.elapsed();
    let db_start = std::time::Instant::now();

    // `run_pipeline` runs from inside `<apg_root>/.trans` (both `cmd_scan` and
    // the hermetic test harness chdir there), so the previous/next artifact is
    // `<apg_root>/.trans/db.lbug` (SPEC §6).
    let apg_root = std::env::current_dir()
        .ok()
        .and_then(|cwd| cwd.parent().map(Path::to_path_buf));

    // A scan REPLACES `db.lbug`, so under the per-invocation session model it
    // is a write: it takes the blocking worktree lock for its previous-database
    // read and the whole rebuild, so a concurrent durable write runs whole
    // before the replacement starts (the acquire waits, never `EAGAIN`) and a
    // later reader, write, scan or merge waits for the rebuild. `cmd_scan`
    // already holds this lock across the scan and the acquire is reentrant
    // within the process; the hermetic harness, which calls the pipeline
    // directly, takes it here. The previous-database facts themselves are read
    // read-only.
    let _lock = apg_root
        .as_deref()
        .map(crate::artifacts::acquire_spec_lock)
        .transpose()?;

    // Crash recovery: a previous database carrying pending state — a dirty row
    // or a pending-removal identity, which
    // `artifacts::db::db_has_pending_state` answers from a fail-closed read-only
    // open — is ahead of the last durable state and must never seed the
    // `db.lbug`-reuse (splice-seed) fast path. The derived index — `db.lbug`
    // with its `.wal`/`.shm` sidecars, the one artifact — is discarded through
    // the ONE shared `discard_derived_index(".")` below and the full load
    // rebuilds it from the assembled graph (`apg/layers/**` + the scanned code)
    // rather than seeding the splice from a database ahead of the durable state.
    //
    // Equivalently, this verdict IS the `db.lbug`-reuse (splice-seed) fast path
    // being disabled: `force_full_load` short-circuits the `try_splice_build`
    // reuse branch below (which would otherwise seed the new DB from the
    // previous `db.lbug` via `input.reuse`) and the shared discard removes the
    // index plus its `.wal`/`.shm` sidecars, so no stale seed survives to poison
    // the rebuild.
    let pending_state = apg_root
        .as_deref()
        .is_some_and(crate::artifacts::db::db_has_pending_state);
    let force_full_load = pending_state;
    if pending_state {
        log.ln(
            "[load] database carries pending state (a database left pending by the retired save model) — discarding it and rebuilding db.lbug from apg/layers/**",
        );
        // cwd is `.trans`, so the derived index lives at ".".
        session::discard_derived_index(Path::new("."));
    }

    // ---- DB build dispatch --------------------------------------------------
    //
    // On the incremental path the previous `db.lbug` already holds every
    // unaffected row, so seed a copy of it, apply the delta as DML
    // (`splice`), and publish the database atomically instead of rebuilding
    // from scratch. The existing full load (remove + create_schema + copy_from)
    // stays the correctness reference and runs whenever the splice is ineligible
    // or fails mid-sequence. `input.reuse` is `Some`
    // exactly on the incremental path (it is `None` on every correctness
    // full-scan fallback), and `input.targets_rel`/`removed_fqns` are the SAME
    // sets that drove the frontend target hand-off.
    let splice_report = match (input, apg_root.as_deref()) {
        (Some(input), Some(apg_root)) if !force_full_load => {
            try_splice_build(&graph, input, apg_root, log)
        }
        _ => None,
    };
    if let Some(report) = splice_report {
        log.ln(&format!(
            "[load] splice: {} node(s) upserted, {} deleted, {} rel(s) re-inserted, {} unresolved GC'd, scan row refreshed: {}; full load skipped",
            report.nodes_upserted,
            report.nodes_deleted,
            report.edges_merged,
            report.unresolved_gc,
            report.scan_refreshed,
        ));
        // Publish (the publish narrows it to one artifact):
        // the target state flips ONE artifact — the database — atomically, so
        // the assembled full in-memory graph lands as `db.lbug` alone, with
        // no export argument left to carry.
    } else {
        // EVERY full-load branch of the incremental path must
        // load the FULL graph. `graph` is the target-only delta graph above, so
        // re-assemble the full graph from the buffered spool plus the
        // unchanged-file reuse plan — covering both causes: `try_splice_build`
        // declining (a guard refusal or a mid-sequence DML failure) and
        // `force_full_load` short-circuiting the splice entirely.
        let full_graph = if delta {
            log.ln(
                "[load] full-load fallback: re-assembling the full graph (buffered spool + unchanged-file reuse) — the delta graph is never loaded",
            );
            let plan = input
                .and_then(|i| i.reuse.as_ref())
                .expect("an incremental delta scan always carries a reuse plan");
            let holder = cache::FactStore::at(plan.store_root.clone()).load();
            let reuse = plan.reuse(&holder);
            let opts = ingest::IngestOptions {
                blacklist,
                language,
                config,
                base,
            };
            let (mut assembled, _) =
                ingest::ingest_with_reuse(delta_spool.iter().cloned(), &opts, Some(&reuse), None);
            // The ORDINARY cleanup: this is the full graph, not a delta-shaped
            // one, so none of the seed-universe pruning applies.
            cleanup(
                &mut assembled,
                &CleanupOptions {
                    user_excludes: path_excludes.to_vec(),
                    language: language.to_string(),
                    universe: BTreeSet::new(),
                },
            );
            Some(assembled)
        } else {
            None
        };
        let graph = full_graph.as_ref().unwrap_or(&graph);
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        log.ln("[load] writing parquet load files...");
        load::build_load_files(graph, &dir).unwrap();
        log.ln("[load] parquet files written");

        // cwd is `.trans`, so the derived index lives at "."; discard the index
        // and its sidecars (a leftover `db.lbug.wal` makes `Database::new`
        // panic) before rebuilding.
        session::discard_derived_index(Path::new("."));
        if std::path::Path::new("db.lbug").exists() {
            panic!(
                "db.lbug still exists (a previous run is still holding it?) — kill any stray apg/java processes and retry"
            );
        }
        log.ln("[load] Database::new...");
        let db = Database::new("db.lbug", db_config.unwrap_or_default()).unwrap();
        log.ln("[load] Database::new done");
        let conn = Connection::new(&db).unwrap();
        log.ln("[load] create_schema...");
        load::create_schema(&conn).unwrap();
        log.ln("[load] schema created");
        log.ln("[load] copy_from...");
        load::copy_from(&conn, &dir).unwrap();
        log.ln("[load] copy_from done");

        log.ln("[load] dropping db...");
        drop(conn);
        drop(db);
        log.ln("[load] db dropped");
        let _ = std::fs::remove_dir_all(&dir);
        log.ln("[load] temp dir removed");
    }
    Ok(timing::PipelineTimings {
        ingest_assembly,
        db_load: db_start.elapsed(),
    })
}

/// The DB-build dispatch: try to seed the working
/// `db.lbug` from the previous scan and apply the delta as DML, then
/// publish `db.lbug` atomically (`splice::publish`).
///
/// Returns the splice report on success; `None` on any ineligibility or
/// mid-sequence failure, in which case the caller runs the existing full load
/// (the correctness reference) and the previous `db.lbug` is left in place.
/// This function never panics: a failure is a logged fallback.
///
/// `graph` is the **target-only delta graph** (`ingest::ingest_delta`): the
/// re-emitted target files' units, the ingested `scan_meta`/authored/transient
/// rows, and the cross-cut rels whose far endpoint lives only in the seed. The
/// unaffected code stays in the seed `db.lbug` and lands only as splice DML.
/// `input` carries the same target/removed sets that drove the frontend
/// hand-off — the delete scope is never re-derived.
///
/// The seed is EQUIVALENCE-GUARDED: the delta/manifest are
/// shared across worktrees while `db.lbug` is local, so the splice is refused
/// unless this worktree's seed was built from the same tree content the shared
/// [`incremental::Prepared::recorded_content_key`] names — see
/// [`splice::seed_checked`]. A refusal is a full load (the correctness
/// reference), never a published DB that diverges from a rebuild.
pub fn try_splice_build(
    graph: &graph::Graph,
    input: &incremental::PipelineInput,
    apg_root: &Path,
    log: &mut Log,
) -> Option<splice::SpliceReport> {
    // Eligibility: the incremental path (a delta/manifest exists)
    // with a previous DB to seed from. A full-scan fallback must never splice —
    // it has no target/removed set and its graph is the full universe.
    input.reuse.as_ref()?;
    let db = splice::db_path(apg_root);
    if !db.exists() {
        log.ln("[load] splice: no previous db.lbug to seed from — full load");
        return None;
    }
    // The seed is a WHOLE-FILE copy, so a previous DB that was not
    // checkpointed/closed cleanly (a leftover WAL/SHM sidecar) could lose its
    // unflushed rows in the copy. Fall back to the full load rather than
    // publish an incomplete database (the checkpoint guard).
    for suffix in [".wal", ".shm"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", db.display()));
        if sidecar.exists() {
            log.ln(&format!(
                "[load] splice: previous db.lbug has a {suffix} sidecar (not cleanly closed) — full load"
            ));
            return None;
        }
    }
    // The delta refreshes the single Scan row; without the ingested scan_meta
    // there is nothing to write, so fall back rather than publish a bogus head.
    let Some(scan) = scan_row_from_graph(graph) else {
        log.ln("[load] splice: delta graph carries no Scan row — full load");
        return None;
    };
    // The delete scope is the FINAL target set (stage-1 ∪ the signature
    // cascade). The delta graph carries repo-relative identities now, so the
    // delete scope includes each target's repo-relative identity verbatim;
    // the absolute spelling is also included so a graph built from absolute
    // fixture paths still matches.
    let targets: BTreeSet<String> = input
        .targets_rel
        .iter()
        .flat_map(|rel| [rel.clone(), incremental::absolute(&input.scan_root, rel)])
        .collect();

    // The content key guards cross-worktree drift; the assembled authored
    // identity additionally requires the seed DB to represent the delta
    // graph's authored/transient rows (the splice writes none), so a
    // spec-only change-set is refused here and the full load runs. The captured
    // snapshot resolves an authored→code edge whose target lives only in the
    // seed, so a delta graph's digest equals `seed_authored_identity(previous)`
    // when the spec is unchanged.
    let assembled_authored =
        splice::assembled_authored_identity_with_previous(graph, input.previous.as_ref());
    let seeded = match splice::seed_checked(
        &db,
        input.recorded_content_key.as_deref(),
        &assembled_authored,
    ) {
        splice::SeedDecision::Seed(seeded) => seeded,
        splice::SeedDecision::FullLoad(reason) => {
            log.ln(&format!("[load] splice: {} — full load", reason.describe()));
            return None;
        }
    };

    let delta = splice::SpliceDelta {
        graph,
        targets: &targets,
        removed_fqns: &input.removed_fqns,
        scan,
    };
    // The delta's own new declarations can make an unresolved target named by
    // an UNCHANGED (seed-resident) file real: those seed edges are never
    // re-emitted, so the seeded copy would keep an unresolved edge into a
    // symbol that now exists unless it is flipped after the delta lands.
    let previous_scanned = input.previous.as_ref().map(|p| &p.scanned);
    let newly_real: BTreeSet<String> = graph
        .nodes
        .iter()
        .filter(|(fqn, node)| {
            matches!(
                node.kind,
                graph::NodeKind::Function | graph::NodeKind::Struct
            ) && node.status.as_deref().is_none_or(str::is_empty)
                && previous_scanned.is_none_or(|scanned| !scanned.contains(*fqn))
        })
        .map(|(fqn, _)| fqn.clone())
        .collect();
    let report = match seeded.apply(&delta) {
        Ok(report) => report,
        Err(e) => {
            // A mid-sequence failure leaves the seeded COPY partially mutated;
            // discard it and hand the caller to the full load. The previous DB
            // was only ever read, so it is untouched.
            log.ln(&format!(
                "[load] splice: delta application failed ({e:#}) — discarding seed, full load"
            ));
            let _ = seeded.discard();
            return None;
        }
    };
    if let Err(e) = seeded
        .conn()
        .and_then(|conn| splice::unresolved::resolve_delta_unresolved(&conn, &newly_real))
    {
        log.ln(&format!(
            "[load] splice: unresolved re-resolution failed ({e:#}) — discarding seed, full load"
        ));
        let _ = seeded.discard();
        return None;
    }

    match splice::publish(seeded) {
        Ok(()) => Some(report),
        Err(e) => {
            // A reported `publish` failure leaves the single published database
            // at its previous bytes, with no second target to roll back.
            log.ln(&format!(
                "[load] splice: publish failed ({e:#}) — falling back to the full load"
            ));
            None
        }
    }
}

/// The `ScanRow` the splice refreshes, read from the delta graph's single
/// `Scan` node (the ingested `scan_meta`). `None` when the graph carries no
/// scan_meta, which makes the splice ineligible.
pub(crate) fn scan_row_from_graph(graph: &graph::Graph) -> Option<splice::ScanRow> {
    let node = graph.nodes.get(schema::SCAN_HEAD)?;
    Some(splice::ScanRow {
        git_sha: node.git_sha.clone(),
        git_clean: node.git_clean,
        content_key: node.content_key.clone(),
        scanned_at: node.scanned_at.clone().unwrap_or_default(),
    })
}
