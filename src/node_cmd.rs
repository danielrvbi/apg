//! `apg node` / `apg edge` — the durable mutation surface of the node-file
//! model (apg-projects SPEC §2.2/§4.1). Generic, type-as-argument: every write
//! routes through [`layers::write_project`] (guard → stale → validate → atomic
//! write → DB re-merge). These commands never touch the legacy `apg/specs/`,
//! `_invariants.jsonl`, or `apg/notes/` paths.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::artifacts::{self, ParsedArgs, parse_args};
use crate::layers::{self, InEdge, Layer, NodeFile, OutEdge, fqn};
use crate::schema::Record;
use crate::session;
use crate::specs;

fn require_apg_root() -> anyhow::Result<PathBuf> {
    let start = std::env::current_dir()?;
    specs::find_apg_root(&start)
        .ok_or_else(|| anyhow::anyhow!("no apg/ directory found from {}", start.display()))
}

/// `--property k=v` (repeatable) → the node-file `properties` metadata map.
fn parse_properties(p: &ParsedArgs) -> BTreeMap<String, String> {
    let mut props = BTreeMap::new();
    for kv in p.all("property") {
        if let Some((k, v)) = kv.split_once('=') {
            props.insert(k.to_string(), v.to_string());
        }
    }
    props
}

/// `--unset-property k` (repeatable) → the property keys to delete.
fn parse_unset_properties(p: &ParsedArgs) -> BTreeSet<String> {
    p.all("unset-property").into_iter().collect()
}

/// The shared property-edit helper for the update surfaces: MERGE
/// `--property k=v` (overwrite only the passed keys) and `--unset-property k`
/// (delete exactly the named keys) over `base`, preserving every other key.
/// Omitting `--unset-property` never drops a key. Reused by `node update` and
/// `edge update`.
///
/// An `--unset-property k` naming a key absent from `base` is refused (never a
/// silent no-op that reports success): the error names the keys present and,
/// when the requested key differs only by `_`/`-`, the stored spelling.
fn edit_properties(
    base: &BTreeMap<String, String>,
    p: &ParsedArgs,
) -> anyhow::Result<BTreeMap<String, String>> {
    let unset = parse_unset_properties(p);
    for k in &unset {
        if base.contains_key(k) {
            continue;
        }
        let present: Vec<&str> = base.keys().map(String::as_str).collect();
        let near = base
            .keys()
            .find(|have| have.replace('_', "-") == k.replace('_', "-"));
        let hint = match near {
            Some(have) => format!(" — did you mean `{have}`?"),
            None => String::new(),
        };
        anyhow::bail!(
            "--unset-property `{k}`: no such property (present: [{}]){hint}",
            present.join(", ")
        );
    }
    Ok(layers::merge_properties(base, &parse_properties(p), &unset))
}

/// Resolve a layer dir name to its [`Layer`] (closed catalog). Public so the
/// `tests/node_cmd_e2e.rs` integration crate reaches it as
/// `apg::node_cmd::resolve_layer`.
pub fn resolve_layer(dir: &str) -> anyhow::Result<Layer> {
    Layer::ALL
        .iter()
        .find(|l| l.layer_dir() == dir)
        .copied()
        .ok_or_else(|| anyhow::anyhow!("unknown layer `{dir}`"))
}

/// The supplied base's node for one identity. The caller's node set is the only
/// source (the on-disk `apg/layers/**` node set this invocation read inside its
/// write critical section) — pure list logic with
/// no `apg/layers/**` read and no `node_file_path` probe.
fn base_node(base: &[NodeFile], layer: Layer, node_type: &str, name: &str) -> Option<NodeFile> {
    base.iter()
        .find(|n| n.layer == layer.layer_dir() && n.node_type == node_type && n.name == name)
        .cloned()
}

