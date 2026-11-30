use super::*;
use crate::layers::NodeProperties;
use crate::testutil::{nf, task_recs};

/// These operate on in-memory `Record`/`NodeFile` values (validation,
/// rendering, edge linking, coverage semantics).
mod unit {
    use super::*;

    /// The whole-branch-delta fixture adapter: with no pre-existing spec the
    /// branch spec IS the delta (law clause 5), so every solution node's
    /// `implemented-by` target is an ADDED claim and a solution node with no
    /// claim becomes a `no_claims` entry. The explicit added/removed/re-pointed
    /// deltas are exercised by the delta unit tests below; the merge-base git
    /// compare by the e2e tier.
    fn delta_from_solution_nodes(nodes: &[crate::layers::NodeFile]) -> SpecDelta {
        let mut added_claims: BTreeSet<(String, String)> = BTreeSet::new();
        let mut no_claims: BTreeSet<String> = BTreeSet::new();
        for n in nodes {
            if n.layer != "solution"
                || !["system", "container", "component"].contains(&n.node_type.as_str())
            {
                continue;
            }
            let fqn = crate::layers::fqn(crate::layers::Layer::Solution, &n.node_type, &n.name);
            let claims: Vec<&str> = n
                .out
                .iter()
                .filter(|e| e.kind == "implemented-by")
                .map(|e| e.target.as_str())
                .collect();
            if claims.is_empty() {
                no_claims.insert(fqn);
            } else {
                for c in claims {
                    added_claims.insert((fqn.clone(), c.to_string()));
                }
            }
        }
        SpecDelta {
            added_claims: added_claims.into_iter().collect(),
            removed_claims: Vec::new(),
            no_claims: no_claims.into_iter().collect(),
            changed_requirements: Vec::new(),
        }
    }

