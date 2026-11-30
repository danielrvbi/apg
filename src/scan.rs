//! The `apg scan` orchestration: the scan temp dir, the merged scanner-record
//! stream, and the `cmd_scan` pipeline driver.
//!
//! Detection, the spawn loop, pre-ingest universe derivation, and the pipeline
//! dispatch all live here.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, IsTerminal};
use std::path::PathBuf;

use crate::frontends::{
    FrontendHandoff, STRUCTURAL_LANGUAGES, auto_detect_languages, available_languages,
    should_spawn_language, spawn_frontend_args, targets_for_language,
};
use crate::logging::{Log, emit_timing};
use crate::warm::{reuse_universe, warm_prepared, warm_universe};
use crate::{
    artifacts, cache, classify, cobol, delta, find_or_create_apg_root, git, graph, incremental,
    ingest, layers, progress, run_pipeline, schema, session, specs, timing, version_gate,
};

pub fn temp_dir() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("apg-load-{}-{nanos}", std::process::id()))
}

/// Build the scanner JSONL record stream from the frontend spools: a
/// `lang_switch` record before each language's records plus the leading
/// `scan_meta` control record. Borrows the spool paths (reopening each file)
/// so it can be run twice — once for the pre-ingest that computes
/// `ingest_tree`'s scanned code-FQN universe, then again for the real
/// pipeline.
pub fn scanner_records<'a>(
    spools: &'a [(String, PathBuf)],
    git_state: &'a git::GitState,
    modules: &[String],
) -> impl Iterator<Item = schema::Record> + 'a {
    let iterators = spools.iter().map(|(lang, spool)| {
        let lines = BufReader::new(std::fs::File::open(spool).unwrap()).lines();
        let records = lines.map(|x| {
            let line = x.expect("io error");
            serde_json::from_str::<schema::Record>(&line)
                .unwrap_or_else(|e| panic!("bad json {e}: {line}"))
        });
        Box::new(
            std::iter::once(schema::Record::LangSwitch {
                language: lang.clone(),
            })
            .chain(records),
        ) as Box<dyn Iterator<Item = schema::Record>>
    });
    let records = iterators.into_iter().flatten();
    std::iter::once(schema::Record::ScanMeta {
        git_sha: git_state.sha.clone(),
        git_clean: git_state.sha.as_ref().map(|_| git_state.clean),
        content_key: git_state.content_key.clone(),
        modules: canonical_modules(modules),
        scanned_at: git::now_iso8601(),
    })
    .chain(records)
}

/// The canonical recorded module-selection identity: the resolved `--module`
/// subtree roots deduplicated and sorted, so two equal selections compare equal
/// regardless of request order, joined by `\n`; empty for a whole-tree scan.
fn canonical_modules(modules: &[String]) -> String {
    let mut paths: Vec<&str> = modules.iter().map(String::as_str).collect();
    paths.sort_unstable();
    paths.dedup();
    paths.join("\n")
}