pub fn cmd_node(args: &[String]) -> anyhow::Result<()> {
    let Some(_sub) = args.first().map(|s| s.as_str()) else {
        anyhow::bail!("usage: apg node <add|update|rm> …");
    };
    let apg_root = require_apg_root()?;
    // Every node mutation is a project-context act (R3). The guard runs BEFORE
    // the session opens and before any subcommand argument, endpoint or
    // existence resolution, so on a main checkout `node add`, `node update` and
    // `node rm` refuse as a context error — never as a missing-database or
    // absent-node error.
    crate::git::require_project_context(&apg_root)?;
    // `node rm`'s post-write feedback sweep deletes by the FQN the removal takes
    // out, derived from the same args the change builder parses. A short arg
    // list or unknown layer is left to the builder's own refusal.
    let mut removed: Option<String> = None;
    if args.first().map(String::as_str) == Some("rm") {
        let p = parse_args(&args[1..]);
        let pos = &p.positional;
        if pos.len() >= 3
            && let Ok(layer) = resolve_layer(&pos[0])
        {
            removed = Some(fqn(layer, &pos[1], &pos[2]));
        }
    }
    // A durable mutation runs through one per-invocation session: take the
    // blocking worktree lock FIRST and open the worktree database write-capable
    // under it (waiting behind a concurrent writer, never `EAGAIN`, so no
    // read-only handle ever races another writer's checkpoint recovery), build
    // the read-modify-write over the committed node set INSIDE that critical
    // section, write → commit → project through the held write handle, then
    // close the handle and release the lock. There is no liveness probe, no
    // routed forward and no at-most-once client id: the blocking lock
    // serialises writers.
    let (mut session, guard) = session::Session::open_for_write(&apg_root)?;
    let applied = build_change(&apg_root, "node", args).and_then(|change| {
        session.write_through(&guard, &change.writes, &change.deletes)?;
        Ok(change)
    });
    // Close the write-capable handle BEFORE releasing the flock: lbug's own
    // database lock is non-blocking, so a writer queued on the flock must not
    // wake at release and find this process's handle still open. Dropping the
    // session (and its database) then the guard closes the handle, then
    // releases the lock — even when the change failed to build or write, so the
    // original error stays primary.
    drop(session);
    drop(guard);
    let change = applied?;
    // Feedback follows its target: the removal has landed and its write handle
    // is closed, so delete every `Feedback` whose `Reviews` edge targets the
    // removed node — the same [`feedback_reviewing`] selection `node_rm_change`
    // counted, so the counted and deleted sets cannot diverge. Only a mirror
    // that lost records is rewritten, and only through the re-ingest funnel
    // (never the bare `specs::write_jsonl`, which would leave the branch graph
    // stale); no `ArtifactDb` stays live across that funnel. The removal's
    // projection already left the target absent, so no feedback can be added
    // for it between the count and this deletion.
    if let Some(removed) = removed {
        let _lock = artifacts::acquire_spec_lock(&apg_root)?;
        if let Ok(identity) = crate::git::repo_identity(&apg_root)
            && let Some(project) = identity.branch.as_deref()
        {
            for mirror in specs::project_transient_files(&apg_root, project) {
                if !mirror.exists() {
                    continue;
                }
                let stored = specs::read_jsonl(&mirror)?;
                let doomed: BTreeSet<String> =
                    feedback_reviewing(&stored, &removed).into_iter().collect();
                if doomed.is_empty() {
                    continue;
                }
                let kept: Vec<Record> = stored
                    .into_iter()
                    .filter(|r| match r {
                        Record::Feedback { fqn, .. } => !doomed.contains(fqn),
                        Record::Reviews { to, .. } => to != &removed,
                        _ => true,
                    })
                    .collect();
                artifacts::write_jsonl_and_reingest(&apg_root, &mirror, project, &kept)?;
            }
        }
    }
    println!("{}", change.message);
    // Write-time advisories — the node-add/update wording advisory alone — print
    // on the caller's stderr after the output: one per line, verbatim, already
    // beginning `apg: warning: …`. They are advisory only and never block or
    // alter the write's result. A `node rm` no longer warns about feedback: it
    // reports the deleted-feedback count in its message and deletes the
    // reviewing Feedback together with its `Reviews` edge (the sweep above).
    for warning in &change.warnings {
        eprintln!("{warning}");
    }
    Ok(())
}

