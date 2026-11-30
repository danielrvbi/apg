//! Two-pass ingestion of unified-schema records into a [`Graph`], including the
//! canonical FQN renderer (SPEC §4).
//!
//! Pass 1 buffers node records and renders canonical FQNs (module
//! `<language-id>.<module-identity>` — the frontend emits the identity verbatim
//! and the ingestor roots it under the `lang_switch` id — struct
//! `parent.name`, function `parent.name` / `parent.name(T1,T2)`, Go
//! `init` → `parent.init#<file-basename>`), building both `id → FQN` and
//! `FQN → Node` maps. Pass 2 resolves edge endpoints against those maps.
//!
//! The renderer fails loudly (panics) on any residual FQN collision between two
//! declarations of the same kind rather than silently overwriting. Cross-kind
//! collisions (a legal JVM package/type sharing a name, or a class in a
//! shadowed package colliding with a method of the shadowing class) resolve by
//! precedence: struct > module, struct > function.
//!
//! The cohesive groups live in submodules — identity rendering ([`identity`]),
//! the scan-hygiene predicate ([`blacklist`]), function FQN rendering
//! ([`render`]), and the edge codec/validators ([`edges`]) — all re-exported
//! here so `crate::ingest::<name>` keeps resolving. The FQN-bearing core
//! (`ingest_records`, `claim`, and the machinery they call) stays in this
//! module, so `rust.apg.ingest.ingest_records` / `rust.apg.ingest.claim` keep
//! exactly their FQNs.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};

use crate::artifacts::PreviousScan;
use crate::classify::{ApgConfig, classify_code_type};
use crate::graph::{Graph, Location, Node, NodeKind};
use crate::progress::Progress;
use crate::schema::{Record, SCAN_HEAD};

pub mod blacklist;
pub mod edges;
pub mod identity;
pub mod render;

pub use identity::*;

pub(crate) use blacklist::is_blacklisted;
pub(crate) use edges::{EdgeReader, filter_edges, kind_is, valid_contains_pair, write_edge};
#[cfg(test)]
pub(crate) use identity::root_edge_endpoint;
pub(crate) use identity::{root_module_endpoint, root_stream_edge_endpoint, rooted_scope};
pub(crate) use render::{FuncDecl, render_function_fqns};

pub struct IngestOptions<'a> {
    pub blacklist: &'a [String],
    pub language: &'a str,
    pub config: Option<&'a ApgConfig>,
    /// The checkout-independent identity base: the git toplevel (or the scan
    /// root when the scanned tree is not a git repository). Every scanner path
    /// is rendered repo-relative against it. `None` (the pure in-memory callers)
    /// is the pass-through sentinel — paths are rendered verbatim.
    pub base: Option<&'a Path>,
}

/// Reuse/splice inputs for an incremental assembly: the
/// cached facts for files whose bytes AND resolution inputs are unchanged,
/// projected onto the current worktree. The target-only re-emitted spool is
/// ingested normally, then the cached units are spliced in.
pub struct Reuse<'a> {
    /// The store the cached units live in (already loaded).
    pub store: &'a crate::cache::FactStore,
    /// The cache key the units were stored under.
    pub cache_key: &'a crate::cache::CacheKey,
    /// Relative path (`/`-separated) -> `(lang, blob OID)` for units to reuse.
    pub files: Vec<(String, String, String)>,
    /// The scan root the cached units are re-based onto (absolute).
    pub reader_root: String,
    /// The languages whose frontend was **skipped entirely** this scan (an
    /// empty target set on a partial/incremental scan). Their global module
    /// scaffolding — the pure-intermediate modules and `Module -> Module`
    /// hierarchy that no per-file fact unit carries — is replayed from the store
    /// so the assembled graph — and, with it, the database rows it lands in —
    /// matches a full rebuild.
    pub skipped_langs: BTreeSet<String>,
}

pub struct IngestReport {
    /// Number of records skipped due to blacklist filtering.
    pub skipped: u64,
    /// Number of module records dropped because a struct/function with the same
    /// FQN claimed that name (Java permits a package and a type to share a
    /// name; flat FQN space can't hold both, so the type wins).
    pub shadowed_modules: u64,
    /// Number of function records dropped because a struct with the same FQN
    /// claimed that name first (a class in a shadowed package can render the
    /// same FQN as a method of the class that shadowed it).
    pub shadowed_functions: u64,
}

/// `None` for empty strings, so spec/plan node fields that are absent stay
/// absent in the DB (queryable with `IS NULL`) instead of storing `""`.
fn opt(s: String) -> Option<String> {
    if s.is_empty() { None } else { Some(s) }
}

/// A spec/plan node carries no location, category, or code_type (SPEC R1).
fn spec_node(kind: NodeKind) -> Node {
    Node {
        kind,
        code_type: String::new(),
        ..Node::default()
    }
}

/// Claims `fqn` for the declaration from `source`, panicking if a declaration
/// from a different source already rendered the same FQN — the panic names both
/// source paths. A repeat from the same source is one declaration streamed
/// twice and is admitted once. `seen` records the claiming source path and kind
/// so the caller can resolve cross-kind collisions (type wins over
/// module/function).
fn claim(seen: &mut HashMap<String, (String, NodeKind)>, source: &str, fqn: &str, kind: NodeKind) {
    if let Some((prev, _)) = seen.get(fqn) {
        if prev != source {
            panic!("FQN collision: `{fqn}` claimed by both `{prev}` and `{source}`");
        }
    } else {
        seen.insert(fqn.to_string(), (source.to_string(), kind));
    }
}

/// Admits `node` at `fqn`, streaming one progress symbol when a code kind is
/// admitted ([`Progress::node`] is silent for every other kind). The early
/// returns below admit nothing and so emit nothing.
///
/// A planned placeholder and a scanned declaration at the same FQN converge on
/// the declaration for all four Implementation kinds — Module, File, Struct and
/// Function: the FQN is kept, `status: planned` is cleared, and the node carries
/// the declaration's own kind and location (a Module is location-less, SPEC §4).
/// The admission order does not change that: a declaration admitted after a
/// placeholder replaces it, and a placeholder admitted after a declaration is
/// dropped.
///
/// A repeated location-bearing identity from the same source path is one
/// declaration streamed twice (a frontend re-emission or a replayed roster):
/// the first admission stands. Two different source paths rendering one
/// identity is a real collision, reported with both paths.
fn insert_node(graph: &mut Graph, fqn: String, node: Node, progress: Option<&mut Progress<'_>>) {
    let source = |node: &Node| {
        node.location.as_ref().map_or_else(
            || "<no source>".to_string(),
            |location| location.path.display().to_string(),
        )
    };
    // A real declaration replaces an unresolved-target placeholder (which lives
    // only in `graph.nodes`, not in `seen`), never the other way around.
    match graph.nodes.get(&fqn) {
        None => {}
        Some(existing) if existing.kind == NodeKind::UnresolvedTarget => {}
        // Scanner-replace (GraphModel-SPEC.md / PlanExecution-SPEC.md): a
        // present (scanned) node at an FQN a `planned` node holds supersedes
        // the planned placeholder. Edges are FQN-keyed, so every incident edge
        // — the `Contains` hierarchy, the spine (`driven-by`/`realises`/
        // `implemented-by`/`requires`/`represents`), and `details`/`reviews` —
        // re-points to the real node automatically.
        Some(existing)
            if existing.status.as_deref() == Some("planned") && node.status.is_none() =>
        {
            graph.nodes.remove(&fqn);
        }
        // A planned node arriving at an FQN a present node already holds is
        // superseded — a plan never overwrites real code (the plan-writer is
        // rejected at authoring time; this is the ingest-side backstop).
        Some(_) if node.status.as_deref() == Some("planned") => return,
        // The same identity, location-bearing, streamed again from its own
        // source path: admit it once.
        Some(existing)
            if existing.kind == node.kind
                && existing
                    .location
                    .as_ref()
                    .zip(node.location.as_ref())
                    .is_some_and(|(a, b)| a.path == b.path) =>
        {
            return;
        }
        Some(existing) => panic!(
            "duplicate project node FQN: `{fqn}` from `{}` and `{}`",
            source(existing),
            source(&node),
        ),
    }
    let kind = node.kind;
    graph.nodes.insert(fqn, node);
    if let Some(progress) = progress {
        progress.node(kind);
    }
}

/// Materialise the `Language` root one admitted `applies-to` edge targets — the
/// same node the scanned-stream roots get (Pass B4), through the same
/// [`insert_node`] path, so a materialised root streams the same one `Language`
/// symbol and kind tally a streamed root does. A language id **no scanned
/// stream produced** still becomes a real `Language` node, so the dangling-edge
/// cleanup cannot silently drop the edge. Idempotent beside a stream that
/// already rooted it: a present node is never re-admitted, so never reported
/// twice.
fn materialise_language(graph: &mut Graph, fqn: &str, progress: Option<&mut Progress<'_>>) {
    if !graph.nodes.contains_key(fqn) {
        insert_node(
            graph,
            fqn.to_string(),
            Node {
                kind: NodeKind::Language,
                ..Node::default()
            },
            progress,
        );
    }
}

/// Builds the tier-4 `Agent` node an `agent` stream record describes: the FQN
/// `agent.<file-stem>` from the record's stem, located at the definition file's
/// repo-relative path and 1-based line span (no byte span), and classified like
/// the md stream's Markdown claim (`docs`).
///
fn agent_node(
    name: &str,
    path: &str,
    start_line: u32,
    end_line: u32,
    base: &Path,
    config: Option<&ApgConfig>,
) -> (String, Node) {
    let fqn = format!("agent.{name}");
    let identity = repo_relative_identity(base, path);
    let code_type = classify_code_type(path, &fqn, "agent", config);
    (
        fqn,
        Node {
            kind: NodeKind::Agent,
            location: Some(Location {
                path: PathBuf::from(identity),
                start: 0,
                end: 0,
                start_line,
                end_line,
            }),
            code_type,
            ..Node::default()
        },
    )
}

/// Selects the language subsequent admissions count against, when an emitter is
/// present. Streamed admissions rely on the current `lang`; the deferred passes
/// (Functions, Modules, Language roots) re-select each node's own language
/// immediately before admitting it.
fn select_language(progress: &mut Option<&mut Progress<'_>>, language: &str) {
    if let Some(progress) = progress.as_deref_mut() {
        progress.language(language);
    }
}

/// Which final prune/validate pass [`ingest_records`] runs at the end.
///
/// `Deferred` leaves it to the caller (the splice path finalizes once
/// after the cached facts merge); `Full` is the ordinary [`finalize_graph`];
/// `Delta` is [`finalize_delta_graph`] against the captured previous scan.
enum Finalizer<'a> {
    Deferred,
    Full,
    Delta(Option<&'a PreviousScan>),
}

pub fn ingest(
    records: impl IntoIterator<Item = Record>,
    opts: &IngestOptions,
    progress: Option<&mut Progress<'_>>,
) -> (Graph, IngestReport) {
    ingest_records(records, opts, Finalizer::Full, progress)
}

