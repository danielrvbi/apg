mod common;

use apg::graph::NodeKind;
use apg::ingest::*;
use apg::layers::NodeProperties;
use apg::schema::{Record, SCAN_HEAD};
use apg::testutil::{fixture_db_config, schema_db_at};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

fn srec(id: &str, parent: &str, name: &str, path: &str) -> Record {
    Record::Struct {
        id: id.to_string(),
        parent: parent.to_string(),
        name: name.to_string(),
        path: path.to_string(),
        start: 0,
        end: 1,
        start_line: 1,
        end_line: 1,
        properties: Default::default(),
    }
}

fn frec(id: &str, parent: &str, name: &str, path: &str) -> Record {
    Record::Function {
        id: id.to_string(),
        parent: parent.to_string(),
        name: name.to_string(),
        params: vec![],
        file: path.to_string(),
        path: path.to_string(),
        start: 0,
        end: 1,
        start_line: 1,
        end_line: 1,
    }
}

fn file_rec(path: &str, parent: &str, end_line: u32) -> Record {
    Record::File {
        path: path.to_string(),
        parent: parent.to_string(),
        start_line: 1,
        end_line,
    }
}

// -----------------------------------------------------------------------
// Real-DB oracle readers (phase-03 task-9). Non-#[test] harness helpers, so
// they live at the `mod tests` root and are shared by the whole module.
// -----------------------------------------------------------------------

/// Runs `query` against a DB file opened read-only and returns every row's
/// cells as strings (empty when the DB cannot be opened/queried).
fn db_rows(path: &Path, query: &str) -> Vec<Vec<String>> {
    let db = lbug::Database::new(path, fixture_db_config().read_only(true))
        .unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    let conn = lbug::Connection::new(&db).unwrap();
    let rows = conn
        .query(query)
        .map(|r| {
            r.map(|row| row.iter().map(|v| v.to_string()).collect::<Vec<String>>())
                .collect::<Vec<Vec<String>>>()
        })
        .unwrap_or_default();
    drop(conn);
    drop(db);
    rows
}

/// Every table's row count in a DB file opened read-only — the per-label
/// NODE counts AND the per-rel-type COUNTS in one map (`show_tables()`
/// enumerates both node and REL tables).
fn db_table_counts(path: &Path) -> std::collections::BTreeMap<String, i64> {
    let mut out = std::collections::BTreeMap::new();
    let tables = db_rows(path, "CALL show_tables() RETURN name, type");
    for row in tables {
        let table = row.first().cloned().unwrap_or_default();
        let kind = row.get(1).cloned().unwrap_or_default();
        let q = if kind == "REL" {
            format!("MATCH ()-[r:{table}]->() RETURN count(*)")
        } else {
            format!("MATCH (n:{table}) RETURN count(*)")
        };
        let n = db_rows(path, &q)
            .first()
            .and_then(|r| r.first())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(-1);
        out.insert(table, n);
    }
    out
}

/// The `UnresolvedTarget` rows of a DB file as `(fqn, category)`.
fn db_unresolved_rows(path: &Path) -> std::collections::BTreeSet<(String, String)> {
    db_rows(path, "MATCH (n:UnresolvedTarget) RETURN n.fqn, n.category")
        .into_iter()
        .map(|r| {
            (
                r.first().cloned().unwrap_or_default(),
                r.get(1).cloned().unwrap_or_default(),
            )
        })
        .collect()
}

/// The single `Scan` row of a DB file as `(sha, clean, key, at)`.
fn db_scan_row(path: &Path) -> (String, String, String, String) {
    let rows = db_rows(
        path,
        "MATCH (s:Scan) RETURN s.git_sha, s.git_clean, s.content_key, s.scanned_at",
    );
    assert_eq!(rows.len(), 1, "exactly one Scan row in {}", path.display());
    let r = &rows[0];
    (
        r.first().cloned().unwrap_or_default(),
        r.get(1).cloned().unwrap_or_default(),
        r.get(2).cloned().unwrap_or_default(),
        r.get(3).cloned().unwrap_or_default(),
    )
}

/// The `RETURN` projection of one code node table's full row — identity,
/// location where the model has one, classification, and the `status` flag a
/// planned row carries until it is realized.
fn code_table_projection(label: &str) -> &'static str {
    match label {
        "Module" => "n.fqn, n.status",
        "File" => "n.fqn, n.start_line, n.end_line, n.code_type, n.status",
        _ => "n.fqn, n.path, n.start, n.`end`, n.start_line, n.end_line, n.code_type, n.status",
    }
}

/// Every row of the four code node tables as a per-table row set — the
/// row-set half of the database oracle (codes are the rows a full rebuild and
/// a splice must agree on; `Language` is scaffolding and is scoped out).
fn db_code_rows(path: &Path) -> std::collections::BTreeMap<String, BTreeSet<Vec<String>>> {
    ["Module", "File", "Struct", "Function"]
        .into_iter()
        .map(|label| {
            let rows = db_rows(
                path,
                &format!("MATCH (n:{label}) RETURN {}", code_table_projection(label)),
            )
            .into_iter()
            .collect();
            (label.to_string(), rows)
        })
        .collect()
}

/// One code node table's row for `fqn`, asserted to exist exactly once — the
/// realized-row half of the database oracle.
fn db_node_row(path: &Path, label: &str, fqn: &str) -> Vec<String> {
    let rows = db_rows(
        path,
        &format!(
            "MATCH (n:{label} {{fqn: '{fqn}'}}) RETURN {}",
            code_table_projection(label)
        ),
    );
    assert_eq!(
        rows.len(),
        1,
        "exactly one {label} row for `{fqn}` in {}",
        path.display()
    );
    rows.into_iter().next().unwrap()
}

/// The `Contains` edges between two code labels as `(from, to)` pairs — the
/// incident-edge half of the database oracle.
fn db_contains_pairs(path: &Path, from: &str, to: &str) -> BTreeSet<Vec<String>> {
    db_rows(
        path,
        &format!("MATCH (a:{from})-[:Contains]->(b:{to}) RETURN a.fqn, b.fqn"),
    )
    .into_iter()
    .collect()
}

/// Every `Language` root row of a DB file as `{fqn}` — the scaffolding rows a
/// skipped language's replay must reproduce exactly.
fn db_language_rows(path: &Path) -> BTreeSet<Vec<String>> {
    db_rows(path, "MATCH (n:Language) RETURN n.fqn")
        .into_iter()
        .collect()
}

/// Every containment edge of a DB file as `(from label, from fqn, to label,
/// to fqn)` — the WHOLE `Contains` set, so a replayed language root or module
/// edge cannot go unnoticed.
fn db_containment_rows(path: &Path) -> BTreeSet<Vec<String>> {
    db_rows(
        path,
        "MATCH (a)-[:Contains]->(b) RETURN label(a), a.fqn, label(b), b.fqn",
    )
    .into_iter()
    .collect()
}

/// Bulk-loads `graph` into a real on-disk `db.lbug` at `path`: the schema half
/// is the process [`schema_db_at`] template copy (not a per-call
/// `create_schema`), and the data half is the same `build_load_files +
/// copy_from` full load the scan path uses — the database, not the JSONL
/// export, is the oracle.
fn build_db(path: &Path, graph: &apg::graph::Graph) {
    let ldir = path.parent().unwrap().join("load");
    std::fs::create_dir_all(&ldir).unwrap();
    apg::load::build_load_files(graph, &ldir).unwrap();
    let db = schema_db_at(path);
    let conn = lbug::Connection::new(&db).unwrap();
    apg::load::copy_from(&conn, &ldir).unwrap();
    drop(conn);
    drop(db);
}

/// Force the next scan onto a cold path: discard the redb fact store (+ its
/// -wal/-shm sidecars) and the transitional JSON records beside it, plus any
/// pre-cutover `facts/` directory. `facts.lock` is left in place.
fn clear_shared_fact_store(repo_root: &Path) {
    let store = repo_root.join(".git").join("apg");
    for name in [
        "facts.db",
        "facts.db-wal",
        "facts.db-shm",
        "manifest.json",
        "scan.json",
    ] {
        let _ = std::fs::remove_file(store.join(name));
    }
    for name in ["index", "facts"] {
        let _ = std::fs::remove_dir_all(store.join(name));
    }
}