pub fn cmd_edge(args: &[String]) -> anyhow::Result<()> {
    let Some(_sub) = args.first().map(|s| s.as_str()) else {
        anyhow::bail!("usage: apg edge <add|update|rm> …");
    };
    let apg_root = require_apg_root()?;
    // Every edge mutation is a project-context act (R3). The guard runs BEFORE
    // the session opens and before either endpoint is looked up, so on a main
    // checkout `edge add`, `edge update` and `edge rm` refuse as a context
    // error — never as a missing-database or absent-node/edge error.
    crate::git::require_project_context(&apg_root)?;
    // A durable mutation runs through one per-invocation session: take the
    // blocking worktree lock FIRST and open the worktree database write-capable
    // under it (waiting behind a concurrent writer, never `EAGAIN`, so no
    // read-only handle ever races another writer's checkpoint recovery), build
    // the read-modify-write over the committed node set INSIDE that critical
    // section, write → commit → project through the held write handle, then
    // close the handle and release the lock. There is no liveness probe, no
    // routed forward and no at-most-once client id: the blocking lock
    // serialises writers.
    let (mut session, guard) = session::Session::open_for_write(&apg_root)?;
    let applied = build_change(&apg_root, "edge", args).and_then(|change| {
        session.write_through(&guard, &change.writes, &change.deletes)?;
        Ok(change)
    });
    // Close the write-capable handle BEFORE releasing the flock: lbug's own
    // database lock is non-blocking, so a writer queued on the flock must not
    // wake at release and find this process's handle still open. Dropping the
    // session (and its database) then the guard closes the handle, then
    // releases the lock — even when the change failed to build or write, so the
    // original error stays primary.
    drop(session);
    drop(guard);
    let change = applied?;
    println!("{}", change.message);
    // Write-time advisories print on the caller's stderr after the output —
    // one per line, verbatim, already beginning `apg: warning: …`. They are
    // advisory only and never block or alter the write's result.
    for warning in &change.warnings {
        eprintln!("{warning}");
    }
    Ok(())
}

/// A complete logical mutation: the node files to write, the paths to delete,
/// the write-time advisories to surface to the caller, and the human message the
/// command prints. Building the change only READS the store (existence checks +
/// RMW); applying it is the durable sequence. The command builds a change and
/// applies it itself in the same invocation.
pub struct Change {
    pub writes: Vec<NodeFile>,
    pub deletes: Vec<PathBuf>,
    /// Write-time advisories built beside the write — the node-add/update
    /// wording advisory alone. They ride in the change so the command that built
    /// it prints them on its own stderr after the result line — they never block
    /// the write. A `node rm` no longer warns about feedback: it reports the
    /// deleted-feedback count in its message (the [`feedback_reviewing`]
    /// selection) and deletes the reviewing Feedback together with its `Reviews`
    /// edge.
    pub warnings: Vec<String>,
    pub message: String,
}

/// Build the complete change for one `node`/`edge` mutation (the shared
/// read-modify-write). It supplies `build_change_over` the on-disk node set as
/// its base ([`layers::read_existing_nodes`]), preserving the existence checks
/// and read-modify-write over `apg/layers/**`.
///
/// The `node rm` feedback selection sources its records from the worktree's
/// `.trans` feedback mirrors (the git branch names the project): the removal's
/// deleted-feedback count and its deletion of the reviewing Feedback
/// ([`feedback_reviewing`]) both read this set — it produces no warning. Every
/// other subcommand passes an empty set, so `.trans` is read only for
/// `node rm`. A malformed `.trans` record still fails loudly through
/// [`specs::read_jsonl`].
pub fn build_change(apg_root: &Path, kind: &str, args: &[String]) -> anyhow::Result<Change> {
    let base = layers::read_existing_nodes(apg_root)?;
    // The command's own `.trans` source for the node-rm deleted-feedback count
    // and deletion (selected through `feedback_reviewing`; moved out of
    // `node_rm_change`). Read ONLY for `node rm`; the loud-on-malformed
    // `read_jsonl` error still propagates.
    let feedback: Vec<Record> = if kind == "node" && args.first().map(String::as_str) == Some("rm")
    {
        let mut records: Vec<Record> = Vec::new();
        if let Ok(identity) = crate::git::repo_identity(apg_root)
            && let Some(project) = identity.branch.as_deref()
        {
            for file in specs::project_transient_files(apg_root, project) {
                if file.exists() {
                    records.extend(specs::read_jsonl(&file)?);
                }
            }
        }
        records
    } else {
        Vec::new()
    };
    build_change_over(&base, &feedback, apg_root, kind, args)
}