/// [`ingest`] with cached-fact reuse.
///
/// On the incremental path the caller ingests the **target-only** re-emitted
/// spool here and passes the unaffected files' cached fact units via `reuse`.
/// The assembler splices those units into the SAME in-memory graph, so the
/// result is the full fact-spliced graph — exact node/edge/unresolved sets —
/// and is the single graph consumed downstream (the incremental and splice
/// paths both consume it).
///
/// Ordering: the spool (real, freshly resolved facts) is ingested first; cached
/// units are then merged, with a freshly-emitted node at an FQN always winning
/// over a cached one (the re-emitted target is authoritative). Cached units
/// provide the unaffected files' nodes and edges.
///
/// Splice hand-off: the returned graph IS the splice delta
/// source. The caller builds `splice::SpliceDelta { graph, targets,
/// removed_fqns, scan }` from it — `targets` being the re-emission
/// target set (the delete scope) and `removed_fqns` the delta's removed
/// declarations — and the splicer derives its DML from exactly that. The
/// previous database rows are never re-read and no second assembly runs; the
/// full-record path ([`ingest`]) is unchanged.
///
/// `progress` streams one symbol per admitted code node from BOTH the spool
/// ([`ingest_records`]) and the cached-fact splice ([`splice_cached`]), so the
/// whole incremental assembly reports through one emitter.
pub fn ingest_with_reuse(
    records: impl IntoIterator<Item = Record>,
    opts: &IngestOptions,
    reuse: Option<&Reuse>,
    mut progress: Option<&mut Progress<'_>>,
) -> (Graph, IngestReport) {
    let (mut graph, report) =
        ingest_records(records, opts, Finalizer::Deferred, progress.as_deref_mut());
    if let Some(reuse) = reuse {
        splice_cached(&mut graph, reuse, progress);
        // One finalize after the cached facts land, so an edge to a cached
        // symbol is not pruned before its endpoint arrives.
        finalize_graph(&mut graph);
    }
    (graph, report)
}

/// The target-only delta assembly — the splice path's
/// counterpart of [`ingest_with_reuse`].
///
/// `records` is exactly what the caller buffered: the changed files'
/// re-emitted spool plus the authored/transient layer+plan records and the
/// captured previous scan's `Agent` roster (re-emitted because the agent
/// frontend is skipped for an unchanged `.opencode/agents/` — without it the
/// `Task`→`Agent` `AssignedTo` rows lose their far endpoint). The
/// unaffected files' facts are deliberately NOT spliced in — the splice lands
/// them against the seed database instead — so the result is the **delta
/// graph** the splicer derives its DML from, never the full fact-spliced
/// assembly, and no second `db.lbug` read happens here.
///
/// The finalizer is [`finalize_delta_graph`], which judges the delta's
/// references against `previous` (the snapshot the caller captured) so a
/// cross-cut edge into unchanged code survives instead of being pruned as
/// dangling.
pub fn ingest_delta(
    records: impl IntoIterator<Item = Record>,
    opts: &IngestOptions,
    previous: Option<&PreviousScan>,
    progress: Option<&mut Progress<'_>>,
) -> (Graph, IngestReport) {
    ingest_records(records, opts, Finalizer::Delta(previous), progress)
}

/// Merges cached per-file fact units into an assembled graph. A fresh node at
/// an FQN wins; a cached node fills a gap and supersedes a `planned`
/// placeholder — the plan store's placeholder never masks the real declaration
/// the cache still holds, exactly as a scanned declaration supersedes one in
/// [`insert_node`]; a cached Struct/Function shadows a fresh Module at its FQN
/// (Pass B2's "type beats module"); and a Struct beats a Function at the same
/// FQN whichever side is cached (Pass B's "struct beats function"): a cached
/// Struct replaces a present Function and drops that Function's own edges
/// (sourced at it, plus the contains into it), a cached Function never
/// displaces a Struct, and pass 3 skips the edges a unit sources at (or
/// contains into) an FQN it declared as a Function that a Struct now holds —
/// incoming uses stay on the Struct, incoming calls fall to
/// [`finalize_graph`]'s Function-target check. Cached edges are added only when both
/// endpoints exist after the merge (the same dangling-edge rule the ingestor
/// applies), and a cached edge already present is a no-op.
///
/// The merge is deliberately THREE passes — every unit's nodes first, then the
/// module records, then every unit's edges — so a cross-file edge whose
/// endpoints live in different units is never dropped by unit iteration order.
/// (A single nodes-then-edges pass per unit would lose a `calls`/`uses` edge
/// whose target unit had not been visited yet; the fact splice must
/// preserve the exact full-scan edge set regardless of ordering.)
fn splice_cached(graph: &mut Graph, reuse: &Reuse, mut progress: Option<&mut Progress<'_>>) {
    // Module FQN -> declaring language, so each pass-2 insert selects the
    // language the module was cached under (the FQN alone does not carry it).
    let mut cached_modules: HashMap<String, String> = HashMap::new();
    let mut loaded: Vec<(crate::cache::FileFragment, String, String)> = Vec::new();
    for (rel, lang, oid) in &reuse.files {
        let Some((frag, stored_root)) = load_reusable(reuse.store, lang, rel, oid, reuse.cache_key)
        else {
            continue;
        };
        loaded.push((frag, stored_root, lang.clone()));
    }

    // Pass 1: every unit's nodes (a fresh node at an FQN wins; a cached node
    // fills a gap or supersedes a `planned` placeholder; an UnresolvedTarget
    // placeholder yields to a real node).
    for (frag, stored_root, lang) in &loaded {
        select_language(&mut progress, lang);
        let (modules, nodes, _) = frag.project(stored_root, &reuse.reader_root);
        for m in modules {
            cached_modules.entry(m).or_insert_with(|| lang.clone());
        }
        for (fqn, node) in nodes {
            let kind = node.kind;
            match graph.nodes.get(&fqn) {
                None => {
                    graph.nodes.insert(fqn, node);
                }
                Some(existing) if existing.kind == NodeKind::UnresolvedTarget => {
                    if node.kind == NodeKind::UnresolvedTarget {
                        continue;
                    }
                    graph.nodes.insert(fqn, node);
                }
                // A cached declaration supersedes a `planned` placeholder exactly
                // as a scanned declaration does in [`insert_node`]: the plan
                // store's placeholder never masks real code the cache holds.
                Some(existing)
                    if existing.status.as_deref() == Some("planned") && node.status.is_none() =>
                {
                    graph.nodes.insert(fqn, node);
                }
                // Type beats module, exactly as Pass B2 on a full scan: the fresh
                // Module is shadowed and dropped with its contains edges in and
                // out; pass 3 re-adds the cached declaration's own edges.
                Some(existing)
                    if existing.kind == NodeKind::Module
                        && matches!(kind, NodeKind::Struct | NodeKind::Function) =>
                {
                    graph.contains.retain(|(a, b)| *a != fqn && *b != fqn);
                    graph.nodes.insert(fqn, node);
                }
                // Struct beats function, exactly as Pass B on a full scan: the
                // shadowed Function loses its own edges (sourced at it, and the
                // contains into it); incoming uses stay with the Struct, and
                // incoming calls fall to finalize_graph's Function-target check.
                Some(existing)
                    if existing.kind == NodeKind::Function && kind == NodeKind::Struct =>
                {
                    graph.contains.retain(|(a, b)| *a != fqn && *b != fqn);
                    graph.calls.retain(|(a, _)| *a != fqn);
                    graph.uses.retain(|(a, _)| *a != fqn);
                    graph.unresolved_calls.retain(|(a, _, _)| *a != fqn);
                    graph.unresolved_uses.retain(|(a, _)| *a != fqn);
                    graph.nodes.insert(fqn, node);
                }
                Some(_) => {
                    // A freshly re-emitted node (or another cached unit's node)
                    // already claims the FQN; keep it.
                    continue;
                }
            }
            if let Some(progress) = progress.as_deref_mut() {
                progress.node(kind);
            }
        }
    }

    // A cached Module is admitted where the graph has no node, or where the
    // node at its FQN is a `planned` placeholder the cached declaration
    // supersedes (`insert_node` swaps the placeholder for the real Module); any
    // other present node keeps its claim.
    let module_needs_insert = |graph: &Graph, fqn: &str| {
        graph
            .nodes
            .get(fqn)
            .is_none_or(|n| n.status.as_deref() == Some("planned"))
    };

    // Pass 2: cached module records — a module declared by a reused unit must
    // exist for its Module→File `contains` edges to survive. Inserted when the
    // spool emitted no real Module at the FQN.
    for (m, lang) in &cached_modules {
        if module_needs_insert(graph, m) {
            select_language(&mut progress, lang);
            insert_node(
                graph,
                m.clone(),
                Node {
                    kind: NodeKind::Module,
                    ..Node::default()
                },
                progress.as_deref_mut(),
            );
        }
    }

    // Pass 2b: the skipped languages' global module scaffolding.
    //
    // A language whose frontend was skipped re-emits nothing, so its
    // pure-intermediate modules and every `Module -> Module` hierarchy edge —
    // which no per-file fact unit can express — must be replayed from the store
    // or the assembled graph — and, with it, the database rows it lands in — is
    // structurally incomplete even when the spliced DB keeps the seed's rows.
    // Only a language the orchestrator actually skipped is replayed, so a
    // spawned language's fresh scaffolding (emitted unconditionally, outside the
    // emission filter) is never shadowed by stale cache rows.
    //
    // The record is addressed by the digest of the blob-identified file set the
    // writing scan observed. A skipped language's files are all unchanged, so
    // `reuse.files` carries that exact set: the pass reads the record keyed on
    // precisely those inputs, never one written for a different tree.
    //
    // The skipped language's `Language` root and each replayed
    // module's `Language -> Module` edge are DERIVED from the skipped language
    // itself, never read back from the record — the record is stored per
    // language, so its modules and the modules the reused per-file units
    // contributed in pass 2 all belong to it. A complete record, a legacy one
    // written before it carried `languages`/`language_edges`, and an absent
    // record still derive the root the record or the reused units' modules
    // attest. A language with an absent record and no replayed module
    // contributes nothing — a full rebuild materialises no root for a language
    // whose frontend emitted no record at all.
    let observed: BTreeMap<String, String> = reuse
        .files
        .iter()
        .map(|(rel, _, oid)| (rel.clone(), oid.clone()))
        .collect();
    for lang in &reuse.skipped_langs {
        let digest = crate::cache::ModuleScaffolding::inputs_digest(lang, &observed);
        let scaffolding = reuse.store.scaffolding(lang, reuse.cache_key, &digest);
        let replayed: BTreeSet<&String> = cached_modules
            .iter()
            .filter(|(_, l)| *l == lang)
            .map(|(m, _)| m)
            .chain(scaffolding.iter().flat_map(|s| &s.modules))
            .collect();
        if scaffolding.is_none() && replayed.is_empty() {
            continue;
        }
        select_language(&mut progress, lang);
        for m in replayed {
            if module_needs_insert(graph, m) {
                insert_node(
                    graph,
                    m.clone(),
                    Node {
                        kind: NodeKind::Module,
                        ..Node::default()
                    },
                    progress.as_deref_mut(),
                );
            }
            graph.contains.insert((lang.clone(), m.clone()));
        }
        if !graph.nodes.contains_key(lang) {
            insert_node(
                graph,
                lang.clone(),
                Node {
                    kind: NodeKind::Language,
                    ..Node::default()
                },
                progress.as_deref_mut(),
            );
        }
        if let Some(scaffolding) = &scaffolding {
            for (from, to) in &scaffolding.edges {
                graph.contains.insert((from.clone(), to.clone()));
            }
        }
    }

    // Pass 3: every unit's edges, now that ALL endpoints exist.
    for (frag, stored_root, _) in &loaded {
        let (_, nodes, edges) = frag.project(stored_root, &reuse.reader_root);
        // FQNs this unit declared as a Function that a Struct holds: the
        // shadowed function's own edges never land (struct beats function).
        let shadowed: HashSet<String> = nodes
            .into_iter()
            .filter(|(fqn, n)| {
                n.kind == NodeKind::Function
                    && graph
                        .nodes
                        .get(fqn)
                        .is_some_and(|g| g.kind == NodeKind::Struct)
            })
            .map(|(fqn, _)| fqn)
            .collect();
        for e in edges {
            if shadowed.contains(&e.from) || (e.kind == "contains" && shadowed.contains(&e.to)) {
                continue;
            }
            // A cached Language→File edge (a namespace-less unit) carries its
            // language root, which no Module record reintroduces; create the
            // root exactly as pass 2b does before applying the edge.
            if e.kind == "contains"
                && !graph.nodes.contains_key(&e.from)
                && crate::layers::LANGUAGE_ROOTS.contains(&e.from.as_str())
                && graph
                    .nodes
                    .get(&e.to)
                    .is_some_and(|n| n.kind == NodeKind::File)
            {
                select_language(&mut progress, &e.from);
                insert_node(
                    graph,
                    e.from.clone(),
                    Node {
                        kind: NodeKind::Language,
                        ..Node::default()
                    },
                    progress.as_deref_mut(),
                );
            }
            if !graph.nodes.contains_key(&e.from) || !graph.nodes.contains_key(&e.to) {
                continue;
            }
            match e.kind.as_str() {
                "contains" => {
                    graph.contains.insert((e.from, e.to));
                }
                "calls" => {
                    graph.calls.insert((e.from, e.to));
                }
                "uses" => {
                    // A freshly emitted record's properties win over the cached ones.
                    if !e.properties.is_empty() {
                        graph
                            .edge_properties
                            .entry(("uses", e.from.clone(), e.to.clone()))
                            .or_insert(e.properties);
                    }
                    graph.uses.insert((e.from, e.to));
                }
                "unresolved_call" => {
                    graph.unresolved_calls.insert((e.from, e.to, e.target_type));
                }
                "unresolved_use" => {
                    graph.unresolved_uses.insert((e.from, e.to));
                }
                _ => {}
            }
        }
    }

    // Pass 4: re-resolve. Pass 1 replaced an UnresolvedTarget
    // placeholder with a cached real node, but a spool-authored (or cached)
    // unresolved edge still names that FQN, so the assembly would carry an
    // unresolved edge to a real symbol — a shape a full scan never produces.
    // Now that EVERY node is merged, convert those edges and drop the
    // UnresolvedTarget rows no unresolved edge still references.
    resolve_unresolved_edges(graph);
}