    #[test]
    fn link_phase_edges_keeps_all_satisfies_and_preserves_other_phases() {
        // Regression: the removal ran inside the loop (only the last edge
        // survived) and removed edges incident to the phase (incoming Gates
        // from a later phase were severed).
        let mut records = vec![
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
            // A later phase gating this one: incoming edge, must survive.
            Record::Gates {
                from: "foo/plan.phase-02".into(),
                to: "foo/plan.phase-01".into(),
            },
        ];
        link_phase_edges(
            "foo/plan.phase-01",
            &["R1".into(), "R2".into(), "R3".into()],
            &["3".into()],
            &mut records,
        )
        .unwrap();
        let satisfies: Vec<&str> = records
            .iter()
            .filter_map(|r| match r {
                Record::Satisfies { from, to } if from == "foo/plan.phase-01" => Some(to.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            satisfies,
            vec![
                "requirements.requirement.R1",
                "requirements.requirement.R2",
                "requirements.requirement.R3"
            ]
        );
        // Outgoing Gates set; the incoming phase-02 → phase-01 gate survives.
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Gates { from, to }
                if from == "foo/plan.phase-01" && to == "foo/plan.phase-03"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Gates { from, to }
                if from == "foo/plan.phase-02" && to == "foo/plan.phase-01"
        )));
        // Linking phase-01 to gate phase-02 would close the incoming
        // phase-02 → phase-01 gate into a cycle — rejected.
        assert!(link_phase_edges("foo/plan.phase-01", &[], &["2".into()], &mut records,).is_err());
        // Re-linking replaces, never duplicates.
        link_phase_edges("foo/plan.phase-01", &["R9".into()], &[], &mut records).unwrap();
        let satisfies: Vec<&str> = records
            .iter()
            .filter_map(|r| match r {
                Record::Satisfies { from, to } if from == "foo/plan.phase-01" => Some(to.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(satisfies, vec!["requirements.requirement.R9"]);
    }

    /// A task's assignment contract: exactly one `assigned-to` Agent, any Agent
    /// in the branch graph's roster assignable (the roster is not partitioned by
    /// role), an assigned Agent the roster lacks classified as drift, and an
    /// `implements` target that must be a Component of the solution layer. Pure
    /// in-memory: the roster is the `BTreeSet` of `agent.<file-stem>` FQNs the
    /// branch graph's Agent nodes carry.
    #[test]
    fn task_assignment_validation() {
        let roster: BTreeSet<String> = [
            "agent.implementer".to_string(),
            "agent.reviewer".to_string(),
        ]
        .into();
        let components: BTreeSet<String> = ["solution.component.app".to_string()].into();
        let assign = |agent: &str| vec![agent.to_string()];

        // Exactly one assigned-to Agent, and it must name an Agent FQN.
        assert!(
            validate_task_assignment(&assign("agent.implementer"), None, &roster, &components)
                .is_ok()
        );
        assert!(validate_task_assignment(&[], None, &roster, &components).is_err());
        assert!(validate_task_assignment(&assign(""), None, &roster, &components).is_err());
        assert!(
            validate_task_assignment(
                &[
                    "agent.implementer".to_string(),
                    "agent.reviewer".to_string()
                ],
                None,
                &roster,
                &components
            )
            .is_err()
        );

        // Any Agent is assignable to any task.
        assert!(
            validate_task_assignment(&assign("agent.reviewer"), None, &roster, &components).is_ok()
        );

        // An assigned Agent absent from the branch graph's Agent roster is drift.
        let err = validate_task_assignment(&assign("agent.ghost"), None, &roster, &components)
            .unwrap_err()
            .to_string();
        assert!(err.contains("drift"), "{err}");

        // The implements target must be a Component of the solution layer.
        assert!(
            validate_task_assignment(
                &assign("agent.implementer"),
                Some("solution.component.app"),
                &roster,
                &components
            )
            .is_ok()
        );
        assert!(
            validate_task_assignment(
                &assign("agent.implementer"),
                Some("solution.component.ghost"),
                &roster,
                &components
            )
            .is_err()
        );
    }

    /// A task's operation contract (SPEC §5): an empty edge set is a valid
    /// target-less activity; `creates` accepts a planned or still-absent target
    /// but refuses real scanned code; `modifies` accepts real scanned code and a
    /// planned node (a planned target is licensed at verify by an earlier
    /// `creates`), while `deletes` requires real scanned code (a planned or
    /// absent FQN is refused); `renames`/`moves` validate BOTH FQNs — a live
    /// source and a destination that collides with no existing code. Pure
    /// in-memory: the caller supplies the two code universes as `BTreeSet`s.
    #[test]
    fn task_operations_validation() {
        use crate::plan_cmd::authoring::{TaskOperation, validate_task_operations};

        let scanned: BTreeSet<String> = [
            "rust.apg.cmd_scan".to_string(),
            "rust.apg.plan_cmd.authoring.validate_task_assignment".to_string(),
        ]
        .into();
        let planned: BTreeSet<String> =
            ["rust.apg.plan_cmd.authoring.validate_task_operations".to_string()].into();
        let op = |kind: &str, verb: &str, target: &str, new_fqn: &str| TaskOperation {
            kind: kind.to_string(),
            verb: verb.to_string(),
            target: target.to_string(),
            new_fqn: new_fqn.to_string(),
        };
        let check = |ops: &[TaskOperation]| validate_task_operations(ops, &scanned, &planned);

        // An empty edge set is a valid target-less activity.
        assert!(check(&[]).is_ok());

        // creates: planned and absent targets are valid; real code is refused.
        assert!(
            check(&[op(
                "function",
                "creates",
                "rust.apg.plan_cmd.authoring.validate_task_operations",
                ""
            )])
            .is_ok()
        );
        assert!(
            check(&[op(
                "function",
                "creates",
                "rust.apg.plan_cmd.authoring.task_operations_validation",
                ""
            )])
            .is_ok()
        );
        let err = check(&[op("function", "creates", "rust.apg.cmd_scan", "")])
            .unwrap_err()
            .to_string();
        assert!(err.contains("already resolves to scanned code"), "{err}");

        // modifies accepts real scanned code and a planned node; deletes
        // requires real scanned code.
        for verb in ["modifies", "deletes"] {
            assert!(check(&[op("function", verb, "rust.apg.cmd_scan", "")]).is_ok());
        }
        assert!(
            check(&[op(
                "function",
                "modifies",
                "rust.apg.plan_cmd.authoring.validate_task_operations",
                "",
            )])
            .is_ok()
        );
        let err = check(&[op(
            "function",
            "deletes",
            "rust.apg.plan_cmd.authoring.validate_task_operations",
            "",
        )])
        .unwrap_err()
        .to_string();
        assert!(err.contains("planned node"), "{err}");

        // Both verbs refuse a target absent from the scanned graph.
        for verb in ["modifies", "deletes"] {
            let err = check(&[op(
                "function",
                verb,
                "rust.apg.plan_cmd.authoring.task_operations_validation",
                "",
            )])
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("does not resolve in the scanned graph"),
                "{verb}: {err}"
            );
        }

        // renames/moves validate both FQNs: a live source and a non-colliding
        // destination.
        for verb in ["renames", "moves"] {
            assert!(check(&[op("function", verb, "rust.apg.cmd_scan", "rust.apg.fresh")]).is_ok());
            let err = check(&[op(
                "function",
                verb,
                "rust.apg.cmd_scan",
                "rust.apg.plan_cmd.authoring.validate_task_assignment",
            )])
            .unwrap_err()
            .to_string();
            assert!(err.contains("must not collide"), "{verb}: {err}");
            let err = check(&[op(
                "function",
                verb,
                "rust.apg.plan_cmd.authoring.task_operations_validation",
                "rust.apg.fresh",
            )])
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("does not resolve in the scanned graph"),
                "{verb}: {err}"
            );
            let err = check(&[op("function", verb, "rust.apg.cmd_scan", "")])
                .unwrap_err()
                .to_string();
            assert!(err.contains("destination-fqn"), "{verb}: {err}");
        }
    }