/// Base-supplied twin of [`build_change`]: the same dispatch, but every arm
/// threads the caller-supplied `base` node set — the on-disk `apg/layers/**`
/// node set this invocation read inside its write critical section — to its
/// change builder, so a mutation's existence checks and read-modify-write
/// resolve against that base directly rather than re-reading `apg/layers/**` on
/// disk.
///
/// The caller-supplied `feedback` record set is threaded to the `node rm` arm
/// as the input to the removal's deleted-feedback count and deletion (through
/// [`feedback_reviewing`]): the removal reports that count and deletes the
/// reviewing Feedback together with its `Reviews` edge, and produces no
/// warning. Every other arm ignores it. The builder itself performs no `.trans`
/// read — [`build_change`] supplies the records.
pub fn build_change_over(
    base: &[NodeFile],
    feedback: &[Record],
    apg_root: &Path,
    kind: &str,
    args: &[String],
) -> anyhow::Result<Change> {
    let Some(sub) = args.first().map(|s| s.as_str()) else {
        anyhow::bail!("usage: apg {kind} <add|update|rm> …");
    };
    let rest = &args[1..];
    match (kind, sub) {
        ("node", "add") => node_add_change(base, rest),
        ("node", "update") => node_update_change(base, rest),
        ("node", "rm") => node_rm_change(base, feedback, apg_root, rest),
        ("edge", "add") => edge_add_change(base, rest),
        ("edge", "update") => edge_update_change(base, rest),
        ("edge", "rm") => edge_rm_change(base, rest),
        (_, other) => anyhow::bail!("unknown apg {kind} subcommand: {other}"),
    }
}

/// Persist a built change through the write-through path and print its message.
fn apply_change(apg_root: &Path, change: Change) -> anyhow::Result<()> {
    layers::write_project(apg_root, &change.writes, &change.deletes)?;
    println!("{}", change.message);
    Ok(())
}

/// `apg node add <layer> <type> <name> [--body B] [--property k=v]*` — refuses
/// when the FQN already exists (existence is never an implicit upsert; a
/// re-add full-replaces the file and drops its edges).
///
/// Admission checks the candidate against the supplied **committed model** — the
/// node set a per-invocation write reads from `apg/layers/**` (the system of
/// record) inside its write critical section — never a database row or another
/// invocation's in-flight state
/// (`requirements.requirement.admission-checks-the-model-not-persistence`). The
/// identity must be absent from the model ([`layers::refuse_if_present`]), and
/// the candidate itself must pass the same per-node structural rules the write
/// funnel applies ([`layers::validate_node`]: name allowlist, type-in-layer,
/// kind attributes, uniqueness). The whole-model minimums stay with
/// `apg spec lint` and the merge gate
/// (`domain.constraint.admission-holds-no-persistence-invariant`). Pure list
/// logic — it never reads `apg/layers/**` and never probes `node_file_path`, so
/// it cannot observe a node file the model does not carry.
fn node_add_change(base: &[NodeFile], args: &[String]) -> anyhow::Result<Change> {
    let p = parse_args(args);
    let pos = &p.positional;
    if pos.len() < 3 {
        anyhow::bail!("usage: apg node add <layer> <type> <name> [--body …] [--property k=v]*");
    }
    let layer = resolve_layer(&pos[0])?;
    let f = fqn(layer, &pos[1], &pos[2]);
    // Identity admission against the committed model alone: the whole
    // read-modify-write runs inside the caller's write critical section, so the
    // model cannot move between this check and the write (no internal lock
    // acquire — `cmd_node` is the single acquisition site).
    layers::refuse_if_present(
        base_node(base, layer, &pos[1], &pos[2]).is_some(),
        &f,
        "apg node update",
        "apg node rm",
    )?;
    // The model's identity universe the shared node rules resolve uniqueness
    // over — the candidate's identity is absent by the gate above, so this is
    // exactly the committed model.
    let universe: BTreeSet<(Layer, String, String)> = base
        .iter()
        .map(|n| {
            Ok((
                resolve_layer(&n.layer)?,
                n.node_type.clone(),
                n.name.clone(),
            ))
        })
        .collect::<anyhow::Result<_>>()?;
    let node = NodeFile {
        layer: layer.layer_dir().to_string(),
        node_type: pos[1].clone(),
        name: pos[2].clone(),
        body: p.get("body").unwrap_or_default(),
        properties: parse_properties(&p),
        out: Vec::new(),
        in_edges: Vec::new(),
    };
    // Structural admission against that same model — the identical rule set and
    // wording the write funnel's `validate_change_over` applies, so an invalid
    // candidate is refused before anything is written.
    layers::validate_node(layer, &pos[1], &pos[2], &node.properties, &universe)?;
    // Advisory-only wording warning (R1/R5): a proposed tier-1-3 body carrying
    // likely-flagged wording rides in the returned [`Change`], but the write
    // proceeds unchanged — the author decides. The selection mirrors
    // `apg spec lint` ([`crate::spec_lint::tier_body_warning`]), so a
    // constraint is exempt (a negative rule lives legitimately in a
    // layer-scoped constraint, R2). Carrying it (rather than printing here)
    // keeps the warning in the returned [`Change`], which `cmd_node` prints on
    // its own stderr while the add completes.
    let mut warnings = Vec::new();
    if let Some(msg) = crate::spec_lint::tier_body_warning(layer.layer_dir(), &pos[1], &node.body) {
        warnings.push(format!("apg: warning: {f}: {msg}"));
    }
    Ok(Change {
        writes: vec![node],
        deletes: Vec::new(),
        warnings,
        message: format!("Added node {f}"),
    })
}

