//! E2E tests for `apg plan`. Real I/O only; every test is `#[ignore]`d and
//! runs through `cargo test-e2e`.

mod common;

use apg::artifacts;
use apg::graph::{Graph, Location, Node, NodeKind};
use apg::layers;
use apg::load;
use apg::plan_cmd::*;
use apg::schema::Record;
use apg::specs;
use apg::testutil::{self, Repo, ScratchGuard, av, nf, task_recs, with_cwd, wt_commit_paths};
use lbug::Connection;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A temp repo with a real project context for `foo` (R4 — non-git
/// fixtures are gone): the worktree on branch `foo` carries a real DB
/// (Module/File/Struct + an UnresolvedTarget) and a fresh scan_meta.
/// Returns `(wt_apg_root, repo, wt_root)`. Tags are module-prefixed so
/// parallel tests in other modules never collide on a temp dir.
fn fixture(name: &str) -> (PathBuf, Repo, PathBuf) {
    let repo = Repo::new(&format!("plan-{name}"));
    let wt = repo.start_project("foo");
    db_at(&wt);
    testutil::write_scan_meta(
        &wt.join(specs::LAYOUT),
        Some(&repo.head_sha()),
        true,
        "2026-09-07T00:00:00Z",
    );
    (wt.join(specs::LAYOUT), repo, wt)
}

/// A project context for plan tests that never open the branch DB: a real
/// git repo whose worktree `foo` on branch `foo` hosts the transient
/// `.trans/plans` store, but with NO code DB — so every plan write takes
/// the JSONL-only path (`write_jsonl_and_reingest` skips both the
/// projection and the stale gate when `db.lbug` is absent). Returns
/// `(wt_apg_root, repo, wt_root)`.
fn plan_store_fixture(name: &str) -> (PathBuf, Repo, PathBuf) {
    let repo = Repo::new(&format!("plan-{name}"));
    let wt = repo.start_project("foo");
    (wt.join(specs::LAYOUT), repo, wt)
}

/// The authored/transient DB labels a full tree re-projection detaches before
/// re-merging — the code graph's own labels are never touched.
const AUTHORED_LABELS: &[&str] = &[
    "Requirement",
    "Stakeholder",
    "User",
    "Note",
    "DomainGroup",
    "Entity",
    "Value",
    "Service",
    "System",
    "Container",
    "Component",
    "Person",
    "Constraint",
    "Plan",
    "PlanPhase",
    "Task",
    "Feedback",
];

/// Resolve a layer directory name back to its [`layers::Layer`].
fn layer_of_dir(dir: &str) -> layers::Layer {
    *layers::Layer::ALL
        .iter()
        .find(|l| l.layer_dir() == dir)
        .unwrap_or_else(|| panic!("unknown layer dir `{dir}`"))
}

/// The FQN a node file's identity derives to (`<layer>.<type>.<name>`).
fn node_file_fqn(n: &layers::NodeFile) -> String {
    format!("{}.{}.{}", n.layer, n.node_type, n.name)
}

/// The single Agent a task-authoring case assigns — [`db_at`]'s shared graph
/// carries the matching `agent.implementer` roster node, so the assignment
/// universe resolves it.
fn assigned_agent() -> Vec<String> {
    vec!["agent.implementer".to_string()]
}

/// One per-kind operation edge for the task-authoring calls.
fn task_op(kind: &str, verb: &str, target: &str, new_fqn: &str) -> TaskOperation {
    TaskOperation {
        kind: kind.to_string(),
        verb: verb.to_string(),
        target: target.to_string(),
        new_fqn: new_fqn.to_string(),
    }
}

/// Every authored/transient FQN the live DB currently carries — the detach set
/// a full tree re-projection replaces. Queried per label so code nodes
/// (`Module`/`File`/`Struct`/`Function`/`UnresolvedTarget`/`Scan`) are never
/// touched.
fn authored_fqns_in_db(apg_root: &Path) -> BTreeSet<String> {
    let db = artifacts::ArtifactDb::open(apg_root).unwrap();
    let conn = db.conn().unwrap();
    let mut out = BTreeSet::new();
    for label in AUTHORED_LABELS {
        let rows = conn
            .query(&format!("MATCH (n:{label}) RETURN n.fqn"))
            .unwrap();
        for row in rows {
            if let Some(v) = row.first() {
                let fqn = v.to_string();
                if !fqn.is_empty() {
                    out.insert(fqn);
                }
            }
        }
    }
    out
}

/// Re-project the fixture worktree's whole authored tree into the DB so the DB
/// carries exactly the rows `tree_authored_identity` assembles — the fixture
/// half of `is_fresh`'s authored/transient reconciliation.
///
/// 1. **Pairing completion**: fixtures write only the out half of an authored
///    edge, but `layers::ingest_tree` requires both halves. Every authored
///    node's in-edge set is rebuilt from the assembled out-edges (a minimal
///    file is materialised for an authored target that has none yet).
/// 2. **Planned registration**: every `implemented-by` target the tree
///    references but the branch database's code universes do not know is
///    registered as a `status: planned` code node in the projected stream (the
///    `PlannedNode` record below), so the tree digest classifies it Pending
///    instead of drifting and the DB materialises the authored→code edge.
/// 3. **Full re-projection**: detach every authored/transient FQN the DB
///    carries, then re-merge the durable tree plus the transient plan/feedback
///    legs.
fn reproject_layers(apg_root: &Path) {
    // 1. Pairing completion.
    let mut nodes = layers::read_existing_nodes(apg_root).unwrap();
    let mut required: BTreeMap<String, Vec<layers::InEdge>> = BTreeMap::new();
    for n in &nodes {
        let source = node_file_fqn(n);
        for oe in &n.out {
            if layers::parse_fqn(&oe.target).is_ok() {
                required
                    .entry(oe.target.clone())
                    .or_default()
                    .push(layers::InEdge {
                        kind: oe.kind.clone(),
                        source: source.clone(),
                        properties: oe.properties.clone(),
                    });
            }
        }
    }
    for n in &mut nodes {
        let f = node_file_fqn(n);
        let mut want = required.remove(&f).unwrap_or_default();
        want.sort_by(|a, b| (&a.kind, &a.source).cmp(&(&b.kind, &b.source)));
        if n.in_edges != want {
            n.in_edges = want;
            let path =
                layers::node_file_path(apg_root, layer_of_dir(&n.layer), &n.node_type, &n.name);
            if let Some(p) = path.parent() {
                std::fs::create_dir_all(p).unwrap();
            }
            std::fs::write(&path, serde_json::to_string_pretty(n).unwrap()).unwrap();
        }
    }
    for (target, in_edges) in required {
        let (layer, node_type, name) = layers::parse_fqn(&target).unwrap();
        let nf = layers::NodeFile {
            layer: layer.layer_dir().to_string(),
            node_type,
            name,
            body: String::new(),
            properties: BTreeMap::new(),
            out: Vec::new(),
            in_edges,
        };
        let path = layers::node_file_path(apg_root, layer, &nf.node_type, &nf.name);
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(&path, serde_json::to_string_pretty(&nf).unwrap()).unwrap();
    }

    // 2. Planned registration.
    let (scanned, mut planned) = artifacts::code_universes(apg_root).unwrap();
    let mut registered: Vec<String> = Vec::new();
    for n in &nodes {
        for oe in &n.out {
            if oe.kind == "implemented-by"
                && layers::classify_code_ref(&oe.target, &scanned, &planned)
                    == layers::CodeRefStatus::Drift
            {
                planned.insert(oe.target.clone());
                registered.push(oe.target.clone());
            }
        }
    }
    registered.sort();
    registered.dedup();

    // 3. Full re-projection.
    let mut records = layers::ingest_tree(apg_root, &scanned, &planned).unwrap();
    for fqn in &registered {
        records.push(Record::PlannedNode {
            fqn: fqn.clone(),
            kind: "module".to_string(),
            name: String::new(),
            parent: String::new(),
        });
    }
    for f in specs::plan_files(apg_root)
        .into_iter()
        .chain(specs::trans_mirror_files(apg_root))
    {
        records.extend(specs::read_jsonl(&f).unwrap());
    }
    let deletes = authored_fqns_in_db(apg_root);
    artifacts::reingest_layers(apg_root, &deletes, &records).unwrap();
}

/// Builds the fixture's only artifact: a real DB + load files under `dir/apg`
/// (used by `fixture`).
fn db_at(dir: &Path) {
    let mut g = Graph::default();
    g.nodes.insert(
        "github.com/x/y".to_string(),
        Node {
            kind: NodeKind::Module,
            ..Node::default()
        },
    );
    g.nodes.insert(
        "/abs/store.go".to_string(),
        Node {
            kind: NodeKind::File,
            location: Some(Location {
                path: "/abs/store.go".into(),
                start: 0,
                end: 0,
                start_line: 1,
                end_line: 100,
            }),
            code_type: "src".to_string(),
            ..Node::default()
        },
    );
    g.nodes.insert(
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
    g.contains
        .insert(("github.com/x/y".to_string(), "/abs/store.go".to_string()));
    g.contains.insert((
        "/abs/store.go".to_string(),
        "github.com/x/y.Store".to_string(),
    ));

    // An unresolved reference — real-code checks must NOT treat it as
    // implementation code (the apply gate's realization check, REVIEW).
    g.nodes.insert(
        "github.com/x/y.Missing".to_string(),
        Node {
            kind: NodeKind::UnresolvedTarget,
            category: Some("external".to_string()),
            ..Node::default()
        },
    );

    // The branch graph's Agent roster `task_assignment_universes` reads: every
    // task-authoring scenario assigns `agent.implementer`, so the shared graph
    // carries it as the located tier-4 node a scan produces (an `agent` record
    // is not code, so the DB's code universes ignore it).
    g.nodes.insert(
        "agent.implementer".to_string(),
        Node {
            kind: NodeKind::Agent,
            location: Some(Location {
                path: ".opencode/agents/implementer.md".into(),
                start: 0,
                end: 0,
                start_line: 1,
                end_line: 546,
            }),
            code_type: "docs".to_string(),
            ..Node::default()
        },
    );

    let ldir = dir.join("apg").join(specs::TRANS).join("load");
    std::fs::create_dir_all(&ldir).unwrap();
    load::build_load_files(&g, &ldir).unwrap();
    let db = testutil::schema_db_at(&dir.join("apg").join(specs::TRANS).join("db.lbug"));
    let conn = Connection::new(&db).unwrap();
    load::copy_from(&conn, &ldir).unwrap();
    drop(conn);
    drop(db);

    // The DB is the only artifact the fixture builds: `code_universes` /
    // `PreviousScan::capture` / `tree_authored_identity` all read it.
    let apg_root = dir.join(specs::LAYOUT);
    // Project any pre-existing durable layers the fixture already carries (a
    // baseline authored on `main` before the branch was cut) so the DB agrees
    // with `tree_authored_identity` from the outset.
    reproject_layers(&apg_root);
}

/// Writes a plan JSONL for `foo` with one phase containing one target-less
/// task: its title+status record plus the phase `Contains` edge, through the
/// shared [`task_recs`] builder.
fn write_plan(apg_root: &Path) -> PathBuf {
    let path = specs::plan_jsonl_path(apg_root, "foo");
    let mut records = vec![
        Record::Plan {
            fqn: "foo/plan".to_string(),
            title: "P".to_string(),
            strategy: String::new(),
        },
        Record::PlanPhase {
            fqn: "foo/plan.phase-01".to_string(),
            number: 1,
            title: "P1".to_string(),
            deliverable: "D".to_string(),
            status: "pending".to_string(),
        },
        Record::Contains {
            from: "foo/plan".to_string(),
            to: "foo/plan.phase-01".to_string(),
            properties: layers::NodeProperties::default(),
        },
    ];
    records.extend(task_recs("", "", "", ""));
    records.push(Record::Contains {
        from: "foo/plan.phase-01".to_string(),
        to: "foo/plan.phase-01.task-1".to_string(),
        properties: layers::NodeProperties::default(),
    });
    artifacts::write_jsonl_and_reingest(apg_root, &path, "foo", &records).unwrap();
    path
}

/// Writes one requirement node file (`requirements.requirement.<name>`)
/// under the layers store so `--satisfies <name>` resolves in the update
/// phase unit tests.
fn write_requirement(apg_root: &Path, name: &str) {
    let path = apg::layers::node_file_path(
        apg_root,
        apg::layers::Layer::Requirements,
        "requirement",
        name,
    );
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body = format!(
        r#"{{"name":"{name}","type":"requirement","layer":"requirements","body":"x","properties":{{}},"out":[],"in":[]}}"#
    );
    std::fs::write(&path, body).unwrap();
    reproject_layers(apg_root);
}

/// Writes one solution-layer node file under `apg/layers/solution/` with
/// the given `implemented-by` code-FQN targets (raw file write — the
/// fixture commits it; the production node-file path is exercised by
/// layers' own tests).
fn write_solution_node(apg_root: &Path, node_type: &str, name: &str, refs: &[&str]) {
    let nf = apg::layers::NodeFile {
        layer: "solution".to_string(),
        node_type: node_type.to_string(),
        name: name.to_string(),
        body: String::new(),
        properties: std::collections::BTreeMap::new(),
        out: refs
            .iter()
            .map(|t| apg::layers::OutEdge {
                kind: "implemented-by".to_string(),
                target: t.to_string(),
                properties: std::collections::BTreeMap::new(),
            })
            .collect(),
        in_edges: Vec::new(),
    };
    let path = apg::layers::node_file_path(apg_root, apg::layers::Layer::Solution, node_type, name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, serde_json::to_string_pretty(&nf).unwrap()).unwrap();
    reproject_layers(apg_root);
}

/// Writes an arbitrary layers node file with the given `(kind, target)`
/// out-edges (raw file write; the fixture commits it).
fn write_node_file(
    apg_root: &Path,
    layer: &str,
    node_type: &str,
    name: &str,
    edges: &[(&str, &str)],
) {
    let l = match layer {
        "requirements" => apg::layers::Layer::Requirements,
        "domain" => apg::layers::Layer::Domain,
        "solution" => apg::layers::Layer::Solution,
        "implementation" => apg::layers::Layer::Implementation,
        "global" => apg::layers::Layer::Global,
        other => panic!("bad layer `{other}`"),
    };
    let node = nf(layer, node_type, name, edges);
    let path = apg::layers::node_file_path(apg_root, l, node_type, name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, serde_json::to_string_pretty(&node).unwrap()).unwrap();
    reproject_layers(apg_root);
}

/// A minimal green plan: Plan + phase-01 (no tasks, no planned nodes, no
/// feedback) — the gates other than coverage are vacuous.
fn bare_plan() -> Vec<Record> {
    vec![
        Record::Plan {
            fqn: "foo/plan".to_string(),
            title: "P".to_string(),
            strategy: String::new(),
        },
        Record::PlanPhase {
            fqn: "foo/plan.phase-01".to_string(),
            number: 1,
            title: "P1".to_string(),
            deliverable: "D".to_string(),
            status: "pending".to_string(),
        },
        Record::Contains {
            from: "foo/plan".to_string(),
            to: "foo/plan.phase-01".to_string(),
            properties: layers::NodeProperties::default(),
        },
    ]
}

/// The worktree branch's HEAD sha — the branch an auto-commit would land
/// on. `repo.head_sha()` reads the main checkout's HEAD, which a worktree
/// commit could never move, so transience assertions must check this one.
fn wt_head(wt: &Path) -> String {
    git2::Repository::open(wt)
        .unwrap()
        .head()
        .unwrap()
        .peel_to_commit()
        .unwrap()
        .id()
        .to_string()
}

/// The `foo` plan record's `(title, strategy)` pair, read back from the
/// transient store.
fn plan_fields(apg_root: &Path) -> (String, String) {
    specs::read_jsonl(&specs::plan_jsonl_path(apg_root, "foo"))
        .unwrap()
        .iter()
        .find_map(|r| match r {
            Record::Plan {
                fqn,
                title,
                strategy,
            } if fqn == "foo/plan" => Some((title.clone(), strategy.clone())),
            _ => None,
        })
        .unwrap()
}

/// No `Feedback`/`Note` record is orphaned (each still has its
/// `Reviews`/`Details` edge) and no plan-family edge points at a record
/// that no longer exists. Under `feedback-follows-its-target` a removed
/// target's `Feedback` is deleted together with its `Reviews` edge, so no
/// `Feedback` is retained when its target goes; a retained item is only a
/// transient leftover — an out-of-band target removal, a restricted scan's
/// config-scope view, or the crash window — which the law does not police.
fn assert_no_orphans(records: &[Record]) {
    let node_fqns: BTreeSet<&str> = records.iter().filter_map(artifacts::node_fqn).collect();
    for r in records {
        if let Record::Feedback { fqn, .. } = r {
            assert!(
                records
                    .iter()
                    .any(|e| matches!(e, Record::Reviews { from, .. } if from == fqn)),
                "orphan Feedback `{fqn}` (no Reviews edge)"
            );
        }
        if let Record::Note { fqn, .. } = r {
            assert!(
                records
                    .iter()
                    .any(|e| matches!(e, Record::Details { from, .. } if from == fqn)),
                "orphan Note `{fqn}` (no Details edge)"
            );
        }
        if let Some((from, to)) = artifacts::edge_endpoints(r) {
            // A removed target's Feedback and its Reviews edge are deleted
            // together, so a Reviews target may name a removed plan-family
            // record only as a transient leftover (an out-of-band removal, a
            // restricted scan's view, or the crash window); every other
            // endpoint must still resolve.
            let reviewed_target_may_dangle = matches!(r, Record::Reviews { .. });
            for (endpoint, may_dangle) in [(from, false), (to, reviewed_target_may_dangle)] {
                if may_dangle {
                    continue;
                }
                // Durable requirement FQNs are not in the transient plan
                // store; every plan-family endpoint must resolve.
                if endpoint.starts_with("foo/plan") || endpoint.starts_with("foo/feedback-") {
                    assert!(
                        node_fqns.contains(endpoint),
                        "edge endpoint `{endpoint}` points at a removed record"
                    );
                }
            }
        }
    }
}

/// e2e tier -- real I/O: every test here writes the transient plan store
/// and node files on disk, opens `db.lbug`, runs git, or spawns the `apg`
/// binary. Each is `#[ignore]`d, so a plain `cargo test` never runs one;
/// the only entry point is the named guard `cargo test-e2e`
/// (= `cargo test tests::e2e:: -- --ignored`).
mod e2e {
    use super::*;

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_done_is_assertion_only_and_undone_reverses() {
        let (apg_root, repo, _wt) = fixture("assertion-done");
        let _path = write_plan(&apg_root);

        // Mark the task done.
        plan_done_at(&apg_root, "foo", "foo/plan.phase-01.task-1").unwrap();
        let recs = specs::read_jsonl(&specs::plan_jsonl_path(&apg_root, "foo")).unwrap();
        let status = recs
            .iter()
            .find_map(|r| match r {
                Record::Task { fqn, status, .. } if fqn == "foo/plan.phase-01.task-1" => {
                    Some(status.as_str())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(status, "done");

        // Assertion-only: no promotion side effects — the plan file still
        // carries only the task's status flip.

        // undone reverses.
        plan_undone_at(&apg_root, "foo", "foo/plan.phase-01.task-1").unwrap();
        let recs = specs::read_jsonl(&specs::plan_jsonl_path(&apg_root, "foo")).unwrap();
        let status = recs
            .iter()
            .find_map(|r| match r {
                Record::Task { fqn, status, .. } if fqn == "foo/plan.phase-01.task-1" => {
                    Some(status.as_str())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(status, "pending");

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_complete_is_milestone_only_with_gate_and_no_retirement() {
        let (apg_root, repo, _wt) = fixture("milestone-complete");

        // Pending task → complete is rejected by the gate.
        let _path = write_plan(&apg_root);
        assert!(plan_complete_at(&apg_root, "foo", 1).is_err());

        // Mark the task done, add resolved feedback to prove the gate accepts.
        plan_done_at(&apg_root, "foo", "foo/plan.phase-01.task-1").unwrap();
        plan_complete_at(&apg_root, "foo", 1).unwrap();

        // Milestone-only: the plan file survives (no retirement) — the phase's
        // durable `status` flipped to done, nothing materialized elsewhere.
        assert!(specs::plan_jsonl_path(&apg_root, "foo").exists());
        let recs = specs::read_jsonl(&specs::plan_jsonl_path(&apg_root, "foo")).unwrap();
        assert!(recs.iter().any(|r| matches!(r, Record::PlanPhase { .. })));

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_note_roundtrip_into_plan_jsonl() {
        let (apg_root, repo, _wt) = fixture("task-note");
        let _path = write_plan(&apg_root);

        plan_note_at(
            &apg_root,
            "foo",
            "foo/plan.phase-01.task-1",
            "deviation: the Store uses a byte slice, not a file handle",
            "note",
        )
        .unwrap();

        let recs = specs::read_jsonl(&specs::plan_jsonl_path(&apg_root, "foo")).unwrap();
        assert!(recs.iter().any(|r| matches!(
            r,
            Record::Note { fqn, body, .. }
                if fqn == "foo/plan.note-1"
                    && body.contains("deviation")
        )));
        assert!(recs.iter().any(|r| matches!(
            r,
            Record::Details { from, to, .. }
                if from == "foo/plan.note-1" && to == "foo/plan.phase-01.task-1"
        )));

        // The note + Details edge land in the live DB.
        let db = artifacts::ArtifactDb::open(&apg_root).unwrap();
        let out = db
            .conn()
            .unwrap()
            .query("MATCH (:Note {fqn: 'foo/plan.note-1'})-[:Details]->(:Task) RETURN count(*)")
            .unwrap()
            .to_string();
        assert!(
            out.lines().last() == Some("1"),
            "note→task Details edge: {out}"
        );
        drop(db);

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn apply_gate_rejects_unrealized_planned_node() {
        let (apg_root, repo, _wt) = fixture("apply-gate");

        // A plan whose task Builds a planned node whose FQN has NO real code
        // in the graph (the code was claimed-done but is missing).
        let path = specs::plan_jsonl_path(&apg_root, "foo");
        let records = vec![
            Record::Plan {
                fqn: "foo/plan".to_string(),
                title: "P".to_string(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T".to_string(),
                status: "done".to_string(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Gateway".to_string(),
                kind: "struct".to_string(),
                name: "Gateway".to_string(),
                parent: String::new(),
            },
        ];
        artifacts::write_jsonl_and_reingest(&apg_root, &path, "foo", &records).unwrap();

        // The gate rejects: the planned node does not resolve to real code.
        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        assert!(err.to_string().contains("coherence gate blocked"), "{err}");
        assert!(err.to_string().contains("github.com/x/y.Gateway"), "{err}");

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn apply_gate_passes_when_planned_node_realized_and_feedback_resolved() {
        let (apg_root, repo, _wt) = fixture("apply-gate-ok");

        // The planned node's FQN resolves to the fixture's real Struct.
        let path = specs::plan_jsonl_path(&apg_root, "foo");
        let records = vec![
            Record::Plan {
                fqn: "foo/plan".to_string(),
                title: "P".to_string(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T".to_string(),
                status: "done".to_string(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Store".to_string(),
                kind: "struct".to_string(),
                name: "Store".to_string(),
                parent: String::new(),
            },
            Record::Feedback {
                fqn: "foo/feedback-1".to_string(),
                body: "x".to_string(),
                status: "resolved".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-1".to_string(),
                to: "foo/plan.phase-01".to_string(),
            },
        ];
        artifacts::write_jsonl_and_reingest(&apg_root, &path, "foo", &records).unwrap();

        // Green: every planned node is realized, all feedback resolved.
        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        testutil::remove(&repo);
    }

    /// Under the per-invocation session contract a durable write completes in
    /// its own invocation, so `apg plan verify` reads the committed database
    /// and runs between writes with no session to save or end.
    ///
    /// `apg node add` is one invocation: inside the blocking worktree lock it
    /// writes its node file, makes exactly one git commit, projects into
    /// `db.lbug` and re-anchors the `Scan` row to the post-commit git state,
    /// then releases. The committed database therefore agrees with the saved
    /// tree exactly — `seed_authored_identity(db) ==
    /// tree_authored_identity(tree)` — so the graph is fresh and the stale
    /// precheck (`is_stale` / `refusal_message`) and the transient write's
    /// stale gate accept:
    ///
    /// * `is_fresh` is TRUE over the write's own committed state;
    /// * `is_stale` / `refusal_message` report NO stale, so a transient
    ///   plan/review write is accepted rather than refused.
    ///
    /// `apg plan verify` then runs green between the writes, and a transient
    /// plan write lands — the completed write induced no stale state and left
    /// nothing pending behind.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/plan store/git/process); run via cargo test-e2e"]
    fn plan_verify_succeeds_between_per_invocation_writes() {
        let (apg_root, repo, wt) = fixture("per-invocation-verify");
        // A green branch plan (no planned nodes, no feedback, no coverage
        // claims), projected into the branch DB.
        write_plan(&apg_root);

        // One durable write, its own invocation: node file, exactly one commit,
        // database projection and the `Scan`-row re-anchor in one blocking
        // critical section. A note lives only in the implementation layer
        // (`global.constraint.note-implementation-only`).
        let commits_before = testutil::commit_count(&wt);
        let add = testutil::spawn_apg(
            &[
                "node",
                "add",
                "implementation",
                "note",
                "committed",
                "--body",
                "durable",
            ],
            &wt,
        );
        assert!(
            add.status.success(),
            "per-invocation node add: {}",
            String::from_utf8_lossy(&add.stderr)
        );

        // The invocation landed its whole write: the node file is on disk,
        // exactly one commit was made and the projection is readable. No
        // daemon or socket is left behind — there is no session to save or end.
        let note_file = layers::node_file_path(
            &apg_root,
            layers::Layer::Implementation,
            "note",
            "committed",
        );
        assert!(
            note_file.exists(),
            "the write invocation must land its node file: {}",
            note_file.display()
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits_before + 1,
            "the write invocation must land exactly one commit"
        );
        {
            let db = artifacts::ArtifactDb::open_read_only(&apg_root).unwrap();
            assert!(
                db.has_node("implementation.note.committed"),
                "the write invocation must project the note into the branch DB"
            );
        }
        assert!(
            !apg_root.join(specs::TRANS).join("session.sock").exists(),
            "a per-invocation write must leave no session socket"
        );

        // The committed state is whole: the database's authored digest equals
        // the saved tree's, so the write's own commit left nothing to reconcile
        // later.
        let db_path = apg_root.join(specs::TRANS).join("db.lbug");
        assert_eq!(
            apg::splice::seed::seed_authored_identity(&db_path).unwrap(),
            apg::splice::seed::tree_authored_identity(&apg_root).unwrap(),
            "the committed projection must equal the committed tree"
        );

        // `is_fresh` reads that committed state and stays TRUE; plan verify's
        // stale precheck and the transient write's stale gate both route
        // through is_stale / refusal_message: neither refuses.
        assert!(
            apg::git::is_fresh(&apg_root),
            "a completed per-invocation write must not make the fast path unfresh"
        );
        assert!(
            !apg::git::is_stale(&apg_root),
            "plan verify's stale precheck must not fire between writes"
        );
        assert!(
            apg::git::refusal_message(&apg_root).is_none(),
            "the transient write's stale gate must accept between writes"
        );

        // `plan verify` runs between writes against the committed database.
        plan_verify_at(&apg_root, "foo").unwrap();

        // A transient plan write is accepted by the stale gate and lands in the
        // branch DB (not refused with a spurious stale).
        let path = specs::plan_jsonl_path(&apg_root, "foo");
        let mut records = specs::read_jsonl(&path).unwrap();
        records.push(Record::Note {
            fqn: "foo/note-1".to_string(),
            body: "per-invocation transient write".to_string(),
            kind: "background".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.push(Record::Details {
            from: "foo/note-1".to_string(),
            to: "foo/plan".to_string(),
            properties: layers::NodeProperties::default(),
        });
        artifacts::write_jsonl_and_reingest(&apg_root, &path, "foo", &records).unwrap();
        {
            let db = artifacts::ArtifactDb::open_read_only(&apg_root).unwrap();
            assert!(
                db.has_node("foo/note-1"),
                "the transient plan write must be projected between writes"
            );
        }

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn apply_gate_checks_every_planned_node_not_just_builds_targets() {
        let (apg_root, repo, _wt) = fixture("apply-gate-all-planned");

        // Two planned nodes, only one built: the gate must block on the
        // unrealized one even though every Builds edge's target resolves (the
        // per-plan realization check, not a Builds-target check).
        let path = specs::plan_jsonl_path(&apg_root, "foo");
        let records = vec![
            Record::Plan {
                fqn: "foo/plan".to_string(),
                title: "P".to_string(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T".to_string(),
                status: "done".to_string(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Store".to_string(),
                kind: "struct".to_string(),
                name: "Store".to_string(),
                parent: String::new(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Gateway".to_string(),
                kind: "struct".to_string(),
                name: "Gateway".to_string(),
                parent: String::new(),
            },
        ];
        artifacts::write_jsonl_and_reingest(&apg_root, &path, "foo", &records).unwrap();

        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        assert!(err.to_string().contains("github.com/x/y.Gateway"), "{err}");

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn apply_gate_rejects_unresolved_feedback() {
        let (apg_root, repo, _wt) = fixture("apply-feedback");

        // Planned node realizes, but an open Feedback reviews the phase.
        let path = specs::plan_jsonl_path(&apg_root, "foo");
        let records = vec![
            Record::Plan {
                fqn: "foo/plan".to_string(),
                title: "P".to_string(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T".to_string(),
                status: "done".to_string(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Store".to_string(),
                kind: "struct".to_string(),
                name: "Store".to_string(),
                parent: String::new(),
            },
            Record::Feedback {
                fqn: "foo/feedback-1".to_string(),
                body: "x".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-1".to_string(),
                to: "foo/plan.phase-01".to_string(),
            },
        ];
        artifacts::write_jsonl_and_reingest(&apg_root, &path, "foo", &records).unwrap();

        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        assert!(
            err.to_string().contains("unresolved review feedback"),
            "{err}"
        );

        testutil::remove(&repo);
    }

    /// Unit: `plan_update_phase_at` updates a phase in place — its task
    /// Contains edges survive — while `--satisfies`/`--prereq` fold `link`'s
    /// set-semantics (a passed set replaces the phase's own outgoing bridge
    /// edges, an omitted dimension is preserved). A bogus `--satisfies` is
    /// refused before any mutation, and an absent target is refused for all
    /// three update cores with the record set left byte-identical.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_update_phase_at_preserves_tasks_validates_satisfies_and_sets_bridge_edges() {
        let (apg_root, repo, _wt) = fixture("update-phase");
        write_requirement(&apg_root, "R1");
        write_requirement(&apg_root, "R2");
        write_requirement(&apg_root, "R3");

        let mut records = vec![
            Record::Plan {
                fqn: "foo/plan".into(),
                title: "P".into(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "D1".into(),
                status: "pending".into(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".into(),
                number: 2,
                title: "P2".into(),
                deliverable: "D2".into(),
                status: "pending".into(),
            },
            Record::Contains {
                from: "foo/plan".into(),
                to: "foo/plan.phase-01".into(),
                properties: layers::NodeProperties::default(),
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".into(),
                title: "T".into(),

                status: "pending".into(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-01.task-1".into(),
                properties: layers::NodeProperties::default(),
            },
            Record::Satisfies {
                from: "foo/plan.phase-01".into(),
                to: "requirements.requirement.R1".into(),
            },
            Record::Gates {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-02".into(),
            },
            // An unrelated phase's own Satisfies must never be touched.
            Record::Satisfies {
                from: "foo/plan.phase-02".into(),
                to: "requirements.requirement.R3".into(),
            },
        ];
        let snapshot = |recs: &[Record]| -> Vec<String> {
            recs.iter()
                .map(|r| serde_json::to_string(r).unwrap())
                .collect()
        };

        // Title/deliverable only: the task Contains edge and both bridge edges
        // survive; phase-02's Satisfies is untouched.
        plan_update_phase_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            Some("P1b"),
            Some("D1b"),
            None,
            None,
        )
        .unwrap();
        let phase = records
            .iter()
            .find_map(|r| match r {
                Record::PlanPhase {
                    fqn,
                    title,
                    deliverable,
                    ..
                } if fqn == "foo/plan.phase-01" => Some((title.as_str(), deliverable.as_str())),
                _ => None,
            })
            .unwrap();
        assert_eq!(phase, ("P1b", "D1b"));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Contains { from, to, .. }
                if from == "foo/plan.phase-01" && to == "foo/plan.phase-01.task-1"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Satisfies { from, to }
                if from == "foo/plan.phase-01" && to == "requirements.requirement.R1"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Gates { from, to }
                if from == "foo/plan.phase-01" && to == "foo/plan.phase-02"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Satisfies { from, to }
                if from == "foo/plan.phase-02" && to == "requirements.requirement.R3"
        )));

        // A passed set replaces only the phase's own outgoing bridge edges;
        // the task Contains edge and the unrelated phase's edge survive.
        let satisfies = vec!["R2".to_string()];
        let prereqs = vec!["02".to_string()];
        plan_update_phase_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            None,
            None,
            Some(&prereqs),
            Some(&satisfies),
        )
        .unwrap();
        let s: Vec<&str> = records
            .iter()
            .filter_map(|r| match r {
                Record::Satisfies { from, to } if from == "foo/plan.phase-01" => Some(to.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(s, vec!["requirements.requirement.R2"]);
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Satisfies { from, to }
                if from == "foo/plan.phase-02" && to == "requirements.requirement.R3"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Contains { from, to, .. }
                if from == "foo/plan.phase-01" && to == "foo/plan.phase-01.task-1"
        )));

        // A bogus --satisfies is refused before any mutation (the passed title
        // must not land).
        let before = snapshot(&records);
        let err = plan_update_phase_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            Some("NOPE"),
            None,
            None,
            Some(&["ghost".to_string()]),
        )
        .unwrap_err();
        assert!(err.to_string().contains("not a requirement"), "{err}");
        assert_eq!(
            snapshot(&records),
            before,
            "a refused satisfies must not mutate the records"
        );

        // Refuse-absent for all three update cores: no bytes change.
        let before = snapshot(&records);
        assert!(
            plan_update_phase_at(
                &apg_root,
                "foo",
                &mut records,
                9,
                Some("X"),
                None,
                None,
                None
            )
            .is_err()
        );
        assert!(
            plan_update_task_at(
                &apg_root,
                "foo",
                &mut records,
                1,
                9,
                Some("X"),
                None,
                None,
                None,
            )
            .is_err()
        );
        assert!(
            plan_update_planned_at(&apg_root, &mut records, "/nope.ts", None, Some("X"), None)
                .is_err()
        );
        assert_eq!(
            snapshot(&records),
            before,
            "every absent-target refusal must leave the store byte-identical"
        );

        testutil::remove(&repo);
    }

    /// Unit: `plan_update_task_at` preserves `status` + incident `Reviews` and
    /// re-validates every effective dimension — the assignment via
    /// `validate_task_assignment` (exactly one assigned Agent present in the
    /// branch graph's Agent roster) and the operation edge set via
    /// `validate_task_operations` (per-verb target rules). A supplied dimension
    /// replaces its edge set; an omitted one leaves the edges untouched. Every
    /// invalid assignment or operation is refused before any write.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_update_task_at_preserves_status_reviews_and_revalidates() {
        let (apg_root, repo, _wt) = fixture("update-task");
        let mut records = vec![
            Record::Plan {
                fqn: "foo/plan".into(),
                title: "P".into(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "D".into(),
                status: "pending".into(),
            },
            Record::Contains {
                from: "foo/plan".into(),
                to: "foo/plan.phase-01".into(),
                properties: layers::NodeProperties::default(),
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".into(),
                title: "T".into(),
                status: "done".into(),
            },
            Record::AssignedTo {
                from: "foo/plan.phase-01.task-1".into(),
                to: "agent.implementer".into(),
            },
            Record::StructModify {
                from: "foo/plan.phase-01.task-1".into(),
                to: "github.com/x/y.Store".into(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-01.task-1".into(),
                properties: layers::NodeProperties::default(),
            },
            Record::Reviews {
                from: "foo/feedback-1".into(),
                to: "foo/plan.phase-01.task-1".into(),
            },
            Record::Feedback {
                fqn: "foo/feedback-1".into(),
                body: "b".into(),
                status: "open".into(),
                disposition: String::new(),
            },
        ];
        let snapshot = |recs: &[Record]| -> Vec<String> {
            recs.iter()
                .map(|r| serde_json::to_string(r).unwrap())
                .collect()
        };

        // A title-only update leaves the seeded assignment + operation edges
        // intact and preserves `status` + the incident Reviews edge.
        plan_update_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            Some("T2"),
            None,
            None,
            None,
        )
        .unwrap();
        let task = records
            .iter()
            .find_map(|r| match r {
                Record::Task {
                    fqn, title, status, ..
                } if fqn == "foo/plan.phase-01.task-1" => Some((title.as_str(), status.as_str())),
                _ => None,
            })
            .unwrap();
        assert_eq!(task, ("T2", "done"));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Reviews { from, to }
                if from == "foo/feedback-1" && to == "foo/plan.phase-01.task-1"
        )));

        // Omission ≠ clear: an update supplying neither the assignment nor the
        // operation dimension leaves both seeded edges byte-for-byte.
        let before = snapshot(&records);
        plan_update_task_at(&apg_root, "foo", &mut records, 1, 1, None, None, None, None).unwrap();
        assert_eq!(
            snapshot(&records),
            before,
            "omitting the assignment/operation dimensions must leave their edges untouched"
        );

        // A supplied assignment + operation edge set replaces and re-validates
        // both dimensions; `status` + the incident Reviews edge still survive.
        plan_update_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            None,
            Some(&assigned_agent()),
            None,
            Some(&[task_op("struct", "creates", "github.com/x/y.NewStore", "")]),
        )
        .unwrap();
        assert!(records.iter().any(|r| matches!(
            r,
            Record::AssignedTo { from, to }
                if from == "foo/plan.phase-01.task-1" && to == "agent.implementer"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::StructCreate { from, to }
                if from == "foo/plan.phase-01.task-1" && to == "github.com/x/y.NewStore"
        )));
        assert!(
            !records
                .iter()
                .any(|r| matches!(r, Record::StructModify { .. })),
            "the supplied operation edge set replaces the seeded one"
        );
        let status = records
            .iter()
            .find_map(|r| match r {
                Record::Task { fqn, status, .. } if fqn == "foo/plan.phase-01.task-1" => {
                    Some(status.as_str())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(status, "done");
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Reviews { from, to }
                if from == "foo/feedback-1" && to == "foo/plan.phase-01.task-1"
        )));

        // Negatives — each refused before any write.
        let before = snapshot(&records);
        let mut try_case =
            |label: &str, assigned: Option<&[String]>, operations: Option<&[TaskOperation]>| {
                let err = plan_update_task_at(
                    &apg_root,
                    "foo",
                    &mut records,
                    1,
                    1,
                    None,
                    assigned,
                    None,
                    operations,
                )
                .unwrap_err();
                assert!(!err.to_string().is_empty(), "{label}");
                assert_eq!(snapshot(&records), before, "{label}: no partial write");
            };
        try_case("no assigned Agent", Some(&[] as &[String]), None);
        try_case("drift Agent", Some(&["agent.ghost".to_string()]), None);
        try_case(
            "invalid verb",
            None,
            Some(&[task_op("struct", "explodes", "github.com/x/y.Store", "")]),
        );
        try_case(
            "creates over real code",
            None,
            Some(&[task_op("struct", "creates", "github.com/x/y.Store", "")]),
        );

        testutil::remove(&repo);
    }

    /// Unit: an empty operation edge set is the core mechanism that drives the
    /// target-less form. An empty operation edge set CLEARS a task's operation
    /// edge to the target-less form (preserving `status`), an omitted operation
    /// edge set leaves the operation edge untouched (omission ≠ clear), and a
    /// target-less task is legal ONLY for `creates`: an empty operation edge set
    /// with a non-`creates` effective verb is refused by
    /// `validate_task_operations` with no partial write. The empty-set mapping
    /// itself lives in `plan_update` (`Some(String::new())`), so this covers the
    /// semantics that flag feeds into `plan_update_task_at`. The task's state is
    /// its operation edge (`StructModify`) plus its stored `status`; there is no
    /// verb/target field to read.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_update_task_clears_target_to_targetless() {
        let (apg_root, repo, _wt) = fixture("clear-target");
        let mut records = vec![
            Record::Plan {
                fqn: "foo/plan".into(),
                title: "P".into(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "D".into(),
                status: "pending".into(),
            },
            Record::Contains {
                from: "foo/plan".into(),
                to: "foo/plan.phase-01".into(),
                properties: layers::NodeProperties::default(),
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".into(),
                title: "T".into(),
                status: "done".into(),
            },
            Record::AssignedTo {
                from: "foo/plan.phase-01.task-1".into(),
                to: "agent.implementer".into(),
            },
            Record::StructModify {
                from: "foo/plan.phase-01.task-1".into(),
                to: "github.com/x/y.Store".into(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-01.task-1".into(),
                properties: layers::NodeProperties::default(),
            },
        ];
        let snapshot = |recs: &[Record]| -> Vec<String> {
            recs.iter()
                .map(|r| serde_json::to_string(r).unwrap())
                .collect()
        };
        let task_state = |recs: &[Record]| -> (String, String, String) {
            let status = recs
                .iter()
                .find_map(|r| match r {
                    Record::Task { fqn, status, .. } if fqn == "foo/plan.phase-01.task-1" => {
                        Some(status.clone())
                    }
                    _ => None,
                })
                .unwrap();
            let (verb, target) = recs
                .iter()
                .find_map(|r| match r {
                    Record::StructModify { from, to } if from == "foo/plan.phase-01.task-1" => {
                        Some(("modifies".to_string(), to.clone()))
                    }
                    _ => None,
                })
                .unwrap_or_default();
            (verb, target, status)
        };

        // 1. Omission ≠ clear: an update that passes no operation edge leaves
        //    the existing real operation edge exactly as it was.
        let real = (
            "modifies".to_string(),
            "github.com/x/y.Store".to_string(),
            "done".to_string(),
        );
        assert_eq!(task_state(&records), real);
        plan_update_task_at(&apg_root, "foo", &mut records, 1, 1, None, None, None, None).unwrap();
        assert_eq!(
            task_state(&records),
            real,
            "omitting the operation edge must leave it unchanged, not clear it"
        );

        // 2. An empty operation edge set CLEARS the operation edge to the
        //    target-less form; `status` survives the clear.
        plan_update_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            None,
            None,
            None,
            Some(&[] as &[TaskOperation]),
        )
        .unwrap();
        assert_eq!(
            task_state(&records),
            (String::new(), String::new(), "done".to_string()),
            "an empty target clears the task to the target-less (no operation edge) form"
        );
        assert!(
            !records
                .iter()
                .any(|r| matches!(r, Record::StructModify { .. })),
            "the cleared operation edge must be gone"
        );

        // 3. Target-less is creates-only. Restore a real target, then empty it
        //    with a non-creates effective verb — both explicitly and by leaving
        //    the stored `modifies` in place — and confirm the refusal plus a
        //    byte-identical record set (no partial write).
        plan_update_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            None,
            None,
            None,
            Some(&[task_op("struct", "modifies", "github.com/x/y.Store", "")]),
        )
        .unwrap();
        let before = snapshot(&records);
        let err = plan_update_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            None,
            None,
            None,
            Some(&[task_op("struct", "modifies", "", "")]),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("requires a target FQN"),
            "expected the target-less operation refusal, got `{err}`"
        );
        assert_eq!(
            snapshot(&records),
            before,
            "a refused clear must leave the record set byte-identical"
        );

        testutil::remove(&repo);
    }

    /// Unit: `plan_update_planned_at` repoints the parent `Contains` edge while
    /// preserving every other incident edge.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_update_planned_at_repoints_parent_and_preserves_other_edges() {
        let (apg_root, repo, _wt) = fixture("update-planned");
        let mut records = vec![
            Record::Plan {
                fqn: "foo/plan".into(),
                title: "P".into(),
                strategy: String::new(),
            },
            Record::PlannedNode {
                fqn: "/todo/app.ts".into(),
                kind: "file".into(),
                name: "app.ts".into(),
                parent: "github.com/x/y.Missing".into(),
            },
            Record::Contains {
                from: "github.com/x/y.Missing".into(),
                to: "/todo/app.ts".into(),
                properties: layers::NodeProperties::default(),
            },
            // A non-Contains incident edge must survive the repoint.
            Record::Reviews {
                from: "foo/feedback-1".into(),
                to: "/todo/app.ts".into(),
            },
            Record::Gates {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-02".into(),
            },
        ];

        plan_update_planned_at(
            &apg_root,
            &mut records,
            "/todo/app.ts",
            Some("function"),
            Some("app2.ts"),
            Some("github.com/x/y"),
        )
        .unwrap();

        let planned = records
            .iter()
            .find_map(|r| match r {
                Record::PlannedNode {
                    fqn,
                    kind,
                    name,
                    parent,
                } if fqn == "/todo/app.ts" => Some((kind.as_str(), name.as_str(), parent.as_str())),
                _ => None,
            })
            .unwrap();
        assert_eq!(planned, ("function", "app2.ts", "github.com/x/y"));
        let contains: Vec<&str> = records
            .iter()
            .filter_map(|r| match r {
                Record::Contains { from, to, .. } if to == "/todo/app.ts" => Some(from.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            contains,
            vec!["github.com/x/y"],
            "exactly the repointed parent Contains edge"
        );
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-1" && to == "/todo/app.ts"
            )),
            "the non-Contains incident edge survives"
        );
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::Gates { from, to }
                    if from == "foo/plan.phase-01" && to == "foo/plan.phase-02"
            )),
            "unrelated edges are untouched"
        );

        // An absent planned node is refused (no record count change).
        let before = records.len();
        assert!(
            plan_update_planned_at(&apg_root, &mut records, "/nope.ts", None, Some("x"), None)
                .is_err()
        );
        assert_eq!(records.len(), before);

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn task_verb_creates_accepts_absent_and_planned_targets() {
        let (apg_root, repo, _wt) = fixture("verb-creates");
        let mut records = vec![
            Record::Plan {
                fqn: "foo/plan".to_string(),
                title: "P".to_string(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
            },
            Record::Contains {
                from: "foo/plan".to_string(),
                to: "foo/plan.phase-01".to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];

        // A `struct creates` edge against an FQN absent from the scanned graph —
        // and not yet declared anywhere — is accepted, and the task lands the
        // `struct_create` operation edge to that planned destination (the rule
        // is only "not existing real code"; the plan may declare the node
        // later).
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            None,
            &[task_op("struct", "creates", "github.com/x/y.Gateway", "")],
        )
        .unwrap();
        match records
            .iter()
            .find(|r| matches!(r, Record::Task { fqn, .. } if fqn == "foo/plan.phase-01.task-1"))
        {
            Some(Record::Task { title, status, .. }) => {
                assert_eq!(title, "T");
                assert_eq!(status, "pending");
            }
            other => panic!("expected the creates task, got {other:?}"),
        }
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::StructCreate { from, to }
                    if from == "foo/plan.phase-01.task-1"
                        && to == "github.com/x/y.Gateway"
            )),
            "the creates edge targets the absent planned destination"
        );

        // A creates edge against a DB `status: planned` node is accepted: the
        // planned-node universe is the DB's planned nodes UNION the
        // `Record::PlannedNode` records — here the planned FQN was written
        // through (re-ingested `status: planned`) while the records handed to
        // the add carry no PlannedNode record, so the DB half must count.
        let mut with_planned = records.clone();
        with_planned.push(Record::PlannedNode {
            fqn: "github.com/x/y.Gateway".to_string(),
            kind: "struct".to_string(),
            name: "Gateway".to_string(),
            parent: String::new(),
        });
        write_through(&apg_root, "foo", &with_planned).unwrap();
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            2,
            "T2",
            &assigned_agent(),
            None,
            &[task_op("struct", "creates", "github.com/x/y.Gateway", "")],
        )
        .unwrap();
        assert!(records.iter().any(|r| matches!(
            r,
            Record::StructCreate { from, to }
                if from == "foo/plan.phase-01.task-2"
                    && to == "github.com/x/y.Gateway"
        )));

        // A creates edge against real scanned code is refused before any Task
        // or operation-edge record lands: `github.com/x/y.Store` is a real
        // Struct in the fixture DB.
        let before = records.len();
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            3,
            "T3",
            &assigned_agent(),
            None,
            &[task_op("struct", "creates", "github.com/x/y.Store", "")],
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("already resolves to scanned code"),
            "{err}"
        );
        assert_eq!(records.len(), before, "a refused creates leaves no record");

        // A `modifies` of the still-planned FQN is accepted: the planned node is
        // licensed at verify by another task's earlier `creates` of the same
        // FQN (the creates above), so the operation edge lands on the task.
        let mut modified = records.clone();
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut modified,
            1,
            4,
            "T4",
            &assigned_agent(),
            None,
            &[task_op("struct", "modifies", "github.com/x/y.Gateway", "")],
        )
        .unwrap();
        assert!(
            modified.iter().any(|r| matches!(
                r,
                Record::StructModify { from, to }
                    if from == "foo/plan.phase-01.task-4"
                        && to == "github.com/x/y.Gateway"
            )),
            "the modifies edge lands on the planned destination"
        );

        // A `deletes` of the planned FQN is still refused — only a creates
        // builds a planned node, and deletes targets existing scanned code only.
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            3,
            "T3",
            &assigned_agent(),
            None,
            &[task_op("struct", "deletes", "github.com/x/y.Gateway", "")],
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("is a planned node, not scanned code"), "{msg}");
        assert_eq!(records.len(), before, "a refused deletes leaves no record");

        // A task with an empty operation edge set is a valid target-less
        // activity in the scratch project worktree: only its Task, assigned-to
        // and phase Contains records land, with no operation edge at all.
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            3,
            "T3",
            &assigned_agent(),
            None,
            &[],
        )
        .unwrap();
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::Task { fqn, title, .. }
                    if fqn == "foo/plan.phase-01.task-3" && title == "T3"
            )),
            "the target-less task lands"
        );
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::Contains { from, to, .. }
                    if from == "foo/plan.phase-01" && to == "foo/plan.phase-01.task-3"
            )),
            "the target-less task keeps its phase Contains edge"
        );
        assert_eq!(
            records.len(),
            before + 3,
            "a target-less task adds only its Task + assigned-to + Contains records, no operation edge"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn task_verb_creates_refuses_real_scanned_code() {
        let (apg_root, repo, _wt) = fixture("verb-creates-real");
        let mut records = vec![
            Record::Plan {
                fqn: "foo/plan".to_string(),
                title: "P".to_string(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
            },
            Record::Contains {
                from: "foo/plan".to_string(),
                to: "foo/plan.phase-01".to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];

        // `github.com/x/y.Store` is a real Struct in the fixture DB — a
        // creates against it is refused before any Task record lands.
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            None,
            &[task_op("struct", "creates", "github.com/x/y.Store", "")],
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("already resolves to scanned code"),
            "{err}"
        );
        assert!(
            records.iter().all(
                |r| !matches!(r, Record::Task { fqn, .. } if fqn == "foo/plan.phase-01.task-1")
            ),
            "a refused creates must not leave a partial Task record"
        );

        testutil::remove(&repo);
    }

    /// Strict-surface repro: the plan's own `status: planned` placeholder must
    /// NOT be silently re-declared. Re-declaring the SAME FQN is refused
    /// (naming `apg plan update`/`apg plan rm`); the parent correction the old
    /// upsert performed now goes through `plan_update_planned_at`, which
    /// repoints the parent `Contains` edge in place.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_add_planned_redeclares_own_placeholder_with_corrected_parent() {
        let (apg_root, repo, _wt) = fixture("planned-redeclare");
        let plan_path = write_plan(&apg_root);
        let mut records = load_plan(&apg_root, "foo").unwrap();

        // First declaration: a planned File whose parent is an UnresolvedTarget
        // (not code — and not a valid Contains pair, so no DB edge is ever
        // merged for it). The write-through re-ingests the placeholder as a
        // `status: planned` File row.
        plan_add_planned_at(
            &apg_root,
            &mut records,
            "file",
            "/todo/app.ts",
            "app.ts",
            Some("github.com/x/y.Missing"),
        )
        .unwrap();
        write_through(&apg_root, "foo", &records).unwrap();

        // Re-declaring the SAME FQN is refused (no implicit upsert), naming the
        // update/rm follow-ups, and the on-disk store is byte-identical.
        let before = std::fs::read_to_string(&plan_path).unwrap();
        let err = plan_add_planned_at(
            &apg_root,
            &mut records,
            "file",
            "/todo/app.ts",
            "app.ts",
            Some("github.com/x/y"),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("already exists"), "{msg}");
        assert!(
            msg.contains("apg plan update foo planned /todo/app.ts"),
            "{msg}"
        );
        assert!(
            msg.contains("apg plan rm foo planned /todo/app.ts"),
            "{msg}"
        );
        assert_eq!(
            std::fs::read_to_string(&plan_path).unwrap(),
            before,
            "a refused planned re-declaration must not touch the plan store"
        );

        // The parent correction goes through the update core, which repoints
        // the parent Contains edge in place (set-semantics for parent).
        plan_update_planned_at(
            &apg_root,
            &mut records,
            "/todo/app.ts",
            None,
            None,
            Some("github.com/x/y"),
        )
        .unwrap();
        write_through(&apg_root, "foo", &records).unwrap();

        // Plan records: one PlannedNode at the FQN with the corrected parent,
        // and exactly one Contains record to it (the old parent edge was
        // repointed, not duplicated).
        let recs = specs::read_jsonl(&specs::plan_jsonl_path(&apg_root, "foo")).unwrap();
        let parents: Vec<&str> = recs
            .iter()
            .filter_map(|r| match r {
                Record::PlannedNode { fqn, parent, .. } if fqn == "/todo/app.ts" => {
                    Some(parent.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            parents,
            vec!["github.com/x/y"],
            "the planned record carries the corrected parent"
        );
        let contains: Vec<&str> = recs
            .iter()
            .filter_map(|r| match r {
                Record::Contains { from, to, .. } if to == "/todo/app.ts" => Some(from.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            contains,
            vec!["github.com/x/y"],
            "exactly the corrected parent Contains edge"
        );

        // DB: the placeholder is still a `status: planned` File (not real
        // code), and the corrected parent's Contains edge is the only one.
        let db = artifacts::ArtifactDb::open(&apg_root).unwrap();
        let out = db
            .q("MATCH (n:File {fqn: '/todo/app.ts'}) RETURN n.status")
            .unwrap();
        assert!(out.contains("planned"), "DB placeholder row: {out}");
        let out = db
            .q("MATCH (p)-[:Contains]->(f:File {fqn: '/todo/app.ts'}) RETURN p.fqn")
            .unwrap();
        assert!(
            out.contains("github.com/x/y"),
            "DB corrected parent edge: {out}"
        );
        assert!(
            !out.contains("github.com/x/y.Missing"),
            "no stale parent edge: {out}"
        );
        drop(db);

        testutil::remove(&repo);
    }

    /// Positive control: a FQN that IS real scanned code is still refused,
    /// with the existing message wording.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_add_planned_refuses_real_scanned_code() {
        let (apg_root, repo, _wt) = fixture("planned-real");
        let _path = write_plan(&apg_root);
        let mut records = load_plan(&apg_root, "foo").unwrap();

        // `github.com/x/y.Store` is a real Struct in the fixture DB — planning
        // over it is refused before any record lands.
        let err = plan_add_planned_at(
            &apg_root,
            &mut records,
            "struct",
            "github.com/x/y.Store",
            "Store",
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("already resolves to a `Struct` code node"),
            "{err}"
        );
        assert!(
            records.iter().all(
                |r| !matches!(r, Record::PlannedNode { fqn, .. } if fqn == "github.com/x/y.Store")
            ),
            "a refused planned node must not leave a record"
        );

        testutil::remove(&repo);
    }

    /// An FQN that matches only an `UnresolvedTarget` is not code: the planned
    /// declaration lands (the old `code_label` probe counted the unresolved
    /// row and refused).
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_add_planned_ignores_unresolved_targets() {
        let (apg_root, repo, _wt) = fixture("planned-unresolved");
        let _path = write_plan(&apg_root);
        let mut records = load_plan(&apg_root, "foo").unwrap();

        plan_add_planned_at(
            &apg_root,
            &mut records,
            "function",
            "github.com/x/y.Missing",
            "Missing",
            None,
        )
        .unwrap();
        write_through(&apg_root, "foo", &records).unwrap();
        assert!(records.iter().any(
            |r| matches!(r, Record::PlannedNode { fqn, .. } if fqn == "github.com/x/y.Missing")
        ));

        testutil::remove(&repo);
    }

    /// The verb contract for the two existing-code verbs: both refuse an FQN
    /// that does not resolve in the scanned graph; `modifies` accepts a still
    /// planned FQN (licensed at verify by an earlier `creates`), `deletes`
    /// refuses it (only real scanned code may be deleted), and both land on
    /// real scanned code.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn task_verb_modifies_deletes_require_real_scanned_code() {
        let (apg_root, repo, _wt) = fixture("verb-modifies");
        let mut records = vec![
            Record::Plan {
                fqn: "foo/plan".to_string(),
                title: "P".to_string(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
            },
            Record::Contains {
                from: "foo/plan".to_string(),
                to: "foo/plan.phase-01".to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];

        // modifies/deletes with an unresolvable (drift) FQN are refused.
        for verb in ["modifies", "deletes"] {
            let err = plan_add_task_at(
                &apg_root,
                "foo",
                &mut records,
                1,
                1,
                "T",
                &assigned_agent(),
                None,
                &[task_op("struct", verb, "github.com/x/y.Nope", "")],
            )
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains("does not resolve in the scanned graph"),
                "{verb}: {err}"
            );
        }
        // A still-planned FQN: `modifies` is accepted — the planned node is
        // licensed at verify by another task's earlier `creates` of the same
        // FQN — while `deletes` targets real scanned code only and is refused.
        let mut with_planned = records.clone();
        with_planned.push(Record::PlannedNode {
            fqn: "github.com/x/y.Gateway".to_string(),
            kind: "struct".to_string(),
            name: "Gateway".to_string(),
            parent: String::new(),
        });
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut with_planned,
            1,
            1,
            "T",
            &assigned_agent(),
            None,
            &[task_op("struct", "modifies", "github.com/x/y.Gateway", "")],
        )
        .unwrap();
        assert!(with_planned.iter().any(|r| matches!(
            r,
            Record::StructModify { from, to }
                if from == "foo/plan.phase-01.task-1"
                    && to == "github.com/x/y.Gateway"
        )));
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut with_planned,
            1,
            2,
            "T2",
            &assigned_agent(),
            None,
            &[task_op("struct", "deletes", "github.com/x/y.Gateway", "")],
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("is a planned node, not scanned code"),
            "{err}"
        );

        // modifies/deletes with a real scanned FQN are accepted; the operation
        // edge lands on the task record.
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            None,
            &[task_op("struct", "modifies", "github.com/x/y.Store", "")],
        )
        .unwrap();
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            2,
            "T2",
            &assigned_agent(),
            None,
            &[task_op("struct", "deletes", "github.com/x/y.Store", "")],
        )
        .unwrap();
        assert!(records.iter().any(|r| matches!(
            r,
            Record::StructModify { from, to }
                if from == "foo/plan.phase-01.task-1"
                    && to == "github.com/x/y.Store"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::StructDelete { from, to }
                if from == "foo/plan.phase-01.task-2"
                    && to == "github.com/x/y.Store"
        )));

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn task_verb_renames_moves_validate_source_and_new_fqn() {
        let (apg_root, repo, wt) = fixture("verb-rename");
        let mut records = vec![
            Record::Plan {
                fqn: "foo/plan".to_string(),
                title: "P".to_string(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
            },
            Record::Contains {
                from: "foo/plan".to_string(),
                to: "foo/plan.phase-01".to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];
        let before = records.len();

        // A renames/moves source that does not resolve in the scanned graph is
        // refused for both verbs.
        for verb in ["renames", "moves"] {
            let err = plan_add_task_at(
                &apg_root,
                "foo",
                &mut records,
                1,
                1,
                "T",
                &assigned_agent(),
                None,
                &[task_op(
                    "struct",
                    verb,
                    "github.com/x/y.Nope",
                    "github.com/x/y.Gateway",
                )],
            )
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains("does not resolve in the scanned graph"),
                "{verb}: {err}"
            );
        }
        // A rename without the destination is refused.
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            None,
            &[task_op("struct", "renames", "github.com/x/y.Store", "")],
        )
        .unwrap_err();
        assert!(err.to_string().contains("requires --target"), "{err}");

        // A destination that already resolves to scanned code is refused before
        // any record lands — both against another real node and against the
        // source itself.
        for (verb, to) in [
            ("renames", "/abs/store.go"),
            ("moves", "github.com/x/y.Store"),
        ] {
            let err = plan_add_task_at(
                &apg_root,
                "foo",
                &mut records,
                1,
                1,
                "T",
                &assigned_agent(),
                None,
                &[task_op("struct", verb, "github.com/x/y.Store", to)],
            )
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains("must not collide with existing code"),
                "{verb}: {err}"
            );
        }
        assert_eq!(
            records.len(),
            before,
            "a refused rename/move leaves no record"
        );

        // A renames/moves whose source is real and whose destination is absent
        // from the scanned graph is accepted: the per-kind operation edge points
        // at the source, and a `target` destination edge carries the new FQN.
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            None,
            &[task_op(
                "struct",
                "renames",
                "github.com/x/y.Store",
                "github.com/x/y.Store2",
            )],
        )
        .unwrap();
        assert!(records.iter().any(|r| matches!(
            r,
            Record::StructRename { from, to }
                if from == "foo/plan.phase-01.task-1"
                    && to == "github.com/x/y.Store"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Target { from, to }
                if from == "foo/plan.phase-01.task-1"
                    && to == "github.com/x/y.Store2"
        )));

        // A planned destination is accepted too: the plan's planned-node
        // universe admits a `Record::PlannedNode` — only real scanned code is
        // refused as a destination.
        records.push(Record::PlannedNode {
            fqn: "github.com/x/y.Gateway".to_string(),
            kind: "struct".to_string(),
            name: "Gateway".to_string(),
            parent: String::new(),
        });
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            2,
            "T2",
            &assigned_agent(),
            None,
            &[task_op(
                "struct",
                "moves",
                "github.com/x/y.Store",
                "github.com/x/y.Gateway",
            )],
        )
        .unwrap();
        assert!(records.iter().any(|r| matches!(
            r,
            Record::StructMove { from, to }
                if from == "foo/plan.phase-01.task-2"
                    && to == "github.com/x/y.Store"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Target { from, to }
                if from == "foo/plan.phase-01.task-2"
                    && to == "github.com/x/y.Gateway"
        )));

        // The operation edge and the destination edge both survive a write
        // round-trip — the destination must not be dropped.
        write_through(&apg_root, "foo", &records).unwrap();
        let reloaded = load_plan(&apg_root, "foo").unwrap();
        assert!(reloaded.iter().any(|r| matches!(
            r,
            Record::StructRename { from, to }
                if from.as_str() == "foo/plan.phase-01.task-1"
                    && to.as_str() == "github.com/x/y.Store"
        )));
        assert!(reloaded.iter().any(|r| matches!(
            r,
            Record::Target { from, to }
                if from.as_str() == "foo/plan.phase-01.task-1"
                    && to.as_str() == "github.com/x/y.Store2"
        )));
        assert!(reloaded.iter().any(|r| matches!(
            r,
            Record::StructMove { from, to }
                if from.as_str() == "foo/plan.phase-01.task-2"
                    && to.as_str() == "github.com/x/y.Store"
        )));
        assert!(reloaded.iter().any(|r| matches!(
            r,
            Record::Target { from, to }
                if from.as_str() == "foo/plan.phase-01.task-2"
                    && to.as_str() == "github.com/x/y.Gateway"
        )));

        // ...and both render, the destination folded in as the `->` arrow.
        let rendered = testutil::spawn_apg(&["plan", "render", "foo", "--out", "-"], &wt);
        assert!(
            rendered.status.success(),
            "render must succeed: {}",
            String::from_utf8_lossy(&rendered.stderr)
        );
        let stdout = String::from_utf8_lossy(&rendered.stdout);
        for needle in [
            "struct rename `github.com/x/y.Store` -> `github.com/x/y.Store2`",
            "struct move `github.com/x/y.Store` -> `github.com/x/y.Gateway`",
        ] {
            assert!(
                stdout.contains(needle),
                "render must keep the destination (`{needle}`):\n{stdout}"
            );
        }

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn task_verb_invalid_verbs_and_flag_combinations_refused() {
        let (apg_root, repo, _wt) = fixture("verb-flags");
        let mut records = vec![
            Record::Plan {
                fqn: "foo/plan".to_string(),
                title: "P".to_string(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
            },
            Record::Contains {
                from: "foo/plan".to_string(),
                to: "foo/plan.phase-01".to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];

        // Unknown verb refused.
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            None,
            &[task_op("struct", "explodes", "github.com/x/y.Store", "")],
        )
        .unwrap_err();
        assert!(err.to_string().contains("invalid task verb"), "{err}");

        // An operation edge without a target FQN is meaningless — refused.
        for verb in ["modifies", "deletes", "renames", "moves"] {
            let err = plan_add_task_at(
                &apg_root,
                "foo",
                &mut records,
                1,
                1,
                "T",
                &assigned_agent(),
                None,
                &[task_op("struct", verb, "", "github.com/x/y.Gateway")],
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("requires a target FQN"),
                "{verb}: {err}"
            );
        }

        // --target is only valid for renames/moves.
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            None,
            &[task_op(
                "struct",
                "creates",
                "github.com/x/y.Gateway",
                "github.com/x/y.Gateway2",
            )],
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("only valid for renames/moves"),
            "{err}"
        );

        // A target-less activity (no operation edge) still authors.
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            None,
            &[],
        )
        .unwrap();
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Task { fqn, .. } if fqn == "foo/plan.phase-01.task-1"
        )));

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn task_verb_old_format_records_default_to_creates() {
        // A task record authored before the verb model (no verb/target keys)
        // parses with the default verb `creates` and no target — the transient
        // plan store is forward-compatible with old-format tasks.
        let dir = std::env::temp_dir().join(format!("apg-plan-verb-parse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("old.jsonl");
        std::fs::write(
            &path,
            r#"{"type":"task","fqn":"foo/plan.phase-01.task-1","title":"T","kind":"source","tier":"","status":"pending"}"#,
        )
        .unwrap();
        let recs = specs::read_jsonl(&path).unwrap();
        match &recs[0] {
            Record::Task { status, .. } => {
                assert_eq!(status, "pending");
            }
            other => panic!("expected a task record, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_add_task_rejects_nonexistent_phase() {
        let (apg_root, repo, _wt) = fixture("task-no-phase");
        let _path = write_plan(&apg_root); // plan has phase-01 only

        let mut records = specs::read_jsonl(&specs::plan_jsonl_path(&apg_root, "foo")).unwrap();
        // A task under phase 02 (not authored) is rejected before any write.
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            2,
            1,
            "T",
            &assigned_agent(),
            None,
            &[],
        )
        .unwrap_err();
        assert!(err.to_string().contains("no such phase"), "{err}");
        assert!(
            records.iter().all(
                |r| !matches!(r, Record::Task { fqn, .. } if fqn.starts_with("foo/plan.phase-02"))
            ),
            "a rejected task must not leave a partial Task record"
        );

        testutil::remove(&repo);
    }

    /// `apg plan link` is retired along with `plan_link_at`; the set-semantics
    /// now live in `plan_update_phase_at`, which refuses an absent phase before
    /// any write — the plan store stays untouched.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_link_rejects_nonexistent_phase() {
        let (apg_root, repo, _wt) = fixture("link-no-phase");
        let plan_path = write_plan(&apg_root); // plan has phase-01 only
        let before = std::fs::read_to_string(&plan_path).unwrap();

        let err = plan_update_phase_at(
            &apg_root,
            "foo",
            &mut load_plan(&apg_root, "foo").unwrap(),
            2,
            Some("ghost"),
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("not a phase of `foo`"), "{err}");
        // The plan JSONL is untouched (no partial write).
        assert_eq!(
            std::fs::read_to_string(&plan_path).unwrap(),
            before,
            "an absent-phase update must not touch the plan store"
        );
        let recs = specs::read_jsonl(&plan_path).unwrap();
        assert!(
            recs.iter().all(|r| !matches!(r, Record::Satisfies { .. })),
            "a rejected update must not write Satisfies"
        );

        testutil::remove(&repo);
    }

    /// Int (fixture repo/branch DB): `plan add phase|task|planned` refuses an
    /// existing entity (naming `update`/`rm`), leaving the existing
    /// Contains/Reviews edges intact and the plan store untouched.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_add_subentities_refuse_existing_and_preserve_edges() {
        let (apg_root, repo, _wt) = fixture("add-refuse-existing");
        let plan_path = write_plan(&apg_root);
        let mut records = load_plan(&apg_root, "foo").unwrap();
        records.push(Record::PlannedNode {
            fqn: "/todo/app.ts".into(),
            kind: "file".into(),
            name: "app.ts".into(),
            parent: "github.com/x/y".into(),
        });
        records.push(Record::Contains {
            from: "github.com/x/y".into(),
            to: "/todo/app.ts".into(),
            properties: layers::NodeProperties::default(),
        });
        records.push(Record::Reviews {
            from: "foo/feedback-1".into(),
            to: "foo/plan.phase-01.task-1".into(),
        });
        artifacts::write_jsonl_and_reingest(&apg_root, &plan_path, "foo", &records).unwrap();
        let before = std::fs::read_to_string(&plan_path).unwrap();

        // Re-adding the existing phase is refused, naming update/rm.
        let err = plan_add_phase_at(
            &apg_root,
            "foo",
            &mut records,
            "foo/plan",
            1,
            "P1b",
            "D",
            &[],
            &[],
        )
        .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert!(
            err.to_string().contains("apg plan update foo phase 1"),
            "{err}"
        );
        assert!(err.to_string().contains("apg plan rm foo phase 1"), "{err}");
        assert_eq!(std::fs::read_to_string(&plan_path).unwrap(), before);

        // Re-adding the existing task is refused; its phase Contains edge and
        // incident Reviews edge survive.
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T2",
            &assigned_agent(),
            None,
            &[],
        )
        .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert!(
            err.to_string().contains("apg plan update foo task 1 1"),
            "{err}"
        );
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Contains { from, to, .. }
                if from == "foo/plan.phase-01" && to == "foo/plan.phase-01.task-1"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Reviews { from, to }
                if from == "foo/feedback-1" && to == "foo/plan.phase-01.task-1"
        )));

        // Re-adding the existing planned node is refused; its parent Contains
        // edge survives.
        let err = plan_add_planned_at(
            &apg_root,
            &mut records,
            "file",
            "/todo/app.ts",
            "app.ts",
            Some("github.com/x/y"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert!(
            err.to_string()
                .contains("apg plan update foo planned /todo/app.ts"),
            "{err}"
        );
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Contains { from, to, .. }
                if from == "github.com/x/y" && to == "/todo/app.ts"
        )));
        assert_eq!(
            std::fs::read_to_string(&plan_path).unwrap(),
            before,
            "every refused add leaves the plan store untouched"
        );

        testutil::remove(&repo);
    }

    /// Int: `apg plan link` is retired (unknown subcommand); `apg plan update
    /// <project> phase <n> --satisfies/--prereq` replaces only that phase's
    /// outgoing Satisfies/Gates edges (set-semantics), leaving other phases and
    /// incoming edges intact.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_link_retired_and_update_phase_sets_bridge_edges() {
        let (apg_root, repo, wt) = fixture("link-retired");
        // A `--satisfies` target must resolve in the layers store; author one
        // and re-anchor the recorded scan_meta dirty (the untracked node file
        // makes the tree dirty, which the write-through's staleness gate sees).
        let req = "phase-update-preserves-tasks";
        let req_fqn = format!("requirements.requirement.{req}");
        write_requirement(&apg_root, req);
        testutil::write_scan_meta(
            &apg_root,
            Some(&repo.head_sha()),
            false,
            "2026-09-07T00:00:00Z",
        );
        let plan_path = specs::plan_jsonl_path(&apg_root, "foo");
        let records = vec![
            Record::Plan {
                fqn: "foo/plan".into(),
                title: "P".into(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "D".into(),
                status: "pending".into(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".into(),
                number: 2,
                title: "P2".into(),
                deliverable: "D".into(),
                status: "pending".into(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-03".into(),
                number: 3,
                title: "P3".into(),
                deliverable: "D".into(),
                status: "pending".into(),
            },
            Record::Contains {
                from: "foo/plan".into(),
                to: "foo/plan.phase-01".into(),
                properties: layers::NodeProperties::default(),
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".into(),
                title: "T".into(),

                status: "pending".into(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-01.task-1".into(),
                properties: layers::NodeProperties::default(),
            },
            Record::Satisfies {
                from: "foo/plan.phase-01".into(),
                to: "requirements.requirement.R1".into(),
            },
            Record::Gates {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-02".into(),
            },
            // A later phase gating phase-01: an incoming edge, must survive.
            Record::Gates {
                from: "foo/plan.phase-03".into(),
                to: "foo/plan.phase-01".into(),
            },
            // An unrelated phase's own Satisfies must survive.
            Record::Satisfies {
                from: "foo/plan.phase-02".into(),
                to: "requirements.requirement.R3".into(),
            },
        ];
        artifacts::write_jsonl_and_reingest(&apg_root, &plan_path, "foo", &records).unwrap();

        // `apg plan link` is retired at dispatch: an unknown subcommand.
        let err = cmd_plan(&["link".to_string(), "foo".to_string(), "1".to_string()]).unwrap_err();
        assert!(
            err.to_string()
                .contains("unknown apg plan subcommand: link"),
            "{err}"
        );

        // The update-phase arm folds link's set-semantics through cmd_plan.
        with_cwd(&wt, || {
            cmd_plan(&[
                "update".to_string(),
                "foo".to_string(),
                "phase".to_string(),
                "1".to_string(),
                "--satisfies".to_string(),
                req.to_string(),
                "--prereq".to_string(),
                "2".to_string(),
            ])
        })
        .unwrap();

        let recs = specs::read_jsonl(&plan_path).unwrap();
        let satisfies: Vec<&str> = recs
            .iter()
            .filter_map(|r| match r {
                Record::Satisfies { from, to } if from == "foo/plan.phase-01" => Some(to.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            satisfies,
            vec![req_fqn.as_str()],
            "the passed --satisfies replaces phase-01's outgoing set"
        );
        let gates: Vec<&str> = recs
            .iter()
            .filter_map(|r| match r {
                Record::Gates { from, to } if from == "foo/plan.phase-01" => Some(to.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            gates,
            vec!["foo/plan.phase-02"],
            "the passed --prereq replaces phase-01's outgoing gate set"
        );
        // Incoming gate + unrelated phase Satisfies + the task Contains edge
        // survive the set-semantics rewrite.
        assert!(recs.iter().any(|r| matches!(
            r,
            Record::Gates { from, to }
                if from == "foo/plan.phase-03" && to == "foo/plan.phase-01"
        )));
        assert!(recs.iter().any(|r| matches!(
            r,
            Record::Satisfies { from, to }
                if from == "foo/plan.phase-02" && to == "requirements.requirement.R3"
        )));
        assert!(recs.iter().any(|r| matches!(
            r,
            Record::Contains { from, to, .. }
                if from == "foo/plan.phase-01" && to == "foo/plan.phase-01.task-1"
        )));

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_complete_writes_durable_phase_status() {
        let (apg_root, repo, _wt) = fixture("durable-phase");

        // Pending task → the phase-complete gate rejects (nothing written).
        let _path = write_plan(&apg_root);
        assert!(plan_complete_at(&apg_root, "foo", 1).is_err());
        let recs = specs::read_jsonl(&specs::plan_jsonl_path(&apg_root, "foo")).unwrap();
        let status = recs
            .iter()
            .find_map(|r| match r {
                Record::PlanPhase { fqn, status, .. } if fqn == "foo/plan.phase-01" => {
                    Some(status.as_str())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            status, "pending",
            "a rejected complete must not flip status"
        );

        // Gate green → the milestone is durably recorded: status flips to done
        // in the JSONL (distinguishable from tasks-done + feedback-resolved).

        plan_done_at(&apg_root, "foo", "foo/plan.phase-01.task-1").unwrap();
        plan_complete_at(&apg_root, "foo", 1).unwrap();
        let recs = specs::read_jsonl(&specs::plan_jsonl_path(&apg_root, "foo")).unwrap();
        let status = recs
            .iter()
            .find_map(|r| match r {
                Record::PlanPhase { fqn, status, .. } if fqn == "foo/plan.phase-01" => {
                    Some(status.as_str())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(status, "done", "complete must write the durable milestone");

        // The DB carries it too (the plan write-through re-ingests).
        let db = artifacts::ArtifactDb::open(&apg_root).unwrap();
        let out = db
            .q(&format!(
                "MATCH (p:PlanPhase {{fqn: {}}}) RETURN p.status",
                artifacts::lit("foo/plan.phase-01")
            ))
            .unwrap()
            .to_string();
        assert!(out.contains("done"), "phase status in DB: {out}");
        drop(db);

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn apply_gate_rejects_unresolved_target_as_unrealized() {
        let (apg_root, repo, _wt) = fixture("apply-unresolved");

        // The planned node's FQN matches an UnresolvedTarget node in the graph
        // (an unresolved reference, NOT real code) — the gate must block.
        let path = specs::plan_jsonl_path(&apg_root, "foo");
        let records = vec![
            Record::Plan {
                fqn: "foo/plan".to_string(),
                title: "P".to_string(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Missing".to_string(),
                kind: "struct".to_string(),
                name: "Missing".to_string(),
                parent: String::new(),
            },
            Record::Feedback {
                fqn: "foo/feedback-1".to_string(),
                body: "x".to_string(),
                status: "resolved".to_string(),
                disposition: String::new(),
            },
        ];
        artifacts::write_jsonl_and_reingest(&apg_root, &path, "foo", &records).unwrap();

        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        assert!(err.to_string().contains("not realized"), "{err}");
        assert!(err.to_string().contains("github.com/x/y.Missing"), "{err}");

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // Change-set delta coverage in plan verify: only the merge-base durable-
    // spec delta's `implemented-by` claims (added, re-pointed/changed or
    // removed) must be touched by at least one plan task (SPEC §5); an
    // unchanged pre-existing claim is exempt. These fixture tests author NO
    // pre-existing spec, so the whole branch spec IS the delta — the
    // traceability for the law's clause 5 ("no pre-existing spec degenerates
    // correctly: the whole spec is the delta",
    // requirements.requirement.plan-coverage-scoped-to-change-set-delta).
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn coverage_holds_when_every_implemented_by_fqn_is_touched() {
        // One solution node whose implemented-by FQNs are a real scanned
        // Module (covered by a modifies task) and an absent FQN (covered by a
        // creates task — the planned-node case: a creates over a still-absent
        // FQN counts exactly like a modifies over real code). The fixture has
        // NO pre-existing spec, so the whole branch spec is the delta (law
        // clause 5): the node is an ADDED claim, in scope; an unchanged
        // pre-existing claim would instead be exempt.
        let (apg_root, repo, wt) = fixture("coverage-ok");
        write_solution_node(
            &apg_root,
            "system",
            "payments",
            &["github.com/x/y", "github.com/x/y.Gateway"],
        );
        let sha = wt_commit_paths(
            &wt,
            &["apg/layers/solution/system/payments.json"],
            "author solution node",
        );
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        // task-1 modifies the real scanned Module; task-2 creates the still-absent
        // Gateway. Each task is its title+status record plus its operation edge.
        let mut records = bare_plan();
        records.extend(task_recs("module", "modifies", "github.com/x/y", ""));
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.push(Record::Task {
            fqn: "foo/plan.phase-01.task-2".to_string(),
            title: "T2".to_string(),
            status: "pending".to_string(),
        });
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-2".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.push(Record::ModuleCreate {
            from: "foo/plan.phase-01.task-2".to_string(),
            to: "github.com/x/y.Gateway".to_string(),
        });
        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &specs::plan_jsonl_path(&apg_root, "foo"),
            "foo",
            &records,
        )
        .unwrap();

        // Every implemented-by FQN is touched -> the bridge is complete.
        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn coverage_refuses_when_an_implemented_by_fqn_is_untouched() {
        // Two branch-added solution nodes; the plan touches only the real
        // scanned Module — the container's absent Gateway FQN is uncovered, so
        // verify refuses, naming the FQN, its solution node, and the matching
        // creates suggestion.
        let (apg_root, repo, wt) = fixture("coverage-gap");
        write_solution_node(&apg_root, "container", "api", &["github.com/x/y.Gateway"]);
        write_solution_node(&apg_root, "component", "checkout", &["github.com/x/y"]);
        let sha = wt_commit_paths(
            &wt,
            &[
                "apg/layers/solution/container/api.json",
                "apg/layers/solution/component/checkout.json",
            ],
            "author solution nodes",
        );
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        let mut records = bare_plan();
        records.extend(task_recs("module", "modifies", "github.com/x/y", ""));
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &specs::plan_jsonl_path(&apg_root, "foo"),
            "foo",
            &records,
        )
        .unwrap();

        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("coverage incomplete"), "{msg}");
        assert!(msg.contains("solution.container.api"), "{msg}");
        assert!(msg.contains("github.com/x/y.Gateway"), "{msg}");
        assert!(
            msg.contains("--verb creates --fqn github.com/x/y.Gateway"),
            "{msg}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn coverage_renames_moves_destination_counts() {
        // A branch-added node whose renames task destination equals the
        // implemented-by FQN touches it (the new_fqn half of the pair) — the
        // bridge holds under branch-delta scoping.
        let (apg_root, repo, wt) = fixture("coverage-rename");
        write_solution_node(
            &apg_root,
            "component",
            "checkout",
            &["github.com/x/y.Store2"],
        );
        let sha = wt_commit_paths(
            &wt,
            &["apg/layers/solution/component/checkout.json"],
            "author solution node",
        );
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        let mut records = bare_plan();
        // A renames edge to the live Module source plus the `target` destination
        // equal to the claim — the destination half of the pair covers it.
        records.extend(task_recs(
            "module",
            "renames",
            "github.com/x/y",
            "github.com/x/y.Store2",
        ));
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &specs::plan_jsonl_path(&apg_root, "foo"),
            "foo",
            &records,
        )
        .unwrap();

        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        testutil::remove(&repo);

        // The destination half only counts when the task actually carries an
        // operation edge: a target-less task (record alone, no `<kind>_<verb>`
        // and no `target` destination) touches nothing, so the same
        // branch-added claim stays uncovered and verify refuses, naming the
        // solution node, the claim and the creates suggestion. A fresh fixture
        // gives this scenario its own independent merge-base delta.
        let (apg_root, repo, wt) = fixture("coverage-rename-targetless");
        write_solution_node(
            &apg_root,
            "component",
            "checkout",
            &["github.com/x/y.Store2"],
        );
        let sha = wt_commit_paths(
            &wt,
            &["apg/layers/solution/component/checkout.json"],
            "author solution node",
        );
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        let mut records = bare_plan();
        records.push(Record::Task {
            fqn: "foo/plan.phase-01.task-1".to_string(),
            title: "T1".to_string(),
            status: "pending".to_string(),
        });
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &specs::plan_jsonl_path(&apg_root, "foo"),
            "foo",
            &records,
        )
        .unwrap();

        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("coverage incomplete"), "{msg}");
        assert!(msg.contains("solution.component.checkout"), "{msg}");
        assert!(msg.contains("github.com/x/y.Store2"), "{msg}");
        assert!(
            msg.contains("--verb creates --fqn github.com/x/y.Store2"),
            "{msg}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn coverage_trivially_holds_with_no_solution_nodes() {
        // No solution-layer node files at all — the branch delta is empty, so
        // coverage is a no-op and verify passes on the other gates alone. (The
        // fixture has no pre-existing spec, so the whole branch spec — here
        // empty — is the delta.)
        let (apg_root, repo, _wt) = fixture("coverage-empty");
        let _path = write_plan(&apg_root);
        assert!(plan_verify_at(&apg_root, "foo").is_ok());
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn coverage_exempts_solution_node_without_implemented_by_edge() {
        // A branch-delta solution node with NO implemented-by edge stays
        // exempt — the rule is over the node's implemented-by FQNs, and with
        // none there is nothing to touch. The gap is surfaced as a `no_claims`
        // warning (no code claims the node), never a blocker: verify PASSES.
        // (The report content is pinned by the task-4/task-10/task-11 unit
        // tests.)
        let (apg_root, repo, wt) = fixture("coverage-no-claim");
        write_solution_node(&apg_root, "system", "payments", &[]);
        let sha = wt_commit_paths(
            &wt,
            &["apg/layers/solution/system/payments.json"],
            "author solution node",
        );
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        let records = bare_plan();
        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &specs::plan_jsonl_path(&apg_root, "foo"),
            "foo",
            &records,
        )
        .unwrap();

        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_verify_at_ignores_spine_and_supplies_merge_base_delta() {
        // plan_verify_at computes the MERGE-BASE delta against the repo's
        // default branch and hands it to coverage_check. It does NOT walk the
        // Requirement ←driven-by— Service ←realises— Component spine and does NOT read
        // the phase Satisfies set for implemented-by coverage: an UNCHANGED
        // pre-existing claim (committed on `main` BEFORE the branch) is exempt
        // and forces no gap, while the branch's changed claim must be touched.
        // The Satisfies set is used ONLY by the requirement-Satisfies gate: a
        // branch-added requirement with no Satisfies'ing phase refuses, naming
        // the requirement FQN, and passes once a phase Satisfies it.
        let repo = Repo::new("verify-spine");
        // The pre-existing worktree-cleanup nodes: present on `main` before the
        // branch is cut, so they are UNCHANGED and outside the merge-base delta
        // — even though a branch requirement's (ignored) spine never reaches
        // them, they must force no gap and no fake `modifies` task.
        for (node_type, name, code) in [
            (
                "component",
                "project-delete",
                "apg.project_cmd.delete_project",
            ),
            (
                "component",
                "project-dispatch",
                "apg.project_cmd.cmd_project",
            ),
            (
                "component",
                "project-merge",
                "apg.project_cmd.project_merge_at",
            ),
            (
                "container",
                "project-command",
                "apg.project_cmd.cmd_project",
            ),
        ] {
            layers::write_node(
                &repo.apg_root(),
                &nf("solution", node_type, name, &[("implemented-by", code)]),
            )
            .unwrap();
        }
        repo.commit_all("author pre-existing worktree-cleanup nodes");
        let wt = repo.start_project("foo");
        db_at(&wt);
        let apg_root = wt.join(specs::LAYOUT);

        // The branch's requirement (the Satisfies-gate input), a service it
        // drives (the spine is IGNORED by coverage), and two branch-added
        // solution nodes: one with a claim (required), one with no claim (a
        // `no_claims` warning, never a blocker).
        write_node_file(&apg_root, "requirements", "requirement", "cr", &[]);
        write_node_file(
            &apg_root,
            "domain",
            "service",
            "plan-record",
            &[("driven-by", "requirements.requirement.cr")],
        );
        write_solution_node(
            &apg_root,
            "component",
            "coverage-spine-validation",
            &["github.com/x/y"],
        );
        write_solution_node(&apg_root, "component", "plan-store-atomic-rewrite", &[]);
        let sha = wt_commit_paths(
            &wt,
            &[
                "apg/layers/requirements/requirement/cr.json",
                "apg/layers/domain/service/plan-record.json",
                "apg/layers/solution/component/coverage-spine-validation.json",
                "apg/layers/solution/component/plan-store-atomic-rewrite.json",
            ],
            "author the branch spine and solution nodes",
        );
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        // Green: the branch-added claim is touched and the branch-added
        // requirement is Satisfies'd; the pre-existing unchanged claims are
        // exempt.
        let mut records = bare_plan();
        records.push(Record::Satisfies {
            from: "foo/plan.phase-01".to_string(),
            to: "requirements.requirement.cr".to_string(),
        });
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.extend(task_recs("module", "modifies", "github.com/x/y", ""));
        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &specs::plan_jsonl_path(&apg_root, "foo"),
            "foo",
            &records,
        )
        .unwrap();
        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        // Claim refusal: drop the touching task (keep the Satisfies) -> the
        // branch-changed claim is a gap, named with its solution node; the
        // unchanged pre-existing nodes are still not named (no false gap).
        let mut records = bare_plan();
        records.push(Record::Satisfies {
            from: "foo/plan.phase-01".to_string(),
            to: "requirements.requirement.cr".to_string(),
        });
        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &specs::plan_jsonl_path(&apg_root, "foo"),
            "foo",
            &records,
        )
        .unwrap();
        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("coverage incomplete"), "{msg}");
        assert!(
            msg.contains("solution.component.coverage-spine-validation"),
            "{msg}"
        );
        assert!(msg.contains("github.com/x/y"), "{msg}");
        // None of the pre-existing unchanged worktree-cleanup nodes is named.
        for name in [
            "project-delete",
            "project-dispatch",
            "project-merge",
            "project-command",
        ] {
            assert!(!msg.contains(name), "{name} named in: {msg}");
        }

        // Requirement-Satisfies gate: restore the touching task but DROP the
        // Satisfies -> verify refuses, naming the branch-added requirement FQN;
        // the now-covered claim is NOT named (the two gates are distinct).
        let mut records = bare_plan();
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.extend(task_recs("module", "modifies", "github.com/x/y", ""));
        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &specs::plan_jsonl_path(&apg_root, "foo"),
            "foo",
            &records,
        )
        .unwrap();
        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("coverage incomplete"), "{msg}");
        assert!(msg.contains("requirements.requirement.cr"), "{msg}");
        assert!(
            !msg.contains("solution.component.coverage-spine-validation"),
            "{msg}"
        );

        // Adding the Satisfies back resolves the requirement gate -> green.
        let mut records = bare_plan();
        records.push(Record::Satisfies {
            from: "foo/plan.phase-01".to_string(),
            to: "requirements.requirement.cr".to_string(),
        });
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.extend(task_recs("module", "modifies", "github.com/x/y", ""));
        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &specs::plan_jsonl_path(&apg_root, "foo"),
            "foo",
            &records,
        )
        .unwrap();
        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // Merge-base delta coverage: the base is merge-base(branch, default) —
    // never the default tip — and a removed edge/node or a re-pointed edge is
    // scoped by the REAL git diff against that base.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn coverage_uses_merge_base_not_the_default_tip() {
        // The delta base is merge-base(branch, default), NOT the default tip:
        // a durable-spec commit that lands on the default branch AFTER the
        // project branch is cut is not pulled into this change-set's scope. The
        // post-cut `main`-only solution node is absent from the branch AND from
        // the merge-base, so its claim forces no task — a default-TIP base
        // would treat it as a REMOVED claim and refuse.
        let repo = Repo::new("verify-merge-base");
        // A baseline node on `main` BEFORE the branch is cut (part of the
        // merge-base, unchanged on the branch -> exempt).
        layers::write_node(
            &repo.apg_root(),
            &nf(
                "solution",
                "component",
                "base",
                &[("implemented-by", "github.com/x/y.Base")],
            ),
        )
        .unwrap();
        repo.commit_all("author the baseline solution node");
        let wt = repo.start_project("foo");
        db_at(&wt);
        let apg_root = wt.join(specs::LAYOUT);

        // A post-cut commit on the DEFAULT branch: `main` now carries a
        // solution node the branch does NOT have.
        layers::write_node(
            &repo.apg_root(),
            &nf(
                "solution",
                "component",
                "main-only",
                &[("implemented-by", "github.com/x/y.MainOnly")],
            ),
        )
        .unwrap();
        repo.commit_all("advance main after the branch cut");

        // The branch carries one node whose claim IS touched, so the delta is
        // non-empty and verify is not passing on a vacuous empty delta.
        write_solution_node(&apg_root, "component", "branch", &["github.com/x/y.Branch"]);
        let sha = wt_commit_paths(
            &wt,
            &["apg/layers/solution/component/branch.json"],
            "author the branch solution node",
        );
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        let mut records = bare_plan();
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.extend(task_recs("struct", "modifies", "github.com/x/y.Branch", ""));
        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &specs::plan_jsonl_path(&apg_root, "foo"),
            "foo",
            &records,
        )
        .unwrap();

        // The branch claim is covered and the post-cut `main`-only node is NOT
        // in the merge-base delta -> green.
        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        // Sanity: drop the branch touch -> ONLY the branch claim is a gap; the
        // `main`-only node is never named, proving the base is the merge-base.
        let records = bare_plan();
        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &specs::plan_jsonl_path(&apg_root, "foo"),
            "foo",
            &records,
        )
        .unwrap();
        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("solution.component.branch"), "{msg}");
        assert!(msg.contains("github.com/x/y.Branch"), "{msg}");
        assert!(!msg.contains("main-only"), "{msg}");
        assert!(!msg.contains("github.com/x/y.MainOnly"), "{msg}");

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn coverage_removed_implemented_by_edge_requires_a_task() {
        // The REAL merge-base git diff drives the delta: one test covers all
        // three shapes — (a) a REMOVED implemented-by edge, (b) a REMOVED
        // solution node (its node file deleted on the branch — a distinct diff
        // path from removing one edge), and (c) a RE-POINTED implemented-by
        // edge on a node that existed on `main` (so BOTH the old and the new
        // code FQN are in scope). Each refuses (naming the owning solution node
        // and the lost FQN) when no task touches it, and passes with a task.
        let repo = Repo::new("verify-removed-claim");
        // Author the three baseline nodes on `main` BEFORE the branch is cut.
        let base = |node_type: &str, name: &str, code: &str| {
            layers::write_node(
                &repo.apg_root(),
                &nf("solution", node_type, name, &[("implemented-by", code)]),
            )
            .unwrap();
        };
        base("component", "edge-removed", "github.com/x/y.EdgeCode");
        base("component", "node-removed", "github.com/x/y.NodeCode");
        base("component", "repointed", "github.com/x/y.OldCode");
        repo.commit_all("author the baseline solution nodes");
        let wt = repo.start_project("foo");
        db_at(&wt);
        let apg_root = wt.join(specs::LAYOUT);

        // (a) remove the edge (keep the node); (b) delete the node file;
        // (c) re-point the edge to a new code FQN.
        write_solution_node(&apg_root, "component", "edge-removed", &[]);
        std::fs::remove_file(apg::layers::node_file_path(
            &apg_root,
            apg::layers::Layer::Solution,
            "component",
            "node-removed",
        ))
        .unwrap();
        write_solution_node(
            &apg_root,
            "component",
            "repointed",
            &["github.com/x/y.NewCode"],
        );
        let sha = wt_commit_paths(
            &wt,
            &[
                "apg/layers/solution/component/edge-removed.json",
                "apg/layers/solution/component/node-removed.json",
                "apg/layers/solution/component/repointed.json",
            ],
            "remove an edge, remove a node, re-point an edge",
        );
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        // No task -> every removed/added claim is a gap; assert each lost FQN
        // and its owning solution node is named.
        let records = bare_plan();
        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &specs::plan_jsonl_path(&apg_root, "foo"),
            "foo",
            &records,
        )
        .unwrap();
        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("coverage incomplete"), "{msg}");
        for (solution, code) in [
            ("solution.component.edge-removed", "github.com/x/y.EdgeCode"),
            ("solution.component.node-removed", "github.com/x/y.NodeCode"),
            ("solution.component.repointed", "github.com/x/y.OldCode"),
            ("solution.component.repointed", "github.com/x/y.NewCode"),
        ] {
            assert!(msg.contains(solution), "{solution} not named in: {msg}");
            assert!(msg.contains(code), "{code} not named in: {msg}");
        }

        // A `renames` task covering BOTH re-pointed ends (source `OldCode`,
        // destination `NewCode`) plus `deletes` tasks over the two removed
        // claims -> green.
        let mut records = bare_plan();
        for (task, verb, target, new_fqn) in [
            ("task-1", "deletes", "github.com/x/y.EdgeCode", ""),
            ("task-2", "deletes", "github.com/x/y.NodeCode", ""),
            (
                "task-3",
                "renames",
                "github.com/x/y.OldCode",
                "github.com/x/y.NewCode",
            ),
        ] {
            let fqn = format!("foo/plan.phase-01.{task}");
            records.push(Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: fqn.clone(),
                properties: layers::NodeProperties::default(),
            });
            records.push(Record::Task {
                fqn: fqn.clone(),
                title: "T".to_string(),
                status: "pending".to_string(),
            });
            // The coverage source is the per-kind operation edge, not a task
            // field (SCHEMA.md task edges).
            match verb {
                "deletes" => records.push(Record::StructDelete {
                    from: fqn.clone(),
                    to: target.to_string(),
                }),
                "renames" => records.push(Record::StructRename {
                    from: fqn.clone(),
                    to: target.to_string(),
                }),
                _ => {}
            }
            if matches!(verb, "renames" | "moves") {
                records.push(Record::Target {
                    from: fqn,
                    to: new_fqn.to_string(),
                });
            }
        }
        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &specs::plan_jsonl_path(&apg_root, "foo"),
            "foo",
            &records,
        )
        .unwrap();
        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // task-5 (coverage tests): the task-text audit gaps — the green path
    // across MULTIPLE solution nodes, both halves of a renames/moves pair as
    // touches, and a refusal that names ONLY the uncovered node.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn coverage_holds_across_multiple_solution_nodes() {
        // The green end-to-end path through plan_verify_at across MULTIPLE
        // branch-delta solution nodes (two containers; one real FQN, one
        // still-absent FQN), not just several FQNs on a single node: verify
        // returns its green verdict. (The derived report content — no gaps,
        // no no-claims warnings — is pinned by the unit coverage tests.)
        let (apg_root, repo, wt) = fixture("coverage-multi-ok");
        write_solution_node(&apg_root, "container", "api", &["github.com/x/y.Gateway"]);
        write_solution_node(&apg_root, "component", "checkout", &["github.com/x/y"]);
        let sha = wt_commit_paths(
            &wt,
            &[
                "apg/layers/solution/container/api.json",
                "apg/layers/solution/component/checkout.json",
            ],
            "author solution nodes",
        );
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        // task-1 modifies the real scanned Module; task-2 creates the still-absent
        // Gateway. Each task is its title+status record plus its operation edge.
        let mut records = bare_plan();
        records.extend(task_recs("module", "modifies", "github.com/x/y", ""));
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.push(Record::Task {
            fqn: "foo/plan.phase-01.task-2".to_string(),
            title: "T2".to_string(),
            status: "pending".to_string(),
        });
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-2".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.push(Record::ModuleCreate {
            from: "foo/plan.phase-01.task-2".to_string(),
            to: "github.com/x/y.Gateway".to_string(),
        });
        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &specs::plan_jsonl_path(&apg_root, "foo"),
            "foo",
            &records,
        )
        .unwrap();

        // Every branch-delta solution node's every implemented-by FQN is
        // touched -> green.
        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn coverage_refusal_names_only_the_uncovered_solution() {
        // Mixed coverage across two branch-added nodes: the component's real
        // FQN is covered by a modifies task, the container's absent FQN is
        // not. The refusal names the uncovered node/FQN only — the covered
        // node and its claim appear nowhere in the message (no false positives
        // for a partially-covered bridge).
        let (apg_root, repo, wt) = fixture("coverage-mixed-names");
        write_solution_node(&apg_root, "container", "api", &["github.com/x/y.Gateway"]);
        write_solution_node(&apg_root, "component", "checkout", &["github.com/x/y"]);
        let sha = wt_commit_paths(
            &wt,
            &[
                "apg/layers/solution/container/api.json",
                "apg/layers/solution/component/checkout.json",
            ],
            "author solution nodes",
        );
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        let mut records = bare_plan();
        records.extend(task_recs("module", "modifies", "github.com/x/y", ""));
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &specs::plan_jsonl_path(&apg_root, "foo"),
            "foo",
            &records,
        )
        .unwrap();

        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("coverage incomplete"), "{msg}");
        assert!(msg.contains("solution.container.api"), "{msg}");
        assert!(msg.contains("github.com/x/y.Gateway"), "{msg}");
        // The covered component and its claim are NOT named.
        assert!(!msg.contains("solution.component.checkout"), "{msg}");
        assert!(
            !msg.contains("--verb modifies --fqn github.com/x/y"),
            "{msg}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn scoped_review_feedback_routes_and_gates_by_scope() {
        // Scoped-review routing (structural vs phase): feedback on the Plan
        // node is the structural scope, feedback on a PlanPhase is the phase
        // scope. The phase-complete gate only checks its phase's scope; the
        // apply gate checks every scope — so structural feedback does not
        // block a phase's completion milestone but blocks apply.
        let (apg_root, repo, _wt) = fixture("scoped-review");
        let path = specs::plan_jsonl_path(&apg_root, "foo");
        let records = vec![
            Record::Plan {
                fqn: "foo/plan".to_string(),
                title: "P".to_string(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T".to_string(),
                status: "done".to_string(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Store".to_string(),
                kind: "struct".to_string(),
                name: "Store".to_string(),
                parent: String::new(),
            },
            // Structural scope: an open review on the Plan node itself.
            Record::Feedback {
                fqn: "foo/feedback-structural".to_string(),
                body: "breakdown issue".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-structural".to_string(),
                to: "foo/plan".to_string(),
            },
            // Phase scope: an open review on the phase.
            Record::Feedback {
                fqn: "foo/feedback-phase".to_string(),
                body: "phase issue".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-phase".to_string(),
                to: "foo/plan.phase-01".to_string(),
            },
        ];
        artifacts::write_jsonl_and_reingest(&apg_root, &path, "foo", &records).unwrap();

        // Phase completion is blocked by the PHASE-scope feedback but NOT the
        // structural (Plan-scope) feedback — the milestone routes by scope.
        // So: resolve the phase feedback, leave the structural open.
        let mut recs = specs::read_jsonl(&specs::plan_jsonl_path(&apg_root, "foo")).unwrap();
        for r in &mut recs {
            if let Record::Feedback { fqn, status, .. } = r
                && fqn == "foo/feedback-phase"
            {
                *status = "resolved".to_string();
            }
        }
        artifacts::write_jsonl_and_reingest(&apg_root, &path, "foo", &recs).unwrap();
        assert!(
            plan_complete_at(&apg_root, "foo", 1).is_ok(),
            "structural (Plan-scope) feedback must not block the phase milestone"
        );

        // Apply is blocked by the STRUCTURAL feedback — every scope must be
        // green at the coherence gate.
        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        assert!(
            err.to_string().contains("unresolved review feedback"),
            "{err}"
        );
        assert!(err.to_string().contains("foo/feedback-structural"), "{err}");

        testutil::remove(&repo);
    }

    /// The coherence gate spans every feedback scope under
    /// `feedback-follows-its-target`, in four arms:
    ///
    /// 1. An open Feedback in a project's tier mirror (here a durable-node
    ///    review in `.trans/requirements/foo.jsonl`) blocks verify and is
    ///    named; a reviewer's resolution clears the gate.
    /// 2. The milestone-only `plan complete` stays phase-scoped — it reads only
    ///    the plan store, so feedback outside its phase/tasks does not gate it.
    /// 3. A forced plan-family cascade deletes the Feedback reviewing the
    ///    removed target together with its `Reviews` edge — the item does not
    ///    survive its target — so verify passes with none outstanding.
    /// 4. A retained item the law does not police (the crash window: an open or
    ///    actioned Feedback whose reviewed target the store no longer holds)
    ///    still blocks verify, named by FQN, until a reviewer resolves it.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_verify_gates_feedback_in_tier_mirrors() {
        let (apg_root, repo, _wt) = fixture("verify-tiers");

        // Plan store: a plan, a completed phase/task, and a realized planned
        // node so verify has no blocker of its own.
        let path = specs::plan_jsonl_path(&apg_root, "foo");
        let records = vec![
            Record::Plan {
                fqn: "foo/plan".to_string(),
                title: "P".to_string(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T".to_string(),
                status: "done".to_string(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Store".to_string(),
                kind: "struct".to_string(),
                name: "Store".to_string(),
                parent: String::new(),
            },
            Record::Contains {
                from: "foo/plan".to_string(),
                to: "foo/plan.phase-01".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];
        artifacts::write_jsonl_and_reingest(&apg_root, &path, "foo", &records).unwrap();

        // A durable-node review lands in the requirements tier mirror — NOT the
        // plan store, so the old plan-store-only check never saw it.
        let mirror =
            specs::transient_feedback_path(&apg_root, "foo", apg::layers::Layer::Requirements);
        let feedback = vec![
            Record::Feedback {
                fqn: "foo/feedback-durable".to_string(),
                body: "durable issue".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-durable".to_string(),
                to: "requirements.requirement.timer".to_string(),
            },
        ];
        artifacts::write_jsonl_and_reingest(&apg_root, &mirror, "foo", &feedback).unwrap();

        // `plan complete` is phase-scoped: feedback outside the phase/its tasks
        // does not gate the milestone.
        assert!(
            plan_complete_at(&apg_root, "foo", 1).is_ok(),
            "phase milestone must ignore feedback outside its scope"
        );

        // The coherence gate DOES see it: verify refuses, naming the FQN.
        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        assert!(
            err.to_string().contains("unresolved review feedback"),
            "{err}"
        );
        assert!(err.to_string().contains("foo/feedback-durable"), "{err}");

        // Resolve it → verify passes.
        let resolved: Vec<Record> = feedback
            .iter()
            .map(|r| match r {
                Record::Feedback {
                    fqn,
                    body,
                    disposition,
                    ..
                } => Record::Feedback {
                    fqn: fqn.clone(),
                    body: body.clone(),
                    status: "resolved".to_string(),
                    disposition: disposition.clone(),
                },
                other => other.clone(),
            })
            .collect();
        artifacts::write_jsonl_and_reingest(&apg_root, &mirror, "foo", &resolved).unwrap();
        assert!(
            plan_verify_at(&apg_root, "foo").is_ok(),
            "verify must pass once every tier-mirror Feedback is resolved"
        );

        // A plan-family review item dies with its target: the forced task
        // cascade removes the reviewed task, the Feedback that reviewed it and
        // that Feedback's Reviews edge — nothing is retained to keep blocking.
        let mut recs = specs::read_jsonl(&path).unwrap();
        recs.push(Record::Feedback {
            fqn: "foo/feedback-orphan".to_string(),
            body: "plan issue".to_string(),
            status: "open".to_string(),
            disposition: String::new(),
        });
        recs.push(Record::Reviews {
            from: "foo/feedback-orphan".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
        });
        artifacts::write_jsonl_and_reingest(&apg_root, &path, "foo", &recs).unwrap();

        plan_rm_task_at(&apg_root, "foo", 1, 1, true).unwrap();
        let recs = specs::read_jsonl(&path).unwrap();
        assert!(
            !recs.iter().any(|r| matches!(r, Record::Task { .. })),
            "the reviewed task must be gone"
        );
        assert!(
            !recs.iter().any(|r| matches!(
                r,
                Record::Feedback { fqn, .. } if fqn == "foo/feedback-orphan"
            )),
            "the feedback must be deleted with its target, never retained"
        );
        assert!(
            !recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, .. } if from == "foo/feedback-orphan"
            )),
            "the deleted feedback's Reviews edge must be gone too"
        );
        assert!(
            plan_verify_at(&apg_root, "foo").is_ok(),
            "verify must pass once the cascade left no feedback outstanding"
        );

        // The crash window is the one retained case the law does not police: an
        // item whose reviewed target the store does not hold (here a task the
        // store never held) still blocks verify while open or actioned, named by
        // FQN, and clears only when a reviewer resolves it.
        let mut recs = specs::read_jsonl(&path).unwrap();
        recs.push(Record::Feedback {
            fqn: "foo/feedback-kept".to_string(),
            body: "crash-window issue".to_string(),
            status: "open".to_string(),
            disposition: String::new(),
        });
        recs.push(Record::Reviews {
            from: "foo/feedback-kept".to_string(),
            to: "foo/plan.phase-01.task-9".to_string(),
        });
        artifacts::write_jsonl_and_reingest(&apg_root, &path, "foo", &recs).unwrap();

        for status in ["open", "actioned"] {
            apg::review_cmd::set_feedback_at(&apg_root, "foo/feedback-kept", "foo", status, None)
                .unwrap();
            let err = plan_verify_at(&apg_root, "foo").unwrap_err();
            assert!(
                err.to_string().contains("unresolved review feedback"),
                "{err}"
            );
            assert!(err.to_string().contains("foo/feedback-kept"), "{err}");
        }

        apg::review_cmd::set_feedback_at(&apg_root, "foo/feedback-kept", "foo", "resolved", None)
            .unwrap();
        assert!(
            plan_verify_at(&apg_root, "foo").is_ok(),
            "verify must pass once the retained item is resolved"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_init_works_and_warns_without_spec_jsonl() {
        // The legacy spec-exists gate is gone: no `apg/specs/<project>.jsonl`
        // (and no requirement node files yet) still allows init — the empty
        // spec is surfaced by the caller, never a blocker. With a requirement
        // in the layers store the gate resolves green.
        let (apg_root, repo, _wt) = fixture("init-no-spec");

        // No requirements yet: init works and reports the warning condition.
        let has = plan_init_at(&apg_root, "foo", "Plan Foo", "S").unwrap();
        assert!(!has, "no requirement node files -> the warning path");
        assert!(
            specs::plan_jsonl_path(&apg_root, "foo").exists(),
            "init must create the plan store even without requirements"
        );
        let recs = specs::read_jsonl(&specs::plan_jsonl_path(&apg_root, "foo")).unwrap();
        assert!(
            recs.iter()
                .any(|r| matches!(r, Record::Plan { fqn, .. } if fqn == "foo/plan")),
            "the Plan record must land in .trans/plans"
        );
        // The legacy spec store is never created or referenced.
        assert!(
            !apg_root.join("specs").exists(),
            "apg/specs must never be written"
        );

        // A requirement node file in the layers store satisfies the gate —
        // under a second project context (init is a per-branch act).
        let wt2 = repo.start_project("bar");
        let bar_apg = wt2.join(specs::LAYOUT);
        layers::write_node(
            &bar_apg,
            &layers::NodeFile {
                body: "x".to_string(),
                ..nf("requirements", "requirement", "timer", &[])
            },
        )
        .unwrap();
        let has = plan_init_at(&bar_apg, "bar", "Plan Bar", "S2").unwrap();
        assert!(
            has,
            "a requirement node file must satisfy the spec-exists gate"
        );
        assert!(specs::plan_jsonl_path(&bar_apg, "bar").exists());
        assert!(
            !bar_apg.join("specs").exists(),
            "apg/specs must never be written"
        );

        testutil::remove(&repo);
    }

    /// E2e (real plan store/git/process): `apg plan add <project>` refuses only
    /// on an existing Plan record — a store left holding feedback alone (the
    /// shape a target removal leaves behind) accepts the new Plan and keeps
    /// every transient item, while a store already holding a Plan still refuses
    /// naming update/rm and leaves the store byte-identical.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/git/process); run via cargo test-e2e"]
    fn plan_add_refuses_only_on_a_plan_record_and_preserves_feedback() {
        let (apg_root, repo, wt) = plan_store_fixture("add-plan-record");
        let path = specs::plan_jsonl_path(&apg_root, "foo");

        // Arm 1 — a feedback-only store is not a plan: one open Feedback plus
        // its Reviews edge to a plan-family FQN the store does not hold.
        specs::write_jsonl(
            &path,
            &[
                Record::Feedback {
                    fqn: "foo/feedback-1".into(),
                    body: "retained".into(),
                    status: "open".into(),
                    disposition: String::new(),
                },
                Record::Reviews {
                    from: "foo/feedback-1".into(),
                    to: "foo/plan.phase-01.task-1".into(),
                },
            ],
        )
        .unwrap();

        let added = testutil::spawn_apg(
            &["plan", "add", "foo", "--title", "P", "--strategy", "S"],
            &wt,
        );
        assert!(
            added.status.success(),
            "a feedback-only store must accept plan add: {}",
            String::from_utf8_lossy(&added.stderr)
        );

        let records = specs::read_jsonl(&path).unwrap();
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::Plan { fqn, title, strategy }
                    if fqn == "foo/plan" && title == "P" && strategy == "S"
            )),
            "the new Plan record must land in the store: {records:?}"
        );
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::Feedback { fqn, body, status, disposition }
                    if fqn == "foo/feedback-1"
                        && body == "retained"
                        && status == "open"
                        && disposition.is_empty()
            )),
            "the seeded Feedback must survive the add: {records:?}"
        );
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-1" && to == "foo/plan.phase-01.task-1"
            )),
            "the seeded Reviews edge must survive the store write: {records:?}"
        );

        // Arm 2 — the store now holds a Plan, so a second add refuses, naming
        // the existing plan with its update/rm fixes, and touches nothing.
        let before = std::fs::read(&path).unwrap();
        let refused = testutil::spawn_apg(
            &["plan", "add", "foo", "--title", "P2", "--strategy", "S2"],
            &wt,
        );
        assert!(
            !refused.status.success(),
            "a store already holding a Plan must refuse: {}",
            String::from_utf8_lossy(&refused.stdout)
        );
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(stderr.contains("already exists"), "{stderr}");
        assert!(stderr.contains("apg plan update foo"), "{stderr}");
        assert!(stderr.contains("apg plan rm foo"), "{stderr}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "a refused add must leave the plan store byte-identical"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_mutations_never_commit() {
        // Transience (SPEC §4.2/§5): plan mutations write the gitignored
        // `.trans/plans/` store and NEVER auto-commit — the branch HEAD does
        // not move and the tree stays clean through add/done/note mutations.
        let (apg_root, repo, _wt) = fixture("never-commit");
        let _path = write_plan(&apg_root);
        let head_before = repo.head_sha();

        // plan add (a phase), plan done (assertion), plan note — three
        // mutations through the central funnel.
        let mut records = specs::read_jsonl(&specs::plan_jsonl_path(&apg_root, "foo")).unwrap();
        let plan_fqn = "foo/plan".to_string();
        plan_add_phase_at(
            &apg_root,
            "foo",
            &mut records,
            &plan_fqn,
            2,
            "P2",
            "D2",
            &[],
            &[],
        )
        .unwrap();
        write_through(&apg_root, "foo", &records).unwrap();
        plan_done_at(&apg_root, "foo", "foo/plan.phase-01.task-1").unwrap();
        plan_note_at(
            &apg_root,
            "foo",
            "foo/plan.phase-01.task-1",
            "concern noted",
            "note",
        )
        .unwrap();

        // The plan state landed in the transient store...
        let recs = specs::read_jsonl(&specs::plan_jsonl_path(&apg_root, "foo")).unwrap();
        assert!(recs.iter().any(|r| matches!(
            r,
            Record::PlanPhase { fqn, .. } if fqn == "foo/plan.phase-02"
        )));
        assert!(recs.iter().any(|r| matches!(
            r,
            Record::Note { fqn, .. } if fqn == "foo/plan.note-1"
        )));
        // ...and nothing was committed: `.trans` is gitignored and transient.
        assert_eq!(
            repo.head_sha(),
            head_before,
            "plan mutations must never auto-commit"
        );
        assert!(
            repo.is_clean(),
            "the tree must stay clean — plan files are gitignored"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_remaining_mutation_paths_never_commit() {
        // Transience surface completion (SPEC §4.2/§5):
        // `plan_mutations_never_commit` covers add-phase/done/note; this
        // closes the rest of the mutation surface: init, task add (an
        // accepted creates through the write-through funnel, and a refused
        // modifies leaving the on-disk store byte-identical), planned-node
        // declaration, phase update (the retired link's successor), complete
        // (the durable milestone), and undone.
        // Every mutation writes only the gitignored `.trans/plans/` store:
        // the project branch HEAD (where an auto-commit would land), the main
        // HEAD, and the tree all stay untouched.
        let (apg_root, repo, wt) = fixture("never-commit-rest");
        let head_before = repo.head_sha();
        let branch_head_before = wt_head(&wt);

        // init writes the Plan record into the transient store.
        let has = plan_init_at(&apg_root, "foo", "P", "S").unwrap();
        assert!(!has, "no requirement node files -> the warning path");
        let plan_path = specs::plan_jsonl_path(&apg_root, "foo");

        // A phase add through the write-through funnel.
        let mut records = specs::read_jsonl(&plan_path).unwrap();
        plan_add_phase_at(
            &apg_root,
            "foo",
            &mut records,
            "foo/plan",
            1,
            "P1",
            "D1",
            &[],
            &[],
        )
        .unwrap();
        write_through(&apg_root, "foo", &records).unwrap();

        // A refused modifies (unresolvable FQN) leaves the on-disk store
        // byte-identical — no partial Task record, no write, no commit.
        let before_file = std::fs::read_to_string(&plan_path).unwrap();
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            None,
            &[task_op("struct", "modifies", "github.com/x/y.Nope", "")],
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("does not resolve in the scanned graph"),
            "{err}"
        );
        assert_eq!(
            std::fs::read_to_string(&plan_path).unwrap(),
            before_file,
            "a refused task add must not touch the plan store"
        );

        // An accepted creates against an unplanned FQN lands through the
        // funnel, verb + target on the task record. The planned-node
        // declaration (the `plan add planned` write) goes in the SAME write so
        // the creates target is never briefly dangling.
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            None,
            &[task_op("struct", "creates", "github.com/x/y.Gateway", "")],
        )
        .unwrap();
        records.push(Record::PlannedNode {
            fqn: "github.com/x/y.Gateway".to_string(),
            kind: "struct".to_string(),
            name: "Gateway".to_string(),
            parent: String::new(),
        });
        write_through(&apg_root, "foo", &records).unwrap();

        // update phase (an in-place write-through — the retired link's
        // successor), then done → complete (the durable milestone) → undone.
        plan_update_phase_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            Some("P1b"),
            None,
            None,
            None,
        )
        .unwrap();
        write_through(&apg_root, "foo", &records).unwrap();
        plan_done_at(&apg_root, "foo", "foo/plan.phase-01.task-1").unwrap();
        plan_complete_at(&apg_root, "foo", 1).unwrap();
        plan_undone_at(&apg_root, "foo", "foo/plan.phase-01.task-1").unwrap();

        // The state landed in the transient store: the milestone, the task
        // (undone) with its verb + target, and the planned node.
        let recs = specs::read_jsonl(&plan_path).unwrap();
        assert!(recs.iter().any(|r| matches!(
            r,
            Record::PlanPhase { fqn, status, .. }
                if fqn == "foo/plan.phase-01" && status == "done"
        )));
        assert!(recs.iter().any(|r| matches!(
            r,
            Record::Task { fqn, status, .. }
                if fqn == "foo/plan.phase-01.task-1"
                    && status == "pending"
        )));
        assert!(recs.iter().any(|r| matches!(
            r,
            Record::PlannedNode { fqn, .. } if fqn == "github.com/x/y.Gateway"
        )));

        // ...and nothing was committed: `.trans` is gitignored and transient.
        assert_eq!(
            wt_head(&wt),
            branch_head_before,
            "plan mutations must never auto-commit on the project branch"
        );
        assert_eq!(
            repo.head_sha(),
            head_before,
            "plan mutations must never move the main HEAD either"
        );
        assert!(
            repo.is_clean(),
            "the tree must stay clean — plan files are gitignored"
        );

        testutil::remove(&repo);
    }

    /// Unit: `plan_update_at` MERGEs title/strategy independently and preserves
    /// every phase/task/planned record and every plan edge
    /// (`Contains`/`Gates`/`Satisfies`/`Reviews`); an absent plan is refused.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_update_at_merges_and_preserves_every_record_and_edge() {
        let (apg_root, repo, _wt) = fixture("plan-update-merge");
        let path = specs::plan_jsonl_path(&apg_root, "foo");
        let records = vec![
            Record::Plan {
                fqn: "foo/plan".to_string(),
                title: "P".to_string(),
                strategy: "S0".to_string(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
            },
            Record::Contains {
                from: "foo/plan".to_string(),
                to: "foo/plan.phase-01".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T".to_string(),

                status: "pending".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Gateway".to_string(),
                kind: "struct".to_string(),
                name: "Gateway".to_string(),
                parent: String::new(),
            },
            Record::Satisfies {
                from: "foo/plan.phase-01".to_string(),
                to: "requirements.requirement.r1".to_string(),
            },
            Record::Gates {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-00".to_string(),
            },
            Record::Reviews {
                from: "foo/feedback-1".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
            },
            Record::Feedback {
                fqn: "foo/feedback-1".to_string(),
                body: "b".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
        ];
        artifacts::write_jsonl_and_reingest(&apg_root, &path, "foo", &records).unwrap();

        // Every non-Plan record, serialized — must be byte-identical before
        // and after each update (phase/task/planned records + all plan edges).
        let others = |recs: &[Record]| -> Vec<String> {
            recs.iter()
                .filter(|r| !matches!(r, Record::Plan { .. }))
                .map(|r| serde_json::to_string(r).unwrap())
                .collect()
        };
        let others_before = others(&records);

        // `--title` alone: strategy unchanged.
        plan_update_at(&apg_root, "foo", Some("New"), None).unwrap();
        assert_eq!(
            plan_fields(&apg_root),
            ("New".to_string(), "S0".to_string())
        );
        assert_eq!(
            others(&specs::read_jsonl(&path).unwrap()),
            others_before,
            "a title-only update must preserve every record and edge"
        );

        // `--strategy` alone: title unchanged.
        plan_update_at(&apg_root, "foo", None, Some("S2")).unwrap();
        assert_eq!(
            plan_fields(&apg_root),
            ("New".to_string(), "S2".to_string())
        );
        assert_eq!(
            others(&specs::read_jsonl(&path).unwrap()),
            others_before,
            "a strategy-only update must preserve every record and edge"
        );

        // Both flags merge together.
        plan_update_at(&apg_root, "foo", Some("T3"), Some("S3")).unwrap();
        assert_eq!(plan_fields(&apg_root), ("T3".to_string(), "S3".to_string()));

        // An absent plan is refused, naming `apg plan add`.
        let err = plan_update_at(&apg_root, "ghost", Some("X"), None).unwrap_err();
        assert!(err.to_string().contains("apg plan add ghost"), "{err}");

        testutil::remove(&repo);
    }

    /// Int (fixture repo/branch DB): the plan-record CLI surface — `apg plan
    /// add <project>` creates and refuses an existing plan; `apg plan update`
    /// MERGEs title/strategy independently and refuses an absent plan; the
    /// retired `apg plan init` is an unknown subcommand.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_add_update_cli_and_init_retirement() {
        let (apg_root, repo, wt) = fixture("plan-add-update-cli");

        // `apg plan init` is retired at dispatch: an unknown subcommand. The
        // match fails before any root resolution, so no cwd is needed.
        let err = cmd_plan(&["init".to_string(), "foo".to_string()]).unwrap_err();
        assert!(
            err.to_string()
                .contains("unknown apg plan subcommand: init"),
            "{err}"
        );

        // `apg plan add <project>` (no second positional) creates the plan.
        with_cwd(&wt, || {
            cmd_plan(&[
                "add".to_string(),
                "foo".to_string(),
                "--title".to_string(),
                "T1".to_string(),
                "--strategy".to_string(),
                "S1".to_string(),
            ])
        })
        .unwrap();
        assert_eq!(plan_fields(&apg_root), ("T1".to_string(), "S1".to_string()));

        // `apg plan add <project>` refuses when the plan already exists.
        let err = with_cwd(&wt, || {
            cmd_plan(&["add".to_string(), "foo".to_string()]).unwrap_err()
        });
        assert!(err.to_string().contains("already exists"), "{err}");

        // `apg plan update`: `--title` alone preserves strategy.
        with_cwd(&wt, || {
            cmd_plan(&[
                "update".to_string(),
                "foo".to_string(),
                "--title".to_string(),
                "T2".to_string(),
            ])
        })
        .unwrap();
        assert_eq!(plan_fields(&apg_root), ("T2".to_string(), "S1".to_string()));

        // `--strategy` alone preserves title.
        with_cwd(&wt, || {
            cmd_plan(&[
                "update".to_string(),
                "foo".to_string(),
                "--strategy".to_string(),
                "S2".to_string(),
            ])
        })
        .unwrap();
        assert_eq!(plan_fields(&apg_root), ("T2".to_string(), "S2".to_string()));

        // Updating an absent plan is refused, naming `apg plan add`.
        let err = with_cwd(&wt, || {
            cmd_plan(&[
                "update".to_string(),
                "ghost".to_string(),
                "--title".to_string(),
                "X".to_string(),
            ])
            .unwrap_err()
        });
        assert!(err.to_string().contains("apg plan add ghost"), "{err}");

        testutil::remove(&repo);
    }

    /// Unit: every plan/phase/task/planned rm refuses while the entity still
    /// has a dependent (plan-with-phases, phase-with-tasks, `done` or
    /// feedback-bearing task, creates-targeted planned node), naming the
    /// dependent plus the `--force` escape; a non-existent entity is a hard
    /// error; every refusal leaves the on-disk JSONL byte-identical.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_rm_refusals_name_dependents_and_leave_the_store_intact() {
        let (apg_root, repo, _wt) = fixture("rm-refusal");
        let path = specs::plan_jsonl_path(&apg_root, "foo");
        let records = vec![
            Record::Plan {
                fqn: "foo/plan".to_string(),
                title: "P".to_string(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
            },
            Record::Contains {
                from: "foo/plan".to_string(),
                to: "foo/plan.phase-01".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T".to_string(),

                status: "pending".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::ModuleCreate {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "github.com/x/y.Gateway".to_string(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Gateway".to_string(),
                kind: "module".to_string(),
                name: "Gateway".to_string(),
                parent: "github.com/x/y".to_string(),
            },
            Record::Contains {
                from: "github.com/x/y".to_string(),
                to: "github.com/x/y.Gateway".to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];
        artifacts::write_jsonl_and_reingest(&apg_root, &path, "foo", &records).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();

        // A plan with a phase refuses, naming the phase + --force.
        let err = plan_rm_at(&apg_root, "foo", false).unwrap_err().to_string();
        assert!(err.contains("foo/plan.phase-01"), "{err}");
        assert!(err.contains("--force"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

        // A phase with a task refuses, naming the task + --force.
        let err = plan_rm_phase_at(&apg_root, "foo", 1, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("foo/plan.phase-01.task-1"), "{err}");
        assert!(err.contains("--force"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

        // A done task refuses, naming the status + --force.
        plan_done_at(&apg_root, "foo", "foo/plan.phase-01.task-1").unwrap();
        let before_done = std::fs::read_to_string(&path).unwrap();
        let err = plan_rm_task_at(&apg_root, "foo", 1, 1, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("done"), "{err}");
        assert!(err.contains("--force"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before_done);

        // A pending task with incident feedback refuses, naming the feedback.
        plan_undone_at(&apg_root, "foo", "foo/plan.phase-01.task-1").unwrap();
        let mut recs = specs::read_jsonl(&path).unwrap();
        recs.push(Record::Feedback {
            fqn: "foo/feedback-1".to_string(),
            body: "b".to_string(),
            status: "open".to_string(),
            disposition: String::new(),
        });
        recs.push(Record::Reviews {
            from: "foo/feedback-1".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
        });
        artifacts::write_jsonl_and_reingest(&apg_root, &path, "foo", &recs).unwrap();
        let before_fb = std::fs::read_to_string(&path).unwrap();
        let err = plan_rm_task_at(&apg_root, "foo", 1, 1, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("foo/feedback-1"), "{err}");
        assert!(err.contains("--force"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before_fb);

        // A creates-targeted planned node refuses, naming the task + --force.
        let err = plan_rm_planned_at(&apg_root, "foo", "github.com/x/y.Gateway", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("foo/plan.phase-01.task-1"), "{err}");
        assert!(err.contains("--force"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before_fb);

        // Non-existent entities are hard errors, never a silent no-op.
        assert!(plan_rm_at(&apg_root, "ghost", true).is_err());
        assert!(plan_rm_phase_at(&apg_root, "foo", 9, false).is_err());
        assert!(plan_rm_task_at(&apg_root, "foo", 1, 9, false).is_err());
        assert!(plan_rm_planned_at(&apg_root, "foo", "github.com/x/y.Nope", false).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before_fb);

        testutil::remove(&repo);
    }

    /// Unit: cascade removals leave no orphan records — no task without its
    /// phase, no edge to a removed plan/phase/task/planned record or Note.
    /// Feedback follows its target: a cascade deletes every `Feedback` whose
    /// `Reviews` target it removes, together with that edge — in the plan store
    /// and in the tier mirrors (a planned node's reviewer lives in
    /// `.trans/implementation/`) — and each rm arm prints the removed count. A
    /// phase whose only dependents are Feedback/Note is removable WITHOUT
    /// `--force` (its orphaned Note is garbage-collected too). A plan `--force`
    /// cascade removes every plan-family record and its feedback, emptying the
    /// store so its file is deleted.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_rm_cascades_leave_no_orphan_records() {
        let (apg_root, repo, wt) = fixture("rm-cascade");
        let path = specs::plan_jsonl_path(&apg_root, "foo");
        let records = vec![
            Record::Plan {
                fqn: "foo/plan".to_string(),
                title: "P".to_string(),
                strategy: String::new(),
            },
            // Plan-level (structural) feedback: its Reviews target is removed
            // only by the plan rm.
            Record::Feedback {
                fqn: "foo/feedback-plan".to_string(),
                body: "structural".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-plan".to_string(),
                to: "foo/plan".to_string(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".to_string(),
                number: 2,
                title: "P2".to_string(),
                deliverable: "D2".to_string(),
                status: "pending".to_string(),
            },
            Record::Contains {
                from: "foo/plan".to_string(),
                to: "foo/plan.phase-01".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::Contains {
                from: "foo/plan".to_string(),
                to: "foo/plan.phase-02".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::Gates {
                from: "foo/plan.phase-02".to_string(),
                to: "foo/plan.phase-01".to_string(),
            },
            Record::Satisfies {
                from: "foo/plan.phase-01".to_string(),
                to: "requirements.requirement.r1".to_string(),
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T".to_string(),

                status: "pending".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::ModuleCreate {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "github.com/x/y.Gateway".to_string(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Gateway".to_string(),
                kind: "module".to_string(),
                name: "Gateway".to_string(),
                parent: "github.com/x/y".to_string(),
            },
            Record::Contains {
                from: "github.com/x/y".to_string(),
                to: "github.com/x/y.Gateway".to_string(),
                properties: layers::NodeProperties::default(),
            },
            // Task-level feedback: dies with the task cascade.
            Record::Feedback {
                fqn: "foo/feedback-task".to_string(),
                body: "task issue".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-task".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
            },
            // Phase-level feedback dies with the phase; the task note GC's when
            // its phase Details edge goes.
            Record::Feedback {
                fqn: "foo/feedback-1".to_string(),
                body: "phase issue".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-1".to_string(),
                to: "foo/plan.phase-01".to_string(),
            },
            Record::Note {
                fqn: "foo/plan.note-1".to_string(),
                body: "note".to_string(),
                kind: "note".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::Details {
                from: "foo/plan.note-1".to_string(),
                to: "foo/plan.phase-01".to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];
        artifacts::write_jsonl_and_reingest(&apg_root, &path, "foo", &records).unwrap();

        // A planned node's reviewer lands in the implementation tier mirror, not
        // the plan store: the planned-node cascade must sweep it there too.
        let mirror_path =
            specs::transient_feedback_path(&apg_root, "foo", layers::Layer::Implementation);
        let mirror_feedback = vec![
            Record::Feedback {
                fqn: "foo/feedback-mirror".to_string(),
                body: "planned-node issue".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-mirror".to_string(),
                to: "github.com/x/y.Gateway".to_string(),
            },
        ];
        artifacts::write_jsonl_and_reingest(&apg_root, &mirror_path, "foo", &mirror_feedback)
            .unwrap();

        // Every rm arm reports how many feedback records its cascade deleted.
        let rm = |args: &[&str]| -> String {
            let out = testutil::spawn_apg(args, &wt);
            assert!(
                out.status.success(),
                "apg {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8(out.stdout).expect("utf-8 plan rm output");
            assert!(
                stdout.lines().any(
                    |l| l.trim() == "Deleted 1 feedback record(s) reviewing removed plan nodes"
                ),
                "expected the deleted-feedback count on stdout, got: {stdout}"
            );
            stdout
        };

        // The creates-targeted planned node refuses without --force; --force
        // removes it plus its parent Contains edge, and deletes the
        // implementation-tier feedback reviewing it with that Reviews edge.
        assert!(plan_rm_planned_at(&apg_root, "foo", "github.com/x/y.Gateway", false).is_err());
        rm(&[
            "plan",
            "rm",
            "foo",
            "planned",
            "github.com/x/y.Gateway",
            "--force",
        ]);
        let recs = specs::read_jsonl(&path).unwrap();
        assert!(!recs.iter().any(
            |r| matches!(r, Record::PlannedNode { fqn, .. } if fqn == "github.com/x/y.Gateway")
        ));
        assert!(
            !recs.iter().any(
                |r| matches!(r, Record::Contains { to, .. } if to == "github.com/x/y.Gateway")
            )
        );
        assert_no_orphans(&recs);
        let mirror = specs::read_jsonl(&mirror_path).unwrap();
        assert!(
            !mirror
                .iter()
                .any(|r| matches!(r, Record::Feedback { fqn, .. } if fqn == "foo/feedback-mirror")),
            "tier-mirror feedback dies with its removed planned target"
        );
        assert!(
            !mirror.iter().any(
                |r| matches!(r, Record::Reviews { from, .. } if from == "foo/feedback-mirror")
            ),
            "the tier-mirror Reviews edge goes with its feedback"
        );
        assert_no_orphans(&mirror);

        // The feedback-bearing task refuses without --force; --force removes the
        // task and its phase Contains edge, and deletes its Feedback with that
        // Reviews edge.
        assert!(plan_rm_task_at(&apg_root, "foo", 1, 1, false).is_err());
        rm(&["plan", "rm", "foo", "task", "1", "1", "--force"]);
        let recs = specs::read_jsonl(&path).unwrap();
        assert!(
            !recs.iter().any(|r| matches!(r, Record::Task { .. })),
            "no task may survive its phase's task cascade"
        );
        assert!(
            !recs
                .iter()
                .any(|r| matches!(r, Record::Feedback { fqn, .. } if fqn == "foo/feedback-task")),
            "the task's feedback dies with its removed target"
        );
        assert!(
            !recs
                .iter()
                .any(|r| matches!(r, Record::Reviews { from, .. } if from == "foo/feedback-task")),
            "the removed feedback's Reviews edge goes with it"
        );
        assert_no_orphans(&recs);

        // A phase whose only dependents are Feedback/Note is removable WITHOUT
        // --force: its incident edges go with it, the Feedback dies with its
        // Reviews edge, and the orphaned Note is GC'd.
        rm(&["plan", "rm", "foo", "phase", "1"]);
        let recs = specs::read_jsonl(&path).unwrap();
        assert!(
            !recs
                .iter()
                .any(|r| matches!(r, Record::PlanPhase { fqn, .. } if fqn == "foo/plan.phase-01"))
        );
        assert!(
            !recs
                .iter()
                .any(|r| matches!(r, Record::Feedback { fqn, .. } if fqn == "foo/feedback-1")),
            "the phase's feedback dies with its removed target"
        );
        assert!(
            !recs
                .iter()
                .any(|r| matches!(r, Record::Reviews { from, .. } if from == "foo/feedback-1")),
            "the removed feedback's Reviews edge goes with it"
        );
        assert!(
            !recs
                .iter()
                .any(|r| matches!(r, Record::Note { fqn, .. } if fqn == "foo/plan.note-1")),
            "an orphaned Note is garbage-collected"
        );
        assert!(
            !recs
                .iter()
                .any(|r| matches!(r, Record::Gates { from, .. } if from == "foo/plan.phase-02")),
            "the phase-02 gate on the removed phase must go too"
        );
        assert_no_orphans(&recs);

        // The plan still carries phase-02, so a plain plan rm refuses...
        assert!(plan_rm_at(&apg_root, "foo", false).is_err());

        // ...and a plan --force cascade removes every plan-family record and the
        // plan-level feedback reviewing it, emptying the store — persist_rm then
        // deletes the file.
        rm(&["plan", "rm", "foo", "--force"]);
        assert!(
            !path.exists(),
            "an emptied plan store must be deleted, not left as an empty file"
        );

        testutil::remove(&repo);
    }

    /// Unit: an error mid-cascade leaves the original plan file exactly as it
    /// was — the whole-record rewrite is atomic, never a half-deleted plan.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_rm_error_mid_cascade_leaves_the_store_untouched() {
        let (apg_root, repo, _wt) = fixture("rm-atomic");
        let path = write_plan(&apg_root);
        let before = std::fs::read(&path).unwrap();

        // Force the single write-through to fail: record a scan_meta that does
        // not match the live git state, so the stale gate refuses the re-ingest
        // after the whole cascade has been computed in memory.
        testutil::write_scan_meta(
            &apg_root,
            Some("0000000000000000000000000000000000000000"),
            true,
            "2026-09-07T00:00:00Z",
        );

        let err = plan_rm_at(&apg_root, "foo", true).unwrap_err();
        assert!(err.to_string().contains("stale"), "{err}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "a mid-cascade failure must leave the plan store byte-identical"
        );

        testutil::remove(&repo);
    }

    /// Int (fixture repo/branch DB): the `apg plan rm` CLI surface — a
    /// dependent-bearing plan/phase refuses (non-zero, naming the dependent
    /// plus the `--force` escape), the same rm with `--force` cascades, an
    /// absent entity is a hard error, and `rm plan --force` deletes the JSONL
    /// so a following `apg plan add` recreates it (rm→add round-trip).
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_rm_cli_refusal_force_and_rm_add_roundtrip() {
        let (apg_root, repo, wt) = plan_store_fixture("rm-cli");
        let path = write_plan(&apg_root);

        // One cwd hold for the whole surface: `cmd_plan` resolves `apg/` by
        // walking up from cwd, so the DB-free path fits every command under
        // a single `CWD_LOCK` acquisition instead of one per command.
        with_cwd(&wt, || {
            // A plan with a phase refuses, naming the phase + --force.
            let err = cmd_plan(&["rm".to_string(), "foo".to_string()]).unwrap_err();
            assert!(err.to_string().contains("foo/plan.phase-01"), "{err}");
            assert!(err.to_string().contains("--force"), "{err}");
            assert!(path.exists());

            // A phase with a task refuses, naming the task + --force.
            let err = cmd_plan(&[
                "rm".to_string(),
                "foo".to_string(),
                "phase".to_string(),
                "1".to_string(),
            ])
            .unwrap_err();
            assert!(
                err.to_string().contains("foo/plan.phase-01.task-1"),
                "{err}"
            );
            assert!(err.to_string().contains("--force"), "{err}");

            // A done task refuses without --force, cascades with it.
            plan_done_at(&apg_root, "foo", "foo/plan.phase-01.task-1").unwrap();
            let err = cmd_plan(&[
                "rm".to_string(),
                "foo".to_string(),
                "task".to_string(),
                "1".to_string(),
                "1".to_string(),
            ])
            .unwrap_err();
            assert!(err.to_string().contains("done"), "{err}");
            cmd_plan(&[
                "rm".to_string(),
                "foo".to_string(),
                "task".to_string(),
                "1".to_string(),
                "1".to_string(),
                "--force".to_string(),
            ])
            .unwrap();
            let recs = specs::read_jsonl(&path).unwrap();
            assert!(!recs.iter().any(|r| matches!(r, Record::Task { .. })));

            // A phase with no tasks removes without --force.
            cmd_plan(&[
                "rm".to_string(),
                "foo".to_string(),
                "phase".to_string(),
                "1".to_string(),
            ])
            .unwrap();
            assert!(
                !specs::read_jsonl(&path)
                    .unwrap()
                    .iter()
                    .any(|r| matches!(r, Record::PlanPhase { .. }))
            );

            // `rm foo --force` deletes the whole plan JSONL...
            cmd_plan(&["rm".to_string(), "foo".to_string(), "--force".to_string()]).unwrap();
            assert!(
                !path.exists(),
                "a plan --force rm must delete the plan JSONL"
            );

            // ...so the following `apg plan add foo` recreates it (rm→add).
            cmd_plan(&["add".to_string(), "foo".to_string()]).unwrap();
            assert!(path.exists(), "apg plan add must recreate the removed plan");

            // A non-existent entity is a hard error.
            let err = cmd_plan(&[
                "rm".to_string(),
                "foo".to_string(),
                "phase".to_string(),
                "9".to_string(),
            ])
            .unwrap_err();
            assert!(err.to_string().contains("no phase 9"), "{err}");
            let err = cmd_plan(&["rm".to_string(), "ghost".to_string()]).unwrap_err();
            assert!(
                err.to_string().contains("no plan for project `ghost`"),
                "{err}"
            );
        });

        testutil::remove(&repo);
    }

    /// E2E, top-level dispatch: `apg plan update` preservation
    /// — a phase title/deliverable update keeps its task `Contains` edges and
    /// replaces `Satisfies`/`Gates` with set-semantics (cycle-refusing); a task
    /// update keeps `status` + incident `Reviews` and re-validates its stored
    /// assignment and operation edges; a planned update repoints the parent
    /// `Contains` edge.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn strict_plan_update_preservation_through_dispatch() {
        let (apg_root, repo, wt) = fixture("dispatch-update");
        write_requirement(&apg_root, "R1");
        write_requirement(&apg_root, "R2");
        // The untracked requirement node files dirty the tree; re-anchor the
        // recorded scan_meta so the update write-through's stale gate passes.
        testutil::write_scan_meta(
            &apg_root,
            Some(&repo.head_sha()),
            false,
            "2026-09-07T00:00:00Z",
        );
        let plan_path = specs::plan_jsonl_path(&apg_root, "foo");
        let records = vec![
            Record::Plan {
                fqn: "foo/plan".into(),
                title: "P".into(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "D1".into(),
                status: "pending".into(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".into(),
                number: 2,
                title: "P2".into(),
                deliverable: "D2".into(),
                status: "pending".into(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-03".into(),
                number: 3,
                title: "P3".into(),
                deliverable: "D3".into(),
                status: "pending".into(),
            },
            Record::Contains {
                from: "foo/plan".into(),
                to: "foo/plan.phase-01".into(),
                properties: layers::NodeProperties::default(),
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".into(),
                title: "T".into(),

                status: "done".into(),
            },
            Record::AssignedTo {
                from: "foo/plan.phase-01.task-1".into(),
                to: "agent.implementer".into(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-01.task-1".into(),
                properties: layers::NodeProperties::default(),
            },
            Record::Satisfies {
                from: "foo/plan.phase-01".into(),
                to: "requirements.requirement.R1".into(),
            },
            Record::Satisfies {
                from: "foo/plan.phase-02".into(),
                to: "requirements.requirement.R2".into(),
            },
            // phase-01's outgoing gate; phase-03 gates into phase-01.
            Record::Gates {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-02".into(),
            },
            Record::Gates {
                from: "foo/plan.phase-03".into(),
                to: "foo/plan.phase-01".into(),
            },
            Record::Reviews {
                from: "foo/feedback-1".into(),
                to: "foo/plan.phase-01.task-1".into(),
            },
            Record::Feedback {
                fqn: "foo/feedback-1".into(),
                body: "task issue".into(),
                status: "open".into(),
                disposition: String::new(),
            },
            Record::PlannedNode {
                fqn: "/todo/app.ts".into(),
                kind: "file".into(),
                name: "app.ts".into(),
                parent: "github.com/x/y".into(),
            },
            Record::Contains {
                from: "github.com/x/y".into(),
                to: "/todo/app.ts".into(),
                properties: layers::NodeProperties::default(),
            },
            Record::Reviews {
                from: "foo/feedback-2".into(),
                to: "/todo/app.ts".into(),
            },
        ];
        artifacts::write_jsonl_and_reingest(&apg_root, &plan_path, "foo", &records).unwrap();

        let task_contains = |recs: &[Record]| {
            recs.iter().any(|r| {
                matches!(
                    r,
                    Record::Contains { from, to, .. }
                        if from == "foo/plan.phase-01" && to == "foo/plan.phase-01.task-1"
                )
            })
        };

        // One cwd hold for the whole surface: `cmd_plan` resolves `apg/` by
        // walking up from cwd, so every command fits under a single
        // `CWD_LOCK` acquisition instead of one per call. The test's own work
        // is sub-second; it was the seven separate re-queues on the
        // process-wide lock that pushed it past libtest's 60s warning.
        with_cwd(&wt, || {
            // A title/deliverable-only phase update: the task Contains edge and both
            // outgoing bridge edges survive.
            cmd_plan(&av(&[
                "update",
                "foo",
                "phase",
                "1",
                "--title",
                "P1b",
                "--deliverable",
                "D1b",
            ]))
            .unwrap();
            let recs = specs::read_jsonl(&plan_path).unwrap();
            assert!(
                recs.iter().any(|r| matches!(
                    r,
                    Record::PlanPhase { fqn, title, deliverable, .. }
                        if fqn == "foo/plan.phase-01" && title == "P1b" && deliverable == "D1b"
                )),
                "phase title/deliverable updated in place"
            );
            assert!(
                task_contains(&recs),
                "task Contains survives a phase update"
            );
            assert!(recs.iter().any(|r| matches!(
                r,
                Record::Satisfies { from, to }
                    if from == "foo/plan.phase-01" && to == "requirements.requirement.R1"
            )));
            assert!(recs.iter().any(|r| matches!(
                r,
                Record::Gates { from, to }
                    if from == "foo/plan.phase-01" && to == "foo/plan.phase-02"
            )));

            // `--satisfies`/`--prereq` replace only phase-01's OWN outgoing sets; the
            // task Contains, the incoming gate, and phase-02's Satisfies survive.
            cmd_plan(&av(&[
                "update",
                "foo",
                "phase",
                "1",
                "--satisfies",
                "R2",
                "--prereq",
                "2",
            ]))
            .unwrap();
            let recs = specs::read_jsonl(&plan_path).unwrap();
            let sat: Vec<&str> = recs
                .iter()
                .filter_map(|r| match r {
                    Record::Satisfies { from, to } if from == "foo/plan.phase-01" => {
                        Some(to.as_str())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                sat,
                vec!["requirements.requirement.R2"],
                "the passed --satisfies replaces phase-01's outgoing set"
            );
            let gates: Vec<&str> = recs
                .iter()
                .filter_map(|r| match r {
                    Record::Gates { from, to } if from == "foo/plan.phase-01" => Some(to.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                gates,
                vec!["foo/plan.phase-02"],
                "the passed --prereq replaces phase-01's outgoing gate set"
            );
            assert!(recs.iter().any(|r| matches!(
                r,
                Record::Gates { from, to }
                    if from == "foo/plan.phase-03" && to == "foo/plan.phase-01"
            )));
            assert!(recs.iter().any(|r| matches!(
                r,
                Record::Satisfies { from, to }
                    if from == "foo/plan.phase-02" && to == "requirements.requirement.R2"
            )));
            assert!(task_contains(&recs));

            // A cycle-forming gate is refused before any write (phase-02 gating
            // phase-01 closes the phase-01 → phase-02 → phase-01 loop).
            let before = std::fs::read_to_string(&plan_path).unwrap();
            let err = cmd_plan(&av(&["update", "foo", "phase", "2", "--prereq", "1"])).unwrap_err();
            assert!(
                err.to_string().to_lowercase().contains("cycle")
                    || err.to_string().to_lowercase().contains("gate"),
                "{err}"
            );
            assert_eq!(std::fs::read_to_string(&plan_path).unwrap(), before);

            // A task update (title only) keeps status: done and the Reviews edge.
            cmd_plan(&av(&["update", "foo", "task", "1", "1", "--title", "T2"])).unwrap();
            let recs = specs::read_jsonl(&plan_path).unwrap();
            assert!(
                recs.iter().any(|r| matches!(
                    r,
                    Record::Task { fqn, title, status, .. }
                        if fqn == "foo/plan.phase-01.task-1" && title == "T2" && status == "done"
                )),
                "the done status survives a task update"
            );
            assert!(recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-1" && to == "foo/plan.phase-01.task-1"
            )));

            // Re-validation: a `--target` with no renames/moves operation edge and a
            // creates-over-real-code are both refused before any write.
            let before = std::fs::read_to_string(&plan_path).unwrap();
            let err = cmd_plan(&av(&[
                "update",
                "foo",
                "task",
                "1",
                "1",
                "--target",
                "github.com/x/y.Store",
            ]))
            .unwrap_err();
            assert!(!err.to_string().is_empty(), "{err}");
            let err = cmd_plan(&av(&[
                "update",
                "foo",
                "task",
                "1",
                "1",
                "--struct-create",
                "github.com/x/y.Store",
            ]))
            .unwrap_err();
            assert!(!err.to_string().is_empty(), "{err}");
            assert_eq!(std::fs::read_to_string(&plan_path).unwrap(), before);

            // A planned update repoints the parent Contains edge and preserves the
            // unrelated Reviews edge.
            cmd_plan(&av(&[
                "update",
                "foo",
                "planned",
                "/todo/app.ts",
                "--kind",
                "function",
                "--name",
                "app2.ts",
                "--parent",
                "github.com/x/y.Store",
            ]))
            .unwrap();
            let recs = specs::read_jsonl(&plan_path).unwrap();
            assert!(
            recs.iter().any(|r| matches!(
                r,
                Record::PlannedNode { fqn, kind, name, parent }
                    if fqn == "/todo/app.ts" && kind == "function" && name == "app2.ts" && parent == "github.com/x/y.Store"
            )),
            "planned node updated in place"
        );
            let contains: Vec<&str> = recs
                .iter()
                .filter_map(|r| match r {
                    Record::Contains { from, to, .. } if to == "/todo/app.ts" => {
                        Some(from.as_str())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                contains,
                vec!["github.com/x/y.Store"],
                "exactly the repointed parent Contains edge"
            );
            assert!(recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-2" && to == "/todo/app.ts"
            )));
        });

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn strict_plan_rm_refusal_and_force_cascade_through_dispatch() {
        let (apg_root, repo, wt) = plan_store_fixture("dispatch-rm");
        let plan_path = specs::plan_jsonl_path(&apg_root, "foo");
        let records = vec![
            Record::Plan {
                fqn: "foo/plan".into(),
                title: "P".into(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "D".into(),
                status: "pending".into(),
            },
            Record::Contains {
                from: "foo/plan".into(),
                to: "foo/plan.phase-01".into(),
                properties: layers::NodeProperties::default(),
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".into(),
                title: "T".into(),
                status: "pending".into(),
            },
            Record::ModuleCreate {
                from: "foo/plan.phase-01.task-1".into(),
                to: "github.com/x/y.Gateway".into(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-01.task-1".into(),
                properties: layers::NodeProperties::default(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Gateway".into(),
                kind: "module".into(),
                name: "Gateway".into(),
                parent: "github.com/x/y".into(),
            },
            Record::Contains {
                from: "github.com/x/y".into(),
                to: "github.com/x/y.Gateway".into(),
                properties: layers::NodeProperties::default(),
            },
        ];
        artifacts::write_jsonl_and_reingest(&apg_root, &plan_path, "foo", &records).unwrap();
        let before = std::fs::read_to_string(&plan_path).unwrap();

        // The two forced cascades drive the real CLI so the printed
        // deleted-feedback count is captured (`persist_rm` prints to stdout;
        // the in-process `plan_rm_*_at` helpers only return `Result<()>`).
        let cascade = |args: &[&str]| -> std::process::Output {
            let out = testutil::ApgCommand::new(args).cwd(&wt).output();
            assert!(
                out.status.success(),
                "apg {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };

        // One cwd hold for the whole surface: `cmd_plan` resolves `apg/` by
        // walking up from cwd, so the DB-free path fits every command under
        // a single `CWD_LOCK` acquisition instead of one per command.
        with_cwd(&wt, || {
            // A plan with a phase refuses, naming the phase + --force.
            let err = cmd_plan(&av(&["rm", "foo"])).unwrap_err();
            assert!(err.to_string().contains("foo/plan.phase-01"), "{err}");
            assert!(err.to_string().contains("--force"), "{err}");
            assert_eq!(std::fs::read_to_string(&plan_path).unwrap(), before);

            // A phase with a task refuses, naming the task + --force.
            let err = cmd_plan(&av(&["rm", "foo", "phase", "1"])).unwrap_err();
            assert!(
                err.to_string().contains("foo/plan.phase-01.task-1"),
                "{err}"
            );
            assert!(err.to_string().contains("--force"), "{err}");
            assert_eq!(std::fs::read_to_string(&plan_path).unwrap(), before);

            // A `done` task refuses, naming the status + --force.
            plan_done_at(&apg_root, "foo", "foo/plan.phase-01.task-1").unwrap();
            let done_before = std::fs::read_to_string(&plan_path).unwrap();
            let err = cmd_plan(&av(&["rm", "foo", "task", "1", "1"])).unwrap_err();
            assert!(err.to_string().contains("done"), "{err}");
            assert!(err.to_string().contains("--force"), "{err}");
            assert_eq!(std::fs::read_to_string(&plan_path).unwrap(), done_before);

            // A pending task with incident Feedback refuses, naming the feedback.
            plan_undone_at(&apg_root, "foo", "foo/plan.phase-01.task-1").unwrap();
            let mut recs = specs::read_jsonl(&plan_path).unwrap();
            recs.push(Record::Feedback {
                fqn: "foo/feedback-1".into(),
                body: "b".into(),
                status: "open".into(),
                disposition: String::new(),
            });
            recs.push(Record::Reviews {
                from: "foo/feedback-1".into(),
                to: "foo/plan.phase-01.task-1".into(),
            });
            artifacts::write_jsonl_and_reingest(&apg_root, &plan_path, "foo", &recs).unwrap();
            let fb_before = std::fs::read_to_string(&plan_path).unwrap();
            let err = cmd_plan(&av(&["rm", "foo", "task", "1", "1"])).unwrap_err();
            assert!(err.to_string().contains("foo/feedback-1"), "{err}");
            assert!(err.to_string().contains("--force"), "{err}");
            assert_eq!(std::fs::read_to_string(&plan_path).unwrap(), fb_before);

            // A creates-targeted planned node refuses, naming the task + --force.
            let err =
                cmd_plan(&av(&["rm", "foo", "planned", "github.com/x/y.Gateway"])).unwrap_err();
            assert!(
                err.to_string().contains("foo/plan.phase-01.task-1"),
                "{err}"
            );
            assert!(err.to_string().contains("--force"), "{err}");
            assert_eq!(std::fs::read_to_string(&plan_path).unwrap(), fb_before);

            // The forced planned cascade removes the node + its parent Contains.
            cmd_plan(&av(&[
                "rm",
                "foo",
                "planned",
                "github.com/x/y.Gateway",
                "--force",
            ]))
            .unwrap();
            let recs = specs::read_jsonl(&plan_path).unwrap();
            assert!(
                !recs.iter().any(|r| matches!(r, Record::PlannedNode { .. })),
                "the planned node is gone"
            );
            assert_no_orphans(&recs);

            // The forced task cascade removes the task AND the feedback
            // reviewing it, together with that Reviews edge — the removal
            // reports the one deleted item.
            let out = cascade(&["plan", "rm", "foo", "task", "1", "1", "--force"]);
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim_end(),
                "Deleted 1 feedback record(s) reviewing removed plan nodes",
                "the task cascade must report its one deleted feedback item"
            );
            let recs = specs::read_jsonl(&plan_path).unwrap();
            assert!(!recs.iter().any(|r| matches!(r, Record::Task { .. })));
            assert!(
                !recs
                    .iter()
                    .any(|r| matches!(r, Record::Feedback { fqn, .. } if fqn == "foo/feedback-1")),
                "the feedback reviewing the removed task is deleted, not retained"
            );
            assert!(
                !recs
                    .iter()
                    .any(|r| matches!(r, Record::Reviews { from, .. } if from == "foo/feedback-1")),
                "the deleted feedback's Reviews edge goes with it"
            );
            assert_no_orphans(&recs);

            // The phase now has no tasks: a plain (no --force) rm removes it.
            cmd_plan(&av(&["rm", "foo", "phase", "1"])).unwrap();
            assert!(
                !specs::read_jsonl(&plan_path)
                    .unwrap()
                    .iter()
                    .any(|r| matches!(r, Record::PlanPhase { .. }))
            );

            // Seed a plan-level item reviewing the plan so the final cascade
            // has one feedback to delete with the plan it reviews.
            let mut recs = specs::read_jsonl(&plan_path).unwrap();
            recs.push(Record::Feedback {
                fqn: "foo/feedback-plan".into(),
                body: "b".into(),
                status: "open".into(),
                disposition: String::new(),
            });
            recs.push(Record::Reviews {
                from: "foo/feedback-plan".into(),
                to: "foo/plan".into(),
            });
            artifacts::write_jsonl_and_reingest(&apg_root, &plan_path, "foo", &recs).unwrap();

            // `rm foo --force` cascades every plan-family record and deletes
            // the feedback reviewing the plan with it; the emptied store is
            // then deleted, so it is gone — never re-read.
            let out = cascade(&["plan", "rm", "foo", "--force"]);
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim_end(),
                "Deleted 1 feedback record(s) reviewing removed plan nodes",
                "the plan cascade must report its one deleted feedback item"
            );
            assert!(
                !plan_path.exists(),
                "an emptied store is deleted, never left behind"
            );
        });

        testutil::remove(&repo);
    }

    /// E2E, top-level dispatch: a mid-cascade failure during
    /// `apg plan rm --force` leaves the on-disk plan file byte-identical — the
    /// whole-record rewrite is atomic, never a half-deleted plan.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn strict_plan_rm_mid_cascade_error_leaves_store_intact_through_dispatch() {
        let (apg_root, repo, wt) = fixture("dispatch-rm-atomic");
        let plan_path = write_plan(&apg_root);
        let before = std::fs::read(&plan_path).unwrap();

        // Force the single write-through to fail: record a scan_meta that does
        // not match the live git state, so the stale gate refuses the re-ingest
        // after the whole cascade has been computed in memory.
        testutil::write_scan_meta(
            &apg_root,
            Some("0000000000000000000000000000000000000000"),
            true,
            "2026-09-07T00:00:00Z",
        );

        let err = with_cwd(&wt, || {
            cmd_plan(&av(&["rm", "foo", "--force"])).unwrap_err()
        });
        assert!(err.to_string().contains("stale"), "{err}");
        assert_eq!(
            std::fs::read(&plan_path).unwrap(),
            before,
            "a mid-cascade failure must leave the plan store byte-identical"
        );

        testutil::remove(&repo);
    }

    /// E2E: on the MAIN checkout — with the invoked project
    /// absent from main's own `.trans/plans` store — every mutating plan verb
    /// refuses with the project-context refusal, never `no plan for project`,
    /// because the dispatcher guards BEFORE any verb core loads the store. The
    /// controls prove the guard is not a blanket refusal: `render` of a plan
    /// seeded in main's own store is a legal read (exit 0), and a real project
    /// worktree runs a mutating verb happily.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn plan_mutations_refuse_context_before_store_resolution_on_main() {
        let repo = Repo::new("plan-guard-main");
        let ghost_task = "ghost/plan.phase-01.task-1";
        // The invoked project is absent from main's own store — the refusal
        // below must not be that absence.
        assert!(!specs::plan_jsonl_path(&repo.apg_root(), "ghost").exists());

        for argv in [
            vec!["plan", "add", "ghost"],
            vec!["plan", "update", "ghost", "--title", "T"],
            vec!["plan", "rm", "ghost"],
            vec!["plan", "done", "ghost", ghost_task],
            vec!["plan", "undone", "ghost", ghost_task],
            vec!["plan", "note", "ghost", ghost_task, "--body", "why"],
            vec!["plan", "complete", "ghost", "1"],
        ] {
            let out = testutil::spawn_apg(&argv, &repo.root);
            assert!(!out.status.success(), "{argv:?} must refuse on main");
            let msg = String::from_utf8_lossy(&out.stderr);
            // The CLI prefixes `apg: `; the message itself begins with the
            // unified refusal prefix.
            let refusal = msg.strip_prefix("apg: ").unwrap_or(&msg);
            assert!(
                refusal.starts_with("mutation refused — "),
                "{argv:?}: {msg}"
            );
            assert!(msg.contains("branch `main`"), "{argv:?}: {msg}");
            assert!(msg.contains("apg project start"), "{argv:?}: {msg}");
            assert!(
                !msg.contains("no plan for project"),
                "{argv:?} must refuse context, never an absent store: {msg}"
            );
        }

        // A read is never a mutation place: `render` of a plan that IS seeded
        // in main's own store succeeds, unguarded. Seeded with the plain JSONL
        // primitive — `write_jsonl_and_reingest` refuses on main by design.
        specs::write_jsonl(
            &specs::plan_jsonl_path(&repo.apg_root(), "foo"),
            &bare_plan(),
        )
        .unwrap();
        let rendered = testutil::spawn_apg(&["plan", "render", "foo", "--out", "-"], &repo.root);
        assert!(
            rendered.status.success(),
            "render must stay legal on main: {}",
            String::from_utf8_lossy(&rendered.stderr)
        );
        assert!(
            String::from_utf8_lossy(&rendered.stdout).contains("# Plan — P"),
            "render must print the seeded plan"
        );

        // The same verb the main checkout refuses runs happily inside a real
        // project worktree (the guard admits the project context).
        let wt = repo.start_project("foo");
        let added = testutil::spawn_apg(
            &["plan", "add", "foo", "--title", "W", "--strategy", "S"],
            &wt,
        );
        assert!(
            added.status.success(),
            "a mutating verb must run inside the project worktree: {}",
            String::from_utf8_lossy(&added.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&added.stderr).contains("mutation refused"),
            "the worktree context must not be refused"
        );
        assert!(
            specs::plan_jsonl_path(&wt.join(specs::LAYOUT), "foo").exists(),
            "the worktree store must hold the created plan"
        );

        testutil::remove(&repo);
    }

    /// E2E: on the MAIN checkout `apg plan render <project>
    /// --out -` reads MAIN's own `.trans/plans` store and prints its content —
    /// the strategy, the phase-table row, the phase heading and the grouped
    /// task line — the content remainder beyond the earlier main-checkout
    /// exit-0 read control. Seeded with the plain JSONL primitive
    /// (`write_jsonl_and_reingest` refuses on main by design); no `mutation
    /// refused` text.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/plan store/process); run via cargo test-e2e"]
    fn plan_render_on_main_prints_main_store_content() {
        let repo = Repo::new("plan-render-main");
        let records = vec![
            Record::Plan {
                fqn: "main/plan".to_string(),
                title: "Main plan".to_string(),
                strategy: "read the store".to_string(),
            },
            Record::PlanPhase {
                fqn: "main/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "the read".to_string(),
                status: "done".to_string(),
            },
            Record::Contains {
                from: "main/plan".to_string(),
                to: "main/plan.phase-01".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::Task {
                fqn: "main/plan.phase-01.task-1".to_string(),
                title: "Read the store".to_string(),

                status: "done".to_string(),
            },
            Record::Contains {
                from: "main/plan.phase-01".to_string(),
                to: "main/plan.phase-01.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::ModuleModify {
                from: "main/plan.phase-01.task-1".to_string(),
                to: "github.com/x/y".to_string(),
            },
        ];
        specs::write_jsonl(&specs::plan_jsonl_path(&repo.apg_root(), "main"), &records).unwrap();

        let out = testutil::spawn_apg(&["plan", "render", "main", "--out", "-"], &repo.root);
        assert!(
            out.status.success(),
            "render must stay legal on main: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("mutation refused"), "{stderr}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        for needle in [
            "# Plan — Main plan",
            "## Strategy\nread the store",
            "| 1 | done | the read |  |  |",
            "## Phase 1 (complete)",
            "- [x] `main/plan.phase-01.task-1` — Read the store",
            "  - module modify `github.com/x/y`",
        ] {
            assert!(
                stdout.contains(needle),
                "main's plan store content must render (`{needle}`):\n{stdout}"
            );
        }

        testutil::remove(&repo);
    }

    /// E2E, half (a): `apg plan verify` stays branch-scoped —
    /// on the main checkout it refuses through the `require_membership` inside
    /// `plan_verify_at` (which precedes `load_plan`), naming the branch framing
    /// and never `no plan for project`.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn plan_verify_on_main_refuses_via_membership_not_missing_plan() {
        let repo = Repo::new("plan-verify-main");
        assert!(!specs::plan_jsonl_path(&repo.apg_root(), "ghost").exists());

        let out = testutil::spawn_apg(&["plan", "verify", "ghost"], &repo.root);
        assert!(
            !out.status.success(),
            "verify must refuse outside the project's branch"
        );
        let msg = String::from_utf8_lossy(&out.stderr);
        let refusal = msg.strip_prefix("apg: ").unwrap_or(&msg);
        assert!(refusal.starts_with("mutation refused — "), "{msg}");
        assert!(msg.contains("branch `main`"), "{msg}");
        assert!(msg.contains("default branch"), "{msg}");
        assert!(msg.contains("apg project start ghost"), "{msg}");
        assert!(
            !msg.contains("no plan for project"),
            "membership must refuse before the plan store is resolved: {msg}"
        );

        testutil::remove(&repo);
    }

    /// E2E, half (b): the merge half needs no second green
    /// round-trip (project_cmd's e2e owns the happy path and the merge-strength
    /// refusal). The non-duplicating proof is a merge refused by the plan-store
    /// blocker class: an open Feedback in the WORKTREE's plan store makes
    /// `apg project merge` refuse at the verify gate naming the item, leaving
    /// the main checkout, worktree and project branch untouched.
    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/db.lbug/git/merge); run via cargo test-e2e"]
    fn merge_refuses_unresolved_plan_feedback_and_leaves_everything_untouched() {
        let (apg_root, repo, wt) = fixture("merge-feedback");

        // An OPEN feedback in the worktree's plan store — the transient record
        // files are the gate's source of truth. Written through the re-ingesting
        // funnel so the branch DB's authored/transient digest agrees with the
        // tree (a bare JSONL write would read as a stale branch graph).
        let plan_path = specs::plan_jsonl_path(&apg_root, "foo");
        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &plan_path,
            "foo",
            &[
                Record::Plan {
                    fqn: "foo/plan".to_string(),
                    title: "P".to_string(),
                    strategy: String::new(),
                },
                Record::Feedback {
                    fqn: "foo/feedback-1".to_string(),
                    body: "open".to_string(),
                    status: "open".to_string(),
                    disposition: String::new(),
                },
                Record::Reviews {
                    from: "foo/feedback-1".to_string(),
                    to: "foo/plan".to_string(),
                },
            ],
        )
        .unwrap();

        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let main_tip_before = main_repo.head().unwrap().peel_to_commit().unwrap().id();
        // The rebuild must never run: the verify gate refuses first.
        let rebuild = |_: &Path| -> anyhow::Result<()> {
            panic!("the verify gate must refuse before the main rebuild")
        };
        let err = apg::project_cmd::project_merge_at(&repo.apg_root(), "foo", Some(&rebuild))
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("unresolved review feedback"), "{msg}");
        assert!(msg.contains("foo/feedback-1"), "{msg}");

        assert_eq!(
            main_repo.head().unwrap().peel_to_commit().unwrap().id(),
            main_tip_before,
            "a verify refusal must not move the main checkout"
        );
        assert!(
            repo.is_clean(),
            "a verify refusal must leave the main checkout untouched"
        );
        assert!(
            wt.is_dir(),
            "a verify refusal must leave the worktree in place"
        );
        assert!(
            main_repo.find_worktree("foo").is_ok(),
            "a verify refusal must leave the worktree registered"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_ok(),
            "a verify refusal must leave the project branch in place"
        );

        testutil::remove(&repo);
    }

    /// E2E: the verify gate's planned-node realization verdict across a
    /// SEPARATE, non-root cargo package.
    ///
    /// Fixture (agentfrontend-shaped): root crate `rootcrate` plus a nested
    /// non-root package at `src/agentlib` whose cargo `[package] name` is
    /// `agentfrontend`. The Rust frontend renders that package's declaration at
    /// the crate-prefixed identity `rust.agentfrontend.collect_definitions`
    /// (the cargo PACKAGE name, not the directory) — the identity the branch
    /// graph carries once the code lands.
    ///
    /// The planned Function is authored at the LANGUAGE-AGNOSTIC identity
    /// (`agentfrontend.collect_definitions`, no root) BEFORE its code exists:
    /// `apg plan add … planned` refuses an FQN that already resolves to real
    /// scanned code, so the plan records must predate the declaration. The
    /// pre-code scan records the placeholders; landing the separate crate's
    /// `lib.rs` and re-scanning then makes the gate satisfy the bare authored
    /// node through `realization_candidates`' `<root>.<identity>` variant
    /// (`rust.agentfrontend.collect_definitions`) — the tolerance this test
    /// exists to pin.
    ///
    /// A SECOND planned Function (`agentfrontend.never_lands`) that no code
    /// realizes is then authored in the same crate: the gate must refuse
    /// naming exactly that awaiting FQN, with the realized one still satisfied
    /// (absent from the blocker list).
    ///
    /// The planned records are realized through a DIFFERENT FQN than their
    /// placeholder (bare authored vs rooted scanned), and the newly landed
    /// file carries fresh facts in the delta, so the known cached-fact
    /// masking defect (a placeholder admitted ahead of a cached
    /// real declaration at the SAME FQN) cannot apply here.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch git repo/spawned apg/rust frontend/db.lbug/plan store); run via cargo test-e2e"]
    fn apply_gate_realizes_a_planned_node_in_a_separate_crate() {
        /// `count(*)` for `query` over the branch database.
        fn count(conn: &Connection, query: &str) -> i64 {
            let (_, rows) = apg::splice::query_rows(conn, query).unwrap();
            rows.first()
                .and_then(|r| r.first())
                .and_then(|c| c.trim().parse().ok())
                .unwrap_or(0)
        }

        /// The branch database's `Function` row at `fqn`: its `(status, path,
        /// start_line)` cells, an absent cell as the empty string. `None` when
        /// no Function row carries the FQN.
        fn function_row(conn: &Connection, fqn: &str) -> Option<Vec<String>> {
            let (_, rows) = apg::splice::query_rows(
                conn,
                &format!(
                    "MATCH (n:Function {{fqn: '{fqn}'}}) \
                     RETURN n.status AS status, n.path AS path, n.start_line AS start_line"
                ),
            )
            .unwrap();
            rows.into_iter().next()
        }

        const MODULE: &str = "agentfrontend";
        const PLANNED_FN: &str = "agentfrontend.collect_definitions";
        const REALIZED_FN: &str = "rust.agentfrontend.collect_definitions";
        const AWAITING_FN: &str = "agentfrontend.never_lands";
        const LIB_PATH: &str = "src/agentlib/src/lib.rs";

        let repo = Repo::new("gate-separate-crate");
        // `cargo metadata` (the Rust scan) writes a lockfile and may build into
        // `target/`; both stay out of git so the checkout remains clean for the
        // plan store's staleness gate.
        repo.write(
            ".gitignore",
            "apg/.trans/\napg/.worktrees/\napg/.scratch/\nCargo.lock\n/target\n**/target\n",
        );
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"rootcrate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        repo.write("src/main.rs", "fn main() {}\n");
        // The nested NON-ROOT package: its identity is the cargo PACKAGE name
        // (`agentfrontend`), not its directory (`agentlib`). Its `lib.rs` is
        // ABSENT here — the declaration lands only in the second commit.
        repo.write(
            "src/agentlib/Cargo.toml",
            "[package]\nname = \"agentfrontend\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        repo.commit_all("root crate + nested agentfrontend package");

        let wt = repo.start_project("demo");
        let apg_root = wt.join(specs::LAYOUT);
        let run = |dir: &Path, args: &[&str]| -> std::process::Output {
            let out = testutil::spawn_apg(args, dir);
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };

        // Author the plan + the planned nodes BEFORE any code exists.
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
                "plan", "add", "demo", "planned", "module", MODULE, "--name", MODULE,
            ],
        );
        run(
            &wt,
            &[
                "plan",
                "add",
                "demo",
                "planned",
                "function",
                PLANNED_FN,
                "--name",
                "collect_definitions",
                "--parent",
                MODULE,
            ],
        );

        // Pre-code scan: the placeholders are recorded; the crate-prefixed
        // declaration's FQN is nowhere in the graph yet.
        run(&wt, &["scan", ".", "--language", "rust"]);
        let db = artifacts::ArtifactDb::open(&apg_root).unwrap();
        let conn = db.conn().unwrap();
        let planned = function_row(&conn, PLANNED_FN)
            .unwrap_or_else(|| panic!("`{PLANNED_FN}` must be a branch-DB Function row"));
        assert_eq!(
            planned.first().map(String::as_str),
            Some("planned"),
            "the planned row must predate the code: {planned:?}"
        );
        for label in ["Module", "File", "Struct", "Function"] {
            assert_eq!(
                count(
                    &conn,
                    &format!("MATCH (n:{label} {{fqn: '{REALIZED_FN}'}}) RETURN count(*)")
                ),
                0,
                "the crate-prefixed declaration must not exist before it lands"
            );
        }
        drop(conn);
        drop(db);

        // Land the separate crate's declaration and commit: a clean tree is
        // what the plan store's staleness gate (and the verify gate) read.
        std::fs::create_dir_all(wt.join("src/agentlib/src")).unwrap();
        std::fs::write(
            wt.join(LIB_PATH),
            "//! A separate non-root cargo package.\n\npub fn collect_definitions() -> usize {\n    0\n}\n",
        )
        .unwrap();
        wt_commit_paths(&wt, &["src/agentlib"], "implement the separate crate");
        run(&wt, &["scan", ".", "--language", "rust"]);

        // The scanned implementation node is the crate-prefixed identity —
        // real, located, no planned status.
        let db = artifacts::ArtifactDb::open(&apg_root).unwrap();
        let conn = db.conn().unwrap();
        let real = function_row(&conn, REALIZED_FN)
            .unwrap_or_else(|| panic!("`{REALIZED_FN}` must be a branch-DB Function row"));
        assert!(
            real.first().cloned().unwrap_or_default().is_empty(),
            "the realized node keeps no planned status: {real:?}"
        );
        assert_eq!(real.get(1).map(String::as_str), Some(LIB_PATH), "{real:?}");
        assert!(
            real.get(2)
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0)
                > 0,
            "the realized node carries a location: {real:?}"
        );

        // The plan record survives the scans and the bare FQN stays a planned
        // placeholder: the scanner never re-prefixes the planned node's FQN,
        // so an EXACT-FQN match could not satisfy it — only
        // `realization_candidates`' `<root>.<identity>` variant can. This is
        // what makes the green below attributable rather than vacuous.
        let plan_records = specs::read_jsonl(&specs::plan_jsonl_path(&apg_root, "demo")).unwrap();
        assert!(
            plan_records
                .iter()
                .any(|r| matches!(r, Record::PlannedNode { fqn, .. } if fqn == PLANNED_FN)),
            "the scan must not drop the planned-node record: {plan_records:?}"
        );
        let bare = function_row(&conn, PLANNED_FN)
            .expect("the bare planned placeholder must still be in the branch database");
        assert_eq!(
            bare.first().map(String::as_str),
            Some("planned"),
            "the bare authored FQN must stay a planned placeholder: {bare:?}"
        );
        drop(conn);
        drop(db);

        // GREEN: the bare authored planned node is satisfied by the rooted
        // scanned node (`realization_candidates`' `<root>.<identity>` variant).
        assert!(
            plan_verify_at(&apg_root, "demo").is_ok(),
            "the gate must realize the separate crate's planned function"
        );

        // A second planned Function in the same crate that no code realizes:
        // the gate refuses, naming exactly that awaiting FQN.
        run(
            &wt,
            &[
                "plan",
                "add",
                "demo",
                "planned",
                "function",
                AWAITING_FN,
                "--name",
                "never_lands",
                "--parent",
                MODULE,
            ],
        );
        let err = plan_verify_at(&apg_root, "demo")
            .expect_err("an unrealized planned function must block the gate");
        let msg = format!("{err:#}");
        assert!(msg.contains("coherence gate blocked"), "{msg}");
        assert!(
            msg.contains(&format!(
                "planned function node `{AWAITING_FN}` is not realized"
            )),
            "{msg}"
        );
        assert_eq!(
            msg.matches("is not realized").count(),
            1,
            "exactly the awaiting FQN blocks verify: {msg}"
        );
        assert!(
            !msg.contains("collect_definitions"),
            "the realized planned node stays satisfied and is never named as a blocker: {msg}"
        );

        testutil::remove(&repo);
    }

    /// `plan verify` decides staleness from **one** freshness snapshot: a fresh
    /// branch graph is never refused, and a stale one is refused with exactly
    /// that snapshot's `differing` list (never a hard-coded subset), so the
    /// verdict and the inputs it names are one evaluation's.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_verify_refuses_a_stale_graph_naming_one_snapshot_differences() {
        let (apg_root, repo, wt) = fixture("verify-stale-snapshot");

        // FRESH ARM: the fixture's recorded scan row matches the clean worktree
        // HEAD, so a green plan verifies instead of being refused.
        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &specs::plan_jsonl_path(&apg_root, "foo"),
            "foo",
            &bare_plan(),
        )
        .unwrap();
        assert!(
            matches!(
                apg::git::freshness_snapshot(&apg_root),
                apg::git::FreshnessSnapshot::Fresh { .. }
            ),
            "the fixture records a fresh scan"
        );
        assert!(
            plan_verify_at(&apg_root, "foo").is_ok(),
            "a fresh branch graph is not refused"
        );

        // STALE ARM: commit a new worktree file and leave the recorded scan row
        // lagging the tree, so at least one freshness input differs.
        std::fs::create_dir_all(wt.join("src")).unwrap();
        std::fs::write(wt.join("src/stale-probe.txt"), "probe\n").unwrap();
        wt_commit_paths(&wt, &["src/stale-probe.txt"], "stale probe");

        let apg::git::FreshnessSnapshot::Stale { differing, .. } =
            apg::git::freshness_snapshot(&apg_root)
        else {
            panic!("a commit the recorded scan row lags must make the snapshot stale");
        };
        assert!(
            !differing.is_empty(),
            "a stale verdict always names at least one differing input"
        );

        let err = plan_verify_at(&apg_root, "foo").expect_err("a stale branch graph is refused");
        let msg = format!("{err:#}");
        // The freshness refusal — not a coherence blocker — naming exactly the
        // one snapshot's inputs, plus the scan guidance.
        assert!(
            msg.contains("the branch graph is stale"),
            "expected the freshness refusal, got: {msg}"
        );
        assert!(
            msg.contains(&format!(
                "the branch graph is stale (differing: {})",
                differing.join(", ")
            )),
            "the refusal must name exactly the snapshot's differing inputs: {msg}"
        );
        assert!(
            msg.contains("run `apg scan` inside the project worktree first"),
            "the refusal must carry the scan guidance: {msg}"
        );

        testutil::remove(&repo);
    }

    /// E2E: a `modifies` of a planned Implementation node is licensed only by
    /// another task's `creates` of the same FQN in a STRICTLY
    /// earlier phase, and the licensed plan passes only once the node is
    /// realized in the branch graph.
    ///
    /// One scratch `/tmp` repo carries NO language source (only the `.md`
    /// fixture written at realization time) plus one
    /// `.opencode/agents/implementer.md` definition, so its branch scan runs
    /// only the bundled structural (`md`) and agent frontends — the scenario is
    /// hermetic (no per-language frontend spawn). The planned File is authored
    /// at its repo-relative path (`docs/helper.md`) BEFORE the code exists (a
    /// plan never plans real code); writing that markdown file and re-scanning
    /// realizes the File node at the same identity.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch git repo/spawned apg/struct+agent frontends/db.lbug/plan store); run via cargo test-e2e"]
    fn task_modifies_of_planned_node_requires_an_earlier_create() {
        const PLANNED: &str = "docs/helper.md";
        const PHASE1_TASK: &str = "demo/plan.phase-01.task-1";
        const PHASE2_TASK: &str = "demo/plan.phase-02.task-1";

        /// The record set the licensing legs rebuild from: two phases, the
        /// parentless planned File (as the apply-gate fixtures declare it),
        /// and the plan/phase Contains edges.
        fn base_plan() -> Vec<Record> {
            vec![
                Record::Plan {
                    fqn: "demo/plan".to_string(),
                    title: "Demo".to_string(),
                    strategy: String::new(),
                },
                Record::PlanPhase {
                    fqn: "demo/plan.phase-01".to_string(),
                    number: 1,
                    title: "P1".to_string(),
                    deliverable: "D".to_string(),
                    status: "pending".to_string(),
                },
                Record::PlanPhase {
                    fqn: "demo/plan.phase-02".to_string(),
                    number: 2,
                    title: "P2".to_string(),
                    deliverable: "D".to_string(),
                    status: "pending".to_string(),
                },
                Record::Contains {
                    from: "demo/plan".to_string(),
                    to: "demo/plan.phase-01".to_string(),
                    properties: layers::NodeProperties::default(),
                },
                Record::Contains {
                    from: "demo/plan".to_string(),
                    to: "demo/plan.phase-02".to_string(),
                    properties: layers::NodeProperties::default(),
                },
                Record::PlannedNode {
                    fqn: PLANNED.to_string(),
                    kind: "file".to_string(),
                    name: "helper.md".to_string(),
                    parent: String::new(),
                },
            ]
        }

        let repo = Repo::new("plan-modifies-licensing");
        // The branch graph's Agent roster supplies the task's `assigned-to`.
        // No language source exists, so the scan spawns only the bundled
        // structural + agent frontends.
        repo.write(".opencode/agents/implementer.md", "# implementer\n");
        repo.commit_all("agent roster");

        let wt = repo.start_project("demo");
        let apg_root = wt.join(specs::LAYOUT);
        let run = |dir: &Path, args: &[&str]| -> std::process::Output {
            let out = testutil::spawn_apg(args, dir);
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };

        // Author the plan and the planned File BEFORE any code exists.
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
                "phase",
                "2",
                "--title",
                "P2",
                "--deliverable",
                "D",
            ],
        );
        run(&wt, &["plan", "add", "demo", "planned", "file", PLANNED]);

        // The branch scan: the structural code graph (no `docs/helper.md` yet)
        // plus the Agent roster the task assignment resolves against. Pin the
        // language set to the two bundled frontends so no per-language binary
        // is ever selected (auto-detect would fall back to every installed
        // frontend on this source-less tree).
        let first_scan = run(&wt, &["scan", ".", "--language", "md,agent"]);
        let first_log = format!(
            "{}{}",
            String::from_utf8_lossy(&first_scan.stdout),
            String::from_utf8_lossy(&first_scan.stderr)
        );
        let languages = first_log
            .lines()
            .find_map(|l| l.strip_prefix("Languages: "))
            .unwrap_or_else(|| panic!("the scan log must name its Languages: {first_log}"));
        for code in [
            "java", "go", "cpp", "rust", "ts", "js", "csharp", "py", "cobol", "sql", "ps",
        ] {
            assert!(
                !languages.split(", ").any(|l| l == code),
                "the scan must spawn no per-language frontend, got `{languages}`"
            );
        }
        assert!(
            languages.split(", ").any(|l| l == "md") && languages.split(", ").any(|l| l == "agent"),
            "the scan must run the bundled structural and agent frontends: {languages}"
        );

        // LEG 1 — authoring accepts BOTH a phase-1 `creates` of the planned FQN
        // and a phase-2 `modifies` of it.
        let mut licensed = base_plan();
        plan_add_task_at(
            &apg_root,
            "demo",
            &mut licensed,
            1,
            1,
            "create helper.md",
            &assigned_agent(),
            None,
            &[task_op("file", "creates", PLANNED, "")],
        )
        .unwrap();
        plan_add_task_at(
            &apg_root,
            "demo",
            &mut licensed,
            2,
            1,
            "modify helper.md",
            &assigned_agent(),
            None,
            &[task_op("file", "modifies", PLANNED, "")],
        )
        .unwrap();
        assert!(
            licensed.iter().any(|r| matches!(
                r,
                Record::FileCreate { from, to } if from == PHASE1_TASK && to == PLANNED
            )),
            "the phase-1 task creates the planned FQN"
        );
        assert!(
            licensed.iter().any(|r| matches!(
                r,
                Record::FileModify { from, to } if from == PHASE2_TASK && to == PLANNED
            )),
            "the planned-node modifies is authored"
        );
        write_through(&apg_root, "demo", &licensed).unwrap();

        // Before realization the licensed plan blocks ONLY on the planned-node
        // realization gate — the earlier `creates` licenses the `modifies`.
        let err = plan_verify_at(&apg_root, "demo")
            .expect_err("an unrealized planned node must block verify");
        let msg = format!("{err:#}");
        assert!(msg.contains("coherence gate blocked"), "{msg}");
        assert!(
            msg.contains(&format!("planned file node `{PLANNED}` is not realized")),
            "{msg}"
        );
        assert!(
            !msg.contains("unlicensed planned-node modifies"),
            "a phase-1 creates licenses the phase-2 modify: {msg}"
        );

        // LEG 2 — unlicensed: the only task modifies the planned FQN and no
        // task creates it.
        let mut unlicensed = base_plan();
        plan_add_task_at(
            &apg_root,
            "demo",
            &mut unlicensed,
            1,
            1,
            "modify helper.md",
            &assigned_agent(),
            None,
            &[task_op("file", "modifies", PLANNED, "")],
        )
        .unwrap();
        write_through(&apg_root, "demo", &unlicensed).unwrap();
        let err = plan_verify_at(&apg_root, "demo")
            .expect_err("a planned-node modify with no creator must block verify");
        let msg = format!("{err:#}");
        assert!(msg.contains("unlicensed planned-node modifies"), "{msg}");
        assert!(
            msg.contains(&format!(
                "planned node `{PLANNED}` is `modifies`d by `{PHASE1_TASK}` (phase 1) but no plan task `creates` it"
            )),
            "{msg}"
        );

        // LEG 3 — mis-ordered: the `creates` sits in a LATER phase than the
        // `modifies`; both author (authoring carries no phase ordering) and the
        // gate names both phases.
        let mut misordered = base_plan();
        plan_add_task_at(
            &apg_root,
            "demo",
            &mut misordered,
            1,
            1,
            "modify helper.md",
            &assigned_agent(),
            None,
            &[task_op("file", "modifies", PLANNED, "")],
        )
        .unwrap();
        plan_add_task_at(
            &apg_root,
            "demo",
            &mut misordered,
            2,
            1,
            "create helper.md",
            &assigned_agent(),
            None,
            &[task_op("file", "creates", PLANNED, "")],
        )
        .unwrap();
        write_through(&apg_root, "demo", &misordered).unwrap();
        let err =
            plan_verify_at(&apg_root, "demo").expect_err("a later-phase creator must block verify");
        let msg = format!("{err:#}");
        assert!(msg.contains("unlicensed planned-node modifies"), "{msg}");
        assert!(
            msg.contains(&format!(
                "planned node `{PLANNED}` is `modifies`d by `{PHASE1_TASK}` (phase 1) but its earliest `creates` is in phase 2 — the creator must be in a strictly earlier phase"
            )),
            "{msg}"
        );

        // LEG 4 — realization: restore the licensed plan, land the planned
        // File's real source, commit, and re-scan. The gate then passes.
        write_through(&apg_root, "demo", &licensed).unwrap();
        std::fs::create_dir_all(wt.join("docs")).unwrap();
        std::fs::write(wt.join("docs/helper.md"), "# helper\n\nPlanned helper.\n").unwrap();
        wt_commit_paths(&wt, &["docs/helper.md"], "implement helper");
        run(&wt, &["scan", ".", "--language", "md,agent"]);

        // The scanned markdown file is real code at its repo-relative identity.
        let db = artifacts::ArtifactDb::open(&apg_root).unwrap();
        assert_eq!(
            db.code_label(PLANNED),
            Some("File"),
            "the landed helper must be scanned as a File at `{PLANNED}`"
        );
        drop(db);

        assert!(
            plan_verify_at(&apg_root, "demo").is_ok(),
            "a licensed planned-node modify passes once the planned node is realized"
        );

        testutil::remove(&repo);
    }

    /// E2E: `plan verify` opens the branch database in the **read-only** class
    /// — it coexists with a read-only handle already held in
    /// this process (a read-write open would fail or conflict) — and against a
    /// present-but-unreadable branch database it refuses naming the database and
    /// the underlying cause, with no waited/budget or another-process contention
    /// claim — never the stale-branch-graph refusal (whose `apg scan` is not the
    /// fix).
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_verify_opens_read_only_and_refuses_a_contended_database() {
        let (apg_root, repo, _wt) = fixture("verify-readonly-contended");

        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &specs::plan_jsonl_path(&apg_root, "foo"),
            "foo",
            &bare_plan(),
        )
        .unwrap();

        // READ-ONLY PROOF: hold a read-only handle in this process, then verify.
        // Verify's own branch handle must be the read-only class and coexist
        // with the held reader; an exclusive read-write open would fail or
        // conflict with it.
        let reader = artifacts::ArtifactDb::open_read_only(&apg_root).unwrap();
        assert!(
            plan_verify_at(&apg_root, "foo").is_ok(),
            "verify's read-only branch handle must coexist with a held reader"
        );
        drop(reader);

        // CONTENDED ARM: keep db.lbug present (its absence is the
        // `NotApplicable` path) but overwrite it with bytes no engine parses,
        // dropping any WAL/shm sidecar so the corrupt main file is all the open
        // can see.
        let db_path = apg_root.join(specs::TRANS).join("db.lbug");
        std::fs::write(&db_path, b"not a database").unwrap();
        for suffix in ["wal", "shm"] {
            let _ = std::fs::remove_file(format!("{}.{suffix}", db_path.display()));
        }

        // The corrupt file fails terminally on the first read (no retry), so the
        // refusal must name the branch database and the underlying cause — and
        // claim no contention (no wait, budget or another process).
        let cause = match apg::git::freshness_snapshot(&apg_root) {
            apg::git::FreshnessSnapshot::Contended { cause, .. } => cause,
            _ => panic!("a corrupt branch database must read Contended"),
        };
        assert!(
            !cause.is_empty(),
            "the read failure must carry an underlying cause"
        );

        let err = plan_verify_at(&apg_root, "foo")
            .expect_err("an unreadable branch database must refuse");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("unreadable"),
            "the refusal must name the unreadable database: {msg}"
        );
        assert!(
            msg.contains(&db_path.display().to_string()),
            "the refusal must name the database path: {msg}"
        );
        assert!(
            msg.contains(&cause),
            "the refusal must name the underlying cause: {msg}"
        );
        for forbidden in [
            "waited",
            "budget",
            "contention",
            "another process",
            "retry once the other process",
        ] {
            assert!(
                !msg.to_lowercase().contains(forbidden),
                "a terminal first read must not claim `{forbidden}`: {msg}"
            );
        }
        assert!(
            !msg.contains("branch graph is stale"),
            "an unreadable database must never read as a stale verdict: {msg}"
        );
        assert!(
            !msg.contains("run `apg scan` inside the project worktree first"),
            "a stale-graph scan is not the unreadable-database fix: {msg}"
        );

        testutil::remove(&repo);
    }

    /// Acceptance: on one scratch `/tmp` branch checkout, soak
    /// `apg plan verify` for 20 rounds beside a **looped**, read-only `apg query`
    /// reader — never a one-shot. The reader starts before verify, is joined
    /// only after verify returns, and every round must show an observed overlap
    /// (a completed reader invocation whose wall-clock interval intersects
    /// verify's). Each round asserts verify exits 0 carrying the success line
    /// and the `Merge:` handoff, its stderr carries neither the stale verdict
    /// nor `differing:`, and every reader invocation exits 0 with the CSV
    /// header. This guards the failure mode where a concurrent read-only apg
    /// process makes verify's freshness verdict misread as a stale branch graph.
    ///
    /// Overlap is produced, not slept for: the reader loops `testutil::spawn_apg`
    /// invocations and the test waits until one has fully completed before
    /// starting verify, so a further invocation is in flight when verify runs.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch git repo/spawned apg readers+verify/db.lbug/plan store); run via cargo test-e2e"]
    fn plan_verify_passes_beside_a_concurrent_read_only_reader() {
        const ROUNDS: usize = 20;
        const READER_QUERY: &str = "MATCH (s:Scan) RETURN s.git_sha";

        let (apg_root, repo, wt) = fixture("verify-concurrent-reader");
        // Owns the fixture and every round's reader: any panic below (a failed
        // rendezvous included) still stops and joins the reader and removes the
        // fixture.
        let mut guard = ScratchGuard::new(repo);
        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &specs::plan_jsonl_path(&apg_root, "foo"),
            "foo",
            &bare_plan(),
        )
        .unwrap();
        assert!(
            matches!(
                apg::git::freshness_snapshot(&apg_root),
                apg::git::FreshnessSnapshot::Fresh { .. }
            ),
            "the fixture must record a fresh scan (precondition)"
        );

        let t0 = Instant::now();
        // One predicate decides overlap, applied to both the observed reader
        // intervals and a synthesized pre-verify set it must reject.
        let overlaps = |intervals: &[(Instant, Instant)], v_start: Instant, v_end: Instant| {
            intervals
                .iter()
                .any(|(r_start, r_end)| *r_start <= v_end && v_start <= *r_end)
        };
        for round in 0..ROUNDS {
            let stop = Arc::new(AtomicBool::new(false));
            let runs: Arc<Mutex<Vec<(Instant, Instant)>>> = Arc::new(Mutex::new(Vec::new()));
            let reader_failures: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

            let reader = {
                let stop = Arc::clone(&stop);
                let runs = Arc::clone(&runs);
                let reader_failures = Arc::clone(&reader_failures);
                let wt = wt.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        let start = Instant::now();
                        let out = testutil::spawn_apg(&["query", READER_QUERY], &wt);
                        let end = Instant::now();
                        runs.lock().unwrap().push((start, end));
                        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
                        if !out.status.success() {
                            reader_failures.lock().unwrap().push(format!(
                                "apg query exited {:?}: {}",
                                out.status.code(),
                                String::from_utf8_lossy(&out.stderr)
                            ));
                        } else if !stdout.contains("s.git_sha") {
                            reader_failures.lock().unwrap().push(format!(
                                "apg query stdout lacked the s.git_sha header: {stdout:?}"
                            ));
                        }
                    }
                })
            };
            guard.register_reader(Arc::clone(&stop), reader);

            // Rendezvous: the reader has completed a full invocation, so it is
            // demonstrably in flight before verify starts.
            let deadline = Instant::now() + Duration::from_secs(120);
            while runs.lock().unwrap().is_empty() {
                assert!(
                    Instant::now() < deadline,
                    "round {round}: the read-only reader never completed a query"
                );
                std::thread::yield_now();
            }

            let v_start = Instant::now();
            let verify = testutil::spawn_apg(&["plan", "verify", "foo"], &wt);
            let v_end = Instant::now();

            // Join only after verify returns; the guard owns the handle so a
            // panic above still tears the reader down.
            guard.stop_and_join();

            let stdout = String::from_utf8_lossy(&verify.stdout);
            let stderr = String::from_utf8_lossy(&verify.stderr);
            assert!(
                verify.status.success(),
                "round {round}: plan verify exited {:?}\nstdout: {stdout}\nstderr: {stderr}",
                verify.status.code()
            );
            assert!(
                stdout.contains("Verify gate passed for foo"),
                "round {round}: verify stdout lacks the success line: {stdout}"
            );
            assert!(
                stdout.contains("Merge:"),
                "round {round}: verify stdout lacks the Merge: handoff: {stdout}"
            );
            assert!(
                !stderr.contains("branch graph is stale"),
                "round {round}: a concurrent reader must not make verify report a stale branch graph: {stderr}"
            );
            assert!(
                !stderr.contains("differing:"),
                "round {round}: verify named a differing freshness input beside a reader: {stderr}"
            );

            let reader_failures = reader_failures.lock().unwrap();
            assert!(
                reader_failures.is_empty(),
                "round {round}: every reader invocation must exit 0 with the CSV header: {reader_failures:?}"
            );

            let observed = runs.lock().unwrap().clone();
            assert!(
                overlaps(&observed, v_start, v_end),
                "round {round}: no observed reader/verify overlap — verify {:?}..{:?}, reader intervals {:?}",
                v_start.duration_since(t0),
                v_end.duration_since(t0),
                observed
                    .iter()
                    .map(|(s, e)| (s.duration_since(t0), e.duration_since(t0)))
                    .collect::<Vec<_>>()
            );

            // Negative control: the same predicate must reject a reader set
            // whose every interval ends before verify began, so a non-empty run
            // list alone never satisfies the overlap assertion.
            let pre_verify_only = [
                (
                    v_start - Duration::from_secs(2),
                    v_start - Duration::from_secs(1),
                ),
                (
                    v_start - Duration::from_secs(1),
                    v_start - Duration::from_millis(500),
                ),
            ];
            assert!(
                !overlaps(&pre_verify_only, v_start, v_end),
                "round {round}: the overlap predicate accepted a pre-verify-only reader set — verify {:?}..{:?}, synthesized intervals {:?}",
                v_start.duration_since(t0),
                v_end.duration_since(t0),
                pre_verify_only
                    .iter()
                    .map(|(s, e)| (
                        v_start.saturating_duration_since(*s),
                        v_start.saturating_duration_since(*e)
                    ))
                    .collect::<Vec<_>>()
            );
        }
    }
}