    /// A phase's task list groups each line under the Agent its `assigned-to`
    /// edge names (`**agent.<stem>**`), with a task carrying no assignment under
    /// `**unassigned**`. Each task renders its title, checkbox status and one
    /// indented line per operation edge, a rename/move folding in its `->`
    /// destination; no owning-kind or tier wording appears.
    #[test]
    fn render_phase_tasks_lists_title_status_and_edges() {
        let task_fqn = "foo/plan.phase-01.task-1";
        let unassigned_fqn = "foo/plan.phase-01.task-2";
        let mut records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P".into(),
                deliverable: "D".into(),
                status: "pending".into(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".into(),
                to: task_fqn.into(),
                properties: NodeProperties::default(),
            },
            // The first task's assignment selects its group heading.
            Record::AssignedTo {
                from: task_fqn.into(),
                to: "agent.implementer".into(),
            },
            // A second task with no `assigned-to` edge renders unassigned.
            Record::Contains {
                from: "foo/plan.phase-01".into(),
                to: unassigned_fqn.into(),
                properties: NodeProperties::default(),
            },
            Record::Task {
                fqn: unassigned_fqn.into(),
                title: "U".into(),
                status: "done".into(),
            },
        ];
        // One shared task fixture carrying two operation edges: a struct
        // modify and a module rename (the latter folds in its `->`
        // destination). `task_recs` pins the task FQN and title, so both calls
        // extend the same task.
        records.extend(task_recs("struct", "modifies", "github.com/x/y.Store", ""));
        records.extend(task_recs(
            "module",
            "renames",
            "rust.apg.old",
            "rust.apg.new",
        ));