/// `apg node update <layer> <type> <name> [--body B] [--property k=v]*
/// [--unset-property k]*` — body/properties only, edge-preserving: the
/// identity (`layer`/`type`/`name`) and every out/in edge are immutable;
/// properties MERGE with an explicit unset. Refuses an absent node.
///
/// The node's existence and base content resolve against the supplied
/// **committed model** — the node set a per-invocation write reads from
/// `apg/layers/**` (the system of record) inside its write critical section —
/// never a database row or another invocation's in-flight state
/// (`requirements.requirement.admission-checks-the-model-not-persistence`): an
/// identity is present exactly when the model carries it, and the refusal and
/// the edge-preserving body/properties merge are applied over that node rather
/// than a fresh disk read. The merged candidate then passes the same per-node
/// structural rules the write funnel applies ([`layers::validate_node`]: name
/// allowlist, type-in-layer, kind attributes, uniqueness) against that model —
/// an update overwrites its identity in place, so its own presence is removed
/// from the uniqueness universe rather than tripping it. The whole-model
/// minimums stay with `apg spec lint` and the merge gate
/// (`domain.constraint.admission-holds-no-persistence-invariant`). Pure list
/// logic — it never reads `apg/layers/**` and never probes `node_file_path`, so
/// it cannot observe a node file the model does not carry.
fn node_update_change(base: &[NodeFile], args: &[String]) -> anyhow::Result<Change> {
    let p = parse_args(args);
    let pos = &p.positional;
    if pos.len() < 3 {
        anyhow::bail!(
            "usage: apg node update <layer> <type> <name> [--body …] [--property k=v]* [--unset-property k]*"
        );
    }
    let layer = resolve_layer(&pos[0])?;
    let f = fqn(layer, &pos[1], &pos[2]);
    let body = p.get("body");
    // Resolve the node's existence and base content from the committed model
    // alone: the identity is present exactly when the model carries it, and the
    // refusal and the edge-preserving body/properties merge are applied over that
    // node rather than a fresh disk read.
    let Some(mut updated) = base_node(base, layer, &pos[1], &pos[2]) else {
        anyhow::bail!("node `{f}` does not exist — use `apg node add` to create it");
    };
    if let Some(body) = body.as_deref() {
        updated.body = body.to_string();
    }
    updated.properties = edit_properties(&updated.properties, &p)?;
    // The model's identity universe the shared node rules resolve uniqueness
    // over — the updated identity is removed because an in-place overwrite must
    // not trip its own uniqueness rule (mirrors `validate_change_over`).
    let mut universe: BTreeSet<(Layer, String, String)> = base
        .iter()
        .map(|n| {
            Ok((
                resolve_layer(&n.layer)?,
                n.node_type.clone(),
                n.name.clone(),
            ))
        })
        .collect::<anyhow::Result<_>>()?;
    universe.remove(&(layer, pos[1].clone(), pos[2].clone()));
    // Structural admission against that same model — the identical rule set and
    // wording the write funnel's `validate_change_over` applies, so an invalid
    // merged candidate (e.g. an `--property kind=…` that breaks a node's kind
    // attribute) is refused before anything is written.
    layers::validate_node(layer, &pos[1], &pos[2], &updated.properties, &universe)?;
    // Advisory-only wording warning (R1/R5): when the supplied `--body` carries
    // likely-flagged wording, carry the shared advisory in the returned
    // [`Change`] but let the update proceed unchanged — the author decides. Only
    // `--body` carries wording, so an update with no body is silent; the
    // selection mirrors `apg spec lint` ([`crate::spec_lint::tier_body_warning`]).
    // Carrying it (rather than printing here) keeps the warning in the returned
    // [`Change`], which `cmd_node` prints on its own stderr while the update
    // completes.
    let mut warnings = Vec::new();
    if let Some(b) = body.as_deref()
        && let Some(msg) = crate::spec_lint::tier_body_warning(layer.layer_dir(), &pos[1], b)
    {
        warnings.push(format!("apg: warning: {f}: {msg}"));
    }
    Ok(Change {
        writes: vec![updated],
        deletes: Vec::new(),
        warnings,
        message: format!("Updated node {f}"),
    })
}

