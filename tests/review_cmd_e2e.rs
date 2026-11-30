mod common;

use apg::artifacts;
use apg::artifacts::parse_args;
use apg::graph::{Graph, Location, Node, NodeKind};
use apg::layers;
use apg::load;
use apg::review_cmd::*;
use apg::schema::Record;
use apg::specs;
use apg::testutil::{self, Repo, spawn_apg};
use common::with_cwd;
use lbug::Connection;
use std::path::{Path, PathBuf};

/// A temp repo with a real project context for `foo` (R4 — non-git
/// fixtures are gone): the worktree on branch `foo` carries a real DB
/// with a minimal code graph and a fresh scan_meta.
fn fixture(name: &str) -> (PathBuf, Repo, PathBuf) {
    let repo = Repo::new(&format!("review-{name}"));
    let wt = repo.start_project("foo");
    db_at(&wt);
    // The fixture's durable `apg/layers/**` node files are untracked, so the
    // worktree is legitimately DIRTY. Record the scan as dirty so the
    // recorded git half agrees with the tree (`is_fresh` compares the recorded
    // cleanliness to the live worktree), and the DB's authored/transient
    // digest — projected by `db_at` — agrees with `tree_authored_identity`.
    testutil::write_scan_meta(
        &wt.join(specs::LAYOUT),
        Some(&repo.head_sha()),
        false,
        "2026-09-07T00:00:00Z",
    );
    (wt.join(specs::LAYOUT), repo, wt)
}

/// Write one durable `apg/layers/**` node file with the given identity and body
/// (the raw file write the review fixtures use; the production node/edge path is
/// exercised by layers' own tests). The file is the durable identity a review
/// resolves against, so backing the DB's authored rows with real files keeps the
/// DB and `tree_authored_identity` in agreement.
fn write_layer_node(
    apg_root: &Path,
    layer: layers::Layer,
    node_type: &str,
    name: &str,
    body: &str,
) {
    let node = layers::NodeFile {
        layer: layer.layer_dir().to_string(),
        node_type: node_type.to_string(),
        name: name.to_string(),
        body: body.to_string(),
        properties: std::collections::BTreeMap::new(),
        out: Vec::new(),
        in_edges: Vec::new(),
    };
    layers::write_node(apg_root, &node).unwrap();
}

/// Builds the fixture's database at `dir/apg/.trans/db.lbug` from its load
/// files, then projects the authored node files into it (used by `fixture`).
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

    let ldir = dir.join("apg").join(specs::TRANS).join("load");
    std::fs::create_dir_all(&ldir).unwrap();
    load::build_load_files(&g, &ldir).unwrap();
    let db = testutil::schema_db_at(&dir.join("apg").join(specs::TRANS).join("db.lbug"));
    let conn = Connection::new(&db).unwrap();
    load::copy_from(&conn, &ldir).unwrap();
    drop(conn);
    drop(db);

    // The durable layer nodes the review fixtures resolve against are REAL
    // `apg/layers/**` node files, not DB-only graph rows: the DB must carry the
    // same authored rows `tree_authored_identity` assembles (the phase-2
    // authored/transient reconciliation `is_fresh` enforces), or every mutation
    // is refused "graph is stale". One node per file-backed tier (SPEC §3.1): a
    // requirements requirement, an implementation note, a domain entity, a
    // solution system, and a global constraint — so reviews of every tier route
    // to their own `.trans` mirror.
    let apg_root = dir.join(specs::LAYOUT);
    write_layer_node(
        &apg_root,
        layers::Layer::Requirements,
        "requirement",
        "timer",
        "x",
    );
    write_layer_node(
        &apg_root,
        layers::Layer::Implementation,
        "note",
        "design",
        "",
    );
    write_layer_node(&apg_root, layers::Layer::Domain, "entity", "order", "");
    write_layer_node(&apg_root, layers::Layer::Solution, "system", "checkout", "");
    write_layer_node(&apg_root, layers::Layer::Global, "constraint", "law", "");

    // The fixture's code universe already lives in `db.lbug` above — the sole
    // code-identity source `code_universes` reads — then the durable authored
    // rows are projected through the funnel (`layers::ingest_tree` +
    // `artifacts::reingest_layers`). The code graph above holds no authored
    // rows, so the detach set is empty.
    let (scanned, planned) = artifacts::code_universes(&apg_root).unwrap();
    let records = layers::ingest_tree(&apg_root, &scanned, &planned).unwrap();
    artifacts::reingest_layers(&apg_root, &std::collections::BTreeSet::new(), &records).unwrap();
}