/// `apg scan [dir] [options] [blacklist...]`: run the scanner + ingestor
/// pipeline and write the derived `db.lbug` and `apg-frontend.log` into
/// the project's `.apg` directory. A repo may mix languages: auto-detection
/// (or `--language a,b`) runs every frontend present and merges their graphs
/// into one database. Opaque ids are namespaced per language
/// (`--id-prefix`), and a `lang_switch` record before each stream tells the
/// ingestor which language the following records came from (for code_type
/// classification and FQN rendering). A `scan_meta` control record leads the
/// whole stream with the git state the scan ran under (recorded as the DB's
/// `Scan` row).
pub(crate) fn cmd_scan(args: &[String]) -> anyhow::Result<()> {
    // Per-phase timing: `scan_start` is taken before any work so the
    // startup/overhead phase spans argument parsing onward.
    let scan_start = std::time::Instant::now();
    let mut timing = timing::TimingReport::new();
    let mut language_args: Vec<String> = Vec::new();
    let mut path_excludes: Vec<String> = Vec::new();
    let mut module_dirs: Vec<String> = Vec::new();
    let mut no_build_scripts = false;
    let mut no_progress = false;
    let mut force = false;
    let mut std_flag: Option<String> = None;
    let mut copy_paths: Vec<String> = Vec::new();
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--language" | "-l" => {
                i += 1;
                if i < args.len() {
                    for l in args[i].split(',') {
                        let l = l.trim();
                        if !l.is_empty() {
                            language_args.push(l.to_string());
                        }
                    }
                }
            }
            "--std" => {
                i += 1;
                if i < args.len() {
                    std_flag = Some(args[i].clone());
                }
            }
            "--copy-path" => {
                i += 1;
                if i < args.len() {
                    copy_paths.push(args[i].clone());
                }
            }
            "--exclude-path" => {
                i += 1;
                if i < args.len() {
                    path_excludes.push(args[i].clone());
                }
            }
            "--module" => {
                i += 1;
                if i < args.len() {
                    module_dirs.push(args[i].clone());
                }
            }
            "--no-build-scripts" => {
                no_build_scripts = true;
            }
            "--no-progress" => {
                no_progress = true;
            }
            "--force" => {
                force = true;
            }
            _ => positional.push(args[i].clone()),
        }
        i += 1;
    }

    let project_dir = if positional.is_empty() {
        std::env::current_dir()?
    } else {
        PathBuf::from(&positional[0])
    };
    let blacklist: Vec<String> = positional.get(1..).unwrap_or(&[]).to_vec();
    let project_dir = project_dir.canonicalize()?;
    // `--copy-path` dirs are resolved against the project so the frontend
    // always receives absolute paths.
    let copy_paths: Vec<String> = copy_paths
        .iter()
        .map(|d| project_dir.join(d).display().to_string())
        .collect();
    // `--module` values resolve against the canonical scan root, never the
    // process CWD: a relative value joins that root, an absolute value passes
    // through unchanged. A value naming a missing directory or a non-directory
    // fails here — before the version gate, the fact store, the `apg/.trans`
    // chdir and any frontend spawn — and a resolved directory is canonicalised
    // to its physical, `..`-free absolute form, so every frontend receives one
    // spelling and a `..` crossing a symlink selects the same subtree in all of
    // them (lexical normalisation would name a different, possibly absent,
    // path). The lexical path stays the fallback when an existing directory
    // cannot be canonicalised, so a working scan never regresses.
    let mut resolved_modules: Vec<String> = Vec::with_capacity(module_dirs.len());
    for requested in &module_dirs {
        let path = if PathBuf::from(requested).is_absolute() {
            PathBuf::from(requested)
        } else {
            project_dir.join(requested)
        };
        if !path.is_dir() {
            anyhow::bail!(
                "`--module {requested}` does not name a directory: {} is missing or not a directory",
                path.display()
            );
        }
        let path = path.canonicalize().unwrap_or(path);
        resolved_modules.push(path.display().to_string());
    }
    module_dirs = resolved_modules;

    // The checkout-independent identity base (`requirements.requirement.
    // repo-relative-file-identity`): the git toplevel, or the scan root when
    // the tree is not a git repository. Every scanner path is rendered
    // repo-relative against it, so `apg scan <repo>` and `apg scan
    // <repo>/subdir` mint the same File identity and two worktrees agree.
    let identity_base = git::repo_rel(&project_dir);

    // One gitignore oracle for the whole scan: the ingestor asks "is this path
    // ignored?" per record, and re-discovering the repository and re-reading
    // the index each time would dominate the run. Held for the rest of
    // `cmd_scan` so the three pre-ingest streams and the pipeline all consult
    // the one probe — bound to a NAMED guard, because `let _ =` would drop it
    // immediately and silently fall back to the per-call oracle.
    let _probe_guard = git::ScanProbeGuard::install(git::IgnoreProbe::new(&identity_base));

    // The git state this scan runs under (repo HEAD sha + tree cleanliness),
    // recorded as the scan_meta control record and the DB's Scan node so later
    // spec/plan/review mutations can refuse to run against a stale DB.
    let git_state = git::git_state(&project_dir);

    // R10 version gate: `apg scan` is a layout-touching op, so the repo must
    // carry a versioned layout — `apg init` is the layout entry/upgrade act
    // that writes the binary version into apg/config.json. A missing version
    // (pre-versioning layout) or a major/minor mismatch in either direction
    // blocks with upgrade guidance; the gate never warns. The gate runs
    // BEFORE find_or_create below so a refusal never leaves a stray,
    // unversioned layout behind.
    let gate_root =
        specs::find_apg_root(&project_dir).unwrap_or_else(|| project_dir.join(specs::LAYOUT));
    version_gate::require_layout_version(&gate_root, "re-run `apg scan`")?;

    // Resolve the committed `apg/` layout root, then run the pipeline from
    // inside its gitignored `.trans/` so db.lbug and apg-frontend.log land
    // there (the committed `apg/` data — config,
    // specs, notes — stays in the root).
    let apg_root = find_or_create_apg_root(&project_dir);
    // A scan replaces `db.lbug` (it unlinks and rebuilds it), so under the
    // per-invocation session model it is a write: it takes the blocking
    // worktree lock for its read-only previous-database read and the whole
    // rebuild, so an in-flight durable write's critical section (node files,
    // commit, projection) closes first and a later reader, write, scan or merge
    // waits for this rebuild. There is no live-session refusal — the blocking
    // lock queues the work instead of failing — and the previous database is
    // read through one read-only handle (`PreviousScan::capture`), released
    // before the replacement.
    //
    // The same extended lock is held across the whole rebuild: a
    // staleness-gated reader (plan verify, a mutation) takes the same flock, so
    // it waits for this scan instead of judging a half-rebuilt DB. Dropped when
    // this function returns (the fast path included).
    let _lock = artifacts::acquire_spec_lock(&apg_root)?;
    let trans_dir = apg_root.join(specs::TRANS);
    std::fs::create_dir_all(&trans_dir)?;
    std::env::set_current_dir(&trans_dir)?;

    let mut log = Log::new();
    log.ln(&format!("Project: {}", project_dir.display()));
    // Staleness of the pre-scan DB vs the tree (STALE/FRESH/N-A). The resolved
    // `--module` selection is threaded in so a requested set differing from the
    // recorded one prints STALE here, exactly as it forces the fast path below.
    log.ln(&git::staleness_line(
        &apg_root,
        &git_state,
        Some(module_dirs.as_slice()),
    ));

    // `--force` is a TRUE REBUILD: discard the derived index through the ONE
    // shared deletion mechanism, so the freshness fast path below cannot reuse
    // the old DB and the pipeline has no previous database to splice.
    // Run after the verdict above, which is therefore the honest pre-force
    // state, and before the fast-path probe. The shared fact store
    // (`<git-common-dir>/apg`, holding `facts.db` and the `facts.lock` writer
    // gate) lives outside `.trans` and is never removed here; `apg/layers/**`
    // and the scanned sources are never touched.
    if force {
        session::discard_derived_index(&trans_dir);
    }

    // The fast path (scan-freshness): when the pre-scan DB's recorded content
    // identity matches the tree exactly, the existing DB is reusable and every
    // language frontend is skipped — reuse the DB and return BEFORE any
    // frontend spawn or DB rebuild. The predicate is content identity (never
    // mtime) and is the same rule `is_stale`/`staleness_line` use, so the
    // printed verdict and the fast-path decision can never disagree. A stale
    // tree falls through to the full pipeline below, and a `--force` scan has
    // already discarded the DB, so the force override always rebuilds.
    if git::is_fresh_with_state(&apg_root, &git_state, Some(module_dirs.as_slice())) {
        log.ln(
            "[scan] fast-path: tree unchanged since the recorded scan — reusing db.lbug (frontends skipped)",
        );
        // The whole-tree fast path runs no frontend and
        // rebuilds nothing, so all the elapsed time is startup/overhead and the
        // frontend phase is reported `frontend-skipped` (with ingest-assembly
        // and db-load at zero, every phase key still present).
        timing.record(timing::Phase::Startup, scan_start.elapsed());
        timing.mark_frontend_skipped();
        emit_timing(&mut log, &timing);
        return Ok(());
    }

    let available = available_languages();
    if available.is_empty() {
        panic!(
            "No scanner frontends found. Install one via brew (e.g. `brew install antz29/apg/apg-go`), the curl installer (e.g. `install.sh go`), set APG_FRONTEND_DIR, or rebuild with the required toolchain."
        );
    }

    let mut languages: Vec<String> = if !language_args.is_empty() {
        for l in &language_args {
            if !available.iter().any(|a| a == l) {
                panic!(
                    "Language '{l}' is not available. Installed frontends: {}. Install it via brew (e.g. `brew install antz29/apg/apg-{l}`) or the curl installer (`install.sh {l}`).",
                    available.join(", ")
                );
            }
        }
        language_args
    } else {
        let detected = auto_detect_languages(&project_dir, &available);
        if detected.is_empty() {
            available.clone()
        } else {
            detected
        }
    };
    // The structural stream ids are selected whenever the bundled
    // `structfrontend` is installed: they are not extension-detectable (the
    // driver enumerates them), so neither `--language` nor auto-detection can
    // name them, and the selection must not drop them. Appended in canonical
    // order after the code languages.
    for lang in STRUCTURAL_LANGUAGES {
        if available.iter().any(|l| l == lang) && !languages.iter().any(|l| l == lang) {
            languages.push(lang.to_string());
        }
    }
    log.ln(&format!("Languages: {}", languages.join(", ")));

    // The COBOL dialect (`--std`, else `cobol.dialect` in apg/config.json, else
    // cobol85). A refused dialect fails the scan here, before any spawn.
    let cobol_dialect: Option<&str> = if languages.iter().any(|l| l == "cobol") {
        let config_text = std::fs::read_to_string(project_dir.join("apg/config.json")).ok();
        Some(cobol::effective_dialect(
            std_flag.as_deref(),
            config_text.as_deref(),
        )?)
    } else {
        None
    };
    let cobol_args = cobol_dialect
        .map(|d| cobol::frontend_args(d, &copy_paths))
        .unwrap_or_default();

    if !blacklist.is_empty() {
        log.ln(&format!("Blacklist: {:?}", blacklist));
    }
    if !path_excludes.is_empty() {
        log.ln(&format!("Path excludes: {:?}", path_excludes));
    }

    let config = classify::ApgConfig::load(&project_dir);

    // The scan config identity shared by the warm-cache probe and the
    // incremental preparation: the exact languages/excludes/modules this scan runs with,
    // plus the classification-config identity (`apg/config.json`) — the
    // ingestor folds that config into every record's `code_type`, so a config
    // change must invalidate the incremental splice and force a full load.
    let scan_config = cache::ScanConfigKey {
        languages: languages.clone(),
        excludes: path_excludes.clone(),
        modules: module_dirs.clone(),
        classification: cache::classification_digest(config.as_ref()),
        cobol_dialect: cobol_dialect.map(str::to_string),
    };

    // The shared fact store's writer gate: a scan that finds another process
    // writing it waits the bounded budget and then fails, naming the contention,
    // before any frontend runs. The gate is released as soon as this probe's open
    // returns — it is never held across a frontend. A genuinely unavailable store
    // (not a git repository, unreadable) keeps the ordinary full-scan fallback.
    // The resolved store is kept: the scan's intent row (just below) and the
    // post-record collector need it.
    let store = match cache::FactStore::resolve(&apg_root) {
        Ok(store) => Some(store),
        Err(err) if cache::store::is_contention(&err) => return Err(err),
        Err(_) => None,
    };

    // The scan's intent row, written and committed BEFORE the first store read
    // that decides reuse: a concurrently running collector roots every unit this
    // scan writes until the intent is cleared, so it can never reap the facts of
    // a scan whose own manifest is not committed yet. It is keyed by the same
    // checkout identity the scan's refs/scan rows use [`cache::worktree_id`]. A
    // `--force` (or blacklisted) scan skips reuse but still records a cold
    // baseline, so it takes the intent too. Its own transaction, committed at
    // once; a non-git / unavailable store writes nothing.
    let worktree = cache::worktree_id(&project_dir);
    if let Some(store) = store.as_ref()
        && let Err(err) = store
            .put_intent(worktree, cache::gc::unix_now())
            .and_then(|()| store.save_index())
    {
        if cache::store::is_contention(&err) {
            return Err(err);
        }
        log.ln(&format!("[scan] scan intent unavailable: {err:#}"));
    }

    // Incremental preparation: the content manifest,
    // git delta + correctness fallbacks, impact target set, and the fact-reuse
    // candidates. `full_scan: Some(reason)` falls through to the full pipeline
    // (the correctness reference). The target set drives the frontend
    // `--targets` hand-off and the fact splice in `run_pipeline`.
    //
    // Warm-cache seed: when the shared store already holds a
    // COMPLETE recorded scan for exactly this HEAD, prepare from the recorded
    // manifest and assemble from its re-based facts — no `Manifest::build`, so
    // no full-tree walk, and zero frontends. The ordinary `prepare` runs only
    // when the warm probe misses. A blacklist is never folded into the cache
    // key, so a blacklisted scan falls back to the ordinary path (never a warm
    // reuse of facts recorded under a different FQN filter). A `--force` scan
    // gates the probe off outright: the store is never consulted for the reuse
    // decision (the ordinary `prepare` still resolves it to record a baseline).
    let warm = if blacklist.is_empty() && !force {
        warm_prepared(&project_dir, &apg_root, &git_state, &scan_config)
    } else {
        None
    };
    let warm_complete = warm.is_some();
    let mut incremental =
        warm.unwrap_or_else(|| incremental::prepare(&project_dir, &apg_root, &scan_config, force));
    // Capture the previous database's snapshot once, past the fast-path return
    // and inside the blocking worktree lock: the read-only handle `capture`
    // opens is released before it returns, so the rebuild below can replace
    // `db.lbug` uncontended and no consumer holds a second handle on it.
    incremental.previous = crate::artifacts::PreviousScan::capture(&apg_root);
    let mut handoff = FrontendHandoff::default();
    let mut reuse_plan: Option<incremental::ReusePlan> = None;
    if let Some(reason) = &incremental.full_scan {
        log.ln(&format!("[scan] {}", reason.describe()));
        // Carry the pinned cache hand-off on the FULL-scan
        // path too, so each frontend's full-scan native-artifact seeding (the
        // Java class surface) is reachable through the CLI.
        // `targets_enabled` stays FALSE — a full scan emits everything and must
        // carry NO `--targets`. The hand-off value is the
        // checkout's per-worktree toolchain cache root
        // (`<checkout>/apg/.trans/cache`), never the shared fact-store root. A
        // tree outside a git repository has no `apg/` root to resolve against
        // (`FullScanReason::NotAGitRepo`), so the hand-off stays unset — never
        // a fabricated or defaulted cache path.
        if !matches!(reason, delta::FullScanReason::NotAGitRepo) {
            handoff.cache_dir = Some(cache::cache_root(&apg_root));
        }
    } else if warm_complete {
        log.ln(&format!(
            "[scan] warm cache: recorded scan at HEAD — assembling {} file(s) from re-based facts (frontends skipped)",
            incremental.reuse_candidates.len(),
        ));
        // No `--targets`: nothing is re-emitted; the per-file units are spliced
        // from the store and their languages' scaffolding is replayed from the
        // store's `skipped_langs` set.
        handoff.cache_dir = Some(cache::cache_root(&apg_root));
        reuse_plan = Some(incremental::ReusePlan {
            store_root: incremental.store_root.clone(),
            cache_key: incremental.cache_key.clone(),
            files: incremental
                .reuse_candidates
                .iter()
                .map(|f| (f.rel.clone(), f.lang.clone(), f.oid.clone()))
                .collect(),
            reader_root: project_dir.to_string_lossy().into_owned(),
            // Every language is reconstructible from the store; the final set is
            // refilled after the (zero-spawn) loop from the same full cache.
            skipped_langs: languages.iter().cloned().collect(),
        });
    } else {
        log.ln(&format!(
            "[scan] incremental: {} target file(s), {} reusable file(s)",
            incremental.targets_rel.len(),
            incremental.reuse_candidates.len(),
        ));
        // The pinned target-set hand-off contract: `--targets` and
        // `--cache-dir` on every language's argv. The target files live in the
        // scan's own temp dir (removed with it).
        handoff.targets_enabled = true;
        handoff.cache_dir = Some(cache::cache_root(&apg_root));
        reuse_plan = Some(incremental::ReusePlan {
            store_root: incremental.store_root.clone(),
            cache_key: incremental.cache_key.clone(),
            files: incremental
                .reuse_candidates
                .iter()
                .map(|f| (f.rel.clone(), f.lang.clone(), f.oid.clone()))
                .collect(),
            reader_root: project_dir.to_string_lossy().into_owned(),
            // Filled from the FINAL target set after the spawn loop.
            skipped_langs: BTreeSet::new(),
        });
    }

    // Each frontend's stderr (progress + compiler diagnostics) is spooled to a
    // per-language temp file, then folded into the log file. On a non-zero
    // exit the tail is also reported to the terminal (SPEC 0.9.1 R1).
    log.ln("Frontend progress -> apg-frontend.log");

    // Startup/overhead ends where the frontend work begins:
    // argument parsing, git state, the version gate, layout discovery, and the
    // incremental preparation all fall in this phase.
    timing.record(timing::Phase::Startup, scan_start.elapsed());
    let frontend_start = std::time::Instant::now();

    // Drain each frontend's stdout to a temp file (spooled to disk, never
    // buffered in memory), then ingest the merged streams. Running them
    // sequentially avoids pipe-backpressure deadlock and matches the old
    // single-frontend behavior. A failing frontend is reported and skipped, not
    // fatal: the remaining languages still produce a graph, and a non-zero exit
    // is aggregated at the end of the run.
    let tmp = temp_dir();
    std::fs::create_dir_all(&tmp).unwrap();
    let multi = languages.len() > 1;
    let mut spools: Vec<(String, PathBuf)> = Vec::new();
    let mut failed: Vec<String> = Vec::new();

    // Stage 1: the changed files ∪ overload peers (the stage-1 target set).
    // The signature early-cutoff is applied AFTER this pass:
    // the stage-1 stream yields the changed files' new exported signatures, and
    // only a genuine signature change pulls the reverse-dependency closure into
    // stage 2. A body-only change ends after stage 1, so its dependents are
    // reused.
    let full_scan_path = incremental.full_scan.is_some();
    let mut phase = 1u32;
    let mut targets_rel = incremental.targets_rel.clone();
    // Every sql spawn lists the manifest's whole tracked .sql/.sqlproj set, so
    // a gitignored .sql is never emitted.
    let sql_targets =
        crate::frontends::sql_stream_targets(incremental.manifest.entries.keys(), &project_dir);
    loop {
        // The scan as a whole has work to re-emit (the PARTIAL case). When it
        // does not, every frontend runs unfiltered instead of skipping
        // (see `should_spawn_language`).
        let any_targets = !targets_rel.is_empty();
        for lang in &languages {
            let targets = targets_for_language(&targets_rel, &project_dir, lang);
            // The per-language spawn skip: on the
            // incremental path an unchanged language (empty target set while
            // the scan has other changed languages) has its frontend process
            // skipped entirely; its per-file facts arrive via the
            // cached-fact reuse path. On a full scan every language spawns. A
            // stage-2 language whose only targets are its stage-1 ones still
            // has them in the final (stage-1 ∪ cascade) set, so it re-runs and
            // replaces its spool; only a language with no targets at all is
            // skipped here.
            if !should_spawn_language(
                full_scan_path,
                targets.is_empty(),
                any_targets,
                warm_complete,
            ) {
                if phase == 1 {
                    if warm_complete {
                        log.ln(&format!(
                            "[scan] {lang}: recorded scan at HEAD — frontend skipped (warm cache)"
                        ));
                    } else {
                        log.ln(&format!(
                            "[scan] {lang}: no changed targets — frontend skipped (facts reused)"
                        ));
                    }
                }
                continue;
            }
            match spawn_frontend_args(
                lang,
                &project_dir,
                &module_dirs,
                &path_excludes,
                no_build_scripts,
                multi,
                &handoff,
                &tmp,
                if lang == "sql" {
                    &sql_targets
                } else {
                    &targets
                },
                phase,
                &cobol_args,
                &mut log,
            )? {
                Some(spool) => {
                    // A stage-2 re-run replaces the language's stage-1 spool, so
                    // each language contributes exactly one stream (no duplicate
                    // emission / FQN collision).
                    spools.retain(|(l, _)| l != lang);
                    spools.push((lang.clone(), spool));
                }
                None => failed.push(lang.clone()),
            }
        }
        if phase == 2 || incremental.full_scan.is_some() {
            break;
        }
        // Apply the signature early-cutoff using the stage-1 stream.
        let extra = {
            let phase1_lang = if languages.len() == 1 {
                languages[0].clone()
            } else {
                languages.join(",")
            };
            let (phase1_graph, _) = ingest::ingest(
                scanner_records(&spools[..], &git_state, &module_dirs),
                &ingest::IngestOptions {
                    blacklist: &blacklist,
                    language: &phase1_lang,
                    config: config.as_ref(),
                    base: Some(&identity_base),
                },
                None,
            );
            incremental::extra_cascade_targets(
                &incremental.store_root,
                &project_dir,
                &phase1_graph,
                &targets_rel,
            )
        };
        if extra.is_empty() {
            break;
        }
        log.ln(&format!(
            "[scan] signature change cascades to {} dependent file(s)",
            extra.len()
        ));
        targets_rel.extend(extra);
        let whole_sql = crate::frontends::whole_language_targets(
            &targets_rel,
            incremental.manifest.entries.keys(),
        );
        targets_rel.extend(whole_sql);
        // Stage 2 re-spawns the languages that gained targets over the UNION
        // (stage-1 ∪ cascade), with the spools accumulated above: a language
        // that gained targets is dropped and re-spawned so its stream covers
        // the union exactly once.
        phase = 2;
    }
    // The frontend phase covers the whole spawn loop — both the stage-1 pass
    // and any signature-cascade stage-2 re-runs.
    timing.record(timing::Phase::Frontend, frontend_start.elapsed());
    // The final re-emission target set (stage 1 ∪ the signature cascade).
    let targets_rel = targets_rel;
    // Rebuild the reuse plan against the FULL target set, so a cascaded
    // dependent is re-emitted rather than reused from stale facts.
    if incremental.full_scan.is_none() {
        let files: Vec<(String, String, String)> = incremental
            .reuse_candidates
            .iter()
            .filter(|f| !targets_rel.contains(&f.rel))
            .map(|f| (f.rel.clone(), f.lang.clone(), f.oid.clone()))
            .collect();
        // The languages whose frontend was skipped this scan: every language
        // with reused facts that has NO file in the final target set. Derived
        // from the SAME final target set that drives the spawn skip and the DB
        // splice, so the scaffolding replay and the spawn skip can never
        // disagree; a language with any target is spawned and emits its own
        // (fresh) scaffolding.
        //
        // Warm-cache completeness: every configured language
        // was skipped, so EVERY language's scaffolding must be replayed from the
        // store — the empty-target-set case below.
        let skipped_langs: BTreeSet<String> = if warm_complete {
            languages.iter().cloned().collect()
        } else if targets_rel.is_empty() {
            BTreeSet::new()
        } else {
            let with_targets: BTreeSet<&str> = targets_rel
                .iter()
                .map(|rel| incremental::language_of(rel))
                .collect();
            files
                .iter()
                .map(|(_, lang, _)| lang)
                .filter(|lang| !with_targets.contains(lang.as_str()))
                .cloned()
                .collect()
        };
        reuse_plan = Some(incremental::ReusePlan {
            store_root: incremental.store_root.clone(),
            cache_key: incremental.cache_key.clone(),
            files,
            reader_root: project_dir.to_string_lossy().into_owned(),
            skipped_langs,
        });
    }

    // Merge the streams into one record iterator, with a `lang_switch` record
    // before each language's records so the ingestor classifies and renders
    // each under the right language. A `scan_meta` control record (the git
    // state this scan ran under) leads the whole stream; the ingestor turns it
    // into the DB's `Scan` row.
    //
    // The scanner stream is built by a helper (borrowing the spool paths) so
    // it can be read twice: once for a pre-ingest that computes the scanned
    // code-FQN universe (the honest renderer reuse for `ingest_tree`'s
    // `implemented-by` validation), and once for the real pipeline.
    // Ingest-assembly starts at the pre-ingest/universe work
    // below and continues through `run_pipeline`'s own ingestion; the DB build
    // after that in `run_pipeline` is the db-load phase.
    let assembly_start = std::time::Instant::now();

    let records = scanner_records(&spools, &git_state, &module_dirs);

    // Cleanup span validation is per-language: keep the single-language value,
    // and disable it (by joining) for mixed scans where the check cannot be
    // attributed per node.
    let cleanup_language = if languages.len() == 1 {
        languages[0].clone()
    } else {
        languages.join(",")
    };

    // Pre-ingest the scanner stream to compute the scanned code-FQN universe
    // `ingest_tree` validates `implemented-by` refs against (real → real).
    //
    // FULL-UNIVERSE SEAM: on the incremental path the spool
    // holds only the re-emitted target facts, so a language skipped/emission-
    // filtered this scan would vanish from the universe and `validate_code_refs`
    // would falsely bail `spec drift`. Derive the FULL universe instead from the
    // previous database's captured scanned universe (the sole full code-identity
    // source) MINUS the delta's removed FQNs UNION the delta's emitted real code
    // FQNs — never the target-only spool. On a full scan the full spool IS the
    // universe.
    //
    // Warm-cache path: the spool is EMPTY (zero frontends) and
    // a fresh worktree has no local database, so derive the universe from the
    // shared store's re-based facts + module scaffolding — exactly the nodes the
    // warm assembly produces.
    let scanned_code: BTreeSet<String> = if warm_complete {
        let warm_langs: BTreeSet<String> = languages.iter().cloned().collect();
        warm_universe(
            &incremental.store_root,
            &incremental.cache_key,
            &incremental.manifest,
            &warm_langs,
        )
    } else if incremental.full_scan.is_some() {
        let (pre, _) = ingest::ingest(
            scanner_records(&spools, &git_state, &module_dirs),
            &ingest::IngestOptions {
                blacklist: &blacklist,
                language: &cleanup_language,
                config: config.as_ref(),
                base: Some(&identity_base),
            },
            None,
        );
        pre.nodes
            .iter()
            .filter(|(_, n)| {
                matches!(
                    n.kind,
                    graph::NodeKind::Module
                        | graph::NodeKind::Struct
                        | graph::NodeKind::Function
                        | graph::NodeKind::File
                ) && n.status.is_none()
            })
            .map(|(f, _)| f.clone())
            .collect()
    } else {
        // The delta's emitted real code FQNs: pre-ingest the target-only spool
        // to discover exactly which FQNs this scan's frontends produced.
        let (emitted, _) = ingest::ingest(
            scanner_records(&spools, &git_state, &module_dirs),
            &ingest::IngestOptions {
                blacklist: &blacklist,
                language: &cleanup_language,
                config: config.as_ref(),
                base: Some(&identity_base),
            },
            None,
        );
        let emitted_fqns: BTreeSet<String> = emitted
            .nodes
            .iter()
            .filter(|(_, n)| {
                matches!(
                    n.kind,
                    graph::NodeKind::Module
                        | graph::NodeKind::Struct
                        | graph::NodeKind::Function
                        | graph::NodeKind::File
                ) && n.status.is_none()
            })
            .map(|(f, _)| f.clone())
            .collect();
        let mut universe = incremental::full_universe(&incremental, &emitted_fqns);
        // The reused files' facts are spliced from the shared store, not
        // re-emitted, so they contribute no spool FQNs. This checkout's previous
        // database can lag the shared store (another worktree scanned ahead), so
        // union in the reused units' own code FQNs — otherwise a reused file
        // newer than the local database would drop out of the universe and
        // falsely trip `spec drift`.
        // Skipped when the local seed matches the store and every reused unit is
        // already in the local database (the one-file rescan's O(files) decode).
        // The index is loaded only once the keys match; an empty (or unreadable)
        // index makes every reused file count as having a recorded unit, so each
        // one is checked against `previous.scanned` and the union runs only if
        // some reused file is missing from the local database.
        let store = std::cell::OnceCell::new();
        if let Some(plan) = &reuse_plan
            && incremental::reuse_universe_needed(
                incremental.previous.as_ref(),
                incremental
                    .previous
                    .as_ref()
                    .and_then(|p| p.content_key.as_deref()),
                incremental.recorded_content_key.as_deref(),
                &plan.files,
                |lang, rel, oid| {
                    let store: &cache::FactStore =
                        store.get_or_init(|| cache::FactStore::at(plan.store_root.clone()).load());
                    store.is_empty() || store.has_unit(lang, rel, oid, &plan.cache_key)
                },
            )
        {
            universe.extend(reuse_universe(
                &plan.store_root,
                &plan.cache_key,
                &plan.files,
                &plan.skipped_langs,
            ));
        }
        universe
    };

    // The whole-tree prune of `global.constraint.feedback-follows-its-target`:
    // a Feedback dies with its target, but only a scan that saw the WHOLE tree
    // can call a target departed. The gate is whole-tree alone — `full_scan` is
    // deliberately not consulted, so a delta, a `--force` scan and every
    // full-scan fallback prune alike from `incremental.departed_fqns` (never the
    // shared `removed_fqns`), while any `--module`/`--exclude-path`/blacklist
    // restriction prunes nothing. The scan root must also BE the identity base
    // (the git toplevel, or the scan root outside a repo), so a departed FQN is
    // a real departure and not a path-identity mismatch.
    let whole_tree = module_dirs.is_empty()
        && path_excludes.is_empty()
        && blacklist.is_empty()
        && std::fs::canonicalize(&project_dir)
            .is_ok_and(|root| root == crate::git::repo_rel(&project_dir));
    let mut pruned_feedback = 0usize;
    for file in specs::plan_files(&apg_root)
        .into_iter()
        .chain(specs::trans_mirror_files(&apg_root))
    {
        let records = specs::read_jsonl(&file).unwrap_or_else(|e| panic!("{e:#}"));
        let (kept, removed) = crate::review_cmd::prune_feedback_for_departed_targets(
            &records,
            &incremental.departed_fqns,
            whole_tree,
        );
        if removed > 0 {
            specs::write_jsonl(&file, &kept)?;
            pruned_feedback += removed;
        }
    }
    if pruned_feedback > 0 {
        log.ln(&format!(
            "[scan] pruned {pruned_feedback} feedback record(s) whose target departed the scan"
        ));
    }

    // Read the transient legs (`.trans/plans/*.jsonl` — the per-branch plan
    // store — plus the five `.trans/<tier>/*.jsonl` feedback mirrors, SPEC
    // §5: feedback sits in the tier dir of its attached node, both halves of
    // the relationship in `.trans`) into both the planned-FQN universe
    // `ingest_tree` uses (planned → pending) and the records the pipeline
    // chains after code.
    let transient_files = specs::plan_files(&apg_root)
        .into_iter()
        .chain(specs::trans_mirror_files(&apg_root))
        .collect::<Vec<_>>();
    let mut transient_records: Vec<schema::Record> = Vec::new();
    let mut planned: BTreeSet<String> = BTreeSet::new();
    for f in &transient_files {
        for r in specs::read_jsonl(f).unwrap_or_else(|e| panic!("{e:#}")) {
            if let schema::Record::PlannedNode { fqn, .. } = &r {
                planned.insert(fqn.clone());
            }
            transient_records.push(r);
        }
    }

    // Ingest the durable `apg/layers/` tree into the new-model records,
    // validating pairing / code-refs / constraints (R14/R16) against the
    // scanned graph and the planned-node universe.
    let layers_records = layers::ingest_tree(&apg_root, &scanned_code, &planned)?;

    if !layers_records.is_empty() || !transient_records.is_empty() {
        log.ln(&format!(
            "Layer tree + transient inputs: {} layer-node records, {} transient records",
            layers_records.len(),
            transient_records.len(),
        ));
    }

    let records = records.chain(layers_records).chain(transient_records);

    // The pipeline input: the store to splice cached facts from and to
    // record the completed scan back into THIS worktree's store rows. The store
    // is ALWAYS recorded (a full scan records the cold baseline the next scan
    // diffs against); only `reuse` is `None` on the full path.
    let pipeline_input = if incremental.store_root.as_os_str().is_empty() {
        None
    } else {
        Some(incremental::PipelineInput {
            store_root: Some(incremental.store_root.clone()),
            cache_key: incremental.cache_key.clone(),
            scan_root: project_dir.clone(),
            manifest: incremental.manifest.clone(),
            sha: git_state.sha.clone().unwrap_or_default(),
            reuse: reuse_plan.clone(),
            warm: warm_complete,
            previous: incremental.previous,
            // The splice's delete scope and subtraction set are the SAME
            // state that drove the frontend target hand-off: the FINAL
            // target set (stage-1 ∪ the signature cascade) and the delta's
            // removed FQNs. Threaded, never re-derived.
            targets_rel: targets_rel.clone(),
            removed_fqns: incremental.removed_fqns.clone(),
            // The shared recorded content identity the delta was derived from,
            // captured before the completed scan replaced THIS worktree's store
            // scan row — the splice's equivalence guard.
            recorded_content_key: incremental.recorded_content_key.clone(),
        })
    };

    timing.add(timing::Phase::IngestAssembly, assembly_start.elapsed());
    // The live progress stream belongs to the tree-scanning
    // path, so the emitter exists only past the fast-path return above —
    // a fresh tree admits no node and prints no start line or summary. It
    // writes to stderr alone (never `apg-frontend.log`), gated on stderr being
    // a terminal and the run carrying no `--no-progress`.
    let gate = std::io::stderr().is_terminal() && !no_progress;
    let mut stderr = std::io::stderr();
    let mut progress = progress::Progress::new(gate, &mut stderr);
    progress.start();
    let pipeline_timings = run_pipeline(
        records,
        &blacklist,
        &path_excludes,
        &cleanup_language,
        config.as_ref(),
        pipeline_input.as_ref(),
        Some(&identity_base),
        &mut log,
        Some(&mut progress),
    )?;
    // The record commit returned inside `run_pipeline`: clear the intent in its
    // own transaction, then run the collector in the collector's own — never
    // inside the record transaction. Both are best-effort cache hygiene: a
    // failure leaves the intent to its grace period and never fails the scan.
    // Clearing before the frontend-failure bail below is right because a partial
    // graph is still recorded.
    if let Some(store) = store.as_ref() {
        if let Err(err) = store
            .remove_intent(worktree)
            .and_then(|()| store.save_index())
        {
            log.ln(&format!("[scan] scan intent clear skipped: {err:#}"));
        }
        if let Err(err) = cache::gc::collect(
            &store.root,
            cache::gc::unix_now(),
            cache::gc::INTENT_GRACE_SECS,
        ) {
            log.ln(&format!("[scan] fact collection skipped: {err:#}"));
        }
    }
    progress.summary();
    timing.add(
        timing::Phase::IngestAssembly,
        pipeline_timings.ingest_assembly,
    );
    timing.record(timing::Phase::DbLoad, pipeline_timings.db_load);
    let _ = std::fs::remove_dir_all(&tmp);
    log.ln("[scan] spool temp dir removed");
    // The per-phase report is first-class scan output: it is
    // emitted on every non-panicking path, including a partial graph after a
    // frontend failure.
    emit_timing(&mut log, &timing);
    if !failed.is_empty() {
        anyhow::bail!(
            "{} frontend(s) failed to scan (partial graph written): {}",
            failed.len(),
            failed.join(", ")
        );
    }
    Ok(())
}