/// The `Feedback` FQNs whose `Reviews` edge targets `target`, sorted and
/// de-duplicated: the one selection an explicit removal reports and deletes by,
/// so the counted and deleted sets cannot diverge. Pure list logic over the
/// caller-supplied transient records.
fn feedback_reviewing(feedback: &[Record], target: &str) -> Vec<String> {
    let mut items: BTreeSet<String> = BTreeSet::new();
    for r in feedback {
        let Record::Feedback { fqn: item, .. } = r else {
            continue;
        };
        if feedback
            .iter()
            .any(|e| matches!(e, Record::Reviews { from, to } if from == item && to == target))
        {
            items.insert(item.clone());
        }
    }
    items.into_iter().collect()
}

/// `apg node rm <layer> <type> <name>` — remove the node file and rewrite every
/// file that references it (drop the incident edges), one atomic mutation.
///
/// The node's existence resolves against the caller-supplied `base` node set
/// alone (the on-disk `apg/layers/**` node set this invocation read inside its
/// write critical section): an identity is present
/// exactly when the base carries it. The incident-edge rewrite iterates that same
/// base, so the removal drops every edge half the base records. The builder never
/// reads `apg/layers/**` and never probes `node_file_path`, so it cannot observe
/// a node file the caller's base does not carry.
///
/// The message reports how many `Feedback` records review the removed node,
/// selected through [`feedback_reviewing`] over the caller-supplied `feedback`
/// set — the same selection the removal deletes by, so the reported count and
/// the deleted set cannot diverge. The builder performs no disk/git I/O;
/// `apg_root` is still needed to compute the deleted file's path.
fn node_rm_change(
    base: &[NodeFile],
    feedback: &[Record],
    apg_root: &Path,
    args: &[String],
) -> anyhow::Result<Change> {
    let p = parse_args(args);
    let pos = &p.positional;
    if pos.len() < 3 {
        anyhow::bail!("usage: apg node rm <layer> <type> <name>");
    }
    let layer = resolve_layer(&pos[0])?;
    let f = fqn(layer, &pos[1], &pos[2]);

    // Count the feedback that follows the removed node through the one shared
    // selector: the count the removal reports and the set it deletes are the
    // same selection, so they cannot diverge. The records come from the
    // caller-supplied effective `feedback` set ([`build_change`] supplies the
    // project's `.trans` records); an empty set reports zero.
    let feedback_deleted = feedback_reviewing(feedback, &f).len();

    // Refuse an absent identity against the caller-supplied base alone,
    // mirroring `node_update_change`: the identity is present exactly when the
    // base carries it.
    if base_node(base, layer, &pos[1], &pos[2]).is_none() {
        anyhow::bail!("node `{f}` does not exist — use `apg node add` to create it");
    }

    let mut deletes = vec![layers::node_file_path(apg_root, layer, &pos[1], &pos[2])];
    let mut writes: Vec<NodeFile> = Vec::new();
    // Rewrite incident edges over the caller-supplied base: every edge half the
    // base records is dropped. The deleted identity's own node is skipped.
    for node in base {
        let node_fqn = fqn(resolve_layer(&node.layer)?, &node.node_type, &node.name);
        if node_fqn == f {
            continue; // the deleted node itself — dropped, not rewritten.
        }
        let mut changed = false;
        let mut nf = node.clone();
        nf.out.retain(|oe| {
            let keep = oe.target != f;
            changed |= !keep;
            keep
        });
        nf.in_edges.retain(|ie| {
            let keep = ie.source != f;
            changed |= !keep;
            keep
        });
        if changed {
            writes.push(nf);
        }
    }

    let deletes: Vec<PathBuf> = std::mem::take(&mut deletes);
    Ok(Change {
        writes,
        deletes,
        warnings: Vec::new(),
        message: format!("Removed node {f} (deleted {feedback_deleted} feedback record(s))"),
    })
}