/// Converts unresolved edges whose target FQN resolves to a real project node in
/// the assembled graph, then GCs the `UnresolvedTarget` rows
/// no remaining unresolved edge references.
///
/// A spool-authored `unresolved_call`/`unresolved_use` to an FQN a cached unit
/// declares as a real `Function`/`Struct` must become the `calls`/`uses` edge a
/// full-scan assembly has. "Real" excludes a still-`planned` placeholder: its
/// edge stays unresolved with its `target_type`, because a full scan never
/// produces a resolved edge to code that does not yet exist. The move keeps
/// `target_type` on the edges that stay unresolved; a resolved `calls`/`uses`
/// edge carries none (a full scan's resolved edges do not). One hash pass over
/// the nodes plus one `partition` per edge set replaces the old
/// per-resolved-edge `retain` walk (O(nodes + edges)). The reference GC mirrors
/// the DB splicer's rule — a shared row lives only while some unresolved edge
/// names it.
fn resolve_unresolved_edges(graph: &mut Graph) {
    // The real (not still-planned) Function/Struct FQNs every edge is checked
    // against. `status` is `None` on every scanned declaration and `planned` on
    // a plan-writer placeholder.
    let mut real_fns: HashSet<&str> = HashSet::new();
    let mut real_structs: HashSet<&str> = HashSet::new();
    for (fqn, node) in &graph.nodes {
        if node.status.as_deref().is_none_or(str::is_empty) {
            match node.kind {
                NodeKind::Function => {
                    real_fns.insert(fqn.as_str());
                }
                NodeKind::Struct => {
                    real_structs.insert(fqn.as_str());
                }
                _ => {}
            }
        }
    }

    // calls: Function → real Function.
    let calls = std::mem::take(&mut graph.unresolved_calls);
    let (resolved, unresolved): (Vec<_>, Vec<_>) = calls.into_iter().partition(|(from, to, _)| {
        graph
            .nodes
            .get(from)
            .is_some_and(|n| n.kind == NodeKind::Function)
            && real_fns.contains(to.as_str())
    });
    graph
        .calls
        .extend(resolved.into_iter().map(|(from, to, _)| (from, to)));
    graph.unresolved_calls = unresolved.into_iter().collect();

    // uses: (Function|Struct) → real Struct.
    let uses = std::mem::take(&mut graph.unresolved_uses);
    let (resolved, unresolved): (Vec<_>, Vec<_>) = uses.into_iter().partition(|(from, to)| {
        graph
            .nodes
            .get(from)
            .is_some_and(|n| matches!(n.kind, NodeKind::Function | NodeKind::Struct))
            && real_structs.contains(to.as_str())
    });
    graph.uses.extend(resolved);
    graph.unresolved_uses = unresolved.into_iter().collect();

    let referenced: HashSet<String> = graph
        .unresolved_calls
        .iter()
        .map(|(_, to, _)| to.clone())
        .chain(graph.unresolved_uses.iter().map(|(_, to)| to.clone()))
        .collect();
    graph
        .nodes
        .retain(|fqn, node| node.kind != NodeKind::UnresolvedTarget || referenced.contains(fqn));
}

/// Loads a reusable cached unit for `(lang, rel, oid)` under `cache_key`. The
/// inputs digest is read from the file's current bytes' candidate unit when the
/// unit's own recorded inputs are needed; the caller keys reuse on the unit's
/// recorded inputs, so a unit is returned only when it exists for this exact
/// content+key. Input drift is checked by the store's index entry.
fn load_reusable(
    store: &crate::cache::FactStore,
    lang: &str,
    rel: &str,
    oid: &str,
    cache_key: &crate::cache::CacheKey,
) -> Option<(crate::cache::FileFragment, String)> {
    // `candidate` returns the unit regardless of input drift; the caller only
    // routes here for units it already accepted, so use it directly.
    store.candidate(lang, rel, oid, cache_key)
}