/// e2e tier -- real I/O: every test here writes/reads the transient tier
/// mirrors on disk and opens `db.lbug`. Each is `#[ignore]`d, so a plain
/// `cargo test` never runs one; the only entry point is the named guard
/// `cargo test-e2e` (= `cargo test tests::e2e:: -- --ignored`).
mod e2e {
    use super::*;

    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn wont_fix_is_not_terminal_until_reviewer_resolves() {
        let (apg_root, repo, _wt) = fixture("wont-fix");

        // A transient plan with a task, plus an open Feedback reviewing it.
        let path = specs::plan_jsonl_path(&apg_root, "foo");
        let records = vec![
            Record::Plan {
                fqn: "foo/plan".to_string(),
                title: "Foo".to_string(),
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
                status: "pending".to_string(),
            },
            Record::AssignedTo {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "agent.go-frontend-implementer".to_string(),
            },
            Record::ModuleModify {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "github.com/x/y".to_string(),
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
            Record::Feedback {
                fqn: "foo/feedback-1".to_string(),
                body: "x".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-1".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
            },
        ];
        // Seeded through the funnel (auto-committed on the branch, DB fresh).
        artifacts::write_jsonl_and_reingest(&apg_root, &path, "foo", &records).unwrap();

        // Writer actions with --wont-fix: a *proposal*, not terminal.
        set_feedback_at(
            &apg_root,
            "foo/feedback-1",
            "foo",
            "actioned",
            Some("wont-fix".to_string()),
        )
        .unwrap();
        let recs = specs::read_jsonl(&path).unwrap();
        let f = recs
            .iter()
            .find_map(|r| match r {
                Record::Feedback {
                    fqn,
                    status,
                    disposition,
                    ..
                } if fqn == "foo/feedback-1" => Some((status.clone(), disposition.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(f, ("actioned".to_string(), "wont-fix".to_string()));

        // A wont-fix actioned item is NOT terminal: the reviewer must approve.
        // Reject reopens it (writer must rework).
        set_feedback_at(
            &apg_root,
            "foo/feedback-1",
            "foo",
            "open",
            Some("rejected".to_string()),
        )
        .unwrap();
        let recs = specs::read_jsonl(&path).unwrap();
        let f = recs
            .iter()
            .find_map(|r| match r {
                Record::Feedback {
                    fqn,
                    status,
                    disposition,
                    ..
                } if fqn == "foo/feedback-1" => Some((status.clone(), disposition.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(f, ("open".to_string(), "rejected".to_string()));

        // The reviewer may instead approve (resolve) — terminal.
        set_feedback_at(&apg_root, "foo/feedback-1", "foo", "resolved", None).unwrap();
        let recs = specs::read_jsonl(&path).unwrap();
        let f = recs
            .iter()
            .find_map(|r| match r {
                Record::Feedback { fqn, status, .. } if fqn == "foo/feedback-1" => {
                    Some(status.clone())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(f, "resolved");

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn first_review_without_transient_files_numbers_feedback_1() {
        // Numbering quirk fix (note-27): the shared `<project>/feedback-<n>`
        // namespace starts at 1 even when NO transient file exists yet — a
        // plan-less project reviewing a durable/code node. The first review
        // must land `foo/feedback-1` (never `feedback-0`); a second review
        // lands `foo/feedback-2` (the counter is shared across mirrors).
        let (apg_root, repo, _wt) = fixture("first-number");

        // The fixture starts with no plan store and no tier mirrors at all.
        for f in specs::project_transient_files(&apg_root, "foo") {
            assert!(
                !f.exists(),
                "fixture must start with no transient file: {}",
                f.display()
            );
        }

        // First review: a code node → the implementation tier mirror.
        let p = parse_args(&[
            "github.com/x/y.Store".to_string(),
            "--body".to_string(),
            "code review".to_string(),
            "--project".to_string(),
            "foo".to_string(),
        ]);
        apply_review_add(&apg_root, &p).unwrap();

        // Second review: a durable node → the requirements tier mirror.
        let p = parse_args(&[
            "requirements.requirement.timer".to_string(),
            "--body".to_string(),
            "req review".to_string(),
            "--project".to_string(),
            "foo".to_string(),
        ]);
        apply_review_add(&apg_root, &p).unwrap();

        // The mirrors carry feedback-1 then feedback-2 — no 0 slot.
        let impl_mirror = apg_root
            .join(specs::TRANS)
            .join("implementation")
            .join("foo.jsonl");
        let req_mirror = apg_root
            .join(specs::TRANS)
            .join("requirements")
            .join("foo.jsonl");
        let impl_recs = specs::read_jsonl(&impl_mirror).unwrap();
        let req_recs = specs::read_jsonl(&req_mirror).unwrap();
        assert!(
            impl_recs.iter().any(|r| matches!(
                r,
                Record::Feedback { fqn, .. } if fqn == "foo/feedback-1"
            )),
            "the first review of a plan-less project must number feedback-1"
        );
        assert!(
            req_recs.iter().any(|r| matches!(
                r,
                Record::Feedback { fqn, .. } if fqn == "foo/feedback-2"
            )),
            "the second review must number feedback-2"
        );

        // Both round-trip into the branch DB; the 0 slot never exists.
        let db = artifacts::ArtifactDb::open(&apg_root).unwrap();
        assert!(db.has_node("foo/feedback-1"), "feedback-1 node dropped");
        assert!(db.has_node("foo/feedback-2"), "feedback-2 node dropped");
        assert!(
            !db.has_node("foo/feedback-0"),
            "feedback-0 must never be created"
        );
        let out = db
            .conn()
            .unwrap()
            .query("MATCH (:Feedback {fqn: 'foo/feedback-1'})-[:Reviews]->(n) RETURN n.fqn")
            .unwrap()
            .to_string();
        assert!(
            out.contains("github.com/x/y.Store"),
            "feedback-1 reviews edge dropped: {out}"
        );
        let out = db
            .conn()
            .unwrap()
            .query("MATCH (:Feedback {fqn: 'foo/feedback-2'})-[:Reviews]->(n) RETURN n.fqn")
            .unwrap()
            .to_string();
        assert!(
            out.contains("requirements.requirement.timer"),
            "feedback-2 reviews edge dropped: {out}"
        );
        drop(db);

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn review_add_roundtrips_reviews_edge_to_task_and_code() {
        // `apg review add <target>` attaches an open Feedback with a Reviews
        // edge; the edge survives the re-ingest for both a plan/task target
        // and a code target (which needs an explicit --project). Both halves
        // land in `.trans` — the plan store for the task, the implementation
        // tier mirror for the code node.
        let (apg_root, repo, _wt) = fixture("roundtrip");

        // A transient plan with one task.
        let path = specs::plan_jsonl_path(&apg_root, "foo");
        let records = vec![
            Record::Plan {
                fqn: "foo/plan".to_string(),
                title: "Foo".to_string(),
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
                status: "pending".to_string(),
            },
            Record::AssignedTo {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "agent.go-frontend-implementer".to_string(),
            },
            Record::ModuleModify {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "github.com/x/y".to_string(),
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

        // Review the task (a plan target — routes to the transient plan
        // store, co-located with the plan records).
        let p = parse_args(&[
            "foo/plan.phase-01.task-1".to_string(),
            "--body".to_string(),
            "task review".to_string(),
        ]);
        apply_review_add(&apg_root, &p).unwrap();

        // Review a code node (needs --project — routes to the implementation
        // tier mirror, NOT the plan file).
        let p = parse_args(&[
            "github.com/x/y.Store".to_string(),
            "--body".to_string(),
            "code review".to_string(),
            "--project".to_string(),
            "foo".to_string(),
        ]);
        apply_review_add(&apg_root, &p).unwrap();

        // The Feedback nodes round-trip WITH their Reviews edges.
        let db = artifacts::ArtifactDb::open(&apg_root).unwrap();
        assert!(db.has_node("foo/feedback-1"), "feedback-1 node dropped");
        assert!(db.has_node("foo/feedback-2"), "feedback-2 node dropped");
        let out = db
            .conn()
            .unwrap()
            .query("MATCH (:Feedback {fqn: 'foo/feedback-1'})-[:Reviews]->(n) RETURN n.fqn")
            .unwrap()
            .to_string();
        assert!(
            out.contains("foo/plan.phase-01.task-1"),
            "task reviews edge dropped: {out}"
        );
        let out = db
            .conn()
            .unwrap()
            .query("MATCH (:Feedback {fqn: 'foo/feedback-2'})-[:Reviews]->(n:Struct) RETURN n.fqn")
            .unwrap()
            .to_string();
        assert!(
            out.contains("github.com/x/y.Store"),
            "code reviews edge dropped: {out}"
        );
        drop(db);

        // Both halves live in `.trans`: the task review in the plan store,
        // the code review in the implementation tier mirror — and the legacy
        // durable stores never exist.
        let task_recs = specs::read_jsonl(&specs::plan_jsonl_path(&apg_root, "foo")).unwrap();
        assert!(
            task_recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-1" && to == "foo/plan.phase-01.task-1"
            )),
            "task review must co-locate with the plan records"
        );
        let impl_mirror = apg_root
            .join(specs::TRANS)
            .join("implementation")
            .join("foo.jsonl");
        let code_recs = specs::read_jsonl(&impl_mirror).unwrap();
        assert!(
            code_recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-2" && to == "github.com/x/y.Store"
            )),
            "code review must land in the implementation tier mirror"
        );
        assert!(
            !apg_root.join("specs").exists(),
            "apg/specs must never be written"
        );
        assert!(
            !apg_root.join("notes").exists(),
            "apg/notes must never be written"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn review_add_roundtrips_reviews_edge_to_note() {
        // A review of a durable `Note` target must land a
        // `Feedback-[:Reviews]->Note` edge in db.lbug. Before the Reviews-only
        // `(Feedback, Note)` pair existed, `rel_pair_allowed` refused the pair
        // and `merge_edge` silently dropped the edge — the Feedback survived
        // but `apg review list` could not show it.
        let (apg_root, repo, _wt) = fixture("note-roundtrip");

        let p = parse_args(&[
            "implementation.note.design".to_string(),
            "--body".to_string(),
            "note review".to_string(),
            "--project".to_string(),
            "foo".to_string(),
        ]);
        apply_review_add(&apg_root, &p).unwrap();

        // A fresh DB read (equivalent to a new apg_query process) sees both the
        // Feedback node and the Reviews edge to the Note.
        let db = artifacts::ArtifactDb::open(&apg_root).unwrap();
        assert!(db.has_node("foo/feedback-1"), "feedback-1 node dropped");
        let out = db
            .conn()
            .unwrap()
            .query("MATCH (:Feedback {fqn: 'foo/feedback-1'})-[:Reviews]->(n:Note) RETURN n.fqn")
            .unwrap()
            .to_string();
        assert!(
            out.contains("implementation.note.design"),
            "note reviews edge dropped: {out}"
        );
        drop(db);

        // Both halves live in the implementation tier mirror (the reviewed
        // node's tier), not the plan store.
        let mirror = apg_root
            .join(specs::TRANS)
            .join("implementation")
            .join("foo.jsonl");
        let recs = specs::read_jsonl(&mirror).unwrap();
        assert!(
            recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-1" && to == "implementation.note.design"
            )),
            "the note review must land in the implementation tier mirror"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn review_add_routes_to_transient_mirrors_and_never_commits() {
        // Transience enforcement (SPEC §5): a review of a durable layer node,
        // a code node, and a plan node each lands its Feedback + Reviews
        // halves under `apg/.trans/` — the tier mirror of the attached node
        // (requirements/implementation) or the plan store — never in
        // `apg/specs/`/`apg/notes/`, never polluting the committed node file,
        // and never committed (the branch HEAD does not move).
        let (apg_root, repo, _wt) = fixture("mirrors");

        // The durable side of the requirement review: the node file in the
        // layers store (committed identity — must stay untouched).
        let req_file = apg::layers::node_file_path(
            &apg_root,
            apg::layers::Layer::Requirements,
            "requirement",
            "timer",
        );
        std::fs::create_dir_all(req_file.parent().unwrap()).unwrap();
        let req_json = r#"{"name":"timer","type":"requirement","layer":"requirements","body":"x","properties":{},"out":[],"in":[]}"#;
        std::fs::write(&req_file, req_json).unwrap();
        // The untracked node file dirties the worktree tree: re-record the
        // scan_meta as dirty so the branch DB stays fresh under the mutations
        // (a recorded dirty matching a dirty tree is fresh — git.rs).
        testutil::write_scan_meta(
            &apg_root,
            Some(&repo.head_sha()),
            false,
            "2026-09-07T00:00:00Z",
        );

        // A transient plan with one task (plan-family target).
        let path = specs::plan_jsonl_path(&apg_root, "foo");
        let records = vec![
            Record::Plan {
                fqn: "foo/plan".to_string(),
                title: "Foo".to_string(),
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
                status: "pending".to_string(),
            },
            Record::AssignedTo {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "agent.go-frontend-implementer".to_string(),
            },
            Record::ModuleModify {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "github.com/x/y".to_string(),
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
        let head_before = repo.head_sha();

        // 1. A durable requirement (--project required: layer FQNs carry no
        //    project prefix) → the requirements tier mirror.
        let p = parse_args(&[
            "requirements.requirement.timer".to_string(),
            "--body".to_string(),
            "req review".to_string(),
            "--project".to_string(),
            "foo".to_string(),
        ]);
        apply_review_add(&apg_root, &p).unwrap();

        // 2. A code node → the implementation tier mirror.
        let p = parse_args(&[
            "github.com/x/y.Store".to_string(),
            "--body".to_string(),
            "code review".to_string(),
            "--project".to_string(),
            "foo".to_string(),
        ]);
        apply_review_add(&apg_root, &p).unwrap();

        // 3. A plan task → the plan store (co-located with the plan records).
        let p = parse_args(&[
            "foo/plan.phase-01.task-1".to_string(),
            "--body".to_string(),
            "task review".to_string(),
        ]);
        apply_review_add(&apg_root, &p).unwrap();

        // Both halves land in the tier dir of the attached node.
        let req_mirror = apg_root
            .join(specs::TRANS)
            .join("requirements")
            .join("foo.jsonl");
        let impl_mirror = apg_root
            .join(specs::TRANS)
            .join("implementation")
            .join("foo.jsonl");
        let req_recs = specs::read_jsonl(&req_mirror).unwrap();
        assert!(
            req_recs
                .iter()
                .any(|r| matches!(r, Record::Feedback { fqn, .. } if fqn == "foo/feedback-1")),
            "requirement review Feedback must land in the requirements mirror"
        );
        assert!(
            req_recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-1" && to == "requirements.requirement.timer"
            )),
            "requirement review Reviews edge must land beside its Feedback"
        );
        let impl_recs = specs::read_jsonl(&impl_mirror).unwrap();
        assert!(
            impl_recs
                .iter()
                .any(|r| matches!(r, Record::Feedback { fqn, .. } if fqn == "foo/feedback-2")),
            "code review Feedback must land in the implementation mirror"
        );
        assert!(
            impl_recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-2" && to == "github.com/x/y.Store"
            )),
            "code review Reviews edge must land beside its Feedback"
        );
        let plan_recs = specs::read_jsonl(&path).unwrap();
        assert!(
            plan_recs
                .iter()
                .any(|r| matches!(r, Record::Feedback { fqn, .. } if fqn == "foo/feedback-3")),
            "task review Feedback must co-locate with the plan records"
        );
        assert!(
            plan_recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-3" && to == "foo/plan.phase-01.task-1"
            )),
            "task review Reviews edge must land beside its Feedback"
        );

        // Never in the legacy durable stores; the committed node file is
        // byte-identical (transient references never pollute node files).
        assert!(
            !apg_root.join("specs").exists(),
            "apg/specs must never be written"
        );
        assert!(
            !apg_root.join("notes").exists(),
            "apg/notes must never be written"
        );
        assert_eq!(
            std::fs::read_to_string(&req_file).unwrap(),
            req_json,
            "the durable node file must never carry transient references"
        );

        // Review state dies with the branch: nothing was committed.
        assert_eq!(
            repo.head_sha(),
            head_before,
            "feedback writes are transient — the branch HEAD must not move"
        );

        // The write-throughs re-ingested every mirror: all three feedback
        // nodes + their edges are in the branch DB, and the requirement
        // review pairs against the durable node.
        let db = artifacts::ArtifactDb::open(&apg_root).unwrap();
        for f in ["foo/feedback-1", "foo/feedback-2", "foo/feedback-3"] {
            assert!(db.has_node(f), "{f} must survive the re-ingest");
        }
        let out = db
            .conn()
            .unwrap()
            .query(
                "MATCH (:Feedback {fqn: 'foo/feedback-1'})-[:Reviews]->(:Requirement {fqn: 'requirements.requirement.timer'}) RETURN count(*)",
            )
            .unwrap()
            .to_string();
        assert_eq!(
            out.lines().last().map(str::trim),
            Some("1"),
            "the requirement review must pair against the durable node: {out}"
        );
        drop(db);

        // Status updates also find feedback across the mirrors: action the
        // mirror-resident review (feedback-1, requirements mirror).
        set_feedback_at(
            &apg_root,
            "foo/feedback-1",
            "foo",
            "actioned",
            Some("fixed".to_string()),
        )
        .unwrap();
        let req_recs = specs::read_jsonl(&req_mirror).unwrap();
        let f = req_recs
            .iter()
            .find_map(|r| match r {
                Record::Feedback {
                    fqn,
                    status,
                    disposition,
                    ..
                } if fqn == "foo/feedback-1" => Some((status.clone(), disposition.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(f, ("actioned".to_string(), "fixed".to_string()));
        assert_eq!(
            repo.head_sha(),
            head_before,
            "feedback status writes are transient too"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn review_all_tier_mirrors_and_status_verbs_never_commit() {
        // Transience surface completion (SPEC §5): the task-1 test covers the
        // requirements/implementation tier mirrors, the plan store, and one
        // action; this closes the rest — a review of a domain, a solution,
        // and a global target each land their Feedback + Reviews halves in
        // that tier's `.trans` mirror, and the action/resolve/reject status
        // verbs write through the same transient files. Review state dies
        // with the branch: the project branch HEAD (where an auto-commit
        // would land), the main HEAD, and the tree all stay untouched.
        let (apg_root, repo, wt) = fixture("all-tiers");
        let head_before = repo.head_sha();
        let branch_head_before = wt_head(&wt);

        // Seed the plan store (the realistic project shape — a plan exists
        // before any review) so the shared feedback namespace starts at
        // `feedback-1` (the task-1 fixture does the same).
        let plan_path = specs::plan_jsonl_path(&apg_root, "foo");
        artifacts::write_jsonl_and_reingest(
            &apg_root,
            &plan_path,
            "foo",
            &[Record::Plan {
                fqn: "foo/plan".to_string(),
                title: "Foo".to_string(),
                strategy: String::new(),
            }],
        )
        .unwrap();

        // One review per untested tier mirror (the fixture DB carries one
        // durable node per file-backed tier).
        for (target, tier, n) in [
            ("domain.entity.order", "domain", 1u64),
            ("solution.system.checkout", "solution", 2),
            ("global.constraint.law", "global", 3),
        ] {
            let p = parse_args(&[
                target.to_string(),
                "--body".to_string(),
                format!("{tier} review"),
                "--project".to_string(),
                "foo".to_string(),
            ]);
            apply_review_add(&apg_root, &p).unwrap();

            // Both halves land in the tier dir of the attached node.
            let mirror = apg_root.join(specs::TRANS).join(tier).join("foo.jsonl");
            let recs = specs::read_jsonl(&mirror).unwrap();
            assert!(
                recs.iter().any(|r| matches!(
                    r,
                    Record::Feedback { fqn, .. } if fqn == &format!("foo/feedback-{n}")
                )),
                "{tier} mirror must carry feedback-{n}"
            );
            assert!(
                recs.iter().any(|r| matches!(
                    r,
                    Record::Reviews { from, to }
                        if from == &format!("foo/feedback-{n}") && to == target
                )),
                "{tier} mirror must carry the Reviews edge beside its Feedback"
            );
        }

        // The status verbs find feedback across the mirrors and write through
        // the same transient files: action, resolve (terminal), reject.
        set_feedback_at(
            &apg_root,
            "foo/feedback-1",
            "foo",
            "actioned",
            Some("fixed".to_string()),
        )
        .unwrap();
        set_feedback_at(&apg_root, "foo/feedback-2", "foo", "resolved", None).unwrap();
        set_feedback_at(
            &apg_root,
            "foo/feedback-3",
            "foo",
            "open",
            Some("rejected".to_string()),
        )
        .unwrap();
        let status_of = |recs: &[Record], fqn: &str| -> (String, String) {
            recs.iter()
                .find_map(|r| match r {
                    Record::Feedback {
                        fqn: f,
                        status,
                        disposition,
                        ..
                    } if f == fqn => Some((status.clone(), disposition.clone())),
                    _ => None,
                })
                .unwrap()
        };
        let dom = specs::read_jsonl(&apg_root.join(specs::TRANS).join("domain").join("foo.jsonl"))
            .unwrap();
        let sol = specs::read_jsonl(
            &apg_root
                .join(specs::TRANS)
                .join("solution")
                .join("foo.jsonl"),
        )
        .unwrap();
        let glo = specs::read_jsonl(&apg_root.join(specs::TRANS).join("global").join("foo.jsonl"))
            .unwrap();
        assert_eq!(
            status_of(&dom, "foo/feedback-1"),
            ("actioned".to_string(), "fixed".to_string())
        );
        assert_eq!(
            status_of(&sol, "foo/feedback-2"),
            ("resolved".to_string(), String::new())
        );
        assert_eq!(
            status_of(&glo, "foo/feedback-3"),
            ("open".to_string(), "rejected".to_string())
        );

        // Never in the legacy durable stores.
        assert!(
            !apg_root.join("specs").exists(),
            "apg/specs must never be written"
        );
        assert!(
            !apg_root.join("notes").exists(),
            "apg/notes must never be written"
        );

        // Review state dies with the branch: nothing was committed.
        assert_eq!(
            wt_head(&wt),
            branch_head_before,
            "feedback writes are transient — the project branch HEAD must not move"
        );
        assert_eq!(
            repo.head_sha(),
            head_before,
            "feedback writes must never move the main HEAD either"
        );
        assert!(
            repo.is_clean(),
            "the tree must stay clean — the mirrors are gitignored"
        );

        testutil::remove(&repo);
    }

    /// `cmd_review` dispatches exactly
    /// `add`/`action`/`resolve`/`reject`/`list`, rejects any other subcommand,
    /// and the feedback body is immutable across the status verbs (only
    /// status/disposition change). Review writes stay transient.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn review_surface_dispatch_unchanged() {
        let (apg_root, repo, wt) = fixture("surface");

        // No subcommand: usage names exactly the five verbs.
        let err = cmd_review(&[]).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("add|action|resolve|reject|list"), "{msg}");

        // Any other subcommand is rejected (no create/update/rm vocabulary).
        for bogus in ["update", "rm", "create", "attach"] {
            let err = cmd_review(&av(&[bogus])).unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("unknown apg review subcommand: {bogus}")),
                "{err}"
            );
        }

        let head_before = repo.head_sha();
        let branch_head_before = wt_head(&wt);

        // One cwd hold for the whole surface: `cmd_review` resolves `apg/`
        // by walking up from cwd, so every command fits under a single
        // `CWD_LOCK` acquisition instead of one per call. The test's own
        // work is sub-second; it was the five separate re-queues on the
        // process-wide lock that pushed it past libtest's 60s warning.
        with_cwd(&wt, || {
            // `add` dispatches and routes the Feedback + Reviews halves to
            // the attached node's tier mirror.
            cmd_review(&av(&[
                "add",
                "domain.entity.order",
                "--body",
                "surface body",
                "--project",
                "foo",
            ]))
            .unwrap();
            let mirror = apg_root.join(specs::TRANS).join("domain").join("foo.jsonl");
            let (feedback_fqn, body) = {
                let recs = specs::read_jsonl(&mirror).unwrap();
                let feedback = recs
                    .iter()
                    .find_map(|r| match r {
                        Record::Feedback {
                            fqn, body, status, ..
                        } => Some((fqn.clone(), body.clone(), status.clone())),
                        _ => None,
                    })
                    .expect("add lands a Feedback record");
                assert_eq!(feedback.2, "open", "a new Feedback starts open");
                assert!(
                    recs.iter().any(|r| matches!(
                        r,
                        Record::Reviews { from, to }
                            if from == &feedback.0 && to == "domain.entity.order"
                    )),
                    "the Reviews edge lands beside its Feedback"
                );
                (feedback.0, feedback.1)
            };
            assert_eq!(body, "surface body");

            // `list` dispatches (read-only) — no store change.
            let mirror_before = std::fs::read_to_string(&mirror).unwrap();
            cmd_review(&av(&["list", "domain.entity.order"])).unwrap();
            assert_eq!(std::fs::read_to_string(&mirror).unwrap(), mirror_before);

            // `action` → `actioned`/`fixed`; the body never changes.
            cmd_review(&av(&["action", &feedback_fqn, "--fix"])).unwrap();
            assert_eq!(
                feedback_status(&mirror, &feedback_fqn),
                ("actioned".to_string(), "fixed".to_string())
            );
            assert_eq!(
                feedback_body(&mirror, &feedback_fqn),
                "surface body",
                "the feedback body is immutable across action"
            );

            // `reject` → back to `open`/`rejected`; body still immutable.
            cmd_review(&av(&["reject", &feedback_fqn])).unwrap();
            assert_eq!(
                feedback_status(&mirror, &feedback_fqn),
                ("open".to_string(), "rejected".to_string())
            );
            assert_eq!(feedback_body(&mirror, &feedback_fqn), "surface body");

            // `resolve` → terminal `resolved`; the prior disposition is preserved
            // (resolve passes no disposition — unchanged semantics); body immutable.
            cmd_review(&av(&["resolve", &feedback_fqn])).unwrap();
            assert_eq!(
                feedback_status(&mirror, &feedback_fqn),
                ("resolved".to_string(), "rejected".to_string())
            );
            assert_eq!(feedback_body(&mirror, &feedback_fqn), "surface body");
        });

        // Review writes stay transient: neither the main nor the project branch
        // HEAD moves and the tree stays clean.
        assert_eq!(repo.head_sha(), head_before, "the main HEAD must not move");
        assert_eq!(
            wt_head(&wt),
            branch_head_before,
            "the project branch HEAD must not move"
        );
        assert!(
            repo.is_clean(),
            "the mirror is gitignored — tree stays clean"
        );

        testutil::remove(&repo);
    }

    /// A Feedback whose target is removed **out of band** is a *retained*
    /// record, not a policed one: `feedback-follows-its-target`
    /// (`global.constraint.feedback-follows-its-target`) deletes an item
    /// together with its `Reviews` edge only through the paths it governs — an
    /// explicit removal (`apg node rm`) and a whole-tree scan that sees its
    /// target depart from the scanned tree — so an out-of-band target removal
    /// is the case the law does not police. This test constructs exactly that
    /// case through the **direct** `apg::layers::write_project` primitive,
    /// which writes and projects the node-file delta alone and never runs the
    /// explicit-removal cascade (`apg node rm` would delete the item and its
    /// `Reviews` edge in one operation).
    ///
    /// The branch DB projection drops the removed node and therefore cannot
    /// project the `Reviews` edge, while the transient record set still holds
    /// both halves — which is why `apg review list` reports the retained item
    /// and marks its absent target with the exact
    /// `<target> (removed target)` cell, and an item carrying no `Reviews`
    /// reference at all `(no target)`. The item still closes through the same
    /// `apg review reject|resolve <fqn>` surfaces as any other.
    ///
    /// Durable mutations are per-invocation: the reviewed node's add and
    /// removal each complete in their own invocation, inside the blocking
    /// worktree critical section (node-file write, exactly one commit, database
    /// projection), so no session is started, saved or ended. The transient
    /// `apg review …` writes take the same extended flock per invocation and
    /// need no live session either, so they run between the add (which the
    /// review attaches to) and the removal (which leaves the item retained).
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn review_list_marks_orphaned_target_and_closes_by_fqn() {
        let (apg_root, repo, wt) = fixture("orphan");

        // The reviewed node is seeded through the DIRECT primitive: the review
        // fixture's base is deliberately partial, so it is not whole-model
        // valid (a judgement `apg spec lint` and the merge gate make, not the
        // write boundary — that contract is pinned in `node_cmd_e2e`), and
        // review's own subject is the transient record set, not the durable
        // write path.
        apg::layers::write_project(
            &apg_root,
            &[testutil::node("requirements", "requirement", "gone")],
            &[],
        )
        .unwrap();

        // Review it while it exists: both halves land in the requirements
        // mirror and the Reviews edge resolves in the DB.
        let reviewed = spawn_apg(
            &[
                "review",
                "add",
                "requirements.requirement.gone",
                "--body",
                "orphan me",
                "--project",
                "foo",
            ],
            &wt,
        );
        assert!(
            reviewed.status.success(),
            "{}",
            String::from_utf8_lossy(&reviewed.stderr)
        );

        // Remove the reviewed node through the direct primitive, which bypasses
        // the explicit-removal cascade: `apg node rm` deletes the item and its
        // `Reviews` edge in one operation, so it cannot construct this retained
        // case. The primitive projects the node-file delta alone — the branch DB
        // drops the node and cannot project the `Reviews` edge — while the
        // transient record set keeps both halves.
        let gone_path = apg::layers::node_file_path(
            &apg_root,
            layers::Layer::Requirements,
            "requirement",
            "gone",
        );
        apg::layers::write_project(&apg_root, &[], &[gone_path]).unwrap();

        // The retained record is still reported, with the exact marker cell for
        // its now-absent target.
        let listed = spawn_apg(&["review", "list"], &wt);
        assert!(
            listed.status.success(),
            "{}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let out = String::from_utf8(listed.stdout).unwrap();
        assert!(
            out.lines().any(
                |l| l == "foo/feedback-1,open,,requirements.requirement.gone (removed target)"
            ),
            "the orphaned item must be listed with its removed-target marker: {out}"
        );

        // It still closes through the same reject/resolve-by-FQN surfaces as
        // any other item: reject is non-terminal (`open`, disposition
        // `rejected`) and the removed-target marker persists.
        let rejected = spawn_apg(&["review", "reject", "foo/feedback-1"], &wt);
        assert!(
            rejected.status.success(),
            "{}",
            String::from_utf8_lossy(&rejected.stderr)
        );
        let listed = spawn_apg(&["review", "list"], &wt);
        assert!(
            listed.status.success(),
            "{}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let out = String::from_utf8(listed.stdout).unwrap();
        assert!(
            out.lines().any(|l| l
                == "foo/feedback-1,open,rejected,requirements.requirement.gone (removed target)"),
            "rejecting by FQN must reach the orphaned item: {out}"
        );

        // Resolve turns it terminal (`resolved`), preserving the rejected
        // disposition, and the marker persists.
        let resolved = spawn_apg(&["review", "resolve", "foo/feedback-1"], &wt);
        assert!(
            resolved.status.success(),
            "{}",
            String::from_utf8_lossy(&resolved.stderr)
        );
        let listed = spawn_apg(&["review", "list"], &wt);
        assert!(
            listed.status.success(),
            "{}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let out = String::from_utf8(listed.stdout).unwrap();
        assert!(
            out.lines()
                .any(|l| l
                    == "foo/feedback-1,resolved,rejected,requirements.requirement.gone (removed target)"),
            "resolving by FQN must close the orphaned item: {out}"
        );

        // A Feedback record with no `Reviews` reference at all is still
        // reported, with an explicit `(no target)` marker in the target column,
        // never skipped.
        let mirror = apg_root
            .join(specs::TRANS)
            .join("requirements")
            .join("foo.jsonl");
        let mut recs = specs::read_jsonl(&mirror).unwrap();
        recs.push(Record::Feedback {
            fqn: "foo/feedback-2".to_string(),
            body: "no target".to_string(),
            status: "open".to_string(),
            disposition: String::new(),
        });
        artifacts::write_jsonl_and_reingest(&apg_root, &mirror, "foo", &recs).unwrap();

        let listed = spawn_apg(&["review", "list"], &wt);
        assert!(
            listed.status.success(),
            "{}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let out = String::from_utf8(listed.stdout).unwrap();
        assert!(
            out.lines().any(|l| l == "foo/feedback-2,open,,(no target)"),
            "a Feedback with no Reviews reference must be listed with a (no target) marker: {out}"
        );

        testutil::remove(&repo);
    }

    /// On the MAIN checkout (no project context) every
    /// review mutation refuses with the project-context refusal — the message
    /// begins `mutation refused —`, never target-not-found — even though the
    /// target is absent too: the guard runs before any target or feedback-store
    /// resolution. `review list` stays a legal read on main and succeeds.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn review_mutations_refuse_context_before_target_on_main() {
        let repo = Repo::new("review-main-context");
        // The read path opens the DB; an empty one with the full schema is
        // enough for `list` (no records on main's branch-local store).
        testutil::touch_db(&repo.apg_root());

        let assert_context_refusal = |out: &std::process::Output| {
            assert!(!out.status.success(), "the mutation must refuse");
            let msg = String::from_utf8_lossy(&out.stderr);
            assert!(
                msg.contains("mutation refused — "),
                "the refusal must be the project-context one, not target-not-found: {msg}"
            );
            assert!(msg.contains("branch `main`"), "{msg}");
            assert!(
                !msg.contains("does not exist in the graph"),
                "main's absent target must not be reported as an absent target: {msg}"
            );
            assert!(
                !msg.contains("not found in"),
                "main's absent feedback must not be reported as an absent item: {msg}"
            );
        };

        // `review add` with a plan-family target absent from main's graph: the
        // guard fires before the DB lookup.
        assert_context_refusal(&spawn_apg(
            &["review", "add", "ghost/plan.phase-01.task-1", "--body", "x"],
            &repo.root,
        ));

        // `action`/`resolve`/`reject` with an absent feedback fqn: the guard
        // fires before the transient-store search.
        for verb in ["action", "resolve", "reject"] {
            let mut args = vec!["review", verb, "ghost/feedback-1"];
            if verb == "action" {
                args.push("--fix");
            }
            assert_context_refusal(&spawn_apg(&args, &repo.root));
        }

        // `review list` is a legal read on main (a read is never a mutation
        // place) — the guard leaves it unguarded.
        let listed = spawn_apg(&["review", "list"], &repo.root);
        assert!(
            listed.status.success(),
            "review list must stay legal on main: {}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let out = String::from_utf8(listed.stdout).unwrap();
        assert!(
            out.starts_with("f.fqn,f.status,f.disposition,n.fqn"),
            "the list header must be printed: {out}"
        );

        testutil::remove(&repo);
    }

    /// On the MAIN checkout `apg review list` is a legal
    /// read of MAIN's own branch-local transient store — the content remainder
    /// beyond the bare exit-0 control. The Feedback record seeded in
    /// main's `.trans/plans/main.jsonl` (the branch name is the project key)
    /// is listed with its status, disposition and reviewed target, and no
    /// `mutation refused` text is printed.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn review_list_on_main_lists_main_branch_local_feedback() {
        let repo = Repo::new("review-main-list");
        let apg_root = repo.apg_root();
        // The read opens main's DB; seed it with the records so the reviewed
        // target resolves (an unprojected target would read `(removed target)`).
        testutil::touch_db(&apg_root);

        let records = vec![
            Record::Plan {
                fqn: "main/plan".to_string(),
                title: "Main plan".to_string(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "main/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
            },
            Record::Contains {
                from: "main/plan".to_string(),
                to: "main/plan.phase-01".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::Feedback {
                fqn: "main/feedback-1".to_string(),
                body: "main-branch review".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "main/feedback-1".to_string(),
                to: "main/plan.phase-01".to_string(),
            },
        ];
        // Main's own branch-local transient store, seeded with the plain JSONL
        // primitive — `write_jsonl_and_reingest` refuses on main by design.
        specs::write_jsonl(&specs::plan_jsonl_path(&apg_root, "main"), &records).unwrap();
        artifacts::reingest_layers(&apg_root, &std::collections::BTreeSet::new(), &records)
            .unwrap();

        let listed = spawn_apg(&["review", "list"], &repo.root);
        assert!(
            listed.status.success(),
            "review list must stay legal on main: {}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let stderr = String::from_utf8_lossy(&listed.stderr);
        assert!(!stderr.contains("mutation refused"), "{stderr}");
        let out = String::from_utf8(listed.stdout).unwrap();
        assert!(
            out.starts_with("f.fqn,f.status,f.disposition,n.fqn"),
            "the list header must be printed: {out}"
        );
        assert!(
            out.lines()
                .any(|l| l == "main/feedback-1,open,,main/plan.phase-01"),
            "main's own branch-local Feedback must be listed with its reviewed target: {out}"
        );

        testutil::remove(&repo);
    }

    /// Inside a project worktree the guard admits the
    /// mutation, so a genuinely absent target reports its own absence naming
    /// the searched project root and branch — distinct from the context
    /// refusal — and `review add` plus `review list` still succeed there.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn review_absent_target_names_searched_project_context() {
        let (_apg_root, repo, wt) = fixture("absent-context");
        let project_root = std::fs::canonicalize(&wt).unwrap();
        let searched_root = format!("project root {}", project_root.display());

        let assert_absent = |out: &std::process::Output, absent: &str| {
            assert!(!out.status.success(), "the absent {absent} must error");
            let msg = String::from_utf8_lossy(&out.stderr);
            assert!(msg.contains(absent), "the error must name it: {msg}");
            assert!(
                msg.contains(&searched_root),
                "the error must name the searched project root: {msg}"
            );
            assert!(
                msg.contains("on branch `foo`"),
                "the error must name the branch searched: {msg}"
            );
            assert!(
                !msg.contains("mutation refused"),
                "inside the project this is an absent-target error, not a context refusal: {msg}"
            );
        };

        // An absent plan-family target.
        assert_absent(
            &spawn_apg(
                &["review", "add", "ghost/plan.phase-01.task-1", "--body", "x"],
                &wt,
            ),
            "ghost/plan.phase-01.task-1",
        );

        // An absent feedback fqn for each status verb.
        for verb in ["action", "resolve", "reject"] {
            let mut args = vec!["review", verb, "foo/feedback-99"];
            if verb == "action" {
                args.push("--fix");
            }
            assert_absent(&spawn_apg(&args, &wt), "foo/feedback-99");
        }

        // The guard admits the worktree: a real review attaches and lists.
        let added = spawn_apg(
            &[
                "review",
                "add",
                "domain.entity.order",
                "--body",
                "in project",
                "--project",
                "foo",
            ],
            &wt,
        );
        assert!(
            added.status.success(),
            "review add must succeed in the project worktree: {}",
            String::from_utf8_lossy(&added.stderr)
        );
        let listed = spawn_apg(&["review", "list"], &wt);
        assert!(
            listed.status.success(),
            "review list must succeed in the project worktree: {}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let out = String::from_utf8(listed.stdout).unwrap();
        assert!(
            out.lines()
                .any(|l| l == "foo/feedback-1,open,,domain.entity.order"),
            "the attached review must list in the worktree: {out}"
        );

        testutil::remove(&repo);
    }

    /// `apg review list` opens the branch database in
    /// the **read-only** class rather than taking the exclusive read-write class
    /// a concurrent verdict/writer occupies. The test process holds both classes
    /// for the whole child run — a read-only reader, and a read-write handle
    /// that owns `db.lbug`'s exclusive lock (lbug refuses a second read-write
    /// open with `Could not set lock … Lock is held by PID …`) — and the child
    /// must still complete: its exit 0 plus the CSV header (printed only after
    /// its own database open succeeds) is the proof.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git/process); run via cargo test-e2e"]
    fn review_list_runs_beside_a_held_read_only_database() {
        let (apg_root, repo, wt) = fixture("readonly-concurrent");

        // A read-only reader and the exclusive read-write class, both held in
        // this process for the whole child run. A `review list` that took the
        // read-write class itself would fail against the held writer's lock.
        let reader = artifacts::ArtifactDb::open_read_only(&apg_root).unwrap();
        let writer = artifacts::ArtifactDb::open(&apg_root).unwrap();
        let listed = spawn_apg(&["review", "list"], &wt);
        assert!(
            listed.status.success(),
            "review list must complete beside a held read-only database: {}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let out = String::from_utf8(listed.stdout).unwrap();
        assert!(
            out.starts_with("f.fqn,f.status,f.disposition,n.fqn"),
            "the header is printed only after the concurrent reader's open: {out}"
        );
        drop(writer);
        drop(reader);

        testutil::remove(&repo);
    }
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

/// The `Vec<String>` argv shape `cmd_review` takes (the slice the top-level
/// dispatch hands it).
fn av(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

/// The `(status, disposition)` of `fqn` in a transient mirror.
fn feedback_status(mirror: &Path, fqn: &str) -> (String, String) {
    specs::read_jsonl(mirror)
        .unwrap()
        .iter()
        .find_map(|r| match r {
            Record::Feedback {
                fqn: f,
                status,
                disposition,
                ..
            } if f == fqn => Some((status.clone(), disposition.clone())),
            _ => None,
        })
        .expect("feedback record present")
}

/// The body of `fqn` in a transient mirror.
fn feedback_body(mirror: &Path, fqn: &str) -> String {
    specs::read_jsonl(mirror)
        .unwrap()
        .iter()
        .find_map(|r| match r {
            Record::Feedback { fqn: f, body, .. } if f == fqn => Some(body.clone()),
            _ => None,
        })
        .expect("feedback record present")
}