/// Read an edge endpoint: an authored node (`<layer>.<type>.<name>`) or, when it
/// does not parse, a code FQN (`implemented-by`/`details` targets). An authored
/// endpoint resolves against the caller-supplied `base` node set alone (the
/// on-disk `apg/layers/**` node set this invocation read inside its write
/// critical section): an identity is present exactly
/// when the base carries it. This is pure list logic — it never reads
/// `apg/layers/**` and never probes `node_file_path`, so it cannot observe a node
/// file the caller's base does not carry. A code FQN resolves to no node file.
/// Infallible.
fn read_endpoint(base: &[NodeFile], f: &str) -> Option<NodeFile> {
    match layers::parse_fqn(f) {
        Ok((layer, node_type, name)) => base_node(base, layer, &node_type, &name),
        Err(_) => None, // code FQN — no node file.
    }
}

/// `apg edge add <kind> <from> <to> [--property k=v]*` — add the out-edge to the
/// source's file and the matching in-edge to the target's file (both halves).
/// Refuses a duplicate `(kind, from, to)` on the source's out-half (the edge is
/// identified by that triple; re-adding duplicates both halves).
///
/// Both endpoints resolve against the caller-supplied `base` node set alone (the
/// on-disk `apg/layers/**` node set this invocation read inside its write
/// critical section) via [`read_endpoint`]: an
/// identity is present exactly when the base carries it. Pure list logic — it
/// never reads `apg/layers/**` and never probes `node_file_path`, so it cannot
/// observe a node file the caller's base does not carry. The duplicate-triple
/// refusal is evaluated on the source's resolved out-half.
fn edge_add_change(base: &[NodeFile], args: &[String]) -> anyhow::Result<Change> {
    let p = parse_args(args);
    let pos = &p.positional;
    if pos.len() < 3 {
        anyhow::bail!("usage: apg edge add <kind> <from> <to> [--property k=v]*");
    }
    let kind = pos[0].as_str();
    let from = pos[1].as_str();
    let to = pos[2].as_str();
    let props = parse_properties(&p);

    let (src_layer, src_type, src_name) = layers::parse_fqn(from)?;
    // This source-file read-push-write RMW (and the target in-half write below)
    // runs inside the write's blocking critical section, so
    // the shared endpoint file is never read outside that scope. The read
    // resolves against the caller-supplied `base`; an identity the base does not
    // carry refuses.
    let mut source = base_node(base, src_layer, &src_type, &src_name).ok_or_else(|| {
        anyhow::anyhow!("node `{from}` does not exist — use `apg node add` to create it")
    })?;
    layers::refuse_if_present(
        source
            .out
            .iter()
            .any(|oe| oe.kind == kind && oe.target == to),
        &format!("edge {kind} {from} -> {to}"),
        "apg edge update",
        "apg edge rm",
    )?;
    source.out.push(OutEdge {
        kind: kind.to_string(),
        target: to.to_string(),
        properties: props.clone(),
    });

    let mut writes = vec![source];
    if let Some(mut target) = read_endpoint(base, to) {
        target.in_edges.push(InEdge {
            kind: kind.to_string(),
            source: from.to_string(),
            properties: props,
        });
        writes.push(target);
    }

    Ok(Change {
        writes,
        deletes: Vec::new(),
        warnings: Vec::new(),
        message: format!("Added edge {kind} {from} -> {to}"),
    })
}