        let out = render_phase_tasks(&records, "foo/plan.phase-01");
        // Tasks group under their Agent heading; the assignment-less task falls
        // back to `**unassigned**`.
        let assigned = out.find("**agent.implementer**\n").expect(&out);
        let unassigned = out.find("**unassigned**\n").expect(&out);
        assert!(assigned < unassigned, "{out}");
        // Each task line carries its title and checkbox status.
        assert!(
            out.contains("- [ ] `foo/plan.phase-01.task-1` — T"),
            "{out}"
        );
        assert!(
            out.contains("- [x] `foo/plan.phase-01.task-2` — U"),
            "{out}"
        );
        // Each operation edge renders as one indented line.
        assert!(
            out.contains("  - struct modify `github.com/x/y.Store`"),
            "{out}"
        );
        assert!(
            out.contains("  - module rename `rust.apg.old` -> `rust.apg.new`"),
            "{out}"
        );
        // No owning-kind or tier wording remains in the render.
        assert!(!out.contains("**source**"), "{out}");
        assert!(!out.contains("**test**"), "{out}");
    }

    #[test]
    fn plan_add_phase_rejects_transitive_gate_cycle() {
        // Phase-1 gates on phase-2, phase-2 gates on phase-3. Adding
        // phase-1 → phase-3 closes 1 → 3 → 2 → 1 — the same
        // `cycle_closing_path` machinery `apg plan link` uses now guards the
        // `plan add phase --prereq` path too (REVIEW: the add arm used to push
        // Gates with no cycle check). Mirrors the spec-side phase_gate_edge
        // test.
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: String::new(),
                status: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".into(),
                number: 2,
                title: "P2".into(),
                deliverable: String::new(),
                status: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-03".into(),
                number: 3,
                title: "P3".into(),
                deliverable: String::new(),
                status: String::new(),
            },
            Record::Gates {
                from: "foo/plan.phase-02".into(),
                to: "foo/plan.phase-01".into(),
            },
            Record::Gates {
                from: "foo/plan.phase-03".into(),
                to: "foo/plan.phase-02".into(),
            },
        ];
        let err = push_gate("foo/plan.phase-01", "foo/plan.phase-03", &records).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("would create a cycle"), "got: {msg}");
        assert!(msg.contains("01 → 03"), "got: {msg}");
        // A self-gate is rejected (dedicated cycle path).
        let err = push_gate("foo/plan.phase-01", "foo/plan.phase-01", &records).unwrap_err();
        assert!(
            format!("{err:#}").contains("would create a cycle"),
            "got: {err:#}"
        );
        // A benign gate (phase-01 → phase-04) closes nothing.
        push_gate("foo/plan.phase-01", "foo/plan.phase-04", &records).unwrap();
    }

    /// Pure semantics of the delta-scoped coverage decision over a task's
    /// operation edges. A task touches each operation edge's target: a
    /// `creates`, `modifies` or `deletes` covers a claim at its target, and a
    /// `renames`/`moves` covers its live source AND its `target` destination.
    /// One task may carry several operation edges, so two distinct
    /// destinations are BOTH covered (no last-wins slot). A target-less task
    /// (no operation edge) covers nothing. FQNs compare by language-agnostic
    /// identity, so a rooted target covers a bare claim and the reverse. With
    /// no pre-existing spec the whole branch spec is the delta, so every
    /// solution claim is an ADDED claim and a claim-less solution node is a
    /// `no_claims` warning; non-solution nodes are ignored.
    #[test]
    fn coverage_check_reports_gaps_no_claims_and_verb_agnostic_touches() {
        // ONE task carrying every verb's operation edge: `task_recs` emits the
        // task record (dropped on the repeats) plus the verb's edge (and, for
        // renames/moves, the `target` destination).
        let mut records = task_recs("struct", "creates", "github.com/x/y.Gateway", "");
        for recs in [
            task_recs("struct", "modifies", "github.com/x/y.Store", ""),
            task_recs("struct", "deletes", "github.com/x/y.Removed", ""),
            task_recs(
                "struct",
                "renames",
                "github.com/x/y.Old",
                "github.com/x/y.Store2",
            ),
        ] {
            records.extend(recs.into_iter().skip(1));
        }
        // The planned-node declaration is irrelevant to coverage — the creates
        // task's touch is what counts (an implemented-by FQN may still be
        // `status: planned` in the DB, awaiting its creates task).
        records.push(Record::PlannedNode {
            fqn: "github.com/x/y.Gateway".to_string(),
            kind: "struct".to_string(),
            name: "Gateway".to_string(),
            parent: String::new(),
        });
        let nodes = vec![
            // Covered by the creates / modifies / deletes targets.
            nf(
                "solution",
                "system",
                "payments",
                &[("implemented-by", "github.com/x/y.Gateway")],
            ),
            nf(
                "solution",
                "container",
                "api",
                &[("implemented-by", "github.com/x/y.Store")],
            ),
            nf(
                "solution",
                "component",
                "legacy",
                &[("implemented-by", "github.com/x/y.Removed")],
            ),
            // A rename covers its LIVE SOURCE and its `target` destination.
            nf(
                "solution",
                "component",
                "orders",
                &[
                    ("implemented-by", "github.com/x/y.Old"),
                    ("implemented-by", "github.com/x/y.Store2"),
                ],
            ),
            // An untouched implemented-by FQN -> the gap.
            nf(
                "solution",
                "component",
                "reporting",
                &[("implemented-by", "github.com/x/y.Reporting")],
            ),
            // No implemented-by edge -> exempt, reported as a warning.
            nf("solution", "component", "checkout", &[]),
            // Not a solution kind -> ignored entirely.
            nf(
                "solution",
                "person",
                "ops",
                &[("implemented-by", "github.com/x/y.Store")],
            ),
            nf(
                "solution",
                "note",
                "design-note",
                &[("implemented-by", "github.com/x/y.Store")],
            ),
        ];
        // The fixture models the whole-branch delta (no pre-existing spec):
        // every solution claim is an added claim, the claim-less node a
        // `no_claims` warning (the merge-base compare is exercised by the e2e
        // tier).
        let delta = delta_from_solution_nodes(&nodes);
        let report = coverage_check(&records, &delta);
        // Only the reporting component's FQN is untouched: Gateway by the
        // creates, Store by the modifies, Removed by the deletes, and Old plus
        // Store2 by the rename's live source and destination.
        assert_eq!(
            report.gaps,
            vec![CoverageGap {
                solution: "solution.component.reporting".to_string(),
                fqn: "github.com/x/y.Reporting".to_string(),
            }]
        );
        assert_eq!(report.no_claims, vec!["solution.component.checkout"]);

        // One task may carry TWO rename/move destinations; BOTH are covered —
        // the touch set inserts every operation edge target, no last-wins slot.
        let mut two_destinations = task_recs(
            "struct",
            "renames",
            "github.com/x/y.OldA",
            "github.com/x/y.NewA",
        );
        two_destinations.extend(
            task_recs(
                "struct",
                "moves",
                "github.com/x/y.OldB",
                "github.com/x/y.NewB",
            )
            .into_iter()
            .skip(1),
        );
        let delta = SpecDelta {
            added_claims: vec![
                (
                    "solution.component.first".to_string(),
                    "github.com/x/y.NewA".to_string(),
                ),
                (
                    "solution.component.second".to_string(),
                    "github.com/x/y.NewB".to_string(),
                ),
            ],
            ..Default::default()
        };
        assert!(
            coverage_check(&two_destinations, &delta).gaps.is_empty(),
            "both destinations of one task's rename/move edge set are covered"
        );

        // A target-less task carries an empty edge set, so it touches nothing:
        // the added claim stays a gap.
        let target_less = task_recs("struct", "creates", "", "");
        assert_eq!(
            target_less.len(),
            1,
            "a target-less task is its record alone: {target_less:?}"
        );
        let delta = SpecDelta {
            added_claims: vec![(
                "solution.component.delta".to_string(),
                "github.com/x/y.Delta".to_string(),
            )],
            ..Default::default()
        };
        assert_eq!(
            coverage_check(&target_less, &delta).gaps,
            vec![CoverageGap {
                solution: "solution.component.delta".to_string(),
                fqn: "github.com/x/y.Delta".to_string(),
            }]
        );

        // Claims and targets compare by language-agnostic identity, so a
        // language-rooted target matches a bare claim and the reverse.
        let rooted_target = task_recs("struct", "creates", "rust.apg.cache", "");
        let bare_claim = SpecDelta {
            added_claims: vec![("solution.system.cache".to_string(), "apg.cache".to_string())],
            ..Default::default()
        };
        assert!(
            coverage_check(&rooted_target, &bare_claim).gaps.is_empty(),
            "a rooted target must cover a bare claim"
        );
        let bare_target = task_recs("struct", "creates", "apg.cache", "");
        let rooted_claim = SpecDelta {
            added_claims: vec![(
                "solution.system.cache".to_string(),
                "rust.apg.cache".to_string(),
            )],
            ..Default::default()
        };
        assert!(
            coverage_check(&bare_target, &rooted_claim).gaps.is_empty(),
            "a bare target must cover a rooted claim"
        );
    }

    /// The coverage gate is language-root agnostic: task targets / rename
    /// destinations may be language-rooted while the delta's `implemented-by`
    /// FQNs are bare (and the reverse) — the identities match, so there are NO
    /// gaps either way.
    #[test]
    fn coverage_identity_tolerates_language_root_on_both_sides() {
        let task = |fqn: &str, verb: &str, target: &str, new_fqn: &str| -> Vec<Record> {
            let mut recs = vec![Record::Task {
                fqn: fqn.to_string(),
                title: "T".to_string(),
                status: "pending".to_string(),
            }];
            let op = match verb {
                "modifies" => Some(Record::StructModify {
                    from: fqn.to_string(),
                    to: target.to_string(),
                }),
                "deletes" => Some(Record::StructDelete {
                    from: fqn.to_string(),
                    to: target.to_string(),
                }),
                "renames" => Some(Record::StructRename {
                    from: fqn.to_string(),
                    to: target.to_string(),
                }),
                "moves" => Some(Record::StructMove {
                    from: fqn.to_string(),
                    to: target.to_string(),
                }),
                _ => Some(Record::StructCreate {
                    from: fqn.to_string(),
                    to: target.to_string(),
                }),
            };
            recs.extend(op);
            if matches!(verb, "renames" | "moves") && !new_fqn.is_empty() {
                recs.push(Record::Target {
                    from: fqn.to_string(),
                    to: new_fqn.to_string(),
                });
            }
            recs
        };
        // Rooted task targets, BARE delta claims.
        let mut rooted_tasks = task("foo/plan.phase-01.task-1", "modifies", "rust.apg.cache", "");
        rooted_tasks.extend(task(
            "foo/plan.phase-01.task-2",
            "renames",
            "rust.apg.old_mod",
            "rust.apg.new_mod",
        ));
        let bare_delta = SpecDelta {
            added_claims: vec![
                ("solution.system.alpha".to_string(), "apg.cache".to_string()),
                (
                    "solution.system.beta".to_string(),
                    "apg.new_mod".to_string(),
                ),
            ],
            ..Default::default()
        };
        let report = coverage_check(&rooted_tasks, &bare_delta);
        assert!(
            report.gaps.is_empty(),
            "rooted task targets must cover bare implemented-by targets: {:?}",
            report.gaps
        );

        // BARE task targets, ROOTED delta claims (the reverse).
        let mut bare_tasks = task("foo/plan.phase-01.task-1", "modifies", "apg.cache", "");
        bare_tasks.extend(task(
            "foo/plan.phase-01.task-2",
            "renames",
            "apg.old_mod",
            "apg.new_mod",
        ));
        let rooted_delta = SpecDelta {
            added_claims: vec![
                (
                    "solution.system.alpha".to_string(),
                    "rust.apg.cache".to_string(),
                ),
                (
                    "solution.system.beta".to_string(),
                    "rust.apg.new_mod".to_string(),
                ),
            ],
            ..Default::default()
        };
        let report = coverage_check(&bare_tasks, &rooted_delta);
        assert!(
            report.gaps.is_empty(),
            "bare task targets must cover rooted implemented-by targets: {:?}",
            report.gaps
        );
    }

    /// A delta's ADDED, RE-POINTED/CHANGED and REMOVED `implemented-by`
    /// claims each oblige their code FQN to be touched — verb- and
    /// status-agnostic, with a `renames`/`moves` destination (`new_fqn`)
    /// counting, so a removed edge (or a removed solution node) yields a
    /// `deletes`/`modifies` obligation. The same pure decision applies the
    /// requirement-Satisfies gate: every requirement the delta adds or changes
    /// must be `Satisfies`'d by a phase, the gap named by the requirement FQN.
    #[test]
    fn coverage_delta_requires_added_changed_and_removed_claims() {
        // A re-pointed edge contributes BOTH ends: the NEW target as an added
        // claim and the OLD target as a removed claim. `service`/`component`
        // are both solution kinds; the two requirements are delta-added and
        // delta-changed respectively (both land in `changed_requirements`).
        let delta = SpecDelta {
            added_claims: vec![(
                "solution.component.repointed".to_string(),
                "github.com/x/y.New".to_string(),
            )],
            removed_claims: vec![(
                "solution.component.removed".to_string(),
                "github.com/x/y.Old".to_string(),
            )],
            changed_requirements: vec![
                "requirements.requirement.added-req".to_string(),
                "requirements.requirement.changed-req".to_string(),
            ],
            ..Default::default()
        };

        // Nothing touches either claim and no phase Satisfies either
        // requirement -> both claims are gaps and both requirements are
        // requirement gaps, each named by its FQN.
        let report = coverage_check(&[], &delta);
        assert_eq!(
            report.gaps,
            vec![
                CoverageGap {
                    solution: "solution.component.removed".to_string(),
                    fqn: "github.com/x/y.Old".to_string(),
                },
                CoverageGap {
                    solution: "solution.component.repointed".to_string(),
                    fqn: "github.com/x/y.New".to_string(),
                },
            ]
        );
        assert_eq!(
            report.requirement_gaps,
            vec![
                "requirements.requirement.added-req".to_string(),
                "requirements.requirement.changed-req".to_string(),
            ]
        );

        // A `renames` destination covers the added claim; a `deletes` covers
        // the removed claim (verb-agnostic); one `Satisfies` per changed
        // requirement clears the requirement gate.
        let mut records = task_recs(
            "struct",
            "renames",
            "github.com/x/y.Unrelated",
            "github.com/x/y.New",
        );
        records.extend(task_recs("struct", "deletes", "github.com/x/y.Old", ""));
        records.extend([
            Record::Satisfies {
                from: "foo/plan.phase-01".to_string(),
                to: "requirements.requirement.added-req".to_string(),
            },
            Record::Satisfies {
                from: "foo/plan.phase-01".to_string(),
                to: "requirements.requirement.changed-req".to_string(),
            },
        ]);
        let report = coverage_check(&records, &delta);
        assert!(report.gaps.is_empty(), "{report:?}");
        assert!(report.requirement_gaps.is_empty(), "{report:?}");

        // The requirement gate is per-FQN: Satisfies'ing only one leaves the
        // other a gap, independent of the (now-covered) claims.
        let mut records = task_recs(
            "struct",
            "renames",
            "github.com/x/y.Unrelated",
            "github.com/x/y.New",
        );
        records.extend(task_recs("struct", "deletes", "github.com/x/y.Old", ""));
        records.push(Record::Satisfies {
            from: "foo/plan.phase-01".to_string(),
            to: "requirements.requirement.added-req".to_string(),
        });
        let report = coverage_check(&records, &delta);
        assert!(report.gaps.is_empty(), "{report:?}");
        assert_eq!(
            report.requirement_gaps,
            vec!["requirements.requirement.changed-req".to_string()]
        );
    }

    /// Coverage is scoped to the merge-base delta, never to spine
    /// reachability: `coverage_check` does not walk the Requirement
    /// ←driven-by— Service ←realises— Component —implemented-by→ code spine,
    /// and the phase `Satisfies` set never widens the implemented-by obligation
    /// set — it ONLY discharges the delta's added-or-changed requirements. A
    /// delta claim reached by no spine is still required; an unchanged
    /// pre-existing claim is exempt however the spine runs.
    #[test]
    fn coverage_delta_exempts_unchanged_nodes_and_ignores_spine() {
        // `r` is a delta requirement (the Satisfies-gate input); the sole
        // claim is an added delta claim reached by no spine.
        let delta = SpecDelta {
            added_claims: vec![(
                "solution.component.delta".to_string(),
                "github.com/x/y.Delta".to_string(),
            )],
            changed_requirements: vec!["requirements.requirement.r".to_string()],
            ..Default::default()
        };

        // A phase Satisfies `r` (whose spine could reach an UNCHANGED
        // pre-existing claim) and the only task touches an unrelated FQN: the
        // delta claim is STILL a gap — scope is the delta, not the spine — and
        // the Satisfies never imposes an obligation on any unchanged code.
        let mut records = task_recs("struct", "modifies", "github.com/x/y.Unrelated", "");
        records.push(Record::Satisfies {
            from: "foo/plan.phase-01".to_string(),
            to: "requirements.requirement.r".to_string(),
        });
        let report = coverage_check(&records, &delta);
        assert_eq!(
            report.gaps,
            vec![CoverageGap {
                solution: "solution.component.delta".to_string(),
                fqn: "github.com/x/y.Delta".to_string(),
            }]
        );
        // `r` is Satisfies'd so the requirement gate is clear; no unchanged
        // pre-existing code appears (it is not in the delta at all).
        assert!(
            report
                .gaps
                .iter()
                .all(|g| g.fqn != "github.com/x/y.Unchanged"),
            "unchanged pre-existing code must never be a gap: {report:?}"
        );
        assert!(report.requirement_gaps.is_empty(), "{report:?}");

        // Touching the delta claim clears the claim gap, and dropping the
        // Satisfies (keeping the touch) makes ONLY the requirement a gap —
        // Satisfies discharges requirements, never implemented-by claims.
        let records = task_recs("struct", "modifies", "github.com/x/y.Delta", "");
        let report = coverage_check(&records, &delta);
        assert!(report.gaps.is_empty(), "{report:?}");
        assert_eq!(
            report.requirement_gaps,
            vec!["requirements.requirement.r".to_string()]
        );

        // Delta claim touched AND requirement Satisfies'd -> the delta decision
        // is fully clear.
        let mut records = task_recs("struct", "modifies", "github.com/x/y.Delta", "");
        records.push(Record::Satisfies {
            from: "foo/plan.phase-01".to_string(),
            to: "requirements.requirement.r".to_string(),
        });
        let report = coverage_check(&records, &delta);
        assert!(report.gaps.is_empty(), "{report:?}");
        assert!(report.requirement_gaps.is_empty(), "{report:?}");
    }

    /// `realization_candidates` (pure) offers the authored FQN, its identity,
    /// and every `<root>.<identity>` variant — the set whose real realization
    /// satisfies the planned-node gate under either rooting.
    #[test]
    fn realization_candidates_cover_both_rootings() {
        let rooted = realization_candidates("rust.apg.cache");
        assert!(rooted.contains(&"rust.apg.cache".to_string()));
        assert!(rooted.contains(&"apg.cache".to_string()));
        assert!(rooted.contains(&"java.apg.cache".to_string()));
        assert!(!rooted.contains(&"rust.rust.apg.cache".to_string()));

        let bare = realization_candidates("apg.cache");
        assert!(bare.contains(&"apg.cache".to_string()));
        assert!(bare.contains(&"rust.apg.cache".to_string()));
        assert!(bare.contains(&"go.apg.cache".to_string()));
    }

    /// Pure licensing semantics for a `modifies` of a still-planned node
    /// (requirement `planned-node-modifies-is-licensed-by-an-earlier-creates`):
    /// the modify is legal only when another task `creates` the same FQN in a
    /// strictly earlier phase. A missing creator and a same- or later-phase
    /// creator are each a gap naming the target and both phases; an
    /// earlier-phase creator licenses it; and a `modifies` of real
    /// (non-declared) code is outside this gate entirely.
    #[test]
    fn planned_modify_licensing() {
        const TARGET: &str = "rust.apg.cache";
        let phase = |number: u32| Record::PlanPhase {
            fqn: format!("foo/plan.phase-{number:02}"),
            number,
            title: format!("P{number}"),
            deliverable: String::new(),
            status: "pending".into(),
        };
        let task_fqn = |phase: u32, k: u32| format!("foo/plan.phase-{phase:02}.task-{k}");
        let task = |phase: u32, k: u32| Record::Task {
            fqn: task_fqn(phase, k),
            title: "T".into(),
            status: "pending".into(),
        };
        let creates = |phase: u32, k: u32| Record::FunctionCreate {
            from: task_fqn(phase, k),
            to: TARGET.into(),
        };
        let modifies = |phase: u32, k: u32| Record::FunctionModify {
            from: task_fqn(phase, k),
            to: TARGET.into(),
        };
        let planned = || Record::PlannedNode {
            fqn: TARGET.into(),
            kind: "function".into(),
            name: "cache".into(),
            parent: "rust.apg".into(),
        };

        // 1. No `creates` anywhere: one gap naming the planned target.
        let gaps = planned_modify_licensing_gaps(&[
            phase(1),
            phase(2),
            task(1, 1),
            modifies(1, 1),
            planned(),
        ]);
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert!(gaps[0].contains(TARGET), "{gaps:?}");
        assert!(gaps[0].contains("no plan task `creates` it"), "{gaps:?}");

        // 2. A `creates` in the SAME phase is not strictly earlier -> a gap.
        let gaps = planned_modify_licensing_gaps(&[
            phase(1),
            task(1, 1),
            modifies(1, 1),
            task(1, 2),
            creates(1, 2),
            planned(),
        ]);
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert!(gaps[0].contains("strictly earlier"), "{gaps:?}");
        assert!(gaps[0].contains("is in phase 1"), "{gaps:?}");

        // 3. A `creates` in a LATER phase -> a gap naming both phases.
        let gaps = planned_modify_licensing_gaps(&[
            phase(1),
            phase(2),
            task(1, 1),
            modifies(1, 1),
            task(2, 1),
            creates(2, 1),
            planned(),
        ]);
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert!(gaps[0].contains("phase 1)"), "{gaps:?}");
        assert!(gaps[0].contains("is in phase 2"), "{gaps:?}");

        // 4. A `creates` in an EARLIER phase licenses the modify.
        let gaps = planned_modify_licensing_gaps(&[
            phase(1),
            phase(2),
            task(1, 1),
            creates(1, 1),
            task(2, 1),
            modifies(2, 1),
            planned(),
        ]);
        assert!(gaps.is_empty(), "{gaps:?}");

        // 5. A `modifies` whose target is not a declared planned node is real
        // code — outside this gate, untouched.
        let gaps = planned_modify_licensing_gaps(&[phase(1), task(1, 1), modifies(1, 1)]);
        assert!(gaps.is_empty(), "{gaps:?}");

        // Repeated identical edges collapse to one gap (sorted, deduplicated).
        let gaps = planned_modify_licensing_gaps(&[
            phase(1),
            task(1, 1),
            modifies(1, 1),
            modifies(1, 1),
            planned(),
        ]);
        assert_eq!(gaps.len(), 1, "{gaps:?}");
    }

    /// A removed target's Feedback record is deleted with it — its `Reviews`
    /// edge goes in the same pass (feedback-follows-its-target) — while a Note
    /// whose only `Details` attachment was the removed node is still
    /// garbage-collected.
    #[test]
    fn cascade_remove_deletes_feedback_records_and_gc_notes() {
        let removed = "foo/plan.phase-01.task-1".to_string();
        let mut records = vec![
            Record::Task {
                fqn: removed.clone(),
                title: "T1".into(),
                status: "pending".into(),
            },
            Record::Feedback {
                fqn: "foo/feedback-1".into(),
                body: "needs work".into(),
                status: "open".into(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-1".into(),
                to: removed.clone(),
            },
            // A Note attached only to the removed task -> orphaned.
            Record::Note {
                fqn: "foo/plan.note-1".into(),
                body: "orphan".into(),
                kind: String::new(),
                properties: NodeProperties::default(),
            },
            Record::Details {
                from: "foo/plan.note-1".into(),
                to: removed.clone(),
                properties: NodeProperties::default(),
            },
            // A Note attached to a surviving record -> kept.
            Record::Note {
                fqn: "foo/plan.note-2".into(),
                body: "keep".into(),
                kind: String::new(),
                properties: NodeProperties::default(),
            },
            Record::Details {
                from: "foo/plan.note-2".into(),
                to: "foo/plan.phase-01".into(),
                properties: NodeProperties::default(),
            },
        ];
        cascade_remove(&mut records, std::slice::from_ref(&removed));

        // The task is gone...
        assert!(
            !records
                .iter()
                .any(|r| matches!(r, Record::Task { fqn, .. } if fqn == &removed)),
            "{records:?}"
        );
        // ...and so does the Feedback record that reviewed it, together with its
        // Reviews reference (feedback dies with its target).
        assert!(
            !records.iter().any(|r| matches!(
                r,
                Record::Feedback { fqn, .. } if fqn == "foo/feedback-1"
            )),
            "{records:?}"
        );
        assert!(
            !records.iter().any(|r| matches!(
                r,
                Record::Reviews { from, .. } if from == "foo/feedback-1"
            )),
            "{records:?}"
        );
        // The orphaned Note (and its Details edge) is GC'd; the attached one
        // survives with its edge intact.
        assert!(
            !records
                .iter()
                .any(|r| matches!(r, Record::Note { fqn, .. } if fqn == "foo/plan.note-1")),
            "{records:?}"
        );
        assert!(
            !records.iter().any(|r| matches!(
                r,
                Record::Details { from, .. } if from == "foo/plan.note-1"
            )),
            "{records:?}"
        );
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Details { from, to, .. }
                if from == "foo/plan.note-2" && to == "foo/plan.phase-01"
        )));
    }
}