/// The core single-pass ingestor: renders canonical FQNs, inserts nodes, and
/// resolves edges. See [`ingest`] / [`ingest_with_reuse`].
///
/// `finalizer` selects the dangling-edge cleanup / edge validation run after
/// the records land (see [`Finalizer`]). `progress` streams one symbol per
/// admitted code node ([`insert_node`]); the spec/plan records and the
/// `ScanMeta`/`Unresolved` control kinds stay silent.
fn ingest_records(
    records: impl IntoIterator<Item = Record>,
    opts: &IngestOptions,
    finalizer: Finalizer<'_>,
    mut progress: Option<&mut Progress<'_>>,
) -> (Graph, IngestReport) {
    let mut graph = Graph::default();
    let mut skipped = 0u64;
    let mut shadowed_modules = 0u64;
    let mut shadowed_functions = 0u64;
    let mut id_to_fqn: HashMap<String, String> = HashMap::new();
    let mut seen: HashMap<String, (String, NodeKind)> = HashMap::new();
    let mut funcs: Vec<FuncDecl> = Vec::new();
    // File nodes keyed by repo-relative path -> their parent module FQN.
    let mut files: HashMap<String, String> = HashMap::new();
    // Modules are buffered (not claimed/inserted immediately): a package and a
    // type may legally share a name in the JVM (`pkg.A` the package and
    // `pkg.A` the class, e.g. NetBeans' QA test-data project layout), and flat
    // FQN space can't represent both. Modules are inserted only after every
    // struct and function FQN is claimed, so a colliding module yields to the
    // type.
    let mut modules: Vec<String> = Vec::new();
    // The raw (unrooted) module identities seen in the stream, PER LANGUAGE, so
    // a `contains` endpoint can be told from an opaque declaration id and a
    // cross-stream canonical FQN can be rooted by its module prefix.
    let mut module_identities: HashMap<String, HashSet<String>> = HashMap::new();
    // Every struct/function record id admitted so far: an edge endpoint naming
    // one is an opaque id, never a global-namespace csharp canonical FQN.
    let mut declared_ids: HashSet<String> = HashSet::new();
    // Rooted module FQN -> its language, for the `Language -Contains-> Module`
    // attachment after the module nodes land.
    let mut module_language: HashMap<String, String> = HashMap::new();
    // Every language stream seen, in first-seen order (one Language node each).
    let mut languages: Vec<String> = Vec::new();
    // Current language: starts at the scan's language and switches when a
    // `lang_switch` record (injected by `apg scan` between frontend streams of
    // a multi-language scan) appears. Drives code_type classification and FQN
    // rendering per record.
    let mut lang: String = opts.language.to_string();
    // The checkout-independent identity base (git toplevel / scan-root
    // fallback). `None` is the pass-through sentinel the pure in-memory callers
    // use, so a `""` base renders every path verbatim.
    let base: &Path = opts.base.unwrap_or_else(|| Path::new(""));

    // Attribute the streamed admissions to the scan's language; each
    // `lang_switch` re-selects for the stream that follows it. The deferred
    // passes below re-select their own node's language instead.
    select_language(&mut progress, &lang);

    // Stream the records in one pass: modules, structs, and unresolved targets
    // have deterministic FQNs and enter the graph immediately; functions are
    // buffered (overload grouping needs every declaration); edges are spooled
    // to a temp file and resolved in a second pass once ids are known. This
    // keeps memory bounded for large projects instead of buffering every
    // record (SPEC §6).
    static SPOOL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let spool = std::env::temp_dir().join(format!(
        "apg-edge-spool-{}-{}-{}",
        std::process::id(),
        SPOOL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    {
        let mut sw = BufWriter::new(std::fs::File::create(&spool).unwrap());
        for r in records {
            match r {
                Record::Module { fqn } => {
                    // Language rooting: the frontend emits the module
                    // identity verbatim; the ingestor renders it repo-relative
                    // (a Markdown identity is an absolute directory path) and
                    // roots it under the stream's `lang_switch` id.
                    let rooted = root_module_fqn(&lang, &fqn, base);
                    if is_blacklisted(&rooted, None, &lang, opts) {
                        skipped += 1;
                        continue;
                    }
                    module_identities
                        .entry(lang.clone())
                        .or_default()
                        .insert(fqn.clone());
                    module_language.insert(rooted.clone(), lang.clone());
                    if !languages.contains(&lang) {
                        languages.push(lang.clone());
                    }
                    if !modules.contains(&rooted) {
                        modules.push(rooted);
                    }
                }
                Record::Struct {
                    id,
                    parent,
                    name,
                    path,
                    start,
                    end,
                    start_line,
                    end_line,
                    properties,
                } => {
                    declared_ids.insert(id.clone());
                    let fqn = format!(
                        "{}.{name}",
                        rooted_scope(&lang, &parent, &module_identities, base)
                    );
                    let identity = repo_relative_identity(base, &path);
                    claim(&mut seen, &identity, &fqn, NodeKind::Struct);
                    id_to_fqn.insert(id.clone(), fqn.clone());
                    if is_blacklisted(&fqn, Some(&identity), &lang, opts) {
                        skipped += 1;
                        continue;
                    }
                    let code_type = classify_code_type(&path, &fqn, &lang, opts.config);
                    insert_node(
                        &mut graph,
                        fqn,
                        Node {
                            kind: NodeKind::Struct,
                            location: Some(Location {
                                path: PathBuf::from(&identity),
                                start,
                                end,
                                start_line,
                                end_line,
                            }),
                            category: None,
                            code_type,
                            properties,
                            ..Node::default()
                        },
                        progress.as_deref_mut(),
                    );
                }
                Record::Function {
                    id,
                    parent,
                    name,
                    params,
                    file,
                    path,
                    start,
                    end,
                    start_line,
                    end_line,
                } => {
                    declared_ids.insert(id.clone());
                    funcs.push(FuncDecl {
                        id,
                        parent: rooted_scope(&lang, &parent, &module_identities, base),
                        name,
                        params,
                        file,
                        path: repo_relative_identity(base, &path),
                        start,
                        end,
                        start_line,
                        end_line,
                        language: lang.clone(),
                    })
                }
                Record::File {
                    path,
                    parent,
                    start_line,
                    end_line,
                } => {
                    // A file belongs to a module; if that module is blacklisted
                    // the file and everything in it is out of scope too. The
                    // parent module FQN is rooted, and the file's
                    // canonical identity is its repo-relative path.
                    //
                    // A STRUCTURAL stream's EMPTY module identity is the
                    // repository root, not the scanner anomaly `rooted_scope`
                    // leaves empty for a code declaration: root it to the bare
                    // `<language>.` root module so the `Module → File` edge from
                    // the repo-root module to the repo-root files survives
                    // (`md.` ⊃ the repo-root Markdown files). A csharp stream's
                    // empty parent is a namespace-less file: it hangs off the
                    // bare `csharp` Language node (registered here as a Module
                    // record would, so Pass B4 materialises it). Any other code
                    // stream's empty parent stays empty (the anomaly).
                    let parent =
                        if parent.is_empty() && crate::classify::is_structural_language(&lang) {
                            root_module_fqn(&lang, "", base)
                        } else if parent.is_empty() && lang == "csharp" {
                            lang.clone()
                        } else {
                            rooted_scope(&lang, &parent, &module_identities, base)
                        };
                    let identity = repo_relative_identity(base, &path);
                    if is_blacklisted(&parent, Some(&identity), &lang, opts) {
                        skipped += 1;
                        continue;
                    }
                    if parent == lang && !languages.contains(&lang) {
                        languages.push(lang.clone());
                    }
                    if !files.contains_key(&identity) {
                        files.insert(identity.clone(), parent.clone());
                        let code_type = classify_code_type(&path, &identity, &lang, opts.config);
                        insert_node(
                            &mut graph,
                            identity.clone(),
                            Node {
                                kind: NodeKind::File,
                                location: Some(Location {
                                    path: PathBuf::from(&identity),
                                    start: 0,
                                    end: 0,
                                    start_line,
                                    end_line,
                                }),
                                category: None,
                                code_type,
                                ..Node::default()
                            },
                            progress.as_deref_mut(),
                        );
                    }
                }
                // The agent stream's module and file records are admitted above;
                // its per-definition record becomes the tier-4 Agent node beside
                // that File node, one per streamed definition.
                Record::Agent {
                    name,
                    path,
                    start_line,
                    end_line,
                } => {
                    let (fqn, node) =
                        agent_node(&name, &path, start_line, end_line, base, opts.config);
                    insert_node(&mut graph, fqn, node, progress.as_deref_mut());
                }
                Record::Unresolved { fqn, category } => {
                    graph.nodes.entry(fqn).or_insert_with(|| Node {
                        kind: NodeKind::UnresolvedTarget,
                        location: None,
                        category,
                        code_type: String::new(),
                        ..Node::default()
                    });
                }
                Record::LangSwitch { language } => {
                    lang = language;
                    select_language(&mut progress, &lang);
                }
                // The scan_meta control record (emitted by `apg scan` ahead of
                // the whole stream) becomes the DB's single `Scan` node: the
                // git state the scan ran under. It leads the stream so a real
                // module can never claim the FQN first; fqn collisions still
                // panic loudly via `insert_node`.
                Record::ScanMeta {
                    git_sha,
                    git_clean,
                    content_key,
                    modules,
                    scanned_at,
                } => insert_node(
                    &mut graph,
                    SCAN_HEAD.to_string(),
                    Node {
                        git_sha,
                        git_clean,
                        content_key,
                        modules,
                        scanned_at: Some(scanned_at),
                        ..spec_node(NodeKind::Scan)
                    },
                    None,
                ),
                // Spec/plan node records carry canonical FQNs (no opaque ids),
                // so they enter the graph immediately like modules and
                // unresolved targets. `insert_node` panics on a residual FQN
                // collision (SPEC R3), never silently overwrites.
                Record::Requirement {
                    fqn,
                    id,
                    title,
                    body,
                    feature,
                    properties,
                } => insert_node(
                    &mut graph,
                    fqn,
                    Node {
                        id: opt(id),
                        title: Some(title),
                        body: opt(body),
                        feature: opt(feature),
                        properties,
                        ..spec_node(NodeKind::Requirement)
                    },
                    None,
                ),
                Record::PlannedNode {
                    fqn,
                    kind,
                    name,
                    parent,
                } => {
                    let kind = match kind.as_str() {
                        "module" => NodeKind::Module,
                        "file" => NodeKind::File,
                        "struct" => NodeKind::Struct,
                        "function" => NodeKind::Function,
                        other => panic!(
                            "planned_node kind must be module/file/struct/function, got `{other}`"
                        ),
                    };
                    insert_node(
                        &mut graph,
                        fqn.clone(),
                        Node {
                            kind,
                            name: opt(name),
                            status: Some("planned".to_string()),
                            ..spec_node(kind)
                        },
                        progress.as_deref_mut(),
                    );
                    if !parent.is_empty() {
                        graph.contains.insert((parent, fqn));
                    }
                }
                // Tier-1/2/3 spec nodes (GraphModel-SPEC.md): authored
                // via the spec tools, never scanned. All carry `name` (+ `body`);
                // Container carries a `kind`.
                Record::Stakeholder {
                    fqn,
                    name,
                    body,
                    properties,
                } => insert_node(
                    &mut graph,
                    fqn,
                    Node {
                        name: Some(name),
                        body: opt(body),
                        properties,
                        ..spec_node(NodeKind::Stakeholder)
                    },
                    None,
                ),
                Record::Entity {
                    fqn,
                    name,
                    body,
                    properties,
                } => insert_node(
                    &mut graph,
                    fqn,
                    Node {
                        name: Some(name),
                        body: opt(body),
                        properties,
                        ..spec_node(NodeKind::Entity)
                    },
                    None,
                ),
                Record::System {
                    fqn,
                    name,
                    body,
                    properties,
                } => insert_node(
                    &mut graph,
                    fqn,
                    Node {
                        name: Some(name),
                        body: opt(body),
                        properties,
                        ..spec_node(NodeKind::System)
                    },
                    None,
                ),
                Record::Container {
                    fqn,
                    name,
                    kind,
                    body,
                    properties,
                } => insert_node(
                    &mut graph,
                    fqn,
                    Node {
                        name: Some(name),
                        sub_kind: opt(kind),
                        body: opt(body),
                        properties,
                        ..spec_node(NodeKind::Container)
                    },
                    None,
                ),
                Record::Component {
                    fqn,
                    name,
                    body,
                    properties,
                } => insert_node(
                    &mut graph,
                    fqn,
                    Node {
                        name: Some(name),
                        body: opt(body),
                        properties,
                        ..spec_node(NodeKind::Component)
                    },
                    None,
                ),
                // New-model tier catalog (SPEC §3.1).
                Record::User {
                    fqn,
                    name,
                    body,
                    properties,
                } => insert_node(
                    &mut graph,
                    fqn,
                    Node {
                        name: Some(name),
                        body: opt(body),
                        properties,
                        ..spec_node(NodeKind::User)
                    },
                    None,
                ),
                Record::Group {
                    fqn,
                    name,
                    attribute,
                    root,
                    body,
                    properties,
                } => insert_node(
                    &mut graph,
                    fqn,
                    Node {
                        name: Some(name),
                        attribute: opt(attribute),
                        root: opt(root),
                        body: opt(body),
                        properties,
                        ..spec_node(NodeKind::Group)
                    },
                    None,
                ),
                Record::Value {
                    fqn,
                    name,
                    body,
                    properties,
                } => insert_node(
                    &mut graph,
                    fqn,
                    Node {
                        name: Some(name),
                        body: opt(body),
                        properties,
                        ..spec_node(NodeKind::Value)
                    },
                    None,
                ),
                Record::Service {
                    fqn,
                    name,
                    body,
                    properties,
                } => insert_node(
                    &mut graph,
                    fqn,
                    Node {
                        name: Some(name),
                        body: opt(body),
                        properties,
                        ..spec_node(NodeKind::Service)
                    },
                    None,
                ),
                Record::Person {
                    fqn,
                    name,
                    body,
                    properties,
                } => insert_node(
                    &mut graph,
                    fqn,
                    Node {
                        name: Some(name),
                        body: opt(body),
                        properties,
                        ..spec_node(NodeKind::Person)
                    },
                    None,
                ),
                Record::Actor {
                    fqn,
                    name,
                    body,
                    properties,
                } => insert_node(
                    &mut graph,
                    fqn,
                    Node {
                        name: Some(name),
                        body: opt(body),
                        properties,
                        ..spec_node(NodeKind::Actor)
                    },
                    None,
                ),
                Record::Role {
                    fqn,
                    name,
                    body,
                    properties,
                } => insert_node(
                    &mut graph,
                    fqn,
                    Node {
                        name: Some(name),
                        body: opt(body),
                        properties,
                        ..spec_node(NodeKind::Role)
                    },
                    None,
                ),
                Record::Constraint {
                    fqn,
                    name,
                    body,
                    properties,
                } => insert_node(
                    &mut graph,
                    fqn,
                    Node {
                        name: Some(name),
                        body: opt(body),
                        properties,
                        ..spec_node(NodeKind::Constraint)
                    },
                    None,
                ),
                Record::Note {
                    fqn,
                    body,
                    kind,
                    properties,
                } => insert_node(
                    &mut graph,
                    fqn,
                    Node {
                        body: Some(body),
                        sub_kind: opt(kind),
                        properties,
                        ..spec_node(NodeKind::Note)
                    },
                    None,
                ),
                Record::Feedback {
                    fqn,
                    body,
                    status,
                    disposition,
                } => insert_node(
                    &mut graph,
                    fqn,
                    Node {
                        body: Some(body),
                        status: opt(status),
                        disposition: opt(disposition),
                        ..spec_node(NodeKind::Feedback)
                    },
                    None,
                ),
                Record::Plan {
                    fqn,
                    title,
                    strategy,
                } => insert_node(
                    &mut graph,
                    fqn,
                    Node {
                        title: Some(title),
                        strategy: opt(strategy),
                        ..spec_node(NodeKind::Plan)
                    },
                    None,
                ),
                Record::PlanPhase {
                    fqn,
                    number,
                    title,
                    deliverable,
                    status,
                } => insert_node(
                    &mut graph,
                    fqn,
                    Node {
                        number: Some(number),
                        title: Some(title),
                        deliverable: opt(deliverable),
                        status: opt(status),
                        ..spec_node(NodeKind::PlanPhase)
                    },
                    None,
                ),
                Record::Task { fqn, title, status } => insert_node(
                    &mut graph,
                    fqn,
                    Node {
                        title: Some(title),
                        status: opt(status),
                        ..spec_node(NodeKind::Task)
                    },
                    None,
                ),
                // Task-edge records (SCHEMA.md) are spooled like every
                // other edge by the catch-all below: their endpoints are
                // canonical FQNs (a plan record carries no opaque id), so they
                // need no rooting and are admitted in Pass C.
                // Rooted code-fact edge endpoints. `Contains`
                // endpoints are module identities (root exactly) or opaque ids
                // (leave). `Calls`/`Uses` endpoints are opaque ids for emitted
                // units or an UNROOTED canonical FQN for a cross-stream target
                // — root the latter by its module prefix
                // (a global-namespace csharp one at the bare `csharp` root).
                // `Unresolved*` roots only the `from` (the emitted unit); the
                // `to` is a FOREIGN name, never rooted.
                Record::Contains {
                    from,
                    to,
                    properties,
                } => write_edge(
                    &mut sw,
                    Record::Contains {
                        from: root_module_endpoint(&lang, &from, &module_identities, base),
                        to: root_module_endpoint(&lang, &to, &module_identities, base),
                        properties,
                    },
                ),
                Record::Calls {
                    from,
                    to,
                    properties,
                } => write_edge(
                    &mut sw,
                    Record::Calls {
                        from: root_stream_edge_endpoint(
                            &lang,
                            &from,
                            |e| declared_ids.contains(e),
                            &module_identities,
                            base,
                        ),
                        to: root_stream_edge_endpoint(
                            &lang,
                            &to,
                            |e| declared_ids.contains(e),
                            &module_identities,
                            base,
                        ),
                        properties,
                    },
                ),
                Record::Uses {
                    from,
                    to,
                    properties,
                } => {
                    // A COBOL COPY copybook or a PowerShell dot-source / import-module
                    // target is a File identity, not a symbol: leave it unrooted.
                    let file_edge = properties
                        .get("kind")
                        .is_some_and(|k| k == "copy" || crate::ps::is_file_edge_kind(k));
                    let to = if file_edge {
                        to
                    } else {
                        root_stream_edge_endpoint(
                            &lang,
                            &to,
                            |e| declared_ids.contains(e),
                            &module_identities,
                            base,
                        )
                    };
                    write_edge(
                        &mut sw,
                        Record::Uses {
                            from: root_stream_edge_endpoint(
                                &lang,
                                &from,
                                |e| declared_ids.contains(e),
                                &module_identities,
                                base,
                            ),
                            to,
                            properties,
                        },
                    )
                }
                Record::UnresolvedCall {
                    from,
                    to,
                    target_type,
                } => write_edge(
                    &mut sw,
                    Record::UnresolvedCall {
                        from: root_stream_edge_endpoint(
                            &lang,
                            &from,
                            |e| declared_ids.contains(e),
                            &module_identities,
                            base,
                        ),
                        to,
                        target_type,
                    },
                ),
                Record::UnresolvedUse { from, to } => write_edge(
                    &mut sw,
                    Record::UnresolvedUse {
                        from: root_stream_edge_endpoint(
                            &lang,
                            &from,
                            |e| declared_ids.contains(e),
                            &module_identities,
                            base,
                        ),
                        to,
                    },
                ),
                edge => write_edge(&mut sw, edge),
            }
        }
    }

    // Pass B: render function FQNs and insert function nodes. Structs claim
    // first (streaming pass), so a function whose FQN a struct already claimed
    // is shadowed: a class in a shadowed package can render the same FQN as a
    // method of the class that shadowed it (NetBeans QA test-data layout), and
    // flat FQN space can't hold both. The struct wins; the function is dropped
    // and its edges pruned as dangling. `seen` records the claiming declaration's
    // repo-relative source path: a repeat from the same source is one
    // declaration streamed twice and is admitted once, while two different
    // sources rendering one FQN is a genuine duplicate declaration and panics
    // naming both sources.
    let function_sources: HashMap<&str, &str> = funcs
        .iter()
        .map(|f| (f.id.as_str(), f.path.as_str()))
        .collect();
    for (id, fqn) in render_function_fqns(&funcs) {
        let source = function_sources[id.as_str()];
        match seen.get(&fqn) {
            None => {
                seen.insert(fqn.clone(), (source.to_string(), NodeKind::Function));
                id_to_fqn.insert(id, fqn);
            }
            Some((_, NodeKind::Struct)) => {
                shadowed_functions += 1;
            }
            Some((prev, _)) if prev == source => {
                id_to_fqn.insert(id, fqn);
            }
            Some((prev, _)) => {
                panic!("FQN collision: `{fqn}` claimed by both `{prev}` and `{source}`");
            }
        }
    }
    for f in &funcs {
        let Some(fqn) = id_to_fqn.get(&f.id).cloned() else {
            continue;
        };
        if is_blacklisted(&fqn, Some(&f.path), &f.language, opts) {
            skipped += 1;
            continue;
        }
        let code_type = classify_code_type(&f.path, &fqn, &f.language, opts.config);
        select_language(&mut progress, &f.language);
        insert_node(
            &mut graph,
            fqn,
            Node {
                kind: NodeKind::Function,
                location: Some(Location {
                    path: PathBuf::from(&f.path),
                    start: f.start,
                    end: f.end,
                    start_line: f.start_line,
                    end_line: f.end_line,
                }),
                params: f.params.clone(),
                category: None,
                code_type,
                ..Node::default()
            },
            progress.as_deref_mut(),
        );
    }

    // Pass B2: insert module nodes. A module whose FQN was already claimed by a
    // struct or function is shadowed (legal Java package/type name sharing); it
    // is dropped and its contains edges are pruned by the dangling-edge cleanup
    // below rather than panicking.
    let mut shadowed: HashSet<String> = HashSet::new();
    for fqn in &modules {
        if seen.contains_key(fqn) {
            shadowed.insert(fqn.clone());
            shadowed_modules += 1;
            continue;
        }
        claim(&mut seen, fqn, fqn, NodeKind::Module);
        if let Some(language) = module_language.get(fqn) {
            select_language(&mut progress, language);
        }
        insert_node(
            &mut graph,
            fqn.clone(),
            Node {
                kind: NodeKind::Module,
                location: None,
                category: None,
                code_type: String::new(),
                ..Node::default()
            },
            progress.as_deref_mut(),
        );
    }

    // Pass B4 (language rooting): materialise exactly ONE `Language`
    // node per scanned stream (the bare `lang_switch` id) and attach each
    // surviving rooted module to its language via `Language -Contains-> Module`
    // exactly once. A shadowed module (already claimed by a type of the same
    // name) carries no language edge, matching the module node it lost.
    for language in &languages {
        select_language(&mut progress, language);
        insert_node(
            &mut graph,
            language.clone(),
            Node {
                kind: NodeKind::Language,
                ..Node::default()
            },
            progress.as_deref_mut(),
        );
    }
    for (module, language) in &module_language {
        if graph
            .nodes
            .get(module)
            .is_some_and(|n| n.kind == NodeKind::Module)
        {
            graph.contains.insert((language.clone(), module.clone()));
        }
    }

    // Pass B3: wire the File layer into containment. Neither endpoint needs the
    // edge spool: Module→File comes from each file record's parent module, and
    // File→unit is derived from every located node's path (a file contains all
    // structs and functions declared in it). A missing module parent (shadowed
    // or blacklisted) leaves the File node in place but prunes the Module→File
    // edge, like any other dangling-edge cleanup. A namespace-less csharp file's
    // parent is its Language node (Language→File).
    for (file_path, parent) in &files {
        if parent.is_empty() {
            continue;
        }
        if graph
            .nodes
            .get(parent)
            .is_some_and(|n| matches!(n.kind, NodeKind::Module | NodeKind::Language))
        {
            graph.contains.insert((parent.clone(), file_path.clone()));
        }
    }
    let located: Vec<(String, String)> = graph
        .nodes
        .iter()
        .filter_map(|(fqn, n)| {
            if matches!(n.kind, NodeKind::Struct | NodeKind::Function) {
                n.location
                    .as_ref()
                    .map(|l| (l.path.to_string_lossy().into_owned(), fqn.clone()))
            } else {
                None
            }
        })
        .collect();
    for (file_path, fqn) in located {
        if graph
            .nodes
            .get(&file_path)
            .is_some_and(|n| n.kind == NodeKind::File)
        {
            graph.contains.insert((file_path, fqn));
        }
    }

    // Pass C: resolve edge endpoints from the spool.
    let resolve =
        |s: &str| -> String { id_to_fqn.get(s).cloned().unwrap_or_else(|| s.to_string()) };
    {
        let mut er = EdgeReader {
            r: BufReader::new(std::fs::File::open(&spool).unwrap()),
        };
        while let Some(e) = er.next_edge() {
            match e {
                Record::Contains {
                    from,
                    to,
                    properties,
                } => {
                    // A shadowed package cannot be a parent: dropping the module
                    // node re-roots its containment tree at the type of the same
                    // name, and a class does not contain a package beneath it
                    // (e.g. class `org.pkg.A` contains no such `org.pkg.A.deep`).
                    if shadowed.contains(&from) {
                        continue;
                    }
                    let a = resolve(&from);
                    let b = resolve(&to);
                    if is_blacklisted(&a, None, &lang, opts)
                        || is_blacklisted(&b, None, &lang, opts)
                    {
                        skipped += 1;
                        continue;
                    }
                    if !properties.is_empty() {
                        graph
                            .edge_properties
                            .insert(("contains", a.clone(), b.clone()), properties);
                    }
                    graph.contains.insert((a, b));
                }
                Record::Calls {
                    from,
                    to,
                    properties,
                } => {
                    let a = resolve(&from);
                    let b = resolve(&to);
                    if is_blacklisted(&a, None, &lang, opts)
                        || is_blacklisted(&b, None, &lang, opts)
                    {
                        skipped += 1;
                        continue;
                    }
                    if !properties.is_empty() {
                        graph
                            .edge_properties
                            .insert(("calls", a.clone(), b.clone()), properties);
                    }
                    graph.calls.insert((a, b));
                }
                Record::Uses {
                    from,
                    to,
                    properties,
                } => {
                    // A COBOL COPY copybook or a PowerShell dot-source / import-module
                    // target is an absolute File path: render it to the same
                    // repo-relative File identity Record::File uses.
                    let file_edge = properties
                        .get("kind")
                        .is_some_and(|k| k == "copy" || crate::ps::is_file_edge_kind(k));
                    let a = resolve(&from);
                    let b = if file_edge {
                        repo_relative_identity(base, &to)
                    } else {
                        resolve(&to)
                    };
                    if is_blacklisted(&a, None, &lang, opts)
                        || is_blacklisted(&b, None, &lang, opts)
                    {
                        skipped += 1;
                        continue;
                    }
                    if !properties.is_empty() {
                        graph
                            .edge_properties
                            .insert(("uses", a.clone(), b.clone()), properties);
                    }
                    graph.uses.insert((a, b));
                }
                Record::UnresolvedCall {
                    from,
                    to,
                    target_type,
                } => {
                    let a = resolve(&from);
                    if is_blacklisted(&a, None, &lang, opts) {
                        skipped += 1;
                        continue;
                    }
                    graph.unresolved_calls.insert((a, to, target_type));
                }
                Record::UnresolvedUse { from, to } => {
                    let a = resolve(&from);
                    if is_blacklisted(&a, None, &lang, opts) {
                        skipped += 1;
                        continue;
                    }
                    graph.unresolved_uses.insert((a, to));
                }
                // Spec/plan edges reference canonical FQNs directly; `resolve`
                // is identity for them. Blacklisting prunes edges into excluded
                // code, like any other edge.
                Record::Details {
                    from,
                    to,
                    properties,
                } => {
                    let (a, b) = (resolve(&from), resolve(&to));
                    if is_blacklisted(&a, None, &lang, opts)
                        || is_blacklisted(&b, None, &lang, opts)
                    {
                        skipped += 1;
                        continue;
                    }
                    if !properties.is_empty() {
                        graph
                            .edge_properties
                            .insert(("details", a.clone(), b.clone()), properties);
                    }
                    graph.details.insert((a, b));
                }
                Record::Reviews { from, to } => {
                    let (a, b) = (resolve(&from), resolve(&to));
                    if is_blacklisted(&a, None, &lang, opts)
                        || is_blacklisted(&b, None, &lang, opts)
                    {
                        skipped += 1;
                        continue;
                    }
                    graph.reviews.insert((a, b));
                }
                // `applies-to` runs an implementation constraint → a scan
                // Language identity. Materialise the target `Language` node
                // (idempotent beside a stream that already rooted it) so the
                // cleanup below keeps the edge when no stream produced it.
                Record::AppliesTo {
                    from,
                    to,
                    properties,
                } => {
                    let (a, b) = (resolve(&from), resolve(&to));
                    if is_blacklisted(&a, None, &lang, opts)
                        || is_blacklisted(&b, None, &lang, opts)
                    {
                        skipped += 1;
                        continue;
                    }
                    materialise_language(&mut graph, &b, progress.as_deref_mut());
                    if !properties.is_empty() {
                        graph
                            .edge_properties
                            .insert(("applies-to", a.clone(), b.clone()), properties);
                    }
                    graph.applies_to.insert((a, b));
                }
                Record::Gates { from, to } => {
                    let (a, b) = (resolve(&from), resolve(&to));
                    if is_blacklisted(&a, None, &lang, opts)
                        || is_blacklisted(&b, None, &lang, opts)
                    {
                        skipped += 1;
                        continue;
                    }
                    graph.gates.insert((a, b));
                }
                Record::Satisfies { from, to } => {
                    let (a, b) = (resolve(&from), resolve(&to));
                    if is_blacklisted(&a, None, &lang, opts)
                        || is_blacklisted(&b, None, &lang, opts)
                    {
                        skipped += 1;
                        continue;
                    }
                    graph.satisfies.insert((a, b));
                }
                // Spine edges (GraphModel-SPEC.md).
                Record::DrivenBy {
                    from,
                    to,
                    properties,
                } => {
                    let (a, b) = (resolve(&from), resolve(&to));
                    if is_blacklisted(&a, None, &lang, opts)
                        || is_blacklisted(&b, None, &lang, opts)
                    {
                        skipped += 1;
                        continue;
                    }
                    if !properties.is_empty() {
                        graph
                            .edge_properties
                            .insert(("driven-by", a.clone(), b.clone()), properties);
                    }
                    graph.driven_by.insert((a, b));
                }
                Record::Represents {
                    from,
                    to,
                    properties,
                } => {
                    let (a, b) = (resolve(&from), resolve(&to));
                    if is_blacklisted(&a, None, &lang, opts)
                        || is_blacklisted(&b, None, &lang, opts)
                    {
                        skipped += 1;
                        continue;
                    }
                    if !properties.is_empty() {
                        graph
                            .edge_properties
                            .insert(("represents", a.clone(), b.clone()), properties);
                    }
                    graph.represents.insert((a, b));
                }
                // New-model §3.3 spec edges.
                Record::SpecImplementedBy {
                    from,
                    to,
                    properties,
                } => {
                    let (a, b) = (resolve(&from), resolve(&to));
                    if is_blacklisted(&a, None, &lang, opts)
                        || is_blacklisted(&b, None, &lang, opts)
                    {
                        skipped += 1;
                        continue;
                    }
                    if !properties.is_empty() {
                        graph
                            .edge_properties
                            .insert(("implemented-by", a.clone(), b.clone()), properties);
                    }
                    graph.spec_implemented_by.insert((a, b));
                }
                Record::Publishes {
                    from,
                    to,
                    properties,
                } => {
                    let (a, b) = (resolve(&from), resolve(&to));
                    if is_blacklisted(&a, None, &lang, opts)
                        || is_blacklisted(&b, None, &lang, opts)
                    {
                        skipped += 1;
                        continue;
                    }
                    if !properties.is_empty() {
                        graph
                            .edge_properties
                            .insert(("publishes", a.clone(), b.clone()), properties);
                    }
                    graph.publishes.insert((a, b));
                }
                Record::Subscribes {
                    from,
                    to,
                    properties,
                } => {
                    let (a, b) = (resolve(&from), resolve(&to));
                    if is_blacklisted(&a, None, &lang, opts)
                        || is_blacklisted(&b, None, &lang, opts)
                    {
                        skipped += 1;
                        continue;
                    }
                    if !properties.is_empty() {
                        graph
                            .edge_properties
                            .insert(("subscribes", a.clone(), b.clone()), properties);
                    }
                    graph.subscribes.insert((a, b));
                }
                // Target-model relationships (schema-rework SPEC §4).
                Record::Requires {
                    from,
                    to,
                    properties,
                } => {
                    let (a, b) = (resolve(&from), resolve(&to));
                    if is_blacklisted(&a, None, &lang, opts)
                        || is_blacklisted(&b, None, &lang, opts)
                    {
                        skipped += 1;
                        continue;
                    }
                    if !properties.is_empty() {
                        graph
                            .edge_properties
                            .insert(("requires", a.clone(), b.clone()), properties);
                    }
                    graph.requires.insert((a, b));
                }
                Record::Reads {
                    from,
                    to,
                    properties,
                } => {
                    let (a, b) = (resolve(&from), resolve(&to));
                    if is_blacklisted(&a, None, &lang, opts)
                        || is_blacklisted(&b, None, &lang, opts)
                    {
                        skipped += 1;
                        continue;
                    }
                    if !properties.is_empty() {
                        graph
                            .edge_properties
                            .insert(("reads", a.clone(), b.clone()), properties);
                    }
                    graph.reads.insert((a, b));
                }
                Record::Writes {
                    from,
                    to,
                    properties,
                } => {
                    let (a, b) = (resolve(&from), resolve(&to));
                    if is_blacklisted(&a, None, &lang, opts)
                        || is_blacklisted(&b, None, &lang, opts)
                    {
                        skipped += 1;
                        continue;
                    }
                    if !properties.is_empty() {
                        graph
                            .edge_properties
                            .insert(("writes", a.clone(), b.clone()), properties);
                    }
                    graph.writes.insert((a, b));
                }
                Record::IsRole {
                    from,
                    to,
                    properties,
                } => {
                    let (a, b) = (resolve(&from), resolve(&to));
                    if is_blacklisted(&a, None, &lang, opts)
                        || is_blacklisted(&b, None, &lang, opts)
                    {
                        skipped += 1;
                        continue;
                    }
                    if !properties.is_empty() {
                        graph
                            .edge_properties
                            .insert(("is-role", a.clone(), b.clone()), properties);
                    }
                    graph.is_role.insert((a, b));
                }
                Record::Realises {
                    from,
                    to,
                    properties,
                } => {
                    let (a, b) = (resolve(&from), resolve(&to));
                    if is_blacklisted(&a, None, &lang, opts)
                        || is_blacklisted(&b, None, &lang, opts)
                    {
                        skipped += 1;
                        continue;
                    }
                    if !properties.is_empty() {
                        graph
                            .edge_properties
                            .insert(("realises", a.clone(), b.clone()), properties);
                    }
                    graph.realises.insert((a, b));
                }
                // Task edges (SCHEMA.md): the transient plan tier's
                // assigned Agent, implemented Component and per-kind operation
                // rows. Their endpoints are canonical FQNs (no opaque id to
                // resolve); a blacklisted endpoint drops the row like any other
                // edge, and `finalize_graph` prunes the pairs the graph lacks.
                e @ (Record::AssignedTo { .. }
                | Record::Implements { .. }
                | Record::Target { .. }
                | Record::ModuleCreate { .. }
                | Record::ModuleModify { .. }
                | Record::ModuleDelete { .. }
                | Record::ModuleMove { .. }
                | Record::ModuleRename { .. }
                | Record::FileCreate { .. }
                | Record::FileModify { .. }
                | Record::FileDelete { .. }
                | Record::FileMove { .. }
                | Record::FileRename { .. }
                | Record::StructCreate { .. }
                | Record::StructModify { .. }
                | Record::StructDelete { .. }
                | Record::StructMove { .. }
                | Record::StructRename { .. }
                | Record::FunctionCreate { .. }
                | Record::FunctionModify { .. }
                | Record::FunctionDelete { .. }
                | Record::FunctionMove { .. }
                | Record::FunctionRename { .. }) => {
                    skipped += u64::from(!admit_task_record(&mut graph, &lang, opts, e));
                }
                _ => unreachable!("non-edge record reached the edge pass"),
            }
        }
    }
    let _ = std::fs::remove_file(&spool);

    // The final prune/validate pass runs HERE unless the caller deferred it; on
    // the splice path the deferred cached facts are merged first, then
    // the caller re-runs `finalize_graph`, so a freshly-emitted
    // edge to a cached symbol survives.
    match finalizer {
        Finalizer::Deferred => {}
        Finalizer::Full => finalize_graph(&mut graph),
        Finalizer::Delta(previous) => finalize_delta_graph(&mut graph, previous),
    }

    (
        graph,
        IngestReport {
            skipped,
            shadowed_modules,
            shadowed_functions,
        },
    )
}

/// A mutable `Graph` edge-set selector for one task-edge kind.
type TaskEdgeSetMut = fn(&mut Graph) -> &mut HashSet<(String, String)>;

/// Admit one task edge (SCHEMA.md) into the `Graph` edge set its kind
/// names. Returns `false` when a blacklisted endpoint dropped the row — the
/// same hygiene every other spooled edge applies. The endpoints are already
/// canonical FQNs, so no `resolve` is involved.
fn admit_task_record(graph: &mut Graph, lang: &str, opts: &IngestOptions, r: Record) -> bool {
    let (from, to, pick): (String, String, TaskEdgeSetMut) = match r {
        Record::AssignedTo { from, to } => (from, to, |g| &mut g.assigned_to),
        Record::Implements { from, to } => (from, to, |g| &mut g.implements),
        Record::Target { from, to } => (from, to, |g| &mut g.target),
        Record::ModuleCreate { from, to } => (from, to, |g| &mut g.module_create),
        Record::ModuleModify { from, to } => (from, to, |g| &mut g.module_modify),
        Record::ModuleDelete { from, to } => (from, to, |g| &mut g.module_delete),
        Record::ModuleMove { from, to } => (from, to, |g| &mut g.module_move),
        Record::ModuleRename { from, to } => (from, to, |g| &mut g.module_rename),
        Record::FileCreate { from, to } => (from, to, |g| &mut g.file_create),
        Record::FileModify { from, to } => (from, to, |g| &mut g.file_modify),
        Record::FileDelete { from, to } => (from, to, |g| &mut g.file_delete),
        Record::FileMove { from, to } => (from, to, |g| &mut g.file_move),
        Record::FileRename { from, to } => (from, to, |g| &mut g.file_rename),
        Record::StructCreate { from, to } => (from, to, |g| &mut g.struct_create),
        Record::StructModify { from, to } => (from, to, |g| &mut g.struct_modify),
        Record::StructDelete { from, to } => (from, to, |g| &mut g.struct_delete),
        Record::StructMove { from, to } => (from, to, |g| &mut g.struct_move),
        Record::StructRename { from, to } => (from, to, |g| &mut g.struct_rename),
        Record::FunctionCreate { from, to } => (from, to, |g| &mut g.function_create),
        Record::FunctionModify { from, to } => (from, to, |g| &mut g.function_modify),
        Record::FunctionDelete { from, to } => (from, to, |g| &mut g.function_delete),
        Record::FunctionMove { from, to } => (from, to, |g| &mut g.function_move),
        Record::FunctionRename { from, to } => (from, to, |g| &mut g.function_rename),
        other => unreachable!("non-task-edge record reached the edge pass: {other:?}"),
    };
    if is_blacklisted(&from, None, lang, opts) || is_blacklisted(&to, None, lang, opts) {
        return false;
    }
    pick(graph).insert((from, to));
    true
}

/// Drop the task-edge rows whose `(Task, to)` kind pair the schema does not
/// declare (the sibling of `filter_edges` for the twenty per-kind operation
/// tables, whose `to` kind is fixed).
///
/// The keep predicate reads the target's node **kind**, never its `status` or
/// location, so a task operation row keyed on a planned FQN survives unchanged
/// once the declaration realizes it at that FQN (the FQN is kept, the node
/// carries the declaration's own kind, and all five verbs of a kind share this
/// one predicate); a still-planned target is judged by the kind its placeholder
/// records.
fn filter_task_ops(
    graph: &Graph,
    edges: &HashSet<(String, String)>,
    to: NodeKind,
) -> HashSet<(String, String)> {
    filter_edges(graph, edges, |g, a, b| {
        kind_is(g, a, NodeKind::Task) && kind_is(g, b, to)
    })
}

/// The dangling-edge cleanup and spec/plan/spine edge validation (SPEC R2/R21,
/// §7). Split out so the splice path can merge cached facts first and
/// then finalize once — an edge to a symbol the target-only
/// spool did not emit must not be pruned before the cached unit lands.
///
/// Every validator resolves an endpoint through `graph.nodes` — the node the
/// FQN currently holds, i.e. the realized Module/File/Struct/Function — never
/// through a placeholder's `status` or missing location, so an edge keyed on a
/// planned FQN keeps resolving once the declaration lands: the renames/moves
/// destination (`target`), a Component's `implemented-by`
/// (`spec_implemented_by`), a Note's `details` (both endpoints exist), and a
/// parent's `contains` (a code pair in `valid_contains_pair`). The planned
/// record's parent `contains` is re-inserted on every build — after
/// `insert_node` even when the placeholder was already superseded — but it is
/// the same FQN-keyed pair onto the realized node, so that re-derivation is
/// idempotent and the retain still drops only a dangling or wrong-kind
/// endpoint.
pub(crate) fn finalize_graph(graph: &mut Graph) {
    // The closed-graph invariant (SPEC R2/R21): every surviving edge endpoint
    // must name a live node — a real Module/File/Struct/Function, an authored
    // or plan node, or a shared `UnresolvedTarget` placeholder. One membership
    // pass over this live-FQN set drops a vanished endpoint from every edge
    // table rather than leaving it dangling or fabricating a replacement
    // unresolved target. The per-table predicates below still enforce the
    // endpoint-kind pairing (`kind_is` looks the endpoint up in the same set).
    let live: HashSet<&str> = graph.nodes.keys().map(String::as_str).collect();

    // Drop edges whose endpoints do not exist (dangling ids, blacklisted nodes).
    // Containment is a strict tree: the code pairs (Language→Module,
    // Module→Module, Module→File, File→Struct, File→Function, Struct→Struct,
    // Struct→Function), the plan pairs (Plan→PlanPhase, PlanPhase→Task), the
    // requirement decomposition (Requirement→Requirement), the domain
    // ownership pairs (Group→Group/Entity/Service, Entity→Value), and the
    // solution hierarchy (System→Container→Component) (SPEC §7, R2, R21).
    graph.contains.retain(|(a, b)| {
        live.contains(a.as_str())
            && live.contains(b.as_str())
            && valid_contains_pair(&graph.nodes[a].kind, &graph.nodes[b].kind)
    });
    graph.calls.retain(|(a, b)| {
        live.contains(a.as_str())
            && live.contains(b.as_str())
            && ((graph.nodes[a].kind == NodeKind::Function
                && graph.nodes[b].kind == NodeKind::Function)
                || (graph.nodes[a].kind == NodeKind::Service
                    && graph.nodes[b].kind == NodeKind::Service)
                || (graph.nodes[a].kind == NodeKind::Actor
                    && graph.nodes[b].kind == NodeKind::Service))
    });
    graph.uses.retain(|(a, b)| {
        live.contains(a.as_str())
            && live.contains(b.as_str())
            && ((graph.nodes[b].kind == NodeKind::Struct
                && matches!(graph.nodes[a].kind, NodeKind::Function | NodeKind::Struct))
                || (graph.nodes[a].kind == NodeKind::Person
                    && graph.nodes[b].kind == NodeKind::Component)
                || (graph.nodes[a].kind == NodeKind::Struct
                    && graph.nodes[b].kind == NodeKind::File
                    && graph
                        .edge_properties
                        .get(&("uses", a.clone(), b.clone()))
                        .and_then(|p| p.get("kind"))
                        .is_some_and(|k| k == "copy" || crate::ps::is_file_edge_kind(k))))
    });
    graph.unresolved_calls.retain(|(a, b, _)| {
        live.contains(a.as_str())
            && live.contains(b.as_str())
            && graph.nodes[a].kind == NodeKind::Function
            && graph.nodes[b].kind == NodeKind::UnresolvedTarget
    });
    graph.unresolved_uses.retain(|(a, b)| {
        live.contains(a.as_str())
            && live.contains(b.as_str())
            && graph.nodes[b].kind == NodeKind::UnresolvedTarget
            && matches!(graph.nodes[a].kind, NodeKind::Function | NodeKind::Struct)
    });

    // Spec/plan edge validation (SPEC R2/R21). Spec records carry no ids, so
    // dangling here means a JSONL referenced a node that isn't in the graph.
    graph.details = filter_edges(graph, &graph.details, |g, a, b| {
        live.contains(a) && live.contains(b) && g.nodes[a].kind == NodeKind::Note
    });
    // An implementation constraint's `applies-to` target is a Language node
    // (materialised at admission when no scanned stream rooted it).
    graph.applies_to = filter_edges(graph, &graph.applies_to, |g, a, b| {
        kind_is(g, a, NodeKind::Constraint) && kind_is(g, b, NodeKind::Language)
    });
    graph.reviews = filter_edges(graph, &graph.reviews, |g, a, b| {
        live.contains(a) && live.contains(b) && g.nodes[a].kind == NodeKind::Feedback
    });
    graph.gates = filter_edges(graph, &graph.gates, |g, a, b| {
        kind_is(g, a, NodeKind::PlanPhase) && kind_is(g, b, NodeKind::PlanPhase)
    });
    graph.satisfies = filter_edges(graph, &graph.satisfies, |g, a, b| {
        kind_is(g, a, NodeKind::PlanPhase) && kind_is(g, b, NodeKind::Requirement)
    });

    // Spine edges (GraphModel-SPEC.md). `driven-by` runs Service →
    // Requirement; `represents` runs Actor → User and Person → Actor (both
    // endpoints must exist and carry the tier kinds).
    graph.driven_by = filter_edges(graph, &graph.driven_by, |g, a, b| {
        kind_is(g, a, NodeKind::Service) && kind_is(g, b, NodeKind::Requirement)
    });
    graph.represents = filter_edges(graph, &graph.represents, |g, a, b| {
        (kind_is(g, a, NodeKind::Actor) && kind_is(g, b, NodeKind::User))
            || (kind_is(g, a, NodeKind::Person) && kind_is(g, b, NodeKind::Actor))
    });

    // New-model §3.3 spec edges. SpecImplementedBy runs
    // Component → code; Publishes runs Service → Entity; Subscribes runs
    // Service/Actor → Entity.
    graph.spec_implemented_by = filter_edges(graph, &graph.spec_implemented_by, |g, a, b| {
        kind_is(g, a, NodeKind::Component)
            && live.contains(b)
            && matches!(
                g.nodes[b].kind,
                NodeKind::Module | NodeKind::File | NodeKind::Struct | NodeKind::Function
            )
    });
    graph.publishes = filter_edges(graph, &graph.publishes, |g, a, b| {
        kind_is(g, a, NodeKind::Service) && kind_is(g, b, NodeKind::Entity)
    });
    graph.subscribes = filter_edges(graph, &graph.subscribes, |g, a, b| {
        (kind_is(g, a, NodeKind::Service) || kind_is(g, a, NodeKind::Actor))
            && kind_is(g, b, NodeKind::Entity)
    });

    // Target-model §4 edges (schema-rework): the same dangling-drop and
    // endpoint-kind hygiene as the sibling spec edges.
    graph.requires = filter_edges(graph, &graph.requires, |g, a, b| {
        (kind_is(g, a, NodeKind::Stakeholder) || kind_is(g, a, NodeKind::User))
            && kind_is(g, b, NodeKind::Requirement)
    });
    graph.reads = filter_edges(graph, &graph.reads, |g, a, b| {
        kind_is(g, a, NodeKind::Service) && kind_is(g, b, NodeKind::Entity)
    });
    graph.writes = filter_edges(graph, &graph.writes, |g, a, b| {
        kind_is(g, a, NodeKind::Service) && kind_is(g, b, NodeKind::Entity)
    });
    graph.is_role = filter_edges(graph, &graph.is_role, |g, a, b| {
        matches!(
            g.nodes.get(a).map(|n| n.kind),
            Some(NodeKind::Container) | Some(NodeKind::Component)
        ) && kind_is(g, b, NodeKind::Role)
    });
    graph.realises = filter_edges(graph, &graph.realises, |g, a, b| {
        kind_is(g, a, NodeKind::Component) && kind_is(g, b, NodeKind::Service)
    });

    // Task edges (SCHEMA.md): the transient plan tier's assigned
    // Agent, implemented Component and per-kind operation rows. Same
    // dangling-drop and endpoint-kind hygiene as the sibling spec edges; the
    // operation/target targets may be planned code nodes (they are Module/
    // File/Struct/Function nodes carrying `status: planned`).
    graph.assigned_to = filter_edges(graph, &graph.assigned_to, |g, a, b| {
        kind_is(g, a, NodeKind::Task) && kind_is(g, b, NodeKind::Agent)
    });
    graph.implements = filter_edges(graph, &graph.implements, |g, a, b| {
        kind_is(g, a, NodeKind::Task) && kind_is(g, b, NodeKind::Component)
    });
    graph.target = filter_edges(graph, &graph.target, |g, a, b| {
        kind_is(g, a, NodeKind::Task)
            && matches!(
                g.nodes.get(b).map(|n| n.kind),
                Some(NodeKind::Module | NodeKind::File | NodeKind::Struct | NodeKind::Function)
            )
    });
    graph.module_create = filter_task_ops(graph, &graph.module_create, NodeKind::Module);
    graph.module_modify = filter_task_ops(graph, &graph.module_modify, NodeKind::Module);
    graph.module_delete = filter_task_ops(graph, &graph.module_delete, NodeKind::Module);
    graph.module_move = filter_task_ops(graph, &graph.module_move, NodeKind::Module);
    graph.module_rename = filter_task_ops(graph, &graph.module_rename, NodeKind::Module);
    graph.file_create = filter_task_ops(graph, &graph.file_create, NodeKind::File);
    graph.file_modify = filter_task_ops(graph, &graph.file_modify, NodeKind::File);
    graph.file_delete = filter_task_ops(graph, &graph.file_delete, NodeKind::File);
    graph.file_move = filter_task_ops(graph, &graph.file_move, NodeKind::File);
    graph.file_rename = filter_task_ops(graph, &graph.file_rename, NodeKind::File);
    graph.struct_create = filter_task_ops(graph, &graph.struct_create, NodeKind::Struct);
    graph.struct_modify = filter_task_ops(graph, &graph.struct_modify, NodeKind::Struct);
    graph.struct_delete = filter_task_ops(graph, &graph.struct_delete, NodeKind::Struct);
    graph.struct_move = filter_task_ops(graph, &graph.struct_move, NodeKind::Struct);
    graph.struct_rename = filter_task_ops(graph, &graph.struct_rename, NodeKind::Struct);
    graph.function_create = filter_task_ops(graph, &graph.function_create, NodeKind::Function);
    graph.function_modify = filter_task_ops(graph, &graph.function_modify, NodeKind::Function);
    graph.function_delete = filter_task_ops(graph, &graph.function_delete, NodeKind::Function);
    graph.function_move = filter_task_ops(graph, &graph.function_move, NodeKind::Function);
    graph.function_rename = filter_task_ops(graph, &graph.function_rename, NodeKind::Function);
}

/// The target-only counterpart of [`finalize_graph`].
///
/// A delta scan's spool emits only the changed files' facts, so the delta graph
/// has no node for the unchanged files' code — yet a delta-emitted edge may
/// target it. The full finalizer's "both endpoints must exist" prune would drop
/// such a cross-cut edge, so this finalizer judges code endpoints against the
/// **previous scan's universe** instead:
///
/// * a delta-emitted `unresolved_call`/`unresolved_use` whose target FQN+kind is
///   real in the delta graph or in [`PreviousScan::scanned`] becomes the
///   resolved `calls`/`uses` edge a full scan produces — the target node stays
///   absent, so the edge is deliberately left dangling for the splice's
///   DB-backed `endpoint_label`/`pair_allowed` to land against the seed. A
///   still-planned target (`previous.planned`, or a delta graph node carrying
///   `status: planned`) and a target absent from both universes stay
///   unresolved;
/// * the code-targeted authored edges — `details`, `reviews`,
///   `spec_implemented_by` — keep their target when it lives in the delta graph
///   or in `previous.scanned` ∪ `previous.planned`, and are dropped only when it
///   lives in neither. The target's kind resolves from the captured snapshot
///   when the delta graph has no node for it.
///
/// The exact endpoint-kind pairing a `calls`/`uses` table declares stays
/// deferred to the splice (the DB-backed `pair_allowed`); only the target kind
/// decides which table an unresolved reference flips into, because that is what
/// tells a full scan's re-resolution whether the edge is a call (Function) or a
/// use (Struct). Every other code edge and `contains` parent is left for the
/// universe-aware [`crate::cleanup::cleanup`].
pub(crate) fn finalize_delta_graph(graph: &mut Graph, previous: Option<&PreviousScan>) {
    // Re-resolve delta-emitted references against the full universe.
    let resolved_calls: Vec<(String, String)> = graph
        .unresolved_calls
        .iter()
        .filter(|(_, to, _)| delta_real_code_kind(graph, previous, to) == Some(NodeKind::Function))
        .map(|(from, to, _)| (from.clone(), to.clone()))
        .collect();
    for (from, to) in resolved_calls {
        graph
            .unresolved_calls
            .retain(|(f, t, _)| !(f == &from && t == &to));
        graph.calls.insert((from, to));
    }

    let resolved_uses: Vec<(String, String)> = graph
        .unresolved_uses
        .iter()
        .filter(|(_, to)| delta_real_code_kind(graph, previous, to) == Some(NodeKind::Struct))
        .map(|(from, to)| (from.clone(), to.clone()))
        .collect();
    for (from, to) in resolved_uses {
        graph.unresolved_uses.remove(&(from.clone(), to.clone()));
        graph.uses.insert((from, to));
    }

    // The reference GC mirrors the full scan's re-resolution: a shared
    // `UnresolvedTarget` row lives only while some unresolved edge names it, so
    // a now-resolved target's placeholder must not survive as a stray row.
    let referenced: HashSet<String> = graph
        .unresolved_calls
        .iter()
        .map(|(_, to, _)| to.clone())
        .chain(graph.unresolved_uses.iter().map(|(_, to)| to.clone()))
        .collect();
    graph
        .nodes
        .retain(|fqn, node| node.kind != NodeKind::UnresolvedTarget || referenced.contains(fqn));

    // Authored edges whose far endpoint may live only in the seed.
    graph.details = filter_edges(graph, &graph.details, |g, a, b| {
        kind_is(g, a, NodeKind::Note) && delta_universe_kind(g, previous, b).is_some()
    });
    graph.reviews = filter_edges(graph, &graph.reviews, |g, a, b| {
        kind_is(g, a, NodeKind::Feedback) && delta_universe_kind(g, previous, b).is_some()
    });
    graph.spec_implemented_by = filter_edges(graph, &graph.spec_implemented_by, |g, a, b| {
        kind_is(g, a, NodeKind::Component)
            && matches!(
                delta_universe_kind(g, previous, b),
                Some(NodeKind::Module | NodeKind::File | NodeKind::Struct | NodeKind::Function)
            )
    });
}

/// Maps a [`PreviousScan::kinds`] entry (`module`/`file`/`struct`/`function`)
/// back to its [`NodeKind`].
fn code_kind_from_label(label: Option<&str>) -> Option<NodeKind> {
    match label {
        Some("module") => Some(NodeKind::Module),
        Some("file") => Some(NodeKind::File),
        Some("struct") => Some(NodeKind::Struct),
        Some("function") => Some(NodeKind::Function),
        _ => None,
    }
}

/// The real (not still-planned) Implementation kind `fqn` resolves to across
/// the delta universe: the delta graph's node (an `UnresolvedTarget` placeholder
/// is not a declaration, so it falls through), else a [`PreviousScan::scanned`]
/// FQN whose kind comes from the captured snapshot. A `planned` delta node, a
/// `previous.planned` FQN, and an FQN in neither universe all yield `None`.
fn delta_real_code_kind(
    graph: &Graph,
    previous: Option<&PreviousScan>,
    fqn: &str,
) -> Option<NodeKind> {
    if let Some(node) = graph.nodes.get(fqn) {
        if node.kind == NodeKind::UnresolvedTarget {
            // Not a declaration — judge by the previous scan below.
        } else if node.status.as_deref() == Some("planned") {
            return None;
        } else {
            return Some(node.kind);
        }
    }
    let previous = previous?;
    if previous.scanned.contains(fqn) {
        code_kind_from_label(previous.kinds.get(fqn).map(String::as_str))
    } else {
        None
    }
}

/// The kind `fqn` resolves to across the delta universe for an authored code
/// edge: the delta graph's node (any status, so a planned target resolves) or a
/// code FQN recorded in the previous scan's kind map (`scanned` ∪ `planned`).
fn delta_universe_kind(
    graph: &Graph,
    previous: Option<&PreviousScan>,
    fqn: &str,
) -> Option<NodeKind> {
    if let Some(node) = graph.nodes.get(fqn)
        && node.kind != NodeKind::UnresolvedTarget
    {
        return Some(node.kind);
    }
    code_kind_from_label(previous?.kinds.get(fqn).map(String::as_str))
}

#[cfg(test)]
mod tests;