/// `apg edge update <kind> <from> <to> --property k=v [--unset-property k]*` —
/// properties only: `kind`/`from`/`to` are immutable identity. Rewrites the
/// source out-half and the target in-half to the same MERGEd property map in
/// one atomic mutation. Refuses an absent edge.
///
/// Both endpoints resolve against the caller-supplied `base` node set alone (the
/// on-disk `apg/layers/**` node set this invocation read inside its write
/// critical section) via [`read_endpoint`]: the
/// source out-half is read from that base (so an edge the base records is found
/// and its properties merge there), and an identity the base does not carry
/// yields nothing. Pure list logic — it never reads `apg/layers/**` and never
/// probes `node_file_path`, so it cannot observe a node file the caller's base
/// does not carry.
fn edge_update_change(base: &[NodeFile], args: &[String]) -> anyhow::Result<Change> {
    let p = parse_args(args);
    let pos = &p.positional;
    if pos.len() < 3 {
        anyhow::bail!(
            "usage: apg edge update <kind> <from> <to> [--property k=v]* [--unset-property k]*"
        );
    }
    let kind = pos[0].as_str();
    let from = pos[1].as_str();
    let to = pos[2].as_str();

    let (src_layer, src_type, src_name) = layers::parse_fqn(from)?;
    let mut source = base_node(base, src_layer, &src_type, &src_name).ok_or_else(|| {
        anyhow::anyhow!("node `{from}` does not exist — use `apg node add` to create it")
    })?;
    let idx = source
        .out
        .iter()
        .position(|oe| oe.kind == kind && oe.target == to)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "edge {kind} {from} -> {to} does not exist — use `apg edge add` to create it"
            )
        })?;
    // MERGE the passed keys over the edge's current out-half properties; both
    // halves must end up with the identical map (pairing requires it).
    let merged = edit_properties(&source.out[idx].properties, &p)?;
    source.out[idx].properties = merged.clone();

    let mut writes = vec![source];
    if let Some(mut target) = read_endpoint(base, to) {
        let Some(in_edge) = target
            .in_edges
            .iter_mut()
            .find(|ie| ie.kind == kind && ie.source == from)
        else {
            anyhow::bail!(
                "edge {kind} {from} -> {to}: the target `{to}` has no matching in-half — the store is not pairing-consistent"
            );
        };
        in_edge.properties = merged;
        writes.push(target);
    }

    Ok(Change {
        writes,
        deletes: Vec::new(),
        warnings: Vec::new(),
        message: format!("Updated edge {kind} {from} -> {to}"),
    })
}

/// `apg edge rm <kind> <from> <to>` — drop the out-edge from the source and the
/// in-edge from the target, one atomic mutation.
///
/// Both endpoints resolve against the caller-supplied `base` node set alone (the
/// on-disk `apg/layers/**` node set this invocation read inside its write
/// critical section) via [`read_endpoint`]: the
/// source out-half is read from that base (so an edge the base records is found
/// and dropped from it), and an identity the base does not carry yields nothing.
/// Pure list logic — it never reads `apg/layers/**` and never probes
/// `node_file_path`, so it cannot observe a node file the caller's base does not
/// carry.
fn edge_rm_change(base: &[NodeFile], args: &[String]) -> anyhow::Result<Change> {
    let p = parse_args(args);
    let pos = &p.positional;
    if pos.len() < 3 {
        anyhow::bail!("usage: apg edge rm <kind> <from> <to>");
    }
    let kind = pos[0].as_str();
    let from = pos[1].as_str();
    let to = pos[2].as_str();

    let (src_layer, src_type, src_name) = layers::parse_fqn(from)?;
    let mut source = base_node(base, src_layer, &src_type, &src_name).ok_or_else(|| {
        anyhow::anyhow!("node `{from}` does not exist — use `apg node add` to create it")
    })?;
    source
        .out
        .retain(|oe| !(oe.kind == kind && oe.target == to));

    let mut writes = vec![source];
    if let Some(mut target) = read_endpoint(base, to) {
        target
            .in_edges
            .retain(|ie| !(ie.kind == kind && ie.source == from));
        writes.push(target);
    }

    Ok(Change {
        writes,
        deletes: Vec::new(),
        warnings: Vec::new(),
        message: format!("Removed edge {kind} {from} -> {to}"),
    })
}

// ---------------------------------------------------------------------------
// Test-facing command wrappers: the `node_add`/`edge_add` command shapes
// (build the change, persist it through `write_project`, print). They keep the
// integration tests' command shape unchanged and are compiled unconditionally
// (`pub`) so the `tests/node_cmd_e2e.rs` integration crate reaches them.
// ---------------------------------------------------------------------------

pub fn node_add(apg_root: &Path, args: &[String]) -> anyhow::Result<()> {
    apply_change(
        apg_root,
        node_add_change(&layers::read_existing_nodes(apg_root)?, args)?,
    )
}

pub fn node_update(apg_root: &Path, args: &[String]) -> anyhow::Result<()> {
    apply_change(
        apg_root,
        node_update_change(&layers::read_existing_nodes(apg_root)?, args)?,
    )
}

pub fn edge_add(apg_root: &Path, args: &[String]) -> anyhow::Result<()> {
    apply_change(
        apg_root,
        edge_add_change(&layers::read_existing_nodes(apg_root)?, args)?,
    )
}

pub fn edge_update(apg_root: &Path, args: &[String]) -> anyhow::Result<()> {
    apply_change(
        apg_root,
        edge_update_change(&layers::read_existing_nodes(apg_root)?, args)?,
    )
}

#[cfg(test)]
mod tests;