/// e2e tier -- real I/O: these tests drive `ingest`/`ingest_with_reuse`,
/// whose `ingest_records` spools to `std::env::temp_dir()` (two of them also
/// stage real temp dirs of their own). Each is `#[ignore]`d, so a plain
/// `cargo test` never runs one; the only entry point is the named guard
/// `cargo test-e2e` (= `cargo test tests::e2e:: -- --ignored`).
mod e2e {
    use super::*;

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    // The empty-base (`None`) render passes each scanner path through verbatim,
    // so the cross-source duplicate must name both contributing paths.
    #[should_panic(expected = "FQN collision: `go.pkg.A` claimed by both `/x/a.go` and `/x/b.go`")]
    fn duplicate_fqn_panics() {
        let records = vec![
            Record::Module {
                fqn: "pkg".to_string(),
            },
            srec("n1", "pkg", "A", "/x/a.go"),
            srec("n2", "pkg", "A", "/x/b.go"),
        ];
        ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
            },
            None,
        );
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn module_shadowed_by_type_does_not_panic() {
        // Java permits a package `org.pkg.A` and a class `org.pkg.A` to coexist.
        // The type wins; the shadowed module is dropped and its Module→File edge
        // pruned (the File node stays, containing the units declared in it),
        // while unrelated modules, files, and edges survive.
        let records = vec![
            Record::Module {
                fqn: "org.pkg".to_string(),
            },
            Record::Module {
                fqn: "org.pkg.A".to_string(),
            },
            Record::Module {
                fqn: "org.pkg.A.deep".to_string(),
            },
            srec("n1", "org.pkg", "A", "/x/A.java"),
            srec("n2", "org.pkg.A.deep", "B", "/y/B.java"),
            file_rec("/x/A.java", "org.pkg", 30),
            file_rec("/y/B.java", "org.pkg.A.deep", 40),
            Record::Contains {
                from: "org.pkg".to_string(),
                to: "org.pkg.A".to_string(),
                properties: NodeProperties::default(),
            },
            Record::Contains {
                from: "org.pkg.A".to_string(),
                to: "org.pkg.A.deep".to_string(),
                properties: NodeProperties::default(),
            },
        ];
        let (graph, report) = ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "java",
                config: None,
                base: None,
            },
            None,
        );
        assert_eq!(report.shadowed_modules, 1);
        // PHASE_09: the module/type collision is at the ROOTED FQN — every
        // module is rooted under its `lang_switch` id (`java.`); the class
        // survives with its rooted canonical FQN.
        assert!(graph.nodes.contains_key("java.org.pkg.A"));
        assert_eq!(graph.nodes["java.org.pkg.A"].kind, NodeKind::Struct);
        // The parent package and the package nested under the shadowed name
        // survive; the shadowed package itself is not present.
        assert!(graph.nodes.contains_key("java.org.pkg"));
        assert!(graph.nodes.contains_key("java.org.pkg.A.deep"));
        assert!(graph.nodes.contains_key("java.org.pkg.A.deep.B"));
        // Files survive (their FQNs are absolute paths, never rooted) with
        // their own module·file·unit containment chains.
        assert!(graph.nodes.contains_key("/x/A.java"));
        assert!(graph.nodes.contains_key("/y/B.java"));
        assert_eq!(graph.nodes["/x/A.java"].kind, NodeKind::File);
        assert!(
            graph
                .contains
                .contains(&("java.org.pkg".to_string(), "/x/A.java".to_string()))
        );
        assert!(
            graph
                .contains
                .contains(&("/x/A.java".to_string(), "java.org.pkg.A".to_string()))
        );
        assert!(
            graph
                .contains
                .contains(&("java.org.pkg.A.deep".to_string(), "/y/B.java".to_string()))
        );
        assert!(
            graph
                .contains
                .contains(&("/y/B.java".to_string(), "java.org.pkg.A.deep.B".to_string()))
        );
        // But the shadowed package is not a parent: its Module→File edge and the
        // package chain through it are pruned.
        assert!(
            !graph
                .contains
                .contains(&("java.org.pkg.A".to_string(), "/x/A.java".to_string()))
        );
        assert!(!graph.contains.contains(&(
            "java.org.pkg.A".to_string(),
            "java.org.pkg.A.deep".to_string()
        )));
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn function_shadowed_by_struct_does_not_panic() {
        // A class in a shadowed package (`p.A.test` in package `p.A`) renders
        // the same FQN as a method of the class `p.A`; the struct wins and the
        // function is dropped. Function-vs-function still panics.
        let records = vec![
            Record::Module {
                fqn: "p".to_string(),
            },
            Record::Module {
                fqn: "p.A".to_string(),
            },
            srec("n1", "p", "A", "/x/A.java"),
            srec("n2", "p.A", "test", "/y/test.java"),
            frec("n3", "p.A", "test", "/x/A.java"),
            frec("n5", "p.A", "other", "/x/A.java"),
            file_rec("/x/A.java", "p", 60),
            file_rec("/y/test.java", "p.A", 20),
            Record::Contains {
                from: "p".to_string(),
                to: "p.A".to_string(),
                properties: NodeProperties::default(),
            },
            Record::Contains {
                from: "n1".to_string(),
                to: "n3".to_string(),
                properties: NodeProperties::default(),
            },
            Record::Contains {
                from: "n1".to_string(),
                to: "n5".to_string(),
                properties: NodeProperties::default(),
            },
        ];
        let (graph, report) = ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "java",
                config: None,
                base: None,
            },
            None,
        );
        // The struct `p.A.test` (from the shadowed package) wins over the
        // method `p.A.test`; the distinct method `p.A.other` survives.
        // PHASE_09: rooting changes only the CROSS-language case — the
        // within-language shadow counts are unchanged and the collision is at
        // the rooted FQN (`java.`).
        assert_eq!(report.shadowed_functions, 1);
        assert_eq!(report.shadowed_modules, 1);
        assert!(graph.nodes.contains_key("java.p.A.test"));
        assert_eq!(graph.nodes["java.p.A.test"].kind, NodeKind::Struct);
        assert!(graph.nodes.contains_key("java.p.A.other"));
        // The shadowed module is gone as a module — `java.p.A` exists only as
        // the winning struct — and the file in it survives but loses its
        // module parent chain (`java.p→java.p.A` module edge pruned).
        assert_eq!(graph.nodes["java.p.A"].kind, NodeKind::Struct);
        assert!(graph.nodes.contains_key("/x/A.java"));
        assert!(graph.nodes.contains_key("/y/test.java"));
        assert!(
            graph
                .contains
                .contains(&("java.p".to_string(), "/x/A.java".to_string()))
        );
        assert!(
            !graph
                .contains
                .contains(&("java.p".to_string(), "java.p.A".to_string()))
        );
        assert!(
            graph
                .contains
                .contains(&("/x/A.java".to_string(), "java.p.A".to_string()))
        );
        assert!(
            graph
                .contains
                .contains(&("/y/test.java".to_string(), "java.p.A.test".to_string()))
        );
        // The dropped function's containment (by struct and by file) is pruned;
        // the surviving function's edges stay.
        assert!(
            !graph
                .contains
                .contains(&("java.p.A".to_string(), "java.p.A.test".to_string()))
        );
        assert!(
            !graph
                .contains
                .contains(&("/x/A.java".to_string(), "java.p.A.test".to_string()))
        );
        assert!(
            graph
                .contains
                .contains(&("java.p.A".to_string(), "java.p.A.other".to_string()))
        );
        assert!(
            graph
                .contains
                .contains(&("/x/A.java".to_string(), "java.p.A.other".to_string()))
        );
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn module_replaces_unresolved_target() {
        // PHASE_09: rooting retires the original 'replaces' premise. A module's
        // identity is rooted (`java.tests`) while a foreign/unresolved name
        // stays verbatim (`tests`), so the module and the unresolved placeholder
        // no longer share an FQN — both survive, each with its own kind. (The
        // original behaviour, a real declaration superseding an
        // UnresolvedTarget placeholder at the SAME FQN, is still exercised by
        // `reuse_splice_reresolves_unresolved_edges_to_cached_real_nodes`.)
        let records = vec![
            Record::Unresolved {
                fqn: "tests".to_string(),
                category: Some("unknown".to_string()),
            },
            Record::Module {
                fqn: "tests".to_string(),
            },
        ];
        let (graph, _) = ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "java",
                config: None,
                base: None,
            },
            None,
        );
        // The module is rooted; the unresolved name is not.
        assert!(graph.nodes.contains_key("java.tests"));
        assert_eq!(graph.nodes["java.tests"].kind, NodeKind::Module);
        assert!(graph.nodes.contains_key("tests"));
        assert_eq!(graph.nodes["tests"].kind, NodeKind::UnresolvedTarget);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn lang_switch_classifies_and_renders_per_record() {
        // A multi-language scan merges several frontend streams, each preceded
        // by a `lang_switch` record. code_type classification uses each
        // record's language (ts test rules vs go test rules), and Go `init`
        // disambiguation applies only to Go declarations.
        let records = vec![
            Record::LangSwitch {
                language: "go".to_string(),
            },
            Record::Module {
                fqn: "github.com/x/y".to_string(),
            },
            srec("g1", "github.com/x/y", "Store", "/abs/store.go"),
            Record::Function {
                id: "g2".to_string(),
                parent: "github.com/x/y".to_string(),
                name: "init".to_string(),
                params: vec![],
                file: "/abs/store.go".to_string(),
                path: "/abs/store.go".to_string(),
                start: 1,
                end: 5,
                start_line: 1,
                end_line: 5,
            },
            file_rec("/abs/store.go", "github.com/x/y", 100),
            Record::LangSwitch {
                language: "ts".to_string(),
            },
            Record::Module {
                fqn: "@co/ui".to_string(),
            },
            srec("t1", "@co/ui.src.app", "App", "/proj/src/app.ts"),
            Record::Function {
                id: "t2".to_string(),
                parent: "@co/ui.src.app".to_string(),
                name: "init".to_string(),
                params: vec![],
                file: "/proj/src/app.ts".to_string(),
                path: "/proj/src/app.ts".to_string(),
                start: 1,
                end: 5,
                start_line: 1,
                end_line: 5,
            },
            file_rec("/proj/src/app.ts", "@co/ui", 30),
            file_rec("/proj/src/app.test.ts", "@co/ui", 20),
            srec("t3", "@co/ui.src.app", "Helper", "/proj/src/app.test.ts"),
            // Two further languages reuse the SAME module identity `apg`:
            // rooting keeps them distinct (`rust.apg` vs `py.apg`).
            Record::LangSwitch {
                language: "rust".to_string(),
            },
            Record::Module {
                fqn: "apg".to_string(),
            },
            Record::LangSwitch {
                language: "py".to_string(),
            },
            Record::Module {
                fqn: "apg".to_string(),
            },
        ];
        let (graph, report) = ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
            },
            None,
        );
        assert_eq!(report.skipped, 0);
        // PHASE_09: rooting makes a cross-language module-module FQN
        // collision impossible by construction, so nothing is shadowed.
        assert_eq!(
            report.shadowed_modules, 0,
            "rooting must keep rust.apg and py.apg distinct"
        );
        assert_eq!(report.shadowed_functions, 0);
        // Rooted module FQNs, one per language.
        for m in ["go.github.com/x/y", "ts.@co/ui", "rust.apg", "py.apg"] {
            assert_eq!(
                graph.nodes.get(m).map(|n| n.kind),
                Some(NodeKind::Module),
                "module `{m}` must be rooted under its language"
            );
        }
        // One Language node per `lang_switch` stream, bare id.
        for l in ["go", "ts", "rust", "py"] {
            assert_eq!(
                graph.nodes.get(l).map(|n| n.kind),
                Some(NodeKind::Language),
                "language root `{l}` must be materialised"
            );
        }
        // `Language -Contains-> Module` exactly once per module.
        for (lang, m) in [
            ("go", "go.github.com/x/y"),
            ("ts", "ts.@co/ui"),
            ("rust", "rust.apg"),
            ("py", "py.apg"),
        ] {
            assert!(
                graph.contains.contains(&(lang.to_string(), m.to_string())),
                "Language `{lang}` must contain `{m}`"
            );
        }
        // Rooted symbols inherit through `parent.name`; Go init is
        // file-disambiguated, the TS function named `init` is not.
        assert!(graph.nodes.contains_key("go.github.com/x/y.Store"));
        assert!(graph.nodes.contains_key("go.github.com/x/y.init#store.go"));
        assert!(graph.nodes.contains_key("ts.@co/ui.src.app.App"));
        assert!(graph.nodes.contains_key("ts.@co/ui.src.app.init"));
        // code_type is per-language: the Go store is src, the .test.ts file
        // (ts test rule) and its struct are test. File FQNs are paths.
        assert_eq!(graph.nodes["/abs/store.go"].code_type, "src");
        assert_eq!(graph.nodes["/proj/src/app.ts"].code_type, "src");
        assert_eq!(graph.nodes["/proj/src/app.test.ts"].code_type, "test");
        assert_eq!(graph.nodes["ts.@co/ui.src.app.Helper"].code_type, "test");
        // Module→File containment is rooted too.
        assert!(
            graph
                .contains
                .contains(&("go.github.com/x/y".to_string(), "/abs/store.go".to_string())),
            "the rooted module must contain its file"
        );
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn scan_meta_record_becomes_scan_node() {
        // `apg scan` leads the stream with a scan_meta record (git state at
        // scan time); the ingestor turns it into the `scan/HEAD` Scan node.
        let records = vec![
            Record::ScanMeta {
                git_sha: Some("abc123".to_string()),
                git_clean: Some(true),
                content_key: Some("deadbeef".to_string()),
                modules: String::new(),
                scanned_at: "2026-09-07T00:00:00Z".to_string(),
            },
            Record::Module {
                fqn: "github.com/x/y".to_string(),
            },
        ];
        let (graph, _) = ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
            },
            None,
        );
        let n = &graph.nodes[SCAN_HEAD];
        assert_eq!(n.kind, NodeKind::Scan);
        assert_eq!(n.git_sha.as_deref(), Some("abc123"));
        assert_eq!(n.git_clean, Some(true));
        assert_eq!(
            n.content_key.as_deref(),
            Some("deadbeef"),
            "the stream's content-identity key must reach the DB Scan node"
        );
        assert_eq!(n.scanned_at.as_deref(), Some("2026-09-07T00:00:00Z"));

        // A non-git scan emits a scan_meta with no git fields; the node still
        // records the timestamp.
        let (graph, _) = ingest(
            vec![Record::ScanMeta {
                git_sha: None,
                git_clean: None,
                content_key: None,
                modules: String::new(),
                scanned_at: "2026-09-07T00:00:00Z".to_string(),
            }],
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
            },
            None,
        );
        let n = &graph.nodes[SCAN_HEAD];
        assert_eq!(n.kind, NodeKind::Scan);
        assert_eq!(n.git_sha, None);
        assert_eq!(n.git_clean, None);
        assert_eq!(n.content_key, None);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn end_to_end_ingest_resolves_edges() {
        let records = vec![
            Record::Module {
                fqn: "github.com/x/y".to_string(),
            },
            srec("n1", "github.com/x/y", "Store", "/abs/store.go"),
            frec("n2", "github.com/x/y", "Compute", "/abs/store.go"),
            Record::Function {
                id: "n2b".to_string(),
                parent: "github.com/x/y.Store".to_string(),
                name: "Get".to_string(),
                params: vec![],
                file: "/abs/store.go".to_string(),
                path: "/abs/store.go".to_string(),
                start: 1,
                end: 50,
                start_line: 1,
                end_line: 50,
            },
            file_rec("/abs/store.go", "github.com/x/y", 100),
            Record::Unresolved {
                fqn: "fmt.Errorf".to_string(),
                category: Some("stdlib".to_string()),
            },
            Record::Contains {
                from: "n1".to_string(),
                to: "n2b".to_string(),
                properties: NodeProperties::default(),
            },
            Record::UnresolvedCall {
                from: "n2".to_string(),
                to: "fmt.Errorf".to_string(),
                target_type: String::new(),
            },
        ];
        let (graph, report) = ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
            },
            None,
        );
        assert_eq!(report.skipped, 0);
        // PHASE_09: every module/symbol FQN is rooted under the scan's
        // `lang_switch` id (`go.`); the unresolved target stays verbatim.
        assert!(graph.nodes.contains_key("go.github.com/x/y.Store"));
        assert!(graph.nodes.contains_key("go.github.com/x/y.Compute"));
        assert!(graph.nodes.contains_key("go.github.com/x/y.Store.Get"));
        assert!(graph.nodes.contains_key("fmt.Errorf"));
        // File layer: module contains the file, the file contains its units,
        // and methods stay under their struct.
        assert!(
            graph
                .contains
                .contains(&("go.github.com/x/y".to_string(), "/abs/store.go".to_string()))
        );
        assert!(graph.contains.contains(&(
            "/abs/store.go".to_string(),
            "go.github.com/x/y.Store".to_string()
        )));
        assert!(graph.contains.contains(&(
            "/abs/store.go".to_string(),
            "go.github.com/x/y.Compute".to_string()
        )));
        assert!(!graph.contains.contains(&(
            "go.github.com/x/y".to_string(),
            "go.github.com/x/y.Store".to_string()
        )));
        assert!(graph.contains.contains(&(
            "go.github.com/x/y.Store".to_string(),
            "go.github.com/x/y.Store.Get".to_string()
        )));
        assert!(graph.unresolved_calls.contains(&(
            "go.github.com/x/y.Compute".to_string(),
            "fmt.Errorf".to_string(),
            String::new()
        )));
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn planned_node_lands_with_parent_contains() {
        // A plan-side planned_node record lands as an Implementation node with
        // `status: planned` (no location); a `parent` names the containing node
        // via a Contains edge (a valid File→Struct pair).
        let records = vec![
            Record::PlannedNode {
                fqn: "/abs/gateway.go".to_string(),
                kind: "file".to_string(),
                name: "gateway.go".to_string(),
                parent: String::new(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/gateway".to_string(),
                kind: "struct".to_string(),
                name: "Gateway".to_string(),
                parent: "/abs/gateway.go".to_string(),
            },
        ];
        let (graph, _) = ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
            },
            None,
        );
        // The planned node lands as a Struct with status=planned (no location).
        let fqn = "github.com/x/gateway".to_string();
        assert_eq!(graph.nodes[&fqn].kind, NodeKind::Struct);
        assert_eq!(graph.nodes[&fqn].status.as_deref(), Some("planned"));
        assert!(graph.nodes[&fqn].location.is_none());
        assert_eq!(
            graph.nodes["/abs/gateway.go"].status.as_deref(),
            Some("planned")
        );
        // The planned File→Struct containment lands (a valid Contains pair).
        assert!(
            graph
                .contains
                .contains(&("/abs/gateway.go".to_string(), fqn))
        );
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn scanner_replace_supersedes_planned_node_and_keeps_edges() {
        // The scanner-replace (PlanExecution-SPEC.md): a real declaration at a
        // planned FQN supersedes the planned node (status cleared, location
        // filled), and FQN-keyed incident edges (implemented-by) re-point to
        // the real node automatically — the why-to-code chain resolves to real
        // code.
        let records = vec![
            Record::Module {
                fqn: "github.com/x/y".to_string(),
            },
            // The scanner's real declaration of the planned FQN.
            srec("n1", "github.com/x/y", "Gateway", "/abs/gateway.go"),
            file_rec("/abs/gateway.go", "github.com/x/y", 50),
            // A solution component the planned node is implemented-by.
            Record::Component {
                fqn: "solution.component.checkout".to_string(),
                name: "checkout".to_string(),
                body: String::new(),
                properties: NodeProperties::default(),
            },
            Record::SpecImplementedBy {
                from: "solution.component.checkout".to_string(),
                to: "go.github.com/x/y.Gateway".to_string(),
                properties: NodeProperties::default(),
            },
            Record::PlannedNode {
                fqn: "go.github.com/x/y.Gateway".to_string(),
                kind: "struct".to_string(),
                name: "Gateway".to_string(),
                parent: String::new(),
            },
        ];
        let (graph, _) = ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
            },
            None,
        );
        let fqn = "go.github.com/x/y.Gateway".to_string();
        let node = &graph.nodes[&fqn];
        // The real (scanned) node won: present, located, not planned.
        assert_eq!(node.kind, NodeKind::Struct);
        assert!(node.status.is_none(), "scanner-replace clears status");
        assert!(node.location.is_some(), "real node carries its location");
        // The implemented-by edge re-points to the realized node (FQN-keyed).
        assert!(
            graph
                .spec_implemented_by
                .contains(&("solution.component.checkout".to_string(), fqn.clone()))
        );
        // The real File→Struct containment landed from the scanner.
        assert!(
            graph
                .contains
                .contains(&("/abs/gateway.go".to_string(), fqn))
        );
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn blacklisted_nodes_and_edges_dropped() {
        let records = vec![
            Record::Module {
                fqn: "keep.mod".to_string(),
            },
            Record::Module {
                fqn: "drop.mod".to_string(),
            },
            srec("n1", "keep.mod", "A", "/x/a.go"),
            srec("n2", "drop.mod", "B", "/x/b.go"),
            file_rec("/x/a.go", "keep.mod", 10),
            file_rec("/x/b.go", "drop.mod", 10),
            Record::Contains {
                from: "drop.mod".to_string(),
                to: "/x/b.go".to_string(),
                properties: NodeProperties::default(),
            },
        ];
        let (graph, report) = ingest(
            records,
            &IngestOptions {
                blacklist: &["go.drop.mod".to_string()],
                language: "go",
                config: None,
                base: None,
            },
            None,
        );
        assert!(report.skipped >= 3);
        // PHASE_09: every module FQN is rooted (`go.`), and
        // `is_blacklisted` matches the ROOTED FQN — hence the rooted pattern.
        assert!(graph.nodes.contains_key("go.keep.mod"));
        assert!(!graph.nodes.contains_key("go.drop.mod"));
        assert!(!graph.nodes.contains_key("go.drop.mod.B"));
        // A file whose parent module is blacklisted is dropped along with its
        // units; the surviving file keeps its module and unit edges.
        assert!(!graph.nodes.contains_key("/x/b.go"));
        assert!(graph.nodes.contains_key("/x/a.go"));
        assert!(
            graph
                .contains
                .contains(&("go.keep.mod".to_string(), "/x/a.go".to_string()))
        );
        assert!(
            graph
                .contains
                .contains(&("/x/a.go".to_string(), "go.keep.mod.A".to_string()))
        );
        assert!(!graph.contains.is_empty());
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn agent_record_skipped_while_module_and_file_admitted() {
        // The agent frontend's stream: the directory module record and each
        // definition's file record are admitted, and each `agent` record is
        // admitted beside its File node as one tier-4 Agent node whose FQN is
        // `agent.<file-stem>` — a distinct FQN per stem. (The name is the
        // phase-02 skip arm's; phase-03 task-4 turned that arm into admission.)
        let definitions = [("go-frontend-implementer", 274u32), ("implementer", 120u32)];
        let mut agent_stream = vec![Record::Module {
            fqn: ".opencode/agents".to_string(),
        }];
        for &(stem, end_line) in &definitions {
            let path = format!(".opencode/agents/{stem}.md");
            agent_stream.push(file_rec(&path, ".opencode/agents", end_line));
            agent_stream.push(Record::Agent {
                name: stem.to_string(),
                path,
                start_line: 1,
                end_line,
            });
        }
        let opts = IngestOptions {
            blacklist: &[],
            language: "agent",
            config: None,
            base: None,
        };
        let (graph, report) = ingest(agent_stream.clone(), &opts, None);
        assert!(
            graph.nodes.contains_key("agent..opencode/agents"),
            "the rooted directory module node is admitted"
        );
        for &(stem, end_line) in &definitions {
            let file = format!(".opencode/agents/{stem}.md");
            let node = graph
                .nodes
                .get(&file)
                .unwrap_or_else(|| panic!("{file} is admitted"));
            assert_eq!(node.kind, NodeKind::File);
            // The definition is a Markdown document: the md stream's `docs` rule.
            assert_eq!(node.code_type, "docs");
            assert!(
                graph
                    .contains
                    .contains(&("agent..opencode/agents".to_string(), file.clone())),
                "Module -> File contains edge for {file}"
            );
            // The Agent node sits beside that File node, located at the
            // definition's path and line span.
            let agent_fqn = format!("agent.{stem}");
            let agent = graph
                .nodes
                .get(&agent_fqn)
                .unwrap_or_else(|| panic!("{agent_fqn} is admitted beside its File node"));
            assert_eq!(agent.kind, NodeKind::Agent);
            let location = agent.location.as_ref().expect("agent node is located");
            assert_eq!(location.path, std::path::PathBuf::from(&file));
            assert_eq!((location.start_line, location.end_line), (1, end_line));
        }
        // One Agent node per streamed definition, distinct per stem.
        let agent_fqns: BTreeSet<&str> = graph
            .nodes
            .iter()
            .filter(|(_, n)| n.kind == NodeKind::Agent)
            .map(|(fqn, _)| fqn.as_str())
            .collect();
        assert_eq!(
            agent_fqns,
            BTreeSet::from(["agent.go-frontend-implementer", "agent.implementer"]),
            "one agent.<stem> node per record, distinct per stem"
        );
        assert_eq!(report.skipped, 0, "agent records are admitted, not skipped");

        // Beside it, a build-output file record is the one record that DOES
        // increment the tally, so `skipped` counts only the blacklisted record.
        let mut records = agent_stream;
        records.push(file_rec("target/build/out.md", ".opencode/agents", 3));
        let (graph, report) = ingest(records, &opts, None);
        assert_eq!(report.skipped, 1, "only the build-output file is skipped");
        assert!(graph.nodes.contains_key("agent..opencode/agents"));
        for &(stem, _) in &definitions {
            assert!(
                graph
                    .nodes
                    .contains_key(&format!(".opencode/agents/{stem}.md"))
            );
            assert!(graph.nodes.contains_key(&format!("agent.{stem}")));
        }
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn cached_cross_file_edges_survive_unit_order() {
        // Regression: the win-B fact splice merges ALL cached nodes before ANY
        // cached edges, so a cross-file `calls`/`uses` edge whose target unit is
        // visited later is not dropped. The reuse list is deliberately ordered
        // so the depending file comes FIRST (its callee lands in a later unit).
        use apg::cache::{CacheKey, FactStore, FileFragment, ScanConfigKey};
        use apg::graph::{Graph, Location, Node, NodeKind};
        use std::path::PathBuf;

        let dir = std::env::temp_dir().join(format!("apg-splice-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache_key = CacheKey::compute(&ScanConfigKey::default());
        let mut store = FactStore::at(dir.join("facts"));

        // Build a two-file graph: b/b.go.Later calls a/a.go.Leaf.
        let mut g = Graph::default();
        g.nodes.insert(
            "scratch".to_string(),
            Node {
                kind: NodeKind::Module,
                ..Node::default()
            },
        );
        for (fqn, path, kind) in [
            ("scratch/a.Leaf", "/w/a/a.go", NodeKind::Function),
            ("scratch/b.Later", "/w/b/b.go", NodeKind::Function),
        ] {
            g.nodes.insert(
                fqn.to_string(),
                Node {
                    kind,
                    location: Some(Location {
                        path: PathBuf::from(path),
                        start: 0,
                        end: 1,
                        start_line: 1,
                        end_line: 1,
                    }),
                    code_type: "src".into(),
                    ..Node::default()
                },
            );
        }
        for path in ["/w/a/a.go", "/w/b/b.go"] {
            g.nodes.insert(
                path.to_string(),
                Node {
                    kind: NodeKind::File,
                    location: Some(Location {
                        path: PathBuf::from(path),
                        start: 0,
                        end: 0,
                        start_line: 1,
                        end_line: 1,
                    }),
                    ..Node::default()
                },
            );
            g.contains.insert(("scratch".to_string(), path.to_string()));
        }
        g.contains
            .insert(("/w/a/a.go".to_string(), "scratch/a.Leaf".to_string()));
        g.contains
            .insert(("/w/b/b.go".to_string(), "scratch/b.Later".to_string()));
        g.calls
            .insert(("scratch/b.Later".to_string(), "scratch/a.Leaf".to_string()));

        for (abs, rel) in [("/w/a/a.go", "a/a.go"), ("/w/b/b.go", "b/b.go")] {
            let frag = FileFragment::from_graph(&g, abs, rel, &format!("oid-{rel}"), "go");
            store.put(&frag, "/w", &cache_key).unwrap();
        }
        // Commit the write round: the facade's reads see committed state only.
        store.save_index().unwrap();

        // The reuse list puts b/b.go (the caller) BEFORE a/a.go (the callee).
        let reuse = Reuse {
            store: &store,
            cache_key: &cache_key,
            files: vec![
                (
                    "b/b.go".to_string(),
                    "go".to_string(),
                    "oid-b/b.go".to_string(),
                ),
                (
                    "a/a.go".to_string(),
                    "go".to_string(),
                    "oid-a/a.go".to_string(),
                ),
            ],
            reader_root: "/fresh".to_string(),
            skipped_langs: BTreeSet::new(),
        };

        let (graph, _) = ingest_with_reuse(
            Vec::<Record>::new(),
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
            },
            Some(&reuse),
            None,
        );
        // All nodes landed and the cross-file call survived (it would be lost if
        // edges were merged per-unit before every node existed).
        assert!(graph.nodes.contains_key("b/b.go"), "{:?}", graph.nodes);
        assert!(graph.nodes.contains_key("a/a.go"));
        assert!(graph.nodes.contains_key("scratch/b.Later"));
        assert!(graph.nodes.contains_key("scratch/a.Leaf"));
        assert!(
            graph
                .calls
                .contains(&("scratch/b.Later".to_string(), "scratch/a.Leaf".to_string())),
            "the cached cross-file call must survive unit order: {:?}",
            graph.calls
        );
        assert!(
            graph
                .contains
                .contains(&("scratch".to_string(), "b/b.go".to_string()))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The reuse splice re-resolves unresolved edges whose target FQN a cached
    /// unit declares as a real node. Pass 1 replaces the UnresolvedTarget
    /// placeholder, but the spool-authored unresolved edges still name the FQN;
    /// pass 4 converts them to `calls`/`uses` and GCs the now-unreferenced row,
    /// so the assembled graph equals a full-scan assembly of the same tree — the
    /// falsifiable re-resolution claim.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn reuse_splice_reresolves_unresolved_edges_to_cached_real_nodes() {
        use apg::cache::{CacheKey, FactStore, FileFragment, ScanConfigKey};
        use apg::graph::{Graph, Location, Node, NodeKind};
        use std::path::PathBuf;

        let dir = std::env::temp_dir().join(format!("apg-reresolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache_key = CacheKey::compute(&ScanConfigKey::default());
        let mut store = FactStore::at(dir.join("facts"));

        // The cached unit b/b.go declares the two real targets.
        let mut cached = Graph::default();
        cached.nodes.insert(
            "go.scratch".to_string(),
            Node {
                kind: NodeKind::Module,
                ..Node::default()
            },
        );
        cached.nodes.insert(
            "b.go".to_string(),
            Node {
                kind: NodeKind::File,
                location: Some(Location {
                    path: PathBuf::from("b.go"),
                    start: 0,
                    end: 0,
                    start_line: 1,
                    end_line: 9,
                }),
                ..Node::default()
            },
        );
        for (fqn, kind, start_line) in [
            ("go.scratch.Callee", NodeKind::Function, 2u32),
            ("go.scratch.Model", NodeKind::Struct, 6u32),
        ] {
            cached.nodes.insert(
                fqn.to_string(),
                Node {
                    kind,
                    location: Some(Location {
                        path: PathBuf::from("b.go"),
                        start: 0,
                        end: 1,
                        start_line,
                        end_line: start_line,
                    }),
                    code_type: "src".into(),
                    ..Node::default()
                },
            );
        }
        cached
            .contains
            .insert(("go.scratch".to_string(), "b.go".to_string()));
        cached
            .contains
            .insert(("b.go".to_string(), "go.scratch.Callee".to_string()));
        cached
            .contains
            .insert(("b.go".to_string(), "go.scratch.Model".to_string()));
        let frag = FileFragment::from_graph(&cached, "b.go", "b.go", "oid-b", "go");
        store.put(&frag, "/fresh", &cache_key).unwrap();
        store.save_index().unwrap();

        // The freshly re-emitted spool: a.go's Caller authors unresolved edges
        // at BOTH cached real FQNs plus one genuinely-unresolved target.
        let spool = vec![
            Record::Module {
                fqn: "scratch".to_string(),
            },
            Record::Function {
                id: "s1".to_string(),
                parent: "scratch".to_string(),
                name: "Caller".to_string(),
                params: vec![],
                file: "a.go".to_string(),
                path: "a.go".to_string(),
                start: 0,
                end: 1,
                start_line: 1,
                end_line: 1,
            },
            file_rec("a.go", "scratch", 10),
            Record::Unresolved {
                fqn: "go.scratch.Callee".to_string(),
                category: Some("unknown".to_string()),
            },
            Record::Unresolved {
                fqn: "go.scratch.Model".to_string(),
                category: Some("external".to_string()),
            },
            Record::Unresolved {
                fqn: "ghost.External".to_string(),
                category: Some("external".to_string()),
            },
            Record::UnresolvedCall {
                from: "s1".to_string(),
                to: "go.scratch.Callee".to_string(),
                target_type: "func()".to_string(),
            },
            Record::UnresolvedUse {
                from: "s1".to_string(),
                to: "go.scratch.Model".to_string(),
            },
            Record::UnresolvedCall {
                from: "s1".to_string(),
                to: "ghost.External".to_string(),
                target_type: String::new(),
            },
        ];
        let reuse = Reuse {
            store: &store,
            cache_key: &cache_key,
            files: vec![("b.go".to_string(), "go".to_string(), "oid-b".to_string())],
            reader_root: "/fresh".to_string(),
            skipped_langs: BTreeSet::new(),
        };
        let (assembled, _) = ingest_with_reuse(
            spool,
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
            },
            Some(&reuse),
            None,
        );

        // The same tree resolved from scratch: the cached targets are declared
        // here and the call/use are RESOLVED edges.
        let full = vec![
            Record::Module {
                fqn: "scratch".to_string(),
            },
            Record::Function {
                id: "f1".to_string(),
                parent: "scratch".to_string(),
                name: "Caller".to_string(),
                params: vec![],
                file: "a.go".to_string(),
                path: "a.go".to_string(),
                start: 0,
                end: 1,
                start_line: 1,
                end_line: 1,
            },
            Record::Function {
                id: "f2".to_string(),
                parent: "scratch".to_string(),
                name: "Callee".to_string(),
                params: vec![],
                file: "b.go".to_string(),
                path: "b.go".to_string(),
                start: 0,
                end: 1,
                start_line: 2,
                end_line: 2,
            },
            srec("f3", "scratch", "Model", "b.go"),
            file_rec("a.go", "scratch", 10),
            file_rec("b.go", "scratch", 9),
            Record::Unresolved {
                fqn: "ghost.External".to_string(),
                category: Some("external".to_string()),
            },
            Record::Calls {
                from: "f1".to_string(),
                to: "f2".to_string(),
                properties: NodeProperties::default(),
            },
            Record::Uses {
                from: "f1".to_string(),
                to: "f3".to_string(),
                properties: NodeProperties::default(),
            },
            Record::UnresolvedCall {
                from: "f1".to_string(),
                to: "ghost.External".to_string(),
                target_type: String::new(),
            },
        ];
        let (reference, _) = ingest(
            full,
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
            },
            None,
        );

        // (a) the converted edges appear in `calls`/`uses`.
        assert!(
            assembled.calls.contains(&(
                "go.scratch.Caller".to_string(),
                "go.scratch.Callee".to_string()
            )),
            "the unresolved call to a cached real Function must move to calls: {:?}",
            assembled.calls
        );
        assert!(
            assembled.uses.contains(&(
                "go.scratch.Caller".to_string(),
                "go.scratch.Model".to_string()
            )),
            "the unresolved use of a cached real Struct must move to uses: {:?}",
            assembled.uses
        );
        // (b) NO unresolved edge targets a real (non-UnresolvedTarget) node.
        for (from, to, _) in &assembled.unresolved_calls {
            assert!(
                assembled
                    .nodes
                    .get(to)
                    .is_some_and(|n| n.kind == NodeKind::UnresolvedTarget),
                "unresolved_call {from} -> {to} must not target a real project FQN"
            );
        }
        for (from, to) in &assembled.unresolved_uses {
            assert!(
                assembled
                    .nodes
                    .get(to)
                    .is_some_and(|n| n.kind == NodeKind::UnresolvedTarget),
                "unresolved_use {from} -> {to} must not target a real project FQN"
            );
        }
        // (c) the genuine unresolved edge + exactly ONE UnresolvedTarget row.
        assert!(assembled.unresolved_calls.contains(&(
            "go.scratch.Caller".to_string(),
            "ghost.External".to_string(),
            String::new()
        )));
        let unresolved = |g: &Graph| -> BTreeSet<String> {
            g.nodes
                .iter()
                .filter(|(_, n)| n.kind == NodeKind::UnresolvedTarget)
                .map(|(fqn, _)| fqn.clone())
                .collect()
        };
        assert_eq!(
            unresolved(&assembled),
            BTreeSet::from(["ghost.External".to_string()]),
            "exactly one shared UnresolvedTarget row may survive"
        );
        // (d) the assembled node/edge/unresolved sets equal a full-scan assembly.
        let node_set = |g: &Graph| -> BTreeSet<String> { g.nodes.keys().cloned().collect() };
        assert_eq!(node_set(&assembled), node_set(&reference));
        assert_eq!(assembled.contains, reference.contains);
        assert_eq!(assembled.calls, reference.calls);
        assert_eq!(assembled.uses, reference.uses);
        assert_eq!(assembled.unresolved_calls, reference.unresolved_calls);
        assert_eq!(assembled.unresolved_uses, reference.unresolved_uses);
        assert_eq!(unresolved(&assembled), unresolved(&reference));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// requirements.requirement.reused-stream-reproduces-every-node: a reused
    /// stream is reconstructible only from a scaffolding record addressed by
    /// exactly the file set that stream observed. A language with no such record
    /// is promoted into the target set by `prepare`, so its frontend runs and
    /// records the scaffolding it emits — the scan never skips it and pass 2b
    /// never replays a `Language` root and modules nothing attests. A record
    /// keyed on the exact observed digest keeps the same language skipped, so
    /// the promotion is keyed on the record's absence, never a blanket re-run.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch git repo/shared fact store/db.lbug); run via cargo test-e2e"]
    fn reused_stream_without_its_record_runs_that_frontend() {
        use apg::cache::{
            CacheKey, FactStore, FileFragment, Manifest, ModuleScaffolding, ScanConfigKey,
        };
        use apg::delta::ScanRecord;
        use apg::testutil::{Repo, touch_db};

        let config = ScanConfigKey {
            languages: vec!["md".into(), "yaml".into()],
            ..Default::default()
        };
        let cache_key = CacheKey::compute(&config);

        // A recorded scan of a scratch checkout carrying a per-file fact unit for
        // every manifest entry, plus (when `seed_yaml_record`) a `yaml`
        // scaffolding record under the exact digest of the yaml file set that
        // scan observed. `docs/a.md` is then edited, so `md` is the only changed
        // language and `yaml` is the stream whose record `prepare` consults.
        let prepare_after_md_edit = |tag: &str, seed_yaml_record: bool| {
            let repo = Repo::new(tag);
            repo.write("docs/a.md", "# A\n\nfirst\n");
            repo.write("conf/app.yaml", "app: one\n");
            let sha = repo.commit_all("source");

            let apg_root = repo.apg_root();
            let store_root = FactStore::resolve(&apg_root).unwrap().root;
            std::fs::create_dir_all(&store_root).unwrap();
            let manifest = Manifest::build(&repo.root);
            manifest.save(&store_root).unwrap();
            let mut store = FactStore::at(store_root.clone()).load();
            for (rel, oid) in &manifest.entries {
                let frag = FileFragment {
                    rel_path: rel.clone(),
                    blob_oid: oid.clone(),
                    lang: apg::incremental::language_of(rel).to_string(),
                    ..Default::default()
                };
                store
                    .put(&frag, &repo.root.to_string_lossy(), &cache_key)
                    .unwrap();
            }
            let yaml_digest = ModuleScaffolding::inputs_digest("yaml", &manifest.entries);
            if seed_yaml_record {
                store
                    .put_scaffolding(
                        "yaml",
                        &ModuleScaffolding {
                            modules: vec!["yaml".into()],
                            languages: vec!["yaml".into()],
                            language_edges: vec![("yaml".into(), "yaml".into())],
                            ..Default::default()
                        },
                        &cache_key,
                        &yaml_digest,
                    )
                    .unwrap();
            }
            store.save_index().unwrap();
            ScanRecord {
                sha,
                cache_key: cache_key.clone(),
                manifest,
                content_key: None,
            }
            .save(&store_root)
            .unwrap();
            touch_db(&apg_root);

            repo.write("docs/a.md", "# A\n\nsecond\n");
            repo.commit_all("md edit");
            let prepared = apg::incremental::prepare(&repo.root, &apg_root, &config, false);
            let store = FactStore::at(store_root).load();
            let reused: BTreeSet<String> = prepared
                .reuse_candidates
                .iter()
                .map(|f| f.rel.clone())
                .collect();
            (repo.root, store, yaml_digest, prepared, reused)
        };

        // (1) No record for yaml's exact inputs: the stream cannot be
        // reconstructed, so prepare promotes the yaml files into the target set
        // and the yaml frontend runs instead.
        let (root, store, yaml_digest, prepared, reused) =
            prepare_after_md_edit("p3-run-frontend-absent", false);
        assert!(prepared.full_scan.is_none(), "{:?}", prepared.full_scan);
        assert!(
            prepared.targets_rel.contains("docs/a.md"),
            "the edited md file is the stage-1 target: {:?}",
            prepared.targets_rel
        );
        assert!(
            store
                .scaffolding("yaml", &cache_key, &yaml_digest)
                .is_none(),
            "the fixture must hold no yaml record for the observed file set"
        );
        assert!(
            prepared.targets_rel.contains("conf/app.yaml"),
            "a language with no record for its exact inputs must run its frontend: {:?}",
            prepared.targets_rel
        );
        assert!(
            !reused.contains("conf/app.yaml"),
            "a promoted file is re-emitted, never reused: {reused:?}"
        );
        let _ = std::fs::remove_dir_all(root);

        // (2) A record keyed on the exact observed digest keeps yaml skipped, so
        // it is reused rather than re-emitted: the promotion is not a blanket
        // re-run of every language.
        let (root, store, yaml_digest, prepared, reused) =
            prepare_after_md_edit("p3-run-frontend-record", true);
        assert!(prepared.full_scan.is_none(), "{:?}", prepared.full_scan);
        assert!(
            store
                .scaffolding("yaml", &cache_key, &yaml_digest)
                .is_some(),
            "the fixture must hold a yaml record for the observed file set"
        );
        assert!(
            !prepared.targets_rel.contains("conf/app.yaml"),
            "a record for the exact inputs keeps the stream skipped: {:?}",
            prepared.targets_rel
        );
        assert!(
            reused.contains("conf/app.yaml"),
            "the recorded stream stays a reuse candidate: {reused:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A skipped csharp language whose every cached
    /// file is namespace-less has no Module to replay, so `splice_cached` must
    /// rebuild the `Language` root itself — the assembly and its database rows
    /// equal a full ingest of the same tree.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool/FactStore dir, db.lbug); run via cargo test-e2e"]
    fn skipped_namespace_less_csharp_reuse_rebuilds_its_language_root() {
        use apg::cache::{
            CacheKey, FactStore, FileFragment, FileIndex, ModuleScaffolding, ScanConfigKey,
        };

        let dir = std::env::temp_dir().join(format!("apg-nsless-cs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache_key = CacheKey::compute(&ScanConfigKey::default());
        let mut store = FactStore::at(dir.join("facts"));
        let opts = IngestOptions {
            blacklist: &[],
            language: "csharp",
            config: None,
            base: None,
        };
        let files = [("cs/A.cs", "Alpha", "oid-a"), ("cs/B.cs", "Beta", "oid-b")];

        // The full ingest of the namespace-less tree is the reference graph.
        let mut records = vec![Record::LangSwitch {
            language: "csharp".to_string(),
        }];
        for (i, (path, name, _)) in files.iter().enumerate() {
            records.push(file_rec(path, "", 10));
            records.push(srec(&format!("s{i}"), "", name, path));
        }
        let (full, _) = ingest(records, &opts, None);

        // Record each unit and the scaffolding through the production paths.
        let index = FileIndex::build(&full);
        for (path, _, oid) in files {
            let frag = FileFragment::from_index(&index, path, path, oid, "csharp");
            store.put(&frag, "/x", &cache_key).unwrap();
        }
        let scaffolding = ModuleScaffolding::extract(&full, Path::new("/x"));
        // The record is addressed by the digest of the observed file set: both
        // namespace-less files are the skipped language's exact inputs.
        let observed: BTreeMap<String, String> = files
            .iter()
            .map(|(path, _, oid)| ((*path).to_string(), (*oid).to_string()))
            .collect();
        let digests: BTreeMap<String, String> = scaffolding
            .keys()
            .map(|lang| {
                (
                    lang.clone(),
                    ModuleScaffolding::inputs_digest(lang, &observed),
                )
            })
            .collect();
        for (lang, scaffolding) in &scaffolding {
            store
                .put_scaffolding(lang, scaffolding, &cache_key, &digests[lang])
                .unwrap();
        }
        store.save_index().unwrap();

        let reuse = Reuse {
            store: &store,
            cache_key: &cache_key,
            files: files
                .iter()
                .map(|(p, _, oid)| (p.to_string(), "csharp".to_string(), oid.to_string()))
                .collect(),
            reader_root: "/x".into(),
            skipped_langs: ["csharp".into()].into_iter().collect(),
        };
        let (assembled, _) = ingest_with_reuse(Vec::<Record>::new(), &opts, Some(&reuse), None);

        assert_eq!(
            assembled.nodes.get("csharp").map(|n| n.kind),
            Some(NodeKind::Language),
            "the skipped namespace-less language's root must be rebuilt: {:?}",
            assembled.nodes.keys().collect::<Vec<_>>()
        );
        for (path, _, _) in files {
            assert!(
                assembled
                    .contains
                    .contains(&("csharp".to_string(), path.to_string())),
                "csharp -> {path} must be spliced: {:?}",
                assembled.contains
            );
        }
        let structs: BTreeSet<&String> = full
            .nodes
            .iter()
            .filter(|(_, n)| n.kind == NodeKind::Struct)
            .map(|(fqn, _)| fqn)
            .collect();
        assert_eq!(structs.len(), files.len(), "each file declares a Struct");
        // The global-namespace structs render language-rooted, and the
        // FactStore round-trip carries exactly those identities.
        let struct_fqns = |g: &apg::graph::Graph| -> BTreeSet<String> {
            g.nodes
                .iter()
                .filter(|(_, n)| n.kind == NodeKind::Struct)
                .map(|(fqn, _)| fqn.clone())
                .collect()
        };
        let pinned: BTreeSet<String> = ["csharp.Alpha".to_string(), "csharp.Beta".to_string()]
            .into_iter()
            .collect();
        assert_eq!(struct_fqns(&full), pinned, "full ingest Struct set");
        assert_eq!(
            struct_fqns(&assembled),
            pinned,
            "reused assembly Struct set"
        );
        let node_set =
            |g: &apg::graph::Graph| -> BTreeSet<String> { g.nodes.keys().cloned().collect() };
        assert_eq!(node_set(&assembled), node_set(&full));
        assert_eq!(assembled.contains, full.contains);

        // Both graphs land the same, non-empty Language rows and Language⊃File pairs.
        let full_db = dir.join("full").join("db.lbug");
        let spliced_db = dir.join("spliced").join("db.lbug");
        for (db, g) in [(&full_db, &full), (&spliced_db, &assembled)] {
            std::fs::create_dir_all(db.parent().unwrap()).unwrap();
            build_db(db, g);
        }
        let languages = |p: &Path| -> BTreeSet<Vec<String>> {
            db_rows(p, "MATCH (n:Language) RETURN n.fqn")
                .into_iter()
                .collect()
        };
        assert!(!languages(&full_db).is_empty());
        assert_eq!(languages(&spliced_db), languages(&full_db));
        let pairs = db_contains_pairs(&full_db, "Language", "File");
        assert_eq!(pairs.len(), files.len(), "{pairs:?}");
        assert_eq!(db_contains_pairs(&spliced_db, "Language", "File"), pairs);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// requirements.requirement.reused-stream-reproduces-every-node: a stream a
    /// scan reuses reproduces every node it produced. The skipped language's
    /// `Language` root, its `Module` rows and each module's `Language -> Module`
    /// edge are replayed from the scaffolding record the store holds for exactly
    /// that stream's observed file set — a complete one, or a legacy one (a
    /// record whose `languages`/`language_edges` are empty) — while the per-file
    /// fact units carry the declarations and their containment chain. A language
    /// with no record for its exact inputs is never replayed here: `prepare`
    /// promotes it into the target set so its frontend runs (see
    /// `reused_stream_without_its_record_runs_that_frontend`).
    #[test]
    #[ignore = "e2e tier: real I/O (temp FactStore + db.lbug); run via cargo test-e2e"]
    fn reused_stream_replays_its_language_root_and_module_rows() {
        use apg::cache::{
            CacheKey, FactStore, FileFragment, FileIndex, ModuleScaffolding, ScanConfigKey,
        };

        let dir = std::env::temp_dir().join(format!("apg-reused-stream-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache_key = CacheKey::compute(&ScanConfigKey::default());
        let mut store = FactStore::at(dir.join("facts"));
        let opts = IngestOptions {
            blacklist: &[],
            language: "go",
            config: None,
            base: None,
        };
        let files = [("pkg/a.go", "oid-a"), ("pkg/b.go", "oid-b")];

        // The go stream a scan reuses: `demo` is a pure-intermediate module above
        // two file-bearing modules, so only the scaffolding record can attest it.
        let mut records = vec![Record::LangSwitch {
            language: "go".to_string(),
        }];
        for fqn in ["demo", "demo/core", "demo/util"] {
            records.push(Record::Module {
                fqn: fqn.to_string(),
            });
        }
        for (from, to) in [("demo", "demo/core"), ("demo", "demo/util")] {
            records.push(Record::Contains {
                from: from.to_string(),
                to: to.to_string(),
                properties: NodeProperties::default(),
            });
        }
        records.push(file_rec("pkg/a.go", "demo/core", 10));
        records.push(file_rec("pkg/b.go", "demo/util", 10));
        records.push(srec("s1", "demo/core", "Core", "pkg/a.go"));
        records.push(frec("f1", "demo/util", "Run", "pkg/b.go"));
        let (full, _) = ingest(records, &opts, None);

        // Record the two units and the language's scaffolding through the
        // production paths.
        let index = FileIndex::build(&full);
        for (path, oid) in files {
            let frag = FileFragment::from_index(&index, path, path, oid, "go");
            store.put(&frag, "/x", &cache_key).unwrap();
        }
        let scaffolding = ModuleScaffolding::extract(&full, Path::new("/x"));
        // The record is addressed by the digest of the observed file set: both
        // files are the skipped language's exact inputs.
        let observed: BTreeMap<String, String> = files
            .iter()
            .map(|(path, oid)| ((*path).to_string(), (*oid).to_string()))
            .collect();
        let go_digest = ModuleScaffolding::inputs_digest("go", &observed);
        store
            .put_scaffolding("go", &scaffolding["go"], &cache_key, &go_digest)
            .unwrap();
        store.save_index().unwrap();

        let assemble = |store: &FactStore, skipped: &[&str]| {
            let reuse = Reuse {
                store,
                cache_key: &cache_key,
                files: files
                    .iter()
                    .map(|(p, oid)| (p.to_string(), "go".to_string(), oid.to_string()))
                    .collect(),
                reader_root: "/x".to_string(),
                skipped_langs: skipped.iter().map(|l| (*l).to_string()).collect(),
            };
            ingest_with_reuse(Vec::<Record>::new(), &opts, Some(&reuse), None).0
        };

        // A complete record: the root, every module and every hierarchy edge.
        let complete = assemble(&store, &["go"]);
        // A legacy record: one whose `languages`/`language_edges` are empty.
        // No serialization is involved — the record is replaced by a struct
        // with those two fields empty, so `splice_cached` must derive them
        // from the skipped language instead.
        let mut legacy_record = scaffolding["go"].clone();
        legacy_record.languages.clear();
        legacy_record.language_edges.clear();
        store
            .put_scaffolding("go", &legacy_record, &cache_key, &go_digest)
            .unwrap();
        store.save_index().unwrap();
        let legacy = assemble(&store, &["go"]);

        // Every record shape reproduces the `Language` root.
        for (shape, graph) in [("complete", &complete), ("legacy", &legacy)] {
            assert_eq!(
                graph.nodes.get("go").map(|n| n.kind),
                Some(NodeKind::Language),
                "{shape}: the reused stream's `Language` root must be replayed"
            );
        }
        // A complete or legacy record reproduces a full rebuild: every module
        // row, every `Language -> Module` edge and every containment edge.
        for (shape, graph) in [("complete", &complete), ("legacy", &legacy)] {
            for m in ["go.demo", "go.demo/core", "go.demo/util"] {
                assert!(
                    graph
                        .nodes
                        .get(m)
                        .is_some_and(|n| n.kind == NodeKind::Module),
                    "{shape}: module `{m}` must be replayed: {:?}",
                    graph.nodes.keys().collect::<Vec<_>>()
                );
                assert!(
                    graph.contains.contains(&("go".to_string(), m.to_string())),
                    "{shape}: the `Language -> Module` edge go -> {m} must be replayed"
                );
            }
            assert_eq!(
                graph.nodes.keys().collect::<BTreeSet<_>>(),
                full.nodes.keys().collect::<BTreeSet<_>>(),
                "{shape}: every scanned node"
            );
            assert_eq!(
                graph.contains, full.contains,
                "{shape}: every containment edge"
            );
        }
        // The replay is gated on the skipped-language verdict: with an empty
        // `skipped_langs` the same store contributes no scaffolding, so no
        // `Language` root is ever fabricated for a stream the scan did not skip.
        let not_skipped = assemble(&store, &[]);
        assert!(
            !not_skipped.nodes.contains_key("go"),
            "a language that was not skipped must not replay cached scaffolding"
        );

        // And in the database it lands in, for every shape: the `Language` root
        // row, every module row and every `Language -> Module` row, plus both
        // declarations closing over their module and language root.
        let full_db = dir.join("full").join("db.lbug");
        std::fs::create_dir_all(full_db.parent().unwrap()).unwrap();
        build_db(&full_db, &full);
        let full_rows = db_code_rows(&full_db);
        let full_roots = db_contains_pairs(&full_db, "Language", "Module");
        for (shape, graph) in [("complete", &complete), ("legacy", &legacy)] {
            let db = dir.join(shape).join("db.lbug");
            std::fs::create_dir_all(db.parent().unwrap()).unwrap();
            build_db(&db, graph);
            let expected_rows = full_rows.clone();
            let expected_roots = full_roots.clone();
            assert_eq!(
                db_rows(&db, "MATCH (n:Language) RETURN n.fqn")
                    .into_iter()
                    .collect::<BTreeSet<_>>(),
                BTreeSet::from([vec!["go".to_string()]]),
                "{shape}: exactly the language root row"
            );
            assert_eq!(
                db_code_rows(&db),
                expected_rows,
                "{shape}: every Module/File/Struct/Function row"
            );
            assert_eq!(
                db_contains_pairs(&db, "Language", "Module"),
                expected_roots,
                "{shape}: every `Language -> Module` row"
            );
            // Both declarations hang under a File under a Module under the root.
            let chain = db_rows(
                &db,
                "MATCH (l:Language)-[:Contains]->(m:Module)-[:Contains]->(f:File)-[:Contains]->(d) RETURN count(*)",
            );
            assert_eq!(
                chain
                    .first()
                    .and_then(|r| r.first())
                    .and_then(|n| n.parse::<i64>().ok()),
                Some(2),
                "{shape}: every declaration closes over its module and language root"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The assembly reports the spool AND every
    /// `splice_cached` admission through the same `Progress` emitter — exactly
    /// one symbol (and one summary tally) per node that enters the graph, never
    /// a second one. The cached go unit's `Callee`/`Model` replace the spool's
    /// `UnresolvedTarget` placeholders (one symbol each, for the real node), its
    /// `Shared` is already re-emitted by the spool (the kept incumbent emits
    /// nothing), its File lands in pass 1, the skipped language's own module in
    /// pass 2, and its remaining scaffolding modules plus the `Language` root in
    /// pass 2b.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn reuse_splice_reports_one_progress_symbol_per_admission() {
        use apg::cache::{CacheKey, FactStore, FileFragment, ModuleScaffolding, ScanConfigKey};
        use apg::graph::{Graph, Location, Node, NodeKind};
        use apg::progress::Progress;
        use std::path::PathBuf;

        let dir = std::env::temp_dir().join(format!("apg-splice-progress-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache_key = CacheKey::compute(&ScanConfigKey::default());
        let mut store = FactStore::at(dir.join("facts"));

        let module = || Node {
            kind: NodeKind::Module,
            ..Node::default()
        };
        let located = |kind: NodeKind, path: &str| Node {
            kind,
            location: Some(Location {
                path: PathBuf::from(path),
                start: 0,
                end: 1,
                start_line: 1,
                end_line: 1,
            }),
            code_type: "src".into(),
            ..Node::default()
        };

        // The reusable go unit: its File, three declarations, and its module.
        let mut cached_go = Graph::default();
        cached_go.nodes.insert("go.scratch".into(), module());
        cached_go
            .nodes
            .insert("b.go".into(), located(NodeKind::File, "b.go"));
        for (fqn, kind) in [
            ("go.scratch.Callee", NodeKind::Function),
            ("go.scratch.Model", NodeKind::Struct),
            ("go.scratch.Shared", NodeKind::Struct),
        ] {
            cached_go.nodes.insert(fqn.into(), located(kind, "b.go"));
        }
        cached_go
            .contains
            .insert(("go.scratch".into(), "b.go".into()));
        for child in ["go.scratch.Callee", "go.scratch.Model", "go.scratch.Shared"] {
            cached_go.contains.insert(("b.go".into(), child.into()));
        }
        store
            .put(
                &FileFragment::from_graph(&cached_go, "b.go", "b.go", "oid-b", "go"),
                "/fresh",
                &cache_key,
            )
            .unwrap();

        // The skipped language's cached unit + global scaffolding.
        let skipped = "csharp/T.cs";
        let mut cached_csharp = Graph::default();
        cached_csharp.nodes.insert(
            "csharp".into(),
            Node {
                kind: NodeKind::Language,
                ..Node::default()
            },
        );
        for m in [
            "Apg",
            "Apg.CsharpFrontend",
            "Apg.CsharpFrontend.Tests",
            "Apg.CsharpFrontend.Tests.Inline",
        ] {
            cached_csharp.nodes.insert(m.into(), module());
        }
        cached_csharp
            .nodes
            .insert(skipped.into(), located(NodeKind::File, skipped));
        cached_csharp.nodes.insert(
            "Apg.CsharpFrontend.Tests.Program".into(),
            located(NodeKind::Struct, skipped),
        );
        for (from, to) in [
            ("Apg", "Apg.CsharpFrontend"),
            ("Apg.CsharpFrontend", "Apg.CsharpFrontend.Tests"),
            (
                "Apg.CsharpFrontend.Tests",
                "Apg.CsharpFrontend.Tests.Inline",
            ),
            ("Apg.CsharpFrontend.Tests", skipped),
            (skipped, "Apg.CsharpFrontend.Tests.Program"),
            ("csharp", "Apg"),
        ] {
            cached_csharp.contains.insert((from.into(), to.into()));
        }
        store
            .put(
                &FileFragment::from_graph(&cached_csharp, skipped, skipped, "oid-t", "csharp"),
                "/x",
                &cache_key,
            )
            .unwrap();
        let cached_scaffolding =
            ModuleScaffolding::extract(&cached_csharp, std::path::Path::new("/x"));
        // The skipped language's observed file set is its reused file.
        let observed: BTreeMap<String, String> = [(skipped.to_string(), "oid-t".to_string())]
            .into_iter()
            .collect();
        let digests: BTreeMap<String, String> = cached_scaffolding
            .keys()
            .map(|lang| {
                (
                    lang.clone(),
                    ModuleScaffolding::inputs_digest(lang, &observed),
                )
            })
            .collect();
        for (lang, scaffolding) in &cached_scaffolding {
            store
                .put_scaffolding(lang, scaffolding, &cache_key, &digests[lang])
                .unwrap();
        }
        store.save_index().unwrap();

        // The freshly re-emitted spool: `Shared` is declared again (the kept
        // incumbent) and the two cached real FQNs appear as unresolved
        // placeholders (replaced in pass 1).
        let spool = vec![
            Record::Module {
                fqn: "scratch".to_string(),
            },
            Record::Function {
                id: "s1".to_string(),
                parent: "scratch".to_string(),
                name: "Caller".to_string(),
                params: vec![],
                file: "a.go".to_string(),
                path: "a.go".to_string(),
                start: 0,
                end: 1,
                start_line: 1,
                end_line: 1,
            },
            file_rec("a.go", "scratch", 10),
            srec("s2", "scratch", "Shared", "a.go"),
            Record::Unresolved {
                fqn: "go.scratch.Callee".to_string(),
                category: Some("unknown".to_string()),
            },
            Record::Unresolved {
                fqn: "go.scratch.Model".to_string(),
                category: Some("external".to_string()),
            },
        ];
        let reuse = Reuse {
            store: &store,
            cache_key: &cache_key,
            files: vec![
                ("b.go".to_string(), "go".to_string(), "oid-b".to_string()),
                (
                    "csharp/T.cs".to_string(),
                    "csharp".to_string(),
                    "oid-t".to_string(),
                ),
            ],
            reader_root: "/fresh".to_string(),
            skipped_langs: ["csharp".to_string()].into_iter().collect(),
        };

        let mut out: Vec<u8> = Vec::new();
        {
            let mut progress = Progress::new(true, &mut out);
            let (_graph, _) = ingest_with_reuse(
                spool,
                &IngestOptions {
                    blacklist: &[],
                    language: "go",
                    config: None,
                    base: None,
                },
                Some(&reuse),
                Some(&mut progress),
            );
            progress.summary();
        }

        assert_eq!(
            String::from_utf8(out).unwrap(),
            concat!(
                // spool: File a.go, Struct Shared, Function Caller, Module, Language
                "📄🧱⚙️📦🌍",
                // pass 1 (go unit): File b.go, Callee, Model — Shared kept silent
                "📄⚙️🧱",
                // pass 1 (skipped unit): Struct Program, File csharp/T.cs
                "🧱📄",
                // pass 2: the skipped file's own module
                "📦",
                // pass 2b: the other scaffolding modules, then the Language root
                "📦📦📦",
                "🌍",
                // The per-language buckets are populated by the WIRING: the
                // spool and pass-1 go admissions count under `go`, the skipped
                // csharp unit's pass-1/pass-2/pass-2b admissions under `csharp`.
                "\n🌍 Language: 2, 📦 Module: 5, 📄 File: 3, 🧱 Struct: 3, ⚙️ Function: 2",
                " | go: 8, csharp: 7\n",
            ),
            "one symbol per admitted node, then one summary tally per kind and language"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A two-stream (`go` then `rust`) spool reports each
    /// language's own node count, including the DEFERRED admissions — Functions
    /// (pass B), Modules (pass B2), and Language roots (pass B4) — which are
    /// inserted after the stream loop and must re-select their own language
    /// rather than inherit the last `lang_switch`. If attribution collapsed to
    /// the last-selected language, `go` would be absent and `rust` would carry
    /// all ten admissions.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn lang_switch_progress_reports_each_language_bucket() {
        use apg::progress::Progress;

        let records = vec![
            Record::LangSwitch {
                language: "go".to_string(),
            },
            Record::Module {
                fqn: "scratch".to_string(),
            },
            file_rec("a.go", "scratch", 10),
            srec("g1", "scratch", "Model", "a.go"),
            frec("g2", "scratch", "Caller", "a.go"),
            Record::LangSwitch {
                language: "rust".to_string(),
            },
            Record::Module {
                fqn: "scratch".to_string(),
            },
            file_rec("src/lib.rs", "scratch", 10),
            srec("r1", "scratch", "Widget", "src/lib.rs"),
            frec("r2", "scratch", "run", "src/lib.rs"),
        ];

        let mut out: Vec<u8> = Vec::new();
        {
            let mut progress = Progress::new(true, &mut out);
            let (graph, _) = ingest(
                records,
                &IngestOptions {
                    blacklist: &[],
                    language: "go",
                    config: None,
                    base: None,
                },
                Some(&mut progress),
            );
            progress.summary();
            // The two streams render distinct rooted FQNs, so the tally below
            // counts two real language buckets, not one shadowed stream.
            assert!(graph.nodes.contains_key("go.scratch.Model"));
            assert!(graph.nodes.contains_key("rust.scratch.Widget"));
        }

        assert_eq!(
            String::from_utf8(out).unwrap(),
            concat!(
                // go stream: File a.go, Struct Model
                "📄🧱",
                // rust stream: File src/lib.rs, Struct Widget
                "📄🧱",
                // pass B (deferred Functions): Caller (go), run (rust)
                "⚙️⚙️",
                // pass B2 (deferred Modules): go.scratch, rust.scratch
                "📦📦",
                // pass B4 (deferred Language roots): go, rust
                "🌍🌍",
                "\n🌍 Language: 2, 📦 Module: 2, 📄 File: 2, 🧱 Struct: 2, ⚙️ Function: 2",
                " | go: 5, rust: 5\n",
            ),
            "each language's deferred admissions must land in its own bucket"
        );
    }

    /// The splice path END-TO-END: a scratch /tmp git repo
    /// driven by the CANDIDATE binary only
    /// (global.constraint.no-real-project-test). (1) The DETERMINISTIC
    /// no-full-DB-rebuild observable: the distinct splice verdict line is
    /// PRESENT on a localized re-scan and ABSENT on a full rebuild, whose path
    /// emits the full-load lines instead — a named observable, not the mere
    /// absence of a frontend spawn. (2) The ENUMERATED equivalence oracle over
    /// the two `db.lbug` files: spliced vs full rebuild on per-label and
    /// per-rel-type counts, the four code tables' full row sets, the
    /// UnresolvedTarget set by FQN WITH categories (per-category counts), the
    /// `Scan` row, and a spine query.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn splice_path_is_taken_and_equals_a_full_rebuild() {
        use apg::testutil::{ApgCommand, Repo};

        let repo = Repo::new("p3-splice-e2e");
        // The isolated HOME lives OUTSIDE the scanned repo. Every scan runs
        // the Go frontend, and the `go` toolchain writes its telemetry (and
        // may write other caches) under HOME; with HOME inside `repo.root`
        // those files are new, untracked members of the scanned tree, so a
        // later scan treats them as changed `misc` targets — spawning a
        // FILTERED misc stream and skipping its scaffolding replay, which
        // makes the splice assembly diverge from a full rebuild. Keeping
        // HOME outside keeps every scan looking at the same tree.
        let home = repo
            .root
            .parent()
            .expect("the repo has a parent scratch dir")
            .join(format!(
                "{}-home-{}",
                repo.root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                std::process::id()
            ));
        std::fs::create_dir_all(&home).unwrap();
        // A real Go module: `b` depends on `a`, `c` depends on `b`.
        repo.write("go.mod", "module scratch\n\ngo 1.21\n");
        repo.write(
            "a/a.go",
            "package a\n\n// A is a struct.\ntype A struct {\n\tX int\n}\n\n// Leaf is the leaf function.\nfunc Leaf() int { return 1 }\n",
        );
        repo.write(
            "b/b.go",
            "package b\n\nimport \"scratch/a\"\n\n// B is a struct.\ntype B struct {\n\tA a.A\n}\n\n// Foo calls the leaf.\nfunc Foo() int { return a.Leaf() }\n",
        );
        repo.write(
            "c/c.go",
            "package c\n\nimport \"scratch/b\"\n\n// Bar calls Foo.\nfunc Bar() int { return b.Foo() }\n",
        );
        repo.commit_all("source");
        let run = |args: &[&str]| {
            ApgCommand::new(args)
                .cwd(&repo.root)
                .env("HOME", home.to_str().unwrap())
                .output()
        };
        let init = run(&["init", "."]);
        assert!(
            init.status.success(),
            "init: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        repo.commit_all("apg init");

        let trans = repo.root.join(apg::specs::LAYOUT).join(apg::specs::TRANS);
        let db_path = trans.join("db.lbug");

        // The cold scan has no previous DB: a FULL load, with no splice verdict.
        let cold = run(&["scan", "."]);
        let cold_err = String::from_utf8_lossy(&cold.stderr).into_owned();
        assert!(cold.status.success(), "cold scan: {cold_err}");
        assert!(
            cold_err.contains("[load] writing parquet load files"),
            "the cold scan must full-load: {cold_err}"
        );
        assert!(
            !cold_err.contains("[load] splice:"),
            "the cold scan must not splice: {cold_err}"
        );
        // The cold scan's own Scan row — the seed the splice must REFRESH.
        let cold_scan = db_scan_row(&db_path);

        // A localized BODY-ONLY edit to the leaf file: `a.go` changes, b/c do not.
        repo.write(
            "a/a.go",
            "package a\n\n// A is a struct.\ntype A struct {\n\tX int\n}\n\n// Leaf is the leaf function.\nfunc Leaf() int { return 42 }\n",
        );

        let inc = run(&["scan", "."]);
        let inc_err = String::from_utf8_lossy(&inc.stderr).into_owned();
        assert!(inc.status.success(), "incremental scan: {inc_err}");
        // (1) The distinct splice verdict is PRESENT and the full-load lines are
        // ABSENT — the splice path was genuinely taken (a full rebuild cannot
        // produce this line).
        assert!(
            inc_err.contains("[load] splice:"),
            "the localized re-scan must take the splice path: {inc_err}"
        );
        assert!(
            !inc_err.contains("[load] writing parquet load files"),
            "the splice path must skip the full load: {inc_err}"
        );
        assert!(
            inc_err.contains("upserted") && inc_err.contains("full load skipped"),
            "the splice verdict must name the applied delta and the skipped full load: {inc_err}"
        );

        // Snapshot the spliced database, then FORCE a full rebuild of the SAME
        // tree: clear the DB AND the shared fact cache so neither the fast-path
        // nor win-B reuse can engage.
        //
        // The snapshot lives OUTSIDE the scanned tree: the bundled structural
        // scanner graphs every untracked, non-gitignored file it walks, so a
        // `spliced.lbug` written inside `repo.root` would be graphed by the
        // full rebuild but not by the splice snapshot that predates it — the
        // oracle would then compare two different trees. The parent scratch dir
        // is outside the scan root, so both scans see exactly the same tree.
        let snapshot_dir = repo
            .root
            .parent()
            .expect("the repo has a parent scratch dir")
            .join(format!(
                "{}-splice-snapshot-{}",
                repo.root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                std::process::id()
            ));
        std::fs::create_dir_all(&snapshot_dir).unwrap();
        let spliced_db = snapshot_dir.join("spliced.lbug");
        std::fs::copy(&db_path, &spliced_db).unwrap();
        std::fs::remove_file(&db_path).unwrap();
        clear_shared_fact_store(&repo.root);
        let full = run(&["scan", "."]);
        let full_err = String::from_utf8_lossy(&full.stderr).into_owned();
        assert!(full.status.success(), "full rebuild: {full_err}");
        assert!(
            full_err.contains("[load] writing parquet load files"),
            "the rebuild must full-load: {full_err}"
        );
        assert!(
            !full_err.contains("[load] splice:"),
            "a full rebuild must not emit the splice verdict: {full_err}"
        );

        // (2) The enumerated equivalence oracle over the two databases.
        let spliced_counts = db_table_counts(&spliced_db);
        let full_counts = db_table_counts(&db_path);
        assert_eq!(
            spliced_counts, full_counts,
            "every table's count must equal a full rebuild"
        );
        for label in ["Module", "File", "Struct", "Function", "UnresolvedTarget"] {
            assert!(
                spliced_counts.contains_key(label),
                "the oracle must enumerate the {label} node table: {spliced_counts:?}"
            );
            assert_eq!(
                spliced_counts.get(label),
                full_counts.get(label),
                "{label} count must equal a full rebuild"
            );
        }
        // The code tables' ROWS too, not just their counts: every Module, File,
        // Struct and Function row (identity, location, code_type, status) must
        // equal the full rebuild's.
        let spliced_code = db_code_rows(&spliced_db);
        assert!(
            spliced_code.values().all(|rows| !rows.is_empty()),
            "the code-table oracle must actually see rows: {spliced_code:?}"
        );
        assert_eq!(
            spliced_code,
            db_code_rows(&db_path),
            "every code-table row must equal a full rebuild's"
        );
        for table in [
            "Contains",
            "Calls",
            "Uses",
            "UnresolvedCall",
            "UnresolvedUse",
        ] {
            assert!(
                spliced_counts.contains_key(table),
                "the oracle must enumerate the {table} rel table: {spliced_counts:?}"
            );
            assert_eq!(
                spliced_counts.get(table),
                full_counts.get(table),
                "{table} count must equal a full rebuild"
            );
        }

        let spliced_unres = db_unresolved_rows(&spliced_db);
        let full_unres = db_unresolved_rows(&db_path);
        assert_eq!(
            spliced_unres, full_unres,
            "the UnresolvedTarget set by (fqn, category) must equal a full rebuild's"
        );
        let per_category = |rows: &std::collections::BTreeSet<(String, String)>| {
            let mut m: std::collections::BTreeMap<String, usize> =
                std::collections::BTreeMap::new();
            for (_, c) in rows {
                *m.entry(c.clone()).or_default() += 1;
            }
            m
        };
        assert_eq!(
            per_category(&spliced_unres),
            per_category(&full_unres),
            "the per-category unresolved counts must equal a full rebuild's"
        );

        // The Scan row: REFRESHED by the delta (never the seeded cold-scan
        // row) and identical to the full rebuild's on its identity fields. The
        // refresh proof is the row DIFFERENCE: `scanned_at` has one-second
        // resolution, so under a serial e2e run the cold scan and the forced
        // rebuild can land in the same wall-clock second and a `scanned_at`-only
        // difference is NOT a reliable discriminator.
        let spliced_scan = db_scan_row(&spliced_db);
        assert_ne!(
            spliced_scan, cold_scan,
            "the seeded Scan row must be deleted+reinserted, not preserved"
        );
        let full_scan = db_scan_row(&db_path);
        assert_eq!(
            (spliced_scan.0.clone(), spliced_scan.1.clone()),
            (full_scan.0.clone(), full_scan.1.clone()),
            "the spliced Scan row's sha/clean must match a full rebuild's"
        );

        // A sample spine query (a bare scratch repo has no authored nodes, so
        // both sides are empty — the equality is still a real assertion).
        let spine = "MATCH (r:Requirement)<-[:DrivenBy]-(:Service)<-[:Realises]-\
                     (:Component)-[:SpecImplementedBy]->(c) RETURN r.fqn, c.fqn";
        assert_eq!(
            db_rows(&spliced_db, spine),
            db_rows(&db_path, spine),
            "the spine query must agree with a full rebuild"
        );

        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&snapshot_dir);
        let _ = std::fs::remove_dir_all(&repo.root);
    }

    /// The cached-fact assembly realization CONTRACT.
    ///
    /// The live defect (`implementation.note.splice-delta-location-selection`):
    /// `ingest_with_reuse` admits the spool — and with it the transient
    /// `planned_node` placeholders — BEFORE `splice_cached` merges the cached
    /// fact units. The merge then discards the cached real declaration at a
    /// placeholder's FQN: pass 1's `Some(_) => continue` for File/Struct/Function
    /// and pass 2/2b's `contains_key` guard for Module. The assembled graph —
    /// and the export it produces — therefore carries `status: planned` at a
    /// location-less placeholder over real code.
    ///
    /// The contract is that a cached declaration supersedes a `planned`
    /// placeholder for all four kinds — status cleared, the FQN kept, the cached
    /// location restored (a Module is location-less by model) — and the
    /// assembled database is table- and row-equal to a no-reuse full rebuild of
    /// the same facts.
    ///
    /// The oracle is the two `db.lbug` files, not the JSONL export: both graphs
    /// are bulk-loaded through [`build_db`] (the `schema_db_at` template plus a
    /// `copy_from` load), then compared on the four code tables' counts and
    /// full row sets, each realized planned row's own status/location, and the
    /// incident code-side `Contains` edges (both halves). The LANGUAGE ROOT is
    /// scaffolding-only and scoped out: this spool carries no module record, so
    /// the assembly has no `Language` node nor its `rust -> rust.diagcrate`
    /// edge, while the no-reuse reference materialises both from its
    /// `Record::Module` (the scaffolding replay is pinned separately by
    /// `reused_stream_replays_its_language_root_and_module_rows`). The Module
    /// ROW is still compared — pass 2/2b realizes it from the warm unit.
    ///
    /// Fixture shape: a warm `FactStore` holds ONE file's
    /// resolved fact unit; the spool re-emits an UNRELATED target file plus the
    /// four `planned_node` records (and their parent `contains` edges). The file
    /// whose facts are warm is NOT a re-emission target, so only the cache
    /// carries its declaration — exactly the masking the seam must undo.
    ///
    /// The still-planned half is pinned beside that matrix: a `planned` Module
    /// with its planned child File, and a `planned` Function under the REALIZED
    /// File, are in the spool but in NO warm fact unit. A cached declaration
    /// supersedes only a placeholder it can fill, so all three keep
    /// `status: planned`, their location-less placeholder rows, and their
    /// incident `Contains` edges (Module -> child File, realized File -> planned
    /// Function) in both the assembled graph and its `db.lbug` — exactly as the
    /// no-reuse reference, which is given the same placeholders, keeps them.
    #[test]
    #[ignore = "e2e tier: real I/O (temp FactStore dir/db.lbug); run via cargo test-e2e"]
    fn cached_declaration_supersedes_a_planned_placeholder() {
        use apg::cache::{CacheKey, FactStore, FileFragment, ScanConfigKey};

        let dir = std::env::temp_dir().join(format!(
            "apg-cached-declaration-planned-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cache_key = CacheKey::compute(&ScanConfigKey::default());

        let opts = IngestOptions {
            blacklist: &[],
            language: "rust",
            config: None,
            base: None,
        };
        let scan = Record::ScanMeta {
            git_sha: Some("abc123".to_string()),
            git_clean: Some(true),
            content_key: Some("deadbeef".to_string()),
            modules: String::new(),
            scanned_at: "2026-10-27T00:00:00Z".to_string(),
        };
        // The four realized identities the warm fact unit holds. A File FQN is
        // its repo-relative path; the rest are language-rooted.
        const MODULE: &str = "rust.diagcrate";
        const FILE: &str = "crate/src/lib.rs";
        const STRUCT: &str = "rust.diagcrate.Widget";
        const FUNCTION: &str = "rust.diagcrate.compute";
        // The still-planned half: a location-less Module, its planned child
        // File, and a planned Function under the REALIZED File. No warm fact
        // unit holds any of them, so no cached declaration can supersede them.
        const FUTURE_MODULE: &str = "rust.futurecrate";
        const FUTURE_FILE: &str = "crate/src/future.rs";
        const FUTURE_FN: &str = "rust.diagcrate.future";

        // The plan store's `planned_node` records exactly as it emits them: the
        // four a cached declaration supersedes and the three that stay planned.
        // `insert_node` re-derives each non-empty `parent` `contains` edge.
        let planned_records = || {
            vec![
                Record::PlannedNode {
                    fqn: MODULE.to_string(),
                    kind: "module".to_string(),
                    name: "diagcrate".to_string(),
                    parent: String::new(),
                },
                Record::PlannedNode {
                    fqn: FILE.to_string(),
                    kind: "file".to_string(),
                    name: "lib.rs".to_string(),
                    parent: MODULE.to_string(),
                },
                Record::PlannedNode {
                    fqn: STRUCT.to_string(),
                    kind: "struct".to_string(),
                    name: "Widget".to_string(),
                    parent: FILE.to_string(),
                },
                Record::PlannedNode {
                    fqn: FUNCTION.to_string(),
                    kind: "function".to_string(),
                    name: "compute".to_string(),
                    parent: FILE.to_string(),
                },
                Record::PlannedNode {
                    fqn: FUTURE_MODULE.to_string(),
                    kind: "module".to_string(),
                    name: "futurecrate".to_string(),
                    parent: String::new(),
                },
                Record::PlannedNode {
                    fqn: FUTURE_FILE.to_string(),
                    kind: "file".to_string(),
                    name: "future.rs".to_string(),
                    parent: FUTURE_MODULE.to_string(),
                },
                Record::PlannedNode {
                    fqn: FUTURE_FN.to_string(),
                    kind: "function".to_string(),
                    name: "future".to_string(),
                    parent: FILE.to_string(),
                },
            ]
        };

        // The real declarations a full scan spools for the same tree (the warm
        // file included) — the real-declarations-only base the warm fact unit
        // and the equality reference are both built from.
        let reference_records = || {
            vec![
                scan.clone(),
                Record::LangSwitch {
                    language: "rust".to_string(),
                },
                Record::Module {
                    fqn: "diagcrate".to_string(),
                },
                file_rec(FILE, "diagcrate", 40),
                srec("n1", "diagcrate", "Widget", FILE),
                frec("n2", "diagcrate", "compute", FILE),
                file_rec("other.rs", "diagcrate", 12),
            ]
        };

        // The no-reuse reference: the real declarations a full scan spools for
        // the same tree (the warm file included).
        let reference = {
            let (graph, _) = ingest(reference_records(), &opts, None);
            for fqn in [MODULE, FILE, STRUCT, FUNCTION] {
                assert!(
                    graph.nodes.contains_key(fqn),
                    "the no-reuse reference must declare `{fqn}`: {:?}",
                    graph.nodes.keys()
                );
            }
            graph
        };
        let reference_db = dir.join("reference").join("db.lbug");

        // Warm the store with that file's real fact unit, extracted FROM the
        // real-declarations-only reference graph so the cached nodes are exactly
        // what a scan stores — no planned placeholder can leak into the cache.
        let mut store = FactStore::at(dir.join("facts"));
        let frag = FileFragment::from_graph(&reference, FILE, FILE, "oid-diag", "rust");
        // The routing this matrix pins: the File and its two located units are
        // per-unit nodes (assembled by pass 1); the Module travels as the unit's
        // module identity (assembled by pass 2/2b).
        let cached_nodes: BTreeSet<(&str, String)> = frag
            .nodes
            .iter()
            .map(|n| (n.kind.as_str(), n.fqn.clone()))
            .collect();
        assert_eq!(
            cached_nodes,
            BTreeSet::from([
                ("file", FILE.to_string()),
                ("function", FUNCTION.to_string()),
                ("struct", STRUCT.to_string()),
            ]),
            "the unit must carry the File/Struct/Function declarations only"
        );
        assert_eq!(
            frag.modules,
            vec![MODULE.to_string()],
            "the Module is the unit's module identity, not a per-unit node"
        );
        store.put(&frag, "/fresh", &cache_key).unwrap();
        store.save_index().unwrap();

        // The equality reference: the same real declarations WITH the plan
        // store's seven placeholders — the fact set the assembled graph must
        // reproduce row for row. The warm unit above is derived from the
        // real-declarations-only graph, so the cache cannot supply a planned
        // placeholder's declaration.
        let reference = {
            let (graph, _) = ingest(
                reference_records().into_iter().chain(planned_records()),
                &opts,
                None,
            );
            graph
        };
        build_db(&reference_db, &reference);

        // The spool: the plan store's `planned_node` records (as it emits them,
        // plus their parent `contains` edges) and ONE unrelated re-emitted target
        // file. No Module record — the module scaffolding is not part of this
        // spool, so its declaration can only arrive from the warm unit.
        let planned = {
            let mut records = vec![
                scan.clone(),
                Record::LangSwitch {
                    language: "rust".to_string(),
                },
                file_rec("other.rs", "diagcrate", 12),
            ];
            records.extend(planned_records());
            // The four realized pairs travel explicitly in the spool; the
            // still-planned pairs are re-derived from each placeholder's
            // `parent` by `insert_node`.
            records.extend([
                Record::Contains {
                    from: MODULE.to_string(),
                    to: FILE.to_string(),
                    properties: NodeProperties::default(),
                },
                Record::Contains {
                    from: FILE.to_string(),
                    to: STRUCT.to_string(),
                    properties: NodeProperties::default(),
                },
                Record::Contains {
                    from: FILE.to_string(),
                    to: FUNCTION.to_string(),
                    properties: NodeProperties::default(),
                },
            ]);
            records
        };
        let reuse = Reuse {
            store: &store,
            cache_key: &cache_key,
            files: vec![(FILE.to_string(), "rust".to_string(), "oid-diag".to_string())],
            reader_root: "/fresh".to_string(),
            skipped_langs: BTreeSet::new(),
        };
        let (assembled, _) = ingest_with_reuse(planned, &opts, Some(&reuse), None);

        // The per-kind realization matrix. Every kind is reported, so a RED run
        // names exactly which kinds the assembly masks (the pinned mechanism:
        // pass 1 for File/Struct/Function, pass 2/2b for Module).
        let loc_key = |n: &apg::graph::Node| {
            n.location.as_ref().map(|l| {
                (
                    l.path.to_string_lossy().into_owned(),
                    l.start,
                    l.end,
                    l.start_line,
                    l.end_line,
                )
            })
        };
        let mut matrix: Vec<String> = Vec::new();
        let mut failed = false;
        for (label, fqn, kind) in [
            ("Module", MODULE, NodeKind::Module),
            ("File", FILE, NodeKind::File),
            ("Struct", STRUCT, NodeKind::Struct),
            ("Function", FUNCTION, NodeKind::Function),
        ] {
            let want = &reference.nodes[fqn];
            let Some(got) = assembled.nodes.get(fqn) else {
                failed = true;
                matrix.push(format!(
                    "{label:<8} RED    `{fqn}` ABSENT from the assembly"
                ));
                continue;
            };
            let mut problems: Vec<String> = Vec::new();
            if got.kind != kind {
                problems.push(format!("kind {:?} (want {kind:?})", got.kind));
            }
            if got.status.as_deref() == Some("planned") {
                problems.push(
                    "status still `planned` — the placeholder masked the cached declaration"
                        .to_string(),
                );
            } else if got.status.is_some() {
                problems.push(format!("status {:?} (want cleared)", got.status));
            }
            if loc_key(got) != loc_key(want) {
                problems.push(format!(
                    "location {:?} (want {:?})",
                    loc_key(got),
                    loc_key(want)
                ));
            }
            if problems.is_empty() {
                matrix.push(format!("{label:<8} GREEN  `{fqn}` realized"));
            } else {
                failed = true;
                matrix.push(format!(
                    "{label:<8} RED    `{fqn}`: {}",
                    problems.join("; ")
                ));
            }
        }
        assert!(
            !failed,
            "a cached declaration must supersede the planned placeholder for all four kinds \
             (phase-07 task-2 fixes this seam in `splice_cached`):\n{}",
            matrix.join("\n")
        );

        // The still-planned half: a placeholder no cached declaration fills keeps
        // `status: planned`, its location-less row, and its `Contains` edges in
        // the assembled graph.
        for (label, fqn, kind) in [
            ("Module", FUTURE_MODULE, NodeKind::Module),
            ("File", FUTURE_FILE, NodeKind::File),
            ("Function", FUTURE_FN, NodeKind::Function),
        ] {
            let got = assembled.nodes.get(fqn).unwrap_or_else(|| {
                panic!("{label} `{fqn}` must survive the cache merge as a placeholder")
            });
            assert_eq!(
                got.kind, kind,
                "{label} `{fqn}` must keep its {kind:?} kind"
            );
            assert_eq!(
                got.status.as_deref(),
                Some("planned"),
                "{label} `{fqn}` must stay `planned`: no cached declaration supersedes it"
            );
            assert!(
                got.location.is_none(),
                "{label} `{fqn}` must stay location-less like the plan store's placeholder"
            );
        }
        for (from, to) in [(FUTURE_MODULE, FUTURE_FILE), (FILE, FUTURE_FN)] {
            assert!(
                assembled
                    .contains
                    .contains(&(from.to_string(), to.to_string())),
                "the still-planned `{from}` -> `{to}` Contains edge must survive the cache merge"
            );
        }

        // The database is the artifact both consumers read (the query index and
        // the splice delta source): the assembled `db.lbug` must be table- and
        // row-equal to a no-reuse full rebuild's. The LANGUAGE ROOT is
        // scaffolding-only and scoped out here: this spool carries no module
        // records, so the assembly has no `Language` node (nor its
        // `rust -> rust.diagcrate` edge) while the no-reuse reference
        // materialises one from its `Record::Module` (the scaffolding replay is
        // pinned separately by
        // `reused_stream_replays_its_language_root_and_module_rows`). The
        // Module ROW itself is still compared: pass 2/2b realizes it from the
        // warm unit.
        let assembled_db = dir.join("assembled").join("db.lbug");
        build_db(&assembled_db, &assembled);

        let reference_counts = db_table_counts(&reference_db);
        let assembled_counts = db_table_counts(&assembled_db);
        for table in ["Module", "File", "Struct", "Function"] {
            assert_eq!(
                assembled_counts.get(table),
                reference_counts.get(table),
                "the {table} table must hold as many rows as a no-reuse full rebuild"
            );
        }
        assert_eq!(
            db_code_rows(&assembled_db),
            db_code_rows(&reference_db),
            "every Module/File/Struct/Function row (identity, location, code_type, status) must \
             equal a no-reuse full rebuild's"
        );

        // Each realized planned node's own row: status CLEARED and the cached
        // location FILLED, identical to the no-reuse reference row (a Module is
        // location-less by model).
        for (label, fqn) in [
            ("Module", MODULE),
            ("File", FILE),
            ("Struct", STRUCT),
            ("Function", FUNCTION),
        ] {
            let got = db_node_row(&assembled_db, label, fqn);
            assert_eq!(
                got,
                db_node_row(&reference_db, label, fqn),
                "{label} `{fqn}` row must equal a no-reuse full rebuild's"
            );
            assert_eq!(
                got.last().map(String::as_str),
                Some(""),
                "{label} `{fqn}` must not carry `status: planned`"
            );
        }

        // Each still-planned node's own row: identity kept, `status: planned`
        // intact, identical to the no-reuse reference row (which was given the
        // same placeholders).
        for (label, fqn) in [
            ("Module", FUTURE_MODULE),
            ("File", FUTURE_FILE),
            ("Function", FUTURE_FN),
        ] {
            let got = db_node_row(&assembled_db, label, fqn);
            assert_eq!(
                got,
                db_node_row(&reference_db, label, fqn),
                "still-planned {label} `{fqn}` row must equal a no-reuse full rebuild's"
            );
            assert_eq!(
                got.last().map(String::as_str),
                Some("planned"),
                "still-planned {label} `{fqn}` must keep `status: planned` in db.lbug"
            );
        }

        // Its incident edges, both halves: every code-side `Contains` pair must
        // equal a no-reuse full rebuild's, and the three edges the placeholder
        // spool declared survive the cached declaration superseding it — as do
        // the still-planned pairs (Module -> planned File, realized File ->
        // planned Function).
        for (from, to) in [
            ("Module", "File"),
            ("File", "Struct"),
            ("File", "Function"),
            ("Struct", "Function"),
        ] {
            assert_eq!(
                db_contains_pairs(&assembled_db, from, to),
                db_contains_pairs(&reference_db, from, to),
                "the {from} -> {to} Contains edges must equal a no-reuse full rebuild's"
            );
        }
        for (from, to, a, b) in [
            ("Module", "File", MODULE, FILE),
            ("File", "Struct", FILE, STRUCT),
            ("File", "Function", FILE, FUNCTION),
            ("Module", "File", FUTURE_MODULE, FUTURE_FILE),
            ("File", "Function", FILE, FUTURE_FN),
        ] {
            assert!(
                db_contains_pairs(&assembled_db, from, to)
                    .contains(&vec![a.to_string(), b.to_string()]),
                "the assembled database must carry the {from} -> {to} edge \
                 `{a}` -> `{b}`"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A cached Struct `csharp.Acme.Foo`
    /// shadows the fresh Module `Acme.Foo` a re-streamed sibling file emits,
    /// exactly as Pass B2's "type beats module" does on a full ingest.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool/FactStore dir); run via cargo test-e2e"]
    fn cached_type_beats_fresh_same_fqn_module() {
        use apg::cache::{
            CacheKey, FactStore, FileFragment, FileIndex, ModuleScaffolding, ScanConfigKey,
        };

        let opts = IngestOptions {
            blacklist: &[],
            language: "csharp",
            config: None,
            base: None,
        };
        let cs = || Record::LangSwitch {
            language: "csharp".to_string(),
        };
        let module = |fqn: &str| Record::Module {
            fqn: fqn.to_string(),
        };
        let p1 = || {
            vec![
                module("Acme"),
                file_rec("cs/Foo.cs", "Acme", 10),
                srec("f0", "Acme", "Foo", "cs/Foo.cs"),
                frec("f1", "Acme.Foo", "M", "cs/Foo.cs"),
                Record::Contains {
                    from: "f0".to_string(),
                    to: "f1".to_string(),
                    properties: NodeProperties::default(),
                },
            ]
        };
        let p2 = |use_to: &str| {
            vec![
                module("Acme"),
                module("Acme.Foo"),
                file_rec("cs/Bar.cs", "Acme.Foo", 10),
                srec("b0", "Acme.Foo", "Bar", "cs/Bar.cs"),
                Record::Uses {
                    from: "b0".to_string(),
                    to: use_to.to_string(),
                    properties: NodeProperties::default(),
                },
            ]
        };
        let edges = |g: &apg::graph::Graph| -> BTreeSet<(&'static str, String, String)> {
            let mut set = BTreeSet::new();
            for (kind, pairs) in [
                ("contains", &g.contains),
                ("calls", &g.calls),
                ("uses", &g.uses),
                ("unresolved_uses", &g.unresolved_uses),
            ] {
                set.extend(pairs.iter().map(|(a, b)| (kind, a.clone(), b.clone())));
            }
            set.extend(
                g.unresolved_calls
                    .iter()
                    .map(|(a, b, _)| ("unresolved_calls", a.clone(), b.clone())),
            );
            set
        };
        let nodes = |g: &apg::graph::Graph| -> BTreeSet<(String, String)> {
            g.nodes
                .iter()
                .map(|(fqn, n)| (fqn.clone(), format!("{:?}", n.kind)))
                .collect()
        };
        let check = |g: &apg::graph::Graph, run: &str| {
            assert_eq!(
                g.nodes.get("csharp.Acme.Foo").map(|n| n.kind),
                Some(NodeKind::Struct),
                "{run}: {:?}",
                nodes(g)
            );
            let c = |a: &str, b: &str| g.contains.contains(&(a.to_string(), b.to_string()));
            assert!(
                c("csharp.Acme.Foo", "csharp.Acme.Foo.M"),
                "{run}: {:?}",
                g.contains
            );
            assert!(
                g.uses.contains(&(
                    "csharp.Acme.Foo.Bar".to_string(),
                    "csharp.Acme.Foo".to_string()
                )),
                "{run}: {:?}",
                g.uses
            );
            assert!(
                !g.nodes
                    .iter()
                    .any(|(f, n)| f == "csharp.Acme.Foo" && n.kind == NodeKind::Module),
                "{run}: no Module csharp.Acme.Foo"
            );
            assert!(
                !g.contains.iter().any(|(_, b)| b == "cs/Bar.cs"),
                "{run}: cs/Bar.cs has no contains in-edge: {:?}",
                g.contains
            );
            assert!(!c("csharp", "csharp.Acme.Foo"), "{run}");
            assert!(!c("csharp.Acme", "csharp.Acme.Foo"), "{run}");
        };

        // (a) Full stream, Bar→Foo Uses by Foo's opaque id.
        let mut records = vec![cs()];
        records.extend(p1());
        records.extend(p2("f0"));
        let (full, _) = ingest(records, &opts, None);
        check(&full, "full");

        // (b) Target-filtered: only cs/Bar.cs re-streamed, its Uses carrying
        // the unrooted canonical FQN; cs/Foo.cs comes from the fact store.
        let dir = std::env::temp_dir().join(format!("apg-type-beats-mod-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache_key = CacheKey::compute(&ScanConfigKey::default());
        let mut store = FactStore::at(dir.join("facts"));
        let index = FileIndex::build(&full);
        let frag = FileFragment::from_index(&index, "cs/Foo.cs", "cs/Foo.cs", "oid-foo", "csharp");
        store.put(&frag, "/x", &cache_key).unwrap();
        let scaffolding = ModuleScaffolding::extract(&full, Path::new("/x"));
        // The record is addressed by the digest of the observed file set.
        let observed: BTreeMap<String, String> = [("cs/Foo.cs".to_string(), "oid-foo".to_string())]
            .into_iter()
            .collect();
        let digests: BTreeMap<String, String> = scaffolding
            .keys()
            .map(|lang| {
                (
                    lang.clone(),
                    ModuleScaffolding::inputs_digest(lang, &observed),
                )
            })
            .collect();
        for (lang, scaffolding) in &scaffolding {
            store
                .put_scaffolding(lang, scaffolding, &cache_key, &digests[lang])
                .unwrap();
        }
        store.save_index().unwrap();
        let reuse = Reuse {
            store: &store,
            cache_key: &cache_key,
            files: vec![(
                "cs/Foo.cs".to_string(),
                "csharp".to_string(),
                "oid-foo".to_string(),
            )],
            reader_root: "/x".into(),
            skipped_langs: BTreeSet::new(),
        };
        let mut targeted = vec![cs()];
        targeted.extend(p2("Acme.Foo"));
        let (filtered, _) = ingest_with_reuse(targeted, &opts, Some(&reuse), None);
        check(&filtered, "reused");
        assert_eq!(nodes(&filtered), nodes(&full));
        assert_eq!(edges(&filtered), edges(&full));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Struct beats a Function at the same
    /// FQN whichever side is cached — global type `Acme`'s method `Foo` and
    /// namespace `Acme`'s type `Foo` both render `csharp.Acme.Foo`.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool/FactStore dir); run via cargo test-e2e"]
    fn cached_struct_beats_fresh_same_fqn_function() {
        use apg::cache::{
            CacheKey, FactStore, FileFragment, FileIndex, ModuleScaffolding, ScanConfigKey,
        };

        let opts = IngestOptions {
            blacklist: &[],
            language: "csharp",
            config: None,
            base: None,
        };
        let cs = || Record::LangSwitch {
            language: "csharp".to_string(),
        };
        let edge = |kind: &str, from: &str, to: &str| {
            let (from, to, properties) = (from.to_string(), to.to_string(), Default::default());
            match kind {
                "contains" => Record::Contains {
                    from,
                    to,
                    properties,
                },
                "calls" => Record::Calls {
                    from,
                    to,
                    properties,
                },
                _ => Record::Uses {
                    from,
                    to,
                    properties,
                },
            }
        };
        // cs/A.cs: global type Acme { Foo() uses Bar, calls Baz; Baz() calls Foo }.
        let a = |bar: Option<&str>| {
            let mut r = vec![
                file_rec("cs/A.cs", "", 10),
                srec("a0", "", "Acme", "cs/A.cs"),
                frec("a1", "Acme", "Foo", "cs/A.cs"),
                frec("a2", "Acme", "Baz", "cs/A.cs"),
                edge("contains", "a0", "a1"),
                edge("contains", "a0", "a2"),
                edge("calls", "a1", "a2"),
                edge("calls", "a2", "a1"),
            ];
            r.extend(bar.map(|b| edge("uses", "a1", b)));
            r
        };
        // cs/B.cs: namespace Acme { type Foo; type Bar }.
        let b = || {
            vec![
                Record::Module {
                    fqn: "Acme".to_string(),
                },
                file_rec("cs/B.cs", "Acme", 10),
                srec("b1", "Acme", "Foo", "cs/B.cs"),
                srec("b2", "Acme", "Bar", "cs/B.cs"),
            ]
        };
        // cs/C.cs: global type User { Run() uses Acme.Foo }.
        let c = |foo: &str| {
            vec![
                file_rec("cs/C.cs", "", 10),
                srec("c0", "", "User", "cs/C.cs"),
                frec("c1", "User", "Run", "cs/C.cs"),
                edge("contains", "c0", "c1"),
                edge("uses", "c1", foo),
            ]
        };
        let edges = |g: &apg::graph::Graph| -> BTreeSet<(&'static str, String, String)> {
            let mut set = BTreeSet::new();
            for (kind, pairs) in [
                ("contains", &g.contains),
                ("calls", &g.calls),
                ("uses", &g.uses),
                ("unresolved_uses", &g.unresolved_uses),
            ] {
                set.extend(pairs.iter().map(|(a, b)| (kind, a.clone(), b.clone())));
            }
            set.extend(
                g.unresolved_calls
                    .iter()
                    .map(|(a, b, _)| ("unresolved_calls", a.clone(), b.clone())),
            );
            set
        };
        let nodes = |g: &apg::graph::Graph| -> BTreeSet<(String, String)> {
            g.nodes
                .iter()
                .map(|(fqn, n)| (fqn.clone(), format!("{:?}", n.kind)))
                .collect()
        };
        let foo = "csharp.Acme.Foo".to_string();

        // (a) Full stream, opaque-id edges.
        let mut records = vec![cs()];
        records.extend(a(Some("b2")));
        records.extend(b());
        records.extend(c("b1"));
        let (full, _) = ingest(records, &opts, None);
        assert_eq!(
            full.nodes.get(&foo).map(|n| n.kind),
            Some(NodeKind::Struct),
            "{:?}",
            nodes(&full)
        );
        assert!(
            full.contains
                .contains(&("cs/B.cs".to_string(), foo.clone())),
            "contains-in from B: {:?}",
            full.contains
        );
        assert!(
            full.uses
                .contains(&("csharp.User.Run".to_string(), foo.clone())),
            "User's uses-in: {:?}",
            full.uses
        );
        let full_edges = edges(&full);
        for (kind, a, b) in &full_edges {
            assert!(
                !(*kind == "contains" && *b == foo && a != "cs/B.cs"),
                "shadowed method's contains-in {a} -> {b}"
            );
            assert!(
                !(a == &foo && *kind != "contains"),
                "shadowed method's own {kind} {a} -> {b}"
            );
            assert!(
                !(*kind == "calls" && b == &foo),
                "a call into the shadowed method {a} -> {b}"
            );
        }
        let index = FileIndex::build(&full);
        let scaffolding = ModuleScaffolding::extract(&full, Path::new("/x"));
        let cache_key = CacheKey::compute(&ScanConfigKey::default());

        // Re-streams `fresh` with `cached` (path, fragment) from the FactStore.
        let reused = |tag: &str, cached: (&str, FileFragment), fresh: Vec<Record>| {
            let dir = std::env::temp_dir()
                .join(format!("apg-struct-beats-fn-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let mut store = FactStore::at(dir.join("facts"));
            store.put(&cached.1, "/x", &cache_key).unwrap();
            let observed: BTreeMap<String, String> = [(cached.0.to_string(), format!("oid-{tag}"))]
                .into_iter()
                .collect();
            let digests: BTreeMap<String, String> = scaffolding
                .keys()
                .map(|lang| {
                    (
                        lang.clone(),
                        ModuleScaffolding::inputs_digest(lang, &observed),
                    )
                })
                .collect();
            for (lang, scaffolding) in &scaffolding {
                store
                    .put_scaffolding(lang, scaffolding, &cache_key, &digests[lang])
                    .unwrap();
            }
            store.save_index().unwrap();
            let reuse = Reuse {
                store: &store,
                cache_key: &cache_key,
                files: vec![(
                    cached.0.to_string(),
                    "csharp".to_string(),
                    format!("oid-{tag}"),
                )],
                reader_root: "/x".into(),
                skipped_langs: BTreeSet::new(),
            };
            let mut stream = vec![cs()];
            stream.extend(fresh);
            let (g, _) = ingest_with_reuse(stream, &opts, Some(&reuse), None);
            let _ = std::fs::remove_dir_all(&dir);
            g
        };

        // (b) cs/A.cs + cs/C.cs re-streamed (canonical cross-file targets),
        // cs/B.cs's Struct Foo cached: the cached Struct replaces the fresh Function.
        let frag_b = FileFragment::from_index(&index, "cs/B.cs", "cs/B.cs", "oid-b", "csharp");
        let mut fresh = a(Some("Acme.Bar"));
        fresh.extend(c("Acme.Foo"));
        let got = reused("b", ("cs/B.cs", frag_b), fresh);
        assert_eq!(nodes(&got), nodes(&full), "B cached");
        assert_eq!(edges(&got), full_edges, "B cached");

        // (c) cs/B.cs + cs/C.cs re-streamed, cs/A.cs cached from a scan that
        // predates cs/B.cs — its Function Foo (and the edges it sources) loses.
        let (a_only, _) = ingest([vec![cs()], a(None)].concat(), &opts, None);
        assert_eq!(
            a_only.nodes.get(&foo).map(|n| n.kind),
            Some(NodeKind::Function)
        );
        let frag_a = FileFragment::from_index(
            &FileIndex::build(&a_only),
            "cs/A.cs",
            "cs/A.cs",
            "oid-a",
            "csharp",
        );
        let mut fresh = b();
        fresh.extend(c("b1"));
        let got = reused("a", ("cs/A.cs", frag_a), fresh);
        assert_eq!(nodes(&got), nodes(&full), "A cached");
        assert_eq!(edges(&got), full_edges, "A cached");
    }

    /// A COBOL `kind=copy` uses target is an absolute copybook path. Pass A must
    /// leave it unrooted. The fixture makes the root module `""` known for
    /// `cobol`, which arms the root-level fallback (`cobol..` + path) that would
    /// otherwise rewrite the target to `cobol../abs/...` and drop the edge.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn cobol_copy_uses_target_survives_root_module_fallback() {
        let base = std::env::temp_dir().join(format!("apg-cobol-copy-{}", std::process::id()));
        let prog = base.join("PROG.cbl").to_string_lossy().into_owned();
        let copy = base
            .join("copy")
            .join("CPY.cpy")
            .to_string_lossy()
            .into_owned();
        let kind_copy: NodeProperties = [("kind".to_string(), "copy".to_string())]
            .into_iter()
            .collect();
        let records = vec![
            Record::LangSwitch {
                language: "cobol".to_string(),
            },
            Record::Module { fqn: String::new() },
            file_rec(&prog, "", 10),
            file_rec(&copy, "", 5),
            srec("cb1", "", "PROG", &prog),
            Record::Uses {
                from: "cb1".to_string(),
                to: copy,
                properties: kind_copy.clone(),
            },
        ];
        let (graph, report) = ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "cobol",
                config: None,
                base: Some(base.as_path()),
            },
            None,
        );
        assert_eq!(report.skipped, 0);
        // The root-level program is rooted by the empty root module (`cobol.`).
        assert_eq!(
            graph.nodes.get("cobol..PROG").map(|n| n.kind),
            Some(NodeKind::Struct)
        );
        // The copybook target is the repo-relative File identity, never rewritten
        // into the fallback's `cobol../abs/...` form.
        assert!(
            !graph.nodes.keys().any(|k| k.starts_with("cobol../")),
            "no fallback-rooted path may leak: {:?}",
            graph.nodes.keys().collect::<Vec<_>>()
        );
        assert!(
            graph
                .uses
                .contains(&("cobol..PROG".to_string(), "copy/CPY.cpy".to_string())),
            "the kind=copy uses must survive as Struct->File: {:?}",
            graph.uses
        );
        assert_eq!(
            graph.edge_properties.get(&(
                "uses",
                "cobol..PROG".to_string(),
                "copy/CPY.cpy".to_string()
            )),
            Some(&kind_copy),
            "the surviving copy edge keeps kind=copy"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A Struct→File
    /// `Uses` without `kind=copy` (absent, or any other kind) is dropped, while
    /// an ordinary Struct→Struct `Uses` is kept.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn non_copy_struct_to_file_uses_is_dropped_and_ordinary_uses_kept() {
        let base = std::env::temp_dir().join(format!("apg-cobol-noncopy-{}", std::process::id()));
        let prog = base.join("PROG.cbl").to_string_lossy().into_owned();
        let copy = base
            .join("copy")
            .join("CPY.cpy")
            .to_string_lossy()
            .into_owned();
        for kind in [None, Some("other")] {
            let properties: NodeProperties = kind
                .map(|k| ("kind".to_string(), k.to_string()))
                .into_iter()
                .collect();
            let records = vec![
                Record::LangSwitch {
                    language: "cobol".to_string(),
                },
                Record::Module { fqn: String::new() },
                file_rec(&prog, "", 40),
                file_rec(&copy, "", 12),
                srec("cb1", "", "PROG", &prog),
                srec("cb2", "", "HELPER", &prog),
                Record::Uses {
                    from: "cb1".to_string(),
                    to: copy.clone(),
                    properties,
                },
                Record::Uses {
                    from: "cb1".to_string(),
                    to: "cb2".to_string(),
                    properties: Default::default(),
                },
            ];
            let (graph, _) = ingest(
                records,
                &IngestOptions {
                    blacklist: &[],
                    language: "cobol",
                    config: None,
                    base: Some(base.as_path()),
                },
                None,
            );
            assert!(
                graph.uses.iter().all(|(_, b)| b != "copy/CPY.cpy"),
                "a Struct→File Uses without kind=copy ({kind:?}) must be dropped: {:?}",
                graph.uses
            );
            assert!(
                graph
                    .uses
                    .contains(&("cobol..PROG".to_string(), "cobol..HELPER".to_string())),
                "an ordinary Struct→Struct Uses must be unchanged ({kind:?}): {:?}",
                graph.uses
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// PowerShell `dot-source` / `import-module` uses targets are absolute
    /// script/module paths that must land as unrooted repo-relative File
    /// identities (never `ps.`-rooted), keeping their properties, whatever the
    /// opaque id prefix.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn ps_file_edge_uses_targets_survive_unrooted() {
        let base = std::env::temp_dir().join(format!("apg-ps-file-edge-{}", std::process::id()));
        let base_str = base.to_string_lossy().into_owned();
        let main = base.join("main.ps1").to_string_lossy().into_owned();
        let util = base
            .join("lib")
            .join("util.ps1")
            .to_string_lossy()
            .into_owned();
        let foo = base
            .join("mods")
            .join("Foo")
            .join("Foo.psm1")
            .to_string_lossy()
            .into_owned();
        let kind = |k: &str| -> NodeProperties {
            [("kind".to_string(), k.to_string())].into_iter().collect()
        };
        let run = |id: &str| {
            let records = vec![
                Record::LangSwitch {
                    language: "ps".to_string(),
                },
                Record::Module { fqn: String::new() },
                file_rec(&main, "", 10),
                file_rec(&util, "", 5),
                file_rec(&foo, "", 7),
                srec(id, "", "main.ps1", &main),
                Record::Uses {
                    from: id.to_string(),
                    to: util.clone(),
                    properties: kind("dot-source"),
                },
                Record::Uses {
                    from: id.to_string(),
                    to: foo.clone(),
                    properties: kind("import-module"),
                },
            ];
            ingest(
                records,
                &IngestOptions {
                    blacklist: &[],
                    language: "ps",
                    config: None,
                    base: Some(base.as_path()),
                },
                None,
            )
        };
        let (graph, report) = run("ps1");
        assert_eq!(report.skipped, 0);
        let script = "ps..main.ps1".to_string();
        for (target, k) in [
            ("lib/util.ps1", "dot-source"),
            ("mods/Foo/Foo.psm1", "import-module"),
        ] {
            let edge = (script.clone(), target.to_string());
            assert!(
                graph.uses.contains(&edge),
                "the kind={k} uses must survive as Struct->File: {:?}",
                graph.uses
            );
            assert_eq!(
                graph
                    .edge_properties
                    .get(&("uses", edge.0.clone(), edge.1.clone())),
                Some(&kind(k)),
                "the surviving {k} edge keeps its properties"
            );
        }
        let leaked = |s: &str| {
            ["ps.lib/", "ps..lib/", "ps.mods/"]
                .iter()
                .any(|p| s.starts_with(p))
                || s.contains(&base_str)
        };
        let endpoints: Vec<&String> = graph
            .nodes
            .keys()
            .chain(
                graph
                    .contains
                    .iter()
                    .chain(&graph.uses)
                    .chain(&graph.calls)
                    .flat_map(|(a, b)| [a, b]),
            )
            .collect();
        assert!(
            !endpoints.iter().any(|s| leaked(s)),
            "no File target may be ps-rooted or absolute: {endpoints:?}"
        );
        // The single-language default opaque prefix (`n1`) yields the same graph.
        let (again, again_report) = run("n1");
        assert_eq!(again_report.skipped, 0);
        let shape = |g: &apg::graph::Graph| {
            let mut nodes: Vec<(String, NodeKind)> =
                g.nodes.iter().map(|(k, n)| (k.clone(), n.kind)).collect();
            nodes.sort_by(|a, b| a.0.cmp(&b.0));
            let mut props: Vec<_> = g
                .edge_properties
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            props.sort_by(|a, b| a.0.cmp(&b.0));
            (nodes, g.contains.clone(), g.uses.clone(), props)
        };
        assert_eq!(shape(&again), shape(&graph));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A ps Struct→File `Uses` whose kind is absent, unknown, or not the exact
    /// lowercase file-edge kind is dropped; an ordinary Struct→Struct `Uses` stays.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn ps_non_file_edge_struct_to_file_uses_is_dropped() {
        let base = std::env::temp_dir().join(format!("apg-ps-nonfile-{}", std::process::id()));
        let main = base.join("main.ps1").to_string_lossy().into_owned();
        let other = base.join("other.ps1").to_string_lossy().into_owned();
        let util = base
            .join("lib")
            .join("util.ps1")
            .to_string_lossy()
            .into_owned();
        for kind in [None, Some("other"), Some("Dot-Source")] {
            let properties: NodeProperties = kind
                .map(|k| ("kind".to_string(), k.to_string()))
                .into_iter()
                .collect();
            let records = vec![
                Record::LangSwitch {
                    language: "ps".to_string(),
                },
                Record::Module { fqn: String::new() },
                file_rec(&main, "", 10),
                file_rec(&other, "", 8),
                file_rec(&util, "", 5),
                srec("ps1", "", "main.ps1", &main),
                srec("ps2", "", "other.ps1", &other),
                Record::Uses {
                    from: "ps1".to_string(),
                    to: util.clone(),
                    properties,
                },
                Record::Uses {
                    from: "ps1".to_string(),
                    to: "ps2".to_string(),
                    properties: Default::default(),
                },
            ];
            let (graph, _) = ingest(
                records,
                &IngestOptions {
                    blacklist: &[],
                    language: "ps",
                    config: None,
                    base: Some(base.as_path()),
                },
                None,
            );
            assert!(
                graph.uses.iter().all(|(_, b)| b != "lib/util.ps1"),
                "a ps Struct→File Uses with kind {kind:?} must be dropped: {:?}",
                graph.uses
            );
            assert!(
                graph
                    .uses
                    .contains(&("ps..main.ps1".to_string(), "ps..other.ps1".to_string())),
                "an ordinary ps Struct→Struct Uses must be kept ({kind:?}): {:?}",
                graph.uses
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Cached ps `dot-source`/`import-module` Struct→File uses (and the COBOL
    /// `copy` neighbour) keep their kind through `splice_cached` and survive
    /// `finalize_graph`; a property-less Struct→File uses is still dropped.
    #[test]
    #[ignore = "e2e tier: real I/O (temp fact store); run via cargo test-e2e"]
    fn cached_ps_file_dependency_edges_keep_their_kind_through_splice_cached() {
        use apg::cache::{CacheKey, FactStore, FileFragment, ScanConfigKey};
        use apg::graph::{Graph, Location, Node};
        use std::path::PathBuf;

        let dir = std::env::temp_dir().join(format!("apg-splice-ps-kind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache_key = CacheKey::compute(&ScanConfigKey::default());
        let mut store = FactStore::at(dir.join("facts"));
        let kind = |k: &str| -> NodeProperties {
            [("kind".to_string(), k.to_string())].into_iter().collect()
        };
        let loc = |path: &str| Location {
            path: PathBuf::from(path),
            start: 0,
            end: 1,
            start_line: 1,
            end_line: 1,
        };

        // (module, file abs path, lang, declared struct)
        let files = [
            (
                "ps.scripts",
                "/w/main.ps1",
                "ps",
                Some("ps.scripts.main.ps1"),
            ),
            (
                "ps.scripts",
                "/w/other.ps1",
                "ps",
                Some("ps.scripts.other.ps1"),
            ),
            ("ps.scripts", "/w/lib/util.ps1", "ps", None),
            ("ps.scripts", "/w/mods/Foo/Foo.psm1", "ps", None),
            (
                "cobol.prog",
                "/w/PROG.cbl",
                "cobol",
                Some("cobol.prog.PROG"),
            ),
            ("cobol.prog", "/w/copy/CPY.cpy", "cobol", None),
        ];
        let mut g = Graph::default();
        for (module, path, _, decl) in files {
            g.nodes.insert(
                module.to_string(),
                Node {
                    kind: NodeKind::Module,
                    ..Node::default()
                },
            );
            g.nodes.insert(
                path.to_string(),
                Node {
                    kind: NodeKind::File,
                    location: Some(loc(path)),
                    ..Node::default()
                },
            );
            g.contains.insert((module.to_string(), path.to_string()));
            if let Some(s) = decl {
                g.nodes.insert(
                    s.to_string(),
                    Node {
                        kind: NodeKind::Struct,
                        location: Some(loc(path)),
                        code_type: "src".into(),
                        ..Node::default()
                    },
                );
                g.contains.insert((path.to_string(), s.to_string()));
            }
        }
        let kinded = [
            ("ps.scripts.main.ps1", "/w/lib/util.ps1", "dot-source"),
            (
                "ps.scripts.main.ps1",
                "/w/mods/Foo/Foo.psm1",
                "import-module",
            ),
            ("cobol.prog.PROG", "/w/copy/CPY.cpy", "copy"),
        ];
        for (from, to, k) in kinded {
            g.uses.insert((from.to_string(), to.to_string()));
            g.edge_properties
                .insert(("uses", from.to_string(), to.to_string()), kind(k));
        }
        g.uses.insert((
            "ps.scripts.other.ps1".to_string(),
            "/w/lib/util.ps1".to_string(),
        ));

        let mut reuse_files = Vec::new();
        for (_, abs, lang, _) in files {
            let rel = abs.strip_prefix("/w/").unwrap();
            let oid = format!("oid-{rel}");
            let frag = FileFragment::from_graph(&g, abs, rel, &oid, lang);
            store.put(&frag, "/w", &cache_key).unwrap();
            reuse_files.push((rel.to_string(), lang.to_string(), oid));
        }
        store.save_index().unwrap();
        let reuse = Reuse {
            store: &store,
            cache_key: &cache_key,
            files: reuse_files,
            reader_root: "/fresh".to_string(),
            skipped_langs: BTreeSet::new(),
        };
        let (graph, _) = ingest_with_reuse(
            Vec::<Record>::new(),
            &IngestOptions {
                blacklist: &[],
                language: "ps",
                config: None,
                base: None,
            },
            Some(&reuse),
            None,
        );

        for (from, to, k) in kinded {
            let edge = (
                from.to_string(),
                to.strip_prefix("/w/").unwrap().to_string(),
            );
            assert!(
                graph.uses.contains(&edge),
                "the cached kind={k} Struct->File uses must survive: {:?}",
                graph.uses
            );
            assert_eq!(
                graph
                    .edge_properties
                    .get(&("uses", edge.0.clone(), edge.1.clone())),
                Some(&kind(k)),
                "the cached {k} edge keeps exactly its properties"
            );
        }
        assert!(
            !graph.uses.iter().any(|(a, _)| a == "ps.scripts.other.ps1"),
            "a property-less cached Struct->File uses is still dropped: {:?}",
            graph.uses
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn namespace_less_csharp_file_is_contained_by_its_language() {
        let opts = IngestOptions {
            blacklist: &[],
            language: "csharp",
            config: None,
            base: None,
        };
        let in_edges = |graph: &apg::graph::Graph, file: &str| -> BTreeSet<String> {
            graph
                .contains
                .iter()
                .filter(|(_, b)| b == file)
                .map(|(a, _)| a.clone())
                .collect()
        };
        // (a) Mixed stream: only the csharp empty parent roots under its
        // Language; go's stays uncontained, md's lands under the `md.` root.
        let records = vec![
            Record::LangSwitch {
                language: "csharp".to_string(),
            },
            Record::Module {
                fqn: "Acme.App".to_string(),
            },
            file_rec("cs/Top.cs", "", 10),
            file_rec("cs/Named.cs", "Acme.App", 20),
            Record::LangSwitch {
                language: "go".to_string(),
            },
            file_rec("go/orphan.go", "", 5),
            Record::LangSwitch {
                language: "md".to_string(),
            },
            Record::Module { fqn: String::new() },
            file_rec("README.md", "", 3),
        ];
        let (graph, _) = ingest(records, &opts, None);
        assert_eq!(
            graph.nodes.get("csharp").map(|n| n.kind),
            Some(NodeKind::Language)
        );
        assert_eq!(
            in_edges(&graph, "cs/Top.cs"),
            BTreeSet::from(["csharp".to_string()]),
            "the namespace-less C# file hangs off the csharp Language"
        );
        assert_eq!(
            in_edges(&graph, "cs/Named.cs"),
            BTreeSet::from(["csharp.Acme.App".to_string()]),
            "the namespaced C# file sits under its rooted module only"
        );
        assert!(graph.nodes.contains_key("go/orphan.go"));
        assert!(
            in_edges(&graph, "go/orphan.go").is_empty(),
            "a go empty parent stays uncontained"
        );
        assert_eq!(
            in_edges(&graph, "README.md"),
            BTreeSet::from(["md.".to_string()]),
            "the md repo-root file sits under the `md.` root module"
        );

        // (b) All-namespace-less csharp stream: no Module record at all.
        let records = vec![
            Record::LangSwitch {
                language: "csharp".to_string(),
            },
            file_rec("Program.cs", "", 4),
        ];
        let (graph, _) = ingest(records, &opts, None);
        let languages: Vec<&str> = graph
            .nodes
            .iter()
            .filter(|(_, n)| n.kind == NodeKind::Language)
            .map(|(fqn, _)| fqn.as_str())
            .collect();
        assert_eq!(
            languages,
            vec!["csharp"],
            "exactly one csharp Language node"
        );
        assert!(
            graph
                .contains
                .contains(&("csharp".to_string(), "Program.cs".to_string())),
            "Program.cs is contained by its Language, not left uncontained"
        );
    }

    /// Global-namespace C# types (empty parent) root
    /// at the bare `csharp` Language id — in a full stream, through a
    /// target-filtered stream's canonical-FQN edges, and beside
    /// collision-qualified project modules.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool/FactStore dir); run via cargo test-e2e"]
    fn global_namespace_csharp_types_root_under_csharp() {
        use apg::cache::{CacheKey, FactStore, FileFragment, FileIndex, ScanConfigKey};

        let opts = IngestOptions {
            blacklist: &[],
            language: "csharp",
            config: None,
            base: None,
        };
        let cs = || Record::LangSwitch {
            language: "csharp".to_string(),
        };
        let a_records = || {
            vec![
                file_rec("cs/A.cs", "", 10),
                srec("a0", "", "Alpha", "cs/A.cs"),
                srec("a1", "Alpha", "Inner", "cs/A.cs"),
                srec("a2", "", "Alpha`1", "cs/A.cs"),
                frec("a3", "Alpha", "M", "cs/A.cs"),
            ]
        };
        let b_records = |call_to: &str, use_to: &str| {
            vec![
                file_rec("cs/B.cs", "", 10),
                srec("b0", "", "Beta", "cs/B.cs"),
                frec("b1", "Beta", "Run", "cs/B.cs"),
                Record::Calls {
                    from: "b1".to_string(),
                    to: call_to.to_string(),
                    properties: NodeProperties::default(),
                },
                Record::Uses {
                    from: "b1".to_string(),
                    to: use_to.to_string(),
                    properties: NodeProperties::default(),
                },
            ]
        };

        // (a) Full stream with opaque-id edges.
        let mut records = vec![cs()];
        records.extend(a_records());
        records.extend(b_records("a3", "a0"));
        let (full, _) = ingest(records, &opts, None);
        for (fqn, kind) in [
            ("csharp.Alpha", NodeKind::Struct),
            ("csharp.Alpha.Inner", NodeKind::Struct),
            ("csharp.Alpha`1", NodeKind::Struct),
            ("csharp.Beta", NodeKind::Struct),
            ("csharp.Alpha.M", NodeKind::Function),
        ] {
            assert_eq!(
                full.nodes.get(fqn).map(|n| n.kind),
                Some(kind),
                "{fqn}: {:?}",
                full.nodes.keys().collect::<Vec<_>>()
            );
        }
        for fqn in full.nodes.keys() {
            assert!(!fqn.starts_with('.'), "unrooted FQN `{fqn}`");
            assert!(
                !fqn.starts_with("csharp..") && !fqn.starts_with("csharp.csharp"),
                "malformed or twice-rooted FQN `{fqn}`"
            );
        }
        for file in ["cs/A.cs", "cs/B.cs"] {
            assert!(
                full.contains
                    .contains(&("csharp".to_string(), file.to_string())),
                "csharp -> {file}: {:?}",
                full.contains
            );
        }
        let call = ("csharp.Beta.Run".to_string(), "csharp.Alpha.M".to_string());
        let used = ("csharp.Beta.Run".to_string(), "csharp.Alpha".to_string());
        assert!(full.calls.contains(&call), "{:?}", full.calls);
        assert!(full.uses.contains(&used), "{:?}", full.uses);

        // (b) Target-filtered: only cs/B.cs re-emitted, its cross-stream edges
        // carry the UNROOTED canonical FQNs; cs/A.cs comes from the fact store.
        let dir = std::env::temp_dir().join(format!("apg-global-cs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache_key = CacheKey::compute(&ScanConfigKey::default());
        let mut store = FactStore::at(dir.join("facts"));
        let index = FileIndex::build(&full);
        let frag = FileFragment::from_index(&index, "cs/A.cs", "cs/A.cs", "oid-a", "csharp");
        store.put(&frag, "/x", &cache_key).unwrap();
        store.save_index().unwrap();
        let reuse = Reuse {
            store: &store,
            cache_key: &cache_key,
            files: vec![(
                "cs/A.cs".to_string(),
                "csharp".to_string(),
                "oid-a".to_string(),
            )],
            reader_root: "/x".into(),
            skipped_langs: BTreeSet::new(),
        };
        let mut targeted = vec![cs()];
        targeted.extend(b_records("Alpha.M", "Alpha"));
        let (filtered, _) = ingest_with_reuse(targeted, &opts, Some(&reuse), None);
        assert!(filtered.calls.contains(&call), "{:?}", filtered.calls);
        assert!(filtered.uses.contains(&used), "{:?}", filtered.uses);
        assert_eq!(filtered.calls, full.calls);
        assert_eq!(filtered.uses, full.uses);
        let _ = std::fs::remove_dir_all(&dir);

        // (c) Collision-qualified global pair: one Alpha under each project.
        let base = Path::new("/r");
        let records = vec![
            cs(),
            Record::Module {
                fqn: "/r/P1/P1.csproj".to_string(),
            },
            Record::Module {
                fqn: "/r/P2/P2.csproj".to_string(),
            },
            file_rec("/r/P1/A.cs", "/r/P1/P1.csproj", 10),
            file_rec("/r/P2/A.cs", "/r/P2/P2.csproj", 10),
            srec("p1", "/r/P1/P1.csproj", "Alpha", "/r/P1/A.cs"),
            srec("p2", "/r/P2/P2.csproj", "Alpha", "/r/P2/A.cs"),
        ];
        let (graph, _) = ingest(
            records,
            &IngestOptions {
                base: Some(base),
                ..opts
            },
            None,
        );
        let of_kind = |kind: NodeKind| -> BTreeSet<&str> {
            graph
                .nodes
                .iter()
                .filter(|(_, n)| n.kind == kind)
                .map(|(fqn, _)| fqn.as_str())
                .collect()
        };
        assert_eq!(
            of_kind(NodeKind::Module),
            BTreeSet::from(["csharp.P1/P1.csproj", "csharp.P2/P2.csproj"]),
            "no trailing-dot module"
        );
        assert_eq!(
            of_kind(NodeKind::Struct),
            BTreeSet::from(["csharp.P1/P1.csproj.Alpha", "csharp.P2/P2.csproj.Alpha"]),
            "two distinct collision-qualified Alphas"
        );
    }

    /// The shared fact store holds every worktree's scaffolding records side by
    /// side, addressed only by the digest of the file set each writer observed.
    /// An incremental scan of one tree must therefore assemble exactly the
    /// nodes and containment a FORCED full scan of that same tree assembles —
    /// even when the skipped language's record for another observed file set (a
    /// second worktree's) is the most recently written one.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/two worktrees/spawned apg/db.lbug); run via cargo test-e2e"]
    fn incremental_scan_equals_a_forced_full_scan_across_a_shared_store() {
        use apg::testutil::{ApgCommand, Repo};

        let repo = Repo::new("p3-shared-store-parity");
        let scratch = repo
            .root
            .parent()
            .expect("the repo has a parent scratch dir");
        let tag = format!(
            "{}-{}",
            repo.root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            std::process::id()
        );
        let home = scratch.join(format!("{tag}-home"));
        std::fs::create_dir_all(&home).unwrap();

        // Three structural languages: the edit targets `md`, so the incremental
        // scan SKIPS `yaml` and must replay its scaffolding.
        repo.write("docs/a.md", "# A\n\nfirst\n");
        repo.write("scripts/run.sh", "#!/bin/sh\necho hi\n");
        repo.write("conf/app.yaml", "app: one\n");
        repo.commit_all("source");

        let run = |dir: &Path, args: &[&str]| {
            ApgCommand::new(args)
                .cwd(dir)
                .env("HOME", home.to_str().unwrap())
                .output()
        };
        let scan = |dir: &Path, args: &[&str]| -> String {
            let out = run(dir, args);
            let err = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(
                out.status.success(),
                "scan {args:?} in {}: {err}",
                dir.display()
            );
            err
        };
        let db_of = |dir: &Path| {
            dir.join(apg::specs::LAYOUT)
                .join(apg::specs::TRANS)
                .join("db.lbug")
        };

        // (1) The main checkout's cold scan records the yaml scaffolding under
        // the file set it observed.
        let cold = scan(&repo.root, &["scan", "."]);
        assert!(
            cold.contains("[load] writing parquet load files"),
            "the cold scan must full-load: {cold}"
        );

        // (2) A second worktree of the SAME checkout observes a DIFFERENT yaml
        // file set, so its scan writes a second yaml record — the most recent
        // write — into the one shared store (`<git-common-dir>/apg`). Main is
        // registered and live, so the collector keeps both records.
        let wt = repo.start_project("other");
        std::fs::create_dir_all(wt.join("other")).unwrap();
        std::fs::write(wt.join("other/extra.yaml"), "app: two\n").unwrap();
        let other = scan(&wt, &["scan", "."]);
        assert!(
            other.contains("[load] writing parquet load files"),
            "the second worktree's cold scan must full-load: {other}"
        );
        assert!(
            db_of(&wt).exists(),
            "the second worktree must land its own database"
        );

        // (3) A localized md body edit in main: md re-emits and yaml is skipped,
        // so its scaffolding is replayed from main's digest-addressed record.
        repo.write("docs/a.md", "# A\n\nsecond\n");
        let incremental = scan(&repo.root, &["scan", "."]);
        assert!(
            incremental.contains("[load] splice:"),
            "the localized rescan must take the splice path: {incremental}"
        );
        assert!(
            !incremental.contains("[load] writing parquet load files"),
            "the splice path must skip the full load: {incremental}"
        );
        assert!(
            incremental.contains("[scan] yaml: no changed targets"),
            "yaml must be skipped, replaying its record for this file set: {incremental}"
        );

        let snapshot = scratch.join(format!("{tag}-snapshot"));
        std::fs::create_dir_all(&snapshot).unwrap();
        let incremental_db = snapshot.join("incremental.lbug");
        std::fs::copy(db_of(&repo.root), &incremental_db).unwrap();

        // (4) FORCE a full rebuild of the SAME tree without clearing the store,
        // so the other worktree's records are still beside main's.
        let forced = scan(&repo.root, &["scan", ".", "--force"]);
        assert!(
            forced.contains("[load] writing parquet load files"),
            "the forced rebuild must full-load: {forced}"
        );
        assert!(
            !forced.contains("[load] splice:"),
            "the forced rebuild must not splice: {forced}"
        );

        // (5) The oracle: identical code-node rows (identity, location,
        // code_type, status), identical Language roots and identical
        // containment — with nothing leaked from the other worktree's yaml
        // record.
        let code = db_code_rows(&incremental_db);
        for label in ["Module", "File", "Struct"] {
            assert!(
                !code[label].is_empty(),
                "the code-table oracle must see {label} rows: {code:?}"
            );
        }
        assert_eq!(
            code,
            db_code_rows(&db_of(&repo.root)),
            "every Module/File/Struct/Function row must equal the forced full rebuild's"
        );
        let languages = db_language_rows(&incremental_db);
        assert_eq!(
            languages,
            db_language_rows(&db_of(&repo.root)),
            "every Language root must equal the forced full rebuild's"
        );
        for lang in ["md", "yaml", "sh"] {
            assert!(
                languages.contains(&vec![lang.to_string()]),
                "the {lang} root must be present: {languages:?}"
            );
        }
        let containment = db_containment_rows(&incremental_db);
        assert!(
            !containment.is_empty(),
            "the containment oracle must see edges"
        );
        assert_eq!(
            containment,
            db_containment_rows(&db_of(&repo.root)),
            "every containment edge must equal the forced full rebuild's"
        );
        assert!(
            !code["Module"].iter().any(|r| r[0] == "yaml.other"),
            "the other worktree's yaml scaffolding must not be replayed: {:?}",
            code["Module"]
        );
        assert!(
            !code["File"].iter().any(|r| r[0] == "other/extra.yaml"),
            "the other worktree's yaml file must not be spliced: {:?}",
            code["File"]
        );

        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&snapshot);
        let _ = std::fs::remove_dir_all(&repo.root);
    }
}
