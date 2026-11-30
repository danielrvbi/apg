//! Relocated e2e tests for `apg project`.
//! The `project_cmd` module is e2e-only — every test
//! does real I/O — so there is no sibling `src/project_cmd/tests.rs` and this
//! crate holds both the tests and their `mod tests`-root support helpers.

mod common;

use apg::artifacts;
use apg::git;
use apg::layers::{self, InEdge, NodeFile, OutEdge};
use apg::plan_cmd;
use apg::project_cmd::*;
use apg::registry;
use apg::schema::Record;
use apg::specs;
use apg::testutil::{self, Repo};
use common::wt_commit;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The module/fqn namespace the payload fixtures use.
const MOD: &str = "fixture.mod";
const FILE: &str = "/abs/store.go";
/// The hermetic scan (`testutil::scan_checkout`, lang_switch `go`) roots the
/// frontend-emitted module identity, so the canonical FQN of the fixture's
/// scanned code is `go.fixture.mod.*` — the form every scanned-code
/// expectation and every authored `implemented-by` target must use.
const MOD_FQN: &str = "go.fixture.mod";

fn start_scan(dir: &Path) -> anyhow::Result<()> {
    testutil::scan_checkout(dir)
}

/// Rewrites the fixture's committed `apg/config.json` (the whole file)
/// and commits it, so the layout declares `version` (`None` → the
/// unversioned, pre-versioning shape).
fn set_layout_version(repo: &Repo, version: Option<&str>) {
    let json = match version {
        Some(v) => {
            format!("{{\n  \"default\": \"src\",\n  \"types\": [],\n  \"version\": \"{v}\"\n}}\n")
        }
        None => "{ \"default\": \"src\", \"types\": [] }\n".to_string(),
    };
    repo.write("apg/config.json", &json);
    repo.commit_all("set layout version");
}

/// The binary's version with a patch bump — same major.minor, so the R10
/// gate must proceed (patch differences never block).
fn patch_shifted_version() -> String {
    let v: Vec<u64> = env!("CARGO_PKG_VERSION")
        .split('.')
        .map(|p| p.parse().unwrap())
        .collect();
    format!("{}.{}.{}", v[0], v[1], v[2] + 1)
}

/// A version whose major.minor is guaranteed older than the binary's
/// (e.g. 0.9.x for a 0.10.4 binary).
fn older_minor_version() -> String {
    let v: Vec<u64> = env!("CARGO_PKG_VERSION")
        .split('.')
        .map(|p| p.parse().unwrap())
        .collect();
    if v[1] > 0 {
        format!("{}.{}.0", v[0], v[1] - 1)
    } else {
        format!("{}.99.0", v[0].saturating_sub(1))
    }
}

/// A version whose major.minor is guaranteed newer than the binary's
/// (e.g. 0.11.x / 1.x for a 0.10.4 binary).
fn newer_minor_version() -> String {
    let v: Vec<u64> = env!("CARGO_PKG_VERSION")
        .split('.')
        .map(|p| p.parse().unwrap())
        .collect();
    format!("{}.{}.0", v[0], v[1] + 1)
}

// ------------------------------------------------------------------
// task-4 AC (int): one command yields worktree + branch + branch DB off
// the DEFAULT branch; in-context re-run no-ops and prints the path;
// identity correct in worktree vs main.
// ------------------------------------------------------------------

// ------------------------------------------------------------------
// task-12 (e2e): start on main -> mutate -> verify -> merge -> main
// rebuild; verify rejects unrealized planned nodes, dangling targets,
// and unresolved feedback.
// ------------------------------------------------------------------

/// Authors the durable spec as a node file under `apg/layers/` (the
/// new-model store) rather than the retired `apg/specs/` JSONL: one
/// requirement node rooted in a User through `requires` (the minimum a
/// whole-model merge-strength check accepts), written through the node-file
/// mutation funnel (guard → validate → atomic write → commit → re-merge).
/// `implemented_by` is the Component's single `implemented-by` target — a real
/// scanned-code FQN in the calling fixture's code universe.
fn write_spec_node(wt_apg: &Path, implemented_by: &str) {
    let mut requirement = nf(
        "requirements",
        "requirement",
        "timer",
        "A workitem can be started",
        &[("id", "R1")],
    );
    requirement
        .in_edges
        .push(in_e("requires", "requirements.user.agent"));
    requirement
        .in_edges
        .push(in_e("driven-by", "domain.service.tick-svc"));
    let mut user = nf(
        "requirements",
        "user",
        "agent",
        "The codebase agent that starts workitems.",
        &[],
    );
    user.out
        .push(out_e("requires", "requirements.requirement.timer"));
    let mut svc = nf("domain", "service", "tick-svc", "One tick", &[]);
    svc.out
        .push(out_e("driven-by", "requirements.requirement.timer"));
    svc.in_edges.push(in_e("contains", "domain.group.billing"));
    svc.in_edges
        .push(in_e("realises", "solution.component.tick-cmp"));
    let mut grp = nf("domain", "group", "billing", "the billing group", &[]);
    grp.out.push(out_e("contains", "domain.service.tick-svc"));
    let mut cmp = nf("solution", "component", "tick-cmp", "tick component", &[]);
    cmp.out.push(out_e("realises", "domain.service.tick-svc"));
    cmp.out.push(out_e("is-role", "solution.role.tick-role"));
    cmp.out.push(out_e("implemented-by", implemented_by));
    let mut role = nf(
        "solution",
        "role",
        "tick-role",
        "the tick role",
        &[("applies-to", "component")],
    );
    role.in_edges
        .push(in_e("is-role", "solution.component.tick-cmp"));
    layers::write_project(wt_apg, &[requirement, user, svc, grp, cmp, role], &[]).unwrap();
}

/// A plan whose single task plans `fixture.mod.Widget` (not yet real
/// code) and carries one open feedback on the task.
fn plan_records(with_feedback: bool) -> Vec<Record> {
    let mut r: Vec<Record> = vec![
        Record::Plan {
            fqn: "foo/plan".into(),
            title: "Foo plan".into(),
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
        Record::Satisfies {
            from: "foo/plan.phase-01".into(),
            to: "requirements.requirement.timer".into(),
        },
        Record::Task {
            fqn: "foo/plan.phase-01.task-1".into(),
            title: "T".into(),
            status: "pending".into(),
        },
        Record::StructCreate {
            from: "foo/plan.phase-01.task-1".into(),
            to: format!("{MOD_FQN}.Widget"),
        },
        Record::Contains {
            from: "foo/plan.phase-01".into(),
            to: "foo/plan.phase-01.task-1".into(),
            properties: layers::NodeProperties::default(),
        },
        Record::PlannedNode {
            fqn: format!("{MOD_FQN}.Widget"),
            kind: "struct".into(),
            name: "Widget".into(),
            parent: MOD_FQN.into(),
        },
    ];
    if with_feedback {
        r.push(Record::Feedback {
            fqn: "foo/feedback-1".into(),
            body: "unresolved".into(),
            status: "open".into(),
            disposition: String::new(),
        });
        r.push(Record::Reviews {
            from: "foo/feedback-1".into(),
            to: "foo/plan.phase-01.task-1".into(),
        });
    }
    r
}

/// A minimal renderable plan store for `project`: one `Plan` record carrying
/// `title`, written with the plain JSONL primitive (no re-ingest, no database).
/// The rendered first line is `# Plan — <title>`, so a binding test can tell
/// which checkout's store a bound read actually touched.
fn plan_with_title(project: &str, title: &str) -> Vec<Record> {
    vec![Record::Plan {
        fqn: format!("{project}/plan"),
        title: title.to_string(),
        strategy: String::new(),
    }]
}

// ------------------------------------------------------------------
// phase-5 task-1 (e2e): bootstrap dogfood — the apg-projects change-set
// re-materializes in the layers model through the REAL project flow
// (SPEC §6: "this spec ... will be re-materialized in the new model
// later" — this is that re-materialization): start from the main
// checkout (worktree + branch + copied scan) -> author the tiers as node
// files through the write_project funnel (the same funnel `apg node`/
// `apg edge` use) -> the transient plan ingests alongside -> verify ->
// merge -> main rebuild. Plus the SPEC §6 guard: the test worktree
// `apg/.worktrees/test` stays until before shipping and cleanup deletes
// no branch.
// ------------------------------------------------------------------

/// The code FQNs the solution tier's `implemented-by` edges claim — all
/// resolve in the fixture's scanned graph, and the plan's tasks must touch
/// every one of them for derived solution coverage (SPEC §5).
const IMPL_FQNS: [&str; 5] = [
    "go.fixture.mod.ProjectStart",
    "go.fixture.mod.MutationGuard",
    "go.fixture.mod.LayersSerializer",
    "go.fixture.mod.PlanBridge",
    "go.fixture.mod.InitVersionGate",
];

/// A bare node file (identity + prose + metadata; edges added by the
/// pairing helpers below).
fn nf(layer: &str, node_type: &str, name: &str, body: &str, props: &[(&str, &str)]) -> NodeFile {
    NodeFile {
        layer: layer.to_string(),
        node_type: node_type.to_string(),
        name: name.to_string(),
        body: body.to_string(),
        properties: props
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        out: Vec::new(),
        in_edges: Vec::new(),
    }
}

fn out_e(kind: &str, target: &str) -> OutEdge {
    OutEdge {
        kind: kind.to_string(),
        target: target.to_string(),
        properties: BTreeMap::new(),
    }
}

fn in_e(kind: &str, source: &str) -> InEdge {
    InEdge {
        kind: kind.to_string(),
        source: source.to_string(),
        properties: BTreeMap::new(),
    }
}

/// Pushes a node and records its FQN (`<layer>.<type>.<name>`) in `idx`.
fn tier_push(nodes: &mut Vec<NodeFile>, idx: &mut BTreeMap<String, usize>, n: NodeFile) {
    let f = format!("{}.{}.{}", n.layer, n.node_type, n.name);
    idx.insert(f, nodes.len());
    nodes.push(n);
}

/// Adds one edge to BOTH endpoint files (SPEC §4.1 pairwise rule — out in
/// the source's file, matching in in the target's).
fn tier_edge(
    nodes: &mut [NodeFile],
    idx: &BTreeMap<String, usize>,
    kind: &str,
    from: &str,
    to: &str,
) {
    nodes[idx[from]].out.push(out_e(kind, to));
    nodes[idx[to]].in_edges.push(in_e(kind, from));
}

/// The re-materialized apg-projects tiers in the layers model: tier 1
/// (stakeholder/user + the 20 requirements R1–R20 with their `contains`
/// decomposition edges, AC constraints), tier 2 (the
/// change-sets domain: group/entities/events/value + the four domain laws
/// as constraints), tier 3 (the apg-cli C4 solution: system + five
/// containers, each with a component that realises the change-set-records
/// service and is `implemented-by` its code FQN), plus the
/// implementation-layer notes (each detailing exactly one code FQN —
/// notes are confined to the implementation layer), threaded through the
/// strictly sequential spine (Requirement ←driven-by— Service ←realises—
/// Component —implemented-by→ code). Bodies are condensed from
/// plans/SPEC-apg-projects.md §1–6 and the old-model bootstrap
/// apg/specs/apg-projects.jsonl — the lossy mapping is the spec-writer's
/// judgement (SPEC §4.1 "re-materialize instead").
fn apg_projects_tier_nodes() -> Vec<NodeFile> {
    let mut nodes: Vec<NodeFile> = Vec::new();
    let mut idx: BTreeMap<String, usize> = BTreeMap::new();

    // --- Tier 1: requirements -------------------------------------
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "requirements",
            "stakeholder",
            "maintainer",
            "The apg maintainers — anyone with an interest in the projects model and its dogfooding (SPEC §1: a thing that has an opinion).",
            &[],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "requirements",
            "user",
            "agent",
            "The codebase agents (navigator/implementer) — a thing that uses the system (SPEC §6 agent flow: the navigator runs `apg project start <name>` from the main checkout and operates with cwd inside the worktree).",
            &[],
        ),
    );
    // (id, feature, body) — condensed from the old-model bootstrap
    // requirements (apg/specs/apg-projects.jsonl), source cites kept.
    let reqs: &[(&str, &str, &str)] = &[
        (
            "R1",
            "project-start",
            "`apg project start <name>` creates the project context in one command: worktree + branch off the repo's DEFAULT branch (symbolic HEAD, not literal main) + auto-scan (worktree + branch + branch DB). Worktree location fixed at <main>/apg/.worktrees/<project>. Always a branch — no escape hatch. Idempotent ONLY when <name> matches the current project context; otherwise hard fail. AC: one command yields worktree + branch + branch DB. Source: SPEC-apg-projects.md §2.1.",
        ),
        (
            "R2",
            "project-start",
            "Hard refusals at project start: non-git dirs (suggest `apg init`); dirty main at start; unborn HEAD; invalid branch names NEVER sanitized (project names inherit git refname constraints); every collision is a case-specific \"project already exists\" naming the actual state and the fix command. `project start` is a main-checkout operation: run from inside a worktree → hard fail (\"you work one project at a time\"). AC: refusal exits 1 with a fix line. Source: SPEC-apg-projects.md §2.1.",
        ),
        (
            "R3",
            "mutation-guard",
            "The project membership guard: guards WRITES only — reads are always allowed; `project start` itself is unguarded (the entry point). Writes refuse outside a project context. Membership = \"the project's worktree, on the project's branch\": current branch == project name AND current checkout is the project's worktree; failure messages name which half failed. Main is never a mutation place — delivered or not. AC: a failure names which half failed. Source: SPEC-apg-projects.md §2.2.",
        ),
        (
            "R4",
            "mutation-guard",
            "The guard lives in the central mutation funnel — write_jsonl_and_reingest (src/artifacts.rs) — beside the existing staleness gate: one check covers all mutations. Consequence: non-git test fixtures gain a real project context (real git fixtures with branch + worktree). Source: SPEC-apg-projects.md §2.3.",
        ),
        (
            "R5",
            "mutation-guard",
            "`apg plan apply` is renamed `apg plan verify` — the binary applies nothing; verify is the pre-merge coherence gate (no remaining planned/dangling nodes + all feedback resolved), guarded (a verdict is only meaningful against the branch's graph). `apg project merge` = verify gate → merge → main rebuild: binary-operated via git2 from the main checkout — the project's terminal lifecycle act; the rebuild is a plain unguarded scan on main. Source: SPEC-apg-projects.md §2.2 + §2.3.",
        ),
        (
            "R6",
            "binary-plumbing",
            "git2 crate with default-features = false (no https/ssh → no OpenSSL). The git CLI is never shelled out to; push/tag remain human-approved acts. VI: cargo check and cargo test pass green with git2 default-features=false. Source: SPEC-apg-projects.md §2.3.",
        ),
        (
            "R7",
            "binary-plumbing",
            "Root resolution split: keep the existing walk-up for checkout-local apg/ (correct in worktrees by construction); git2 for identity (branch, checkout path, main path, worktree existence). Invariant: the git checkout root contains the walked-up apg/ — verify cheaply, error on divergence. Source: SPEC-apg-projects.md §2.3.",
        ),
        (
            "R8",
            "binary-plumbing",
            "Graph mutations auto-commit on the project branch via git2: one commit per logical mutation (single-file diffs); after an auto-commit the staleness gate's recorded scan_meta is re-anchored (DB and tree in sync by construction). Plan mutations NEVER commit — .trans is gitignored and transient. Source: SPEC-apg-projects.md §2.3 + §4.2.",
        ),
        (
            "R9",
            "init-version-gate",
            "`apg init` scaffolds apg/.worktrees/ + its gitignore entry and writes the binary version into apg/config.json as a binary-managed `version` field (user code_type rules untouched). `project start` self-heals the dir/gitignore if absent. Source: SPEC-apg-projects.md §2.4.",
        ),
        (
            "R10",
            "init-version-gate",
            "The version gate BLOCKS, never warns: same major.minor → proceed (patch diff fine); missing `version` → block; major or minor mismatch in EITHER direction → block with upgrade guidance. Applies to `apg scan` and `apg project start` (the layout-touching ops); `apg init` is the upgrade act. Source: SPEC-apg-projects.md §2.4.",
        ),
        (
            "R11",
            "tier-model",
            "One model per layer (2.0 catalog): requirements = Stakeholder/User/Requirement/Note/Constraint with the requirement tree at all depths (theme → epic → feature → story is ONE node type; decompose until each requirement is atomic/testable); domain = Group/Entity/Value/Service/Note/Constraint; solution = System/Container/Component/Person/Note/Constraint; plans = the bridge, .trans-only; implementation = code — scanned, never serialized (Note/Constraint attach only); global = Constraint (the laws) + Notes. Source: SPEC-apg-projects.md §3.1.",
        ),
        (
            "R12",
            "tier-model",
            "Domain semantics use PLAIN names (DDD nomenclature is cryptic): Group hierarchical (groups in groups), attributes core/supporting/generic + optional root (aggregate-groups); BoundedContext/Subdomain/Aggregate/DomainRule collapse into it. Entity kind entity|event (events are ephemeral entities with motion, not a type). Value immutable. Service stateless behaviour. Container kind app/service/db/queue. Solution = C4 only; Person is the C4 view of User/Stakeholder. Stakeholder = anyone with an interest (\"a thing that has an opinion\"); User ⊂ Stakeholder (\"a thing that uses the system\"). Source: SPEC-apg-projects.md §3.1.",
        ),
        (
            "R13",
            "tier-model",
            "Spine strictly sequential — no tier skips (lint): Stakeholder/User —requires→ Requirement —contains→ Requirement —drives→ Service ←realises— Component —implemented-by→ code. Write-time relationship catalogue (§4): requires/contains/drives/realises/is-role/reads/writes/calls/publishes/subscribes/uses/represents/implemented-by with their exact source/target shapes and cardinalities. Node rules: name allowlist [a-z0-9][a-z0-9-]* (refuse, never sanitize); type must exist in its layer; Entity requires kind; Group takes core/supporting/generic + optional root; Container takes app/service/db/queue; FQN = <layer>.<type>.<name>; names unique per (layer, type); contains trees acyclic; dangling FQN references are write-time errors. Source: SPEC.md §4.",
        ),
        (
            "R14",
            "tier-model",
            "Coupling is DERIVED, never stored: A and B are coupled iff a service/event edge chain connects them. The DDD context-map flavors (direct/published/translated/shared/coevolving) are EDGE ATTRIBUTES on calls/publishes/subscribes — never node types, never Group→Group edges. Constraints are PROSE (\"X must hold\") over things that EXIST: the binary validates structure and references at write time; a constraint's layer declares its scope (a requirements/domain/solution constraint binds that tier); SATISFACTION IS ASSESSED BY REVIEW, never executed. Source: SPEC.md §4 + §7.1.",
        ),
        (
            "R15",
            "serialization",
            "Layout + identity: the SIX-layer catalog with storage policy separate from it — plans serialize only under apg/.trans/plans/ (transient, per branch); implementation = the code (scanned, never serialized; attach-only note/constraint durable dir); the other four durable. apg/layers/ tree plus the complete .trans mirrors (all six tiers incl. global). One file per node; the file name IS the identity: FQN = <layer>.<type>.<name>, no project prefix. Node-file schema: layer/type/name/body/properties/in/out. Short ids may exist as metadata only, never as identity. Source: SPEC-apg-projects.md §4.1.",
        ),
        (
            "R16",
            "serialization",
            "Edge pairing + atomic write-throughs: BOTH in and out edges live in the node file; an in/out edge in one file without the matching out/in edge (same source, kind, target, AND properties) in the other endpoint's file is an ERROR caught at ingestion; outgoing edges are canonical. Transient-to-durable relationships stay ENTIRELY in .trans. Code endpoints are EXEMPT from the pairwise rule — implemented-by is recorded spec-side only, validated against the scanned graph: resolves → real; planned → pending, not an error; gone → error (spec drift). Renames/deletions are atomic write-throughs: one logical mutation updates ALL affected files and commits once; restore the previous state on failure. Source: SPEC-apg-projects.md §4.1.",
        ),
        (
            "R17",
            "serialization",
            "No migration: legacy apg/specs/*.jsonl and apg/notes/ are NOT read; the version gate blocks old layouts; re-materialize instead — the lossy mapping is the spec-writer's judgement, not a converter's. The old `apg spec` / `apg invariant` command surfaces and the old-model graph vocabulary are removed from the binary — node kinds are exactly the §3.2 vocabulary plus the code kinds and the transient plan/review kinds; edge kinds are exactly the §4 relationship catalogue plus the §5 plan/feedback edges. Source: SPEC-apg-projects.md §4.1.",
        ),
        (
            "R18",
            "plans-transient",
            "Plans are tier 4 — the bridge. Plan nodes (PlanPhase, Task, planned Implementation nodes) exist ONLY in apg/.trans/plans/ per branch, never durable. Plan edges: contains (Plan ⊃ PlanPhase ⊃ Task), gates (PlanPhase→PlanPhase), satisfies (PlanPhase→Requirement), and Task→Implementation verbs (creates/modifies/deletes/renames/moves — further verbs reveal themselves through dogfooding). Feedback is transient — branch-lifecycle data, never committed; .trans mirrors the layers structure; Reviews edges link feedback to durable nodes; review state dies with the branch, the reviewed nodes persist. Verification items are the plan's test tier (unit/int/e2e), not graph content. Source: SPEC-apg-projects.md §5.",
        ),
        (
            "R19",
            "plans-transient",
            "Coverage is derived and enforced: every solution node's implemented-by FQN must be touched by at least one plan task; the plan is the HOW for the whole solution; the bridge is complete iff coverage holds. Source: SPEC-apg-projects.md §5.",
        ),
        (
            "R20",
            "rollout",
            "Standalone change-set + dogfood operational flow: the apg repo dogfoods the model — THIS spec is the bootstrap dogfood (authored with the v0.10.4 binary in the old model, within its boundaries; branch/worktree created manually because `apg project start` does not exist yet; from the next feature onward the binary handles it). Agent flow: the navigator runs `apg project start <name>` from the main checkout; the binary prints the worktree path; the navigator operates with cwd inside the worktree; suite tools work unchanged — walk-up discovery finds the worktree's own apg/. Test worktree apg/.worktrees/test stays until before shipping; cleanup deletes no branch. Source: SPEC-apg-projects.md §6.",
        ),
    ];
    for (id, feature, body) in reqs {
        tier_push(
            &mut nodes,
            &mut idx,
            nf(
                "requirements",
                "requirement",
                &id.to_lowercase(),
                body,
                &[("id", id), ("feature", feature)],
            ),
        );
    }
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "requirements",
            "constraint",
            "ac-start-one-command",
            "R1 AC (§2.1): one `apg project start <name>` command yields the worktree + branch + branch DB — the branch DB exists after start.",
            &[],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "requirements",
            "constraint",
            "ac-refusals-name-fix",
            "R2 AC (§2.1): every hard-refusal case exits 1 with a fix line on stderr naming the actual state and the command that fixes it.",
            &[],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "requirements",
            "constraint",
            "ac-membership-names-half",
            "R3 AC (§2.2): a refused mutation's error names which membership half failed (branch half vs worktree half) plus one actionable fix line.",
            &[],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "implementation",
            "note",
            "bootstrap-dogfood",
            "This session is the bootstrap dogfood: branch/worktree created manually because `apg project start` does not exist yet; from the next feature onward the binary handles it. This change-set is standalone (SPEC §6).",
            &[("kind", "background")],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "implementation",
            "note",
            "worktree-safety",
            "The fixed worktree location <main>/apg/.worktrees/<project> is a gitignored path INSIDE the main checkout — tested and verified safe; the test worktree apg/.worktrees/test stays until before shipping; cleanup deletes no branch (SPEC §2.1/§6).",
            &[("kind", "background")],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "implementation",
            "note",
            "write-through-regression",
            "Regression target (bootstrap note-18): a node rewrite must preserve/rewrite ALL incident edges — never drop them silently. The old-model body-upsert did exactly that; the 2.0 atomic write-through (R16, §4.1) is the fix.",
            &[("kind", "design")],
        ),
    );

    // --- Tier 2: domain -------------------------------------------
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "domain",
            "group",
            "change-sets",
            "The projects-model domain (SPEC §1): a project is a container for a change-set over the graph (and the code that underpins it) — a project ≠ a spec ≠ a plan, it CONTAINS those things. The worktree/branch context, the membership guard, the node-file serialization semantics, and the .trans plan bridge all express this one domain concept.",
            &[("attribute", "core")],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "domain",
            "service",
            "change-set-records",
            "The change-set bookkeeping behaviour: recording project membership, node-file writes, and the pairwise-edge invariants every mutation must hold (SPEC §4).",
            &[],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "domain",
            "entity",
            "project",
            "The change-set container created by `apg project start <name>`: a git worktree at <main>/apg/.worktrees/<project> on a branch named after the project — branch name == project name is the membership mechanism — off the repo's DEFAULT branch (SPEC §2.1).",
            &[("kind", "entity")],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "domain",
            "entity",
            "graph-node",
            "The universal graph node the serialization and pairwise-edge rules talk about: code nodes (scanned, never serialized) and tier-1–3 nodes (one file per node under the apg/layers/ tree) (SPEC §3.1/§5).",
            &[("kind", "entity")],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "domain",
            "entity",
            "project-started",
            "The event a change-set comes into being: `apg project start <name>` creates the project context — worktree + branch + auto-scan branch DB in one command (SPEC §2.1).",
            &[("kind", "event")],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "domain",
            "entity",
            "node-file-written",
            "The event a node file lands in the worktree: every node/edge mutation writes its file(s) and auto-commits on the project branch — one commit per logical mutation (SPEC §4.2).",
            &[("kind", "event")],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "domain",
            "value",
            "node-name",
            "A node's file name IS its identity — the name allowlist [a-z0-9][a-z0-9-]* (refuse, never sanitize); FQN = <layer>.<type>.<name>, no project prefix (SPEC §3.3/§4.1).",
            &[],
        ),
    );
    for (name, body) in [
        (
            "project-name",
            "A project's branch-name identity — branch name == project name is the membership mechanism (SPEC §2.1).",
        ),
        (
            "start-command",
            "The command that creates a project context: `apg project start <name>` (SPEC §2.1).",
        ),
        (
            "node-file-path",
            "A node file's path under apg/layers/: <layer>/<type>/<name>.json (SPEC §3.3/§4.1).",
        ),
    ] {
        tier_push(&mut nodes, &mut idx, nf("domain", "value", name, body, &[]));
    }
    for (name, body) in [
        (
            "mutation-requires-project",
            "\"It is not possible to mutate the graph without a project — at all\" (SPEC §2.2): writes refuse outside a project context — membership = the project's worktree on the project's branch.",
        ),
        (
            "pairwise-edge-matching",
            "An edge appears in BOTH endpoint files (out in the source's, in in the target's); a match requires the same source, kind, target, AND properties; outgoing edges are canonical (SPEC §4.1).",
        ),
        (
            "plan-covers-solution",
            "Every solution node's implemented-by FQN must be touched by at least one plan task; the bridge is complete iff coverage holds (SPEC §5).",
        ),
        (
            "drift-is-error",
            "An implemented-by code FQN gone from the scanned graph is spec drift and an error — the scanned graph is the stronger check (resolves → real, planned → pending, gone → error) (SPEC §4.1).",
        ),
    ] {
        tier_push(
            &mut nodes,
            &mut idx,
            nf("domain", "constraint", name, body, &[]),
        );
    }

    // --- Tier 3: solution -----------------------------------------
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "solution",
            "system",
            "apg-cli",
            "The apg binary itself — the single C4 system that hosts the project commands, the mutation guard, the layers serializer, the plan bridge and the init/version gate (SPEC §2.3/§6).",
            &[],
        ),
    );
    for (name, kind, body) in [
        (
            "project-commands",
            "app",
            "The `apg project` command surface: `apg project start <name>` (§2.1) and `apg project merge` = verify gate → merge → main rebuild, binary-operated via git2 from the main checkout (§2.3).",
        ),
        (
            "mutation-guard",
            "service",
            "The cross-cutting enforcement point: the project membership guard in the central mutation funnel write_jsonl_and_reingest beside the staleness gate (§2.2/§2.3), plus the pre-merge coherence gate behind the renamed `apg plan verify` (§2.2).",
        ),
        (
            "layers-serializer",
            "app",
            "The node-file serializer behind §3 (tier model, edge-kind validation matrix) and §4 (apg/layers/ layout, one file per node, pairwise edges, atomic write-throughs, auto-commit).",
        ),
        (
            "plan-bridge",
            "app",
            "The transient tier-4 bridge (§5): PlanPhase/Task/planned Implementation nodes live only in apg/.trans/plans/ per branch, never durable; Task→Implementation verbs; feedback transient in .trans mirrors.",
        ),
        (
            "init-version-gate",
            "app",
            "`apg init` scaffolding apg/.worktrees/ + gitignore entry + binary-managed `version` in apg/config.json (§2.4), and the version gate (blocks not warns; applies to apg scan + apg project start; init is the upgrade act).",
        ),
    ] {
        tier_push(
            &mut nodes,
            &mut idx,
            nf("solution", "container", name, body, &[("kind", kind)]),
        );
    }
    // --- Roles: the architectural classification of each container and its
    // component (SPEC §3.3/§4.4: exactly one `is-role` target each).
    for (name, body) in [
        (
            "command-surface",
            "The command-surface role: the project command entry points.",
        ),
        (
            "guard",
            "The enforcement role: the membership and pre-merge coherence guards.",
        ),
        (
            "serializer",
            "The persistence role: the node-file serializer and auto-commit.",
        ),
        (
            "bridge",
            "The bridge role: the transient tier-4 plan bridge.",
        ),
        (
            "version-gate",
            "The scaffolding role: init scaffolding and the version gate.",
        ),
    ] {
        tier_push(
            &mut nodes,
            &mut idx,
            nf("solution", "role", name, body, &[("applies-to", "both")]),
        );
    }

    // --- The spine + trees (paired both halves, SPEC §4) ----
    let req_fqns: Vec<String> = (1..=20)
        .map(|i| format!("requirements.requirement.r{i}"))
        .collect();
    // requires: User → every Requirement.
    for r in &req_fqns {
        tier_edge(&mut nodes, &idx, "requires", "requirements.user.agent", r);
    }
    // requires: the Stakeholder roots the rollout requirement (every
    // Stakeholder/User requires at least one Requirement, SPEC §4.1).
    tier_edge(
        &mut nodes,
        &idx,
        "requires",
        "requirements.stakeholder.maintainer",
        "requirements.requirement.r20",
    );
    // contains: the requirement decomposition (SPEC §4.1 source ordering; the
    // R8→R6/R7 pair mirrors the bootstrap feedback-1 resolution).
    for (from, to) in [
        ("r2", "r1"),
        ("r3", "r1"),
        ("r4", "r3"),
        ("r5", "r4"),
        ("r7", "r6"),
        ("r8", "r6"),
        ("r8", "r7"),
        ("r10", "r9"),
        ("r15", "r10"),
        ("r16", "r15"),
        ("r17", "r10"),
        ("r19", "r18"),
    ] {
        tier_edge(
            &mut nodes,
            &idx,
            "contains",
            &format!("requirements.requirement.{from}"),
            &format!("requirements.requirement.{to}"),
        );
    }
    // driven-by: the change-set-records domain service → every Requirement.
    for r in &req_fqns {
        tier_edge(
            &mut nodes,
            &idx,
            "driven-by",
            "domain.service.change-set-records",
            r,
        );
    }
    // contains: the change-sets group hosts its service and entities.
    for (name, node_type) in [
        ("change-set-records", "service"),
        ("project", "entity"),
        ("graph-node", "entity"),
        ("project-started", "entity"),
        ("node-file-written", "entity"),
    ] {
        tier_edge(
            &mut nodes,
            &idx,
            "contains",
            "domain.group.change-sets",
            &format!("domain.{node_type}.{name}"),
        );
    }
    // contains: an Entity owns its Value(s) (SPEC §4.2 — every Entity owns at
    // least one Value).
    for (entity, value) in [
        ("graph-node", "node-name"),
        ("project", "project-name"),
        ("project-started", "start-command"),
        ("node-file-written", "node-file-path"),
    ] {
        tier_edge(
            &mut nodes,
            &idx,
            "contains",
            &format!("domain.entity.{entity}"),
            &format!("domain.value.{value}"),
        );
    }
    // contains: System ⊃ the five Containers.
    for c in [
        "project-commands",
        "mutation-guard",
        "layers-serializer",
        "plan-bridge",
        "init-version-gate",
    ] {
        tier_edge(
            &mut nodes,
            &idx,
            "contains",
            "solution.system.apg-cli",
            &format!("solution.container.{c}"),
        );
    }
    // Each Container contains one Component; the Component realises the
    // change-set-records service and is `implemented-by` its scanned code FQN
    // (the external boundary — code-exempt, spec-side only, validated against
    // the scanned graph at write time and at scan).
    for (i, container) in [
        "project-commands",
        "mutation-guard",
        "layers-serializer",
        "plan-bridge",
        "init-version-gate",
    ]
    .iter()
    .enumerate()
    {
        let component = format!("{container}-impl");
        tier_push(
            &mut nodes,
            &mut idx,
            nf(
                "solution",
                "component",
                &component,
                "The implementation component behind its container (SPEC §3.1).",
                &[],
            ),
        );
        tier_edge(
            &mut nodes,
            &idx,
            "contains",
            &format!("solution.container.{container}"),
            &format!("solution.component.{component}"),
        );
        tier_edge(
            &mut nodes,
            &idx,
            "realises",
            &format!("solution.component.{component}"),
            "domain.service.change-set-records",
        );
        nodes[idx[&format!("solution.component.{component}")]]
            .out
            .push(out_e("implemented-by", IMPL_FQNS[i]));
    }
    // is-role: each Container and its Component classify under exactly one Role
    // (SPEC §4.4 — a Role may classify several architectural elements).
    for (container, role) in [
        ("project-commands", "command-surface"),
        ("mutation-guard", "guard"),
        ("layers-serializer", "serializer"),
        ("plan-bridge", "bridge"),
        ("init-version-gate", "version-gate"),
    ] {
        for source in [
            format!("solution.container.{container}"),
            format!("solution.component.{container}-impl"),
        ] {
            tier_edge(
                &mut nodes,
                &idx,
                "is-role",
                &source,
                &format!("solution.role.{role}"),
            );
        }
    }
    // details: an implementation-layer note attaches to the code it explains
    // (`global.constraint.note-implementation-only`): notes live only in the
    // implementation layer, and each `details` edge names exactly one non-note
    // node — here a scanned CODE FQN (`global.constraint.note-details-shape`).
    // A code endpoint has no node file, so only the note's out-half exists; the
    // pairing check parses-and-skips a code target.
    for (note, code) in [
        (
            "implementation.note.bootstrap-dogfood",
            "go.fixture.mod.ProjectStart",
        ),
        (
            "implementation.note.worktree-safety",
            "go.fixture.mod.MutationGuard",
        ),
        (
            "implementation.note.write-through-regression",
            "go.fixture.mod.LayersSerializer",
        ),
    ] {
        nodes[idx[note]].out.push(out_e("details", code));
    }

    nodes
}

/// The transient plan that pairs with the re-materialized tiers (SPEC §5):
/// one phase satisfying the rollout requirement, and one `modifies` task
/// per solution `implemented-by` FQN — derived coverage holds, no planned
/// nodes, no feedback, so the verify gate passes green. FQNs are
/// project-prefixed (`<project>/plan…`), matching the branch/project name
/// the plan JSONL lives under (`.trans/plans/<project>.jsonl`).
fn apg_projects_plan_records(project: &str) -> Vec<Record> {
    let mut r: Vec<Record> = vec![
        Record::Plan {
            fqn: format!("{project}/plan"),
            title: "apg-projects plan".to_string(),
            strategy:
                "Bootstrap dogfood: re-materialize the change-set in the layers model (SPEC §6)"
                    .to_string(),
        },
        Record::PlanPhase {
            fqn: format!("{project}/plan.phase-01"),
            number: 1,
            title: "rollout".to_string(),
            deliverable: "re-materialized tiers".to_string(),
            status: "pending".to_string(),
        },
        Record::Contains {
            from: format!("{project}/plan"),
            to: format!("{project}/plan.phase-01"),
            properties: layers::NodeProperties::default(),
        },
        Record::Satisfies {
            from: format!("{project}/plan.phase-01"),
            to: "requirements.requirement.r20".to_string(),
        },
    ];
    for i in 1..=19 {
        r.push(Record::Satisfies {
            from: format!("{project}/plan.phase-01"),
            to: format!("requirements.requirement.r{i}"),
        });
    }
    for (i, code) in IMPL_FQNS.iter().enumerate() {
        let task = format!("{project}/plan.phase-01.task-{}", i + 1);
        r.push(Record::Task {
            fqn: task.clone(),
            title: format!("touch {code}"),
            status: "pending".to_string(),
        });
        r.push(Record::StructModify {
            from: task.clone(),
            to: code.to_string(),
        });
        r.push(Record::Contains {
            from: format!("{project}/plan.phase-01"),
            to: task,
            properties: layers::NodeProperties::default(),
        });
    }
    r
}

/// Every durable FQN the re-materialization authors — the e2e asserts the
/// branch DB holds all of them (tier 1 + tier 2 + tier 3).
fn expected_tier_fqns() -> Vec<String> {
    let mut fqns: Vec<String> = (1..=20)
        .map(|i| format!("requirements.requirement.r{i}"))
        .collect();
    fqns.extend([
        "requirements.stakeholder.maintainer".to_string(),
        "requirements.user.agent".to_string(),
        "requirements.constraint.ac-start-one-command".to_string(),
        "requirements.constraint.ac-refusals-name-fix".to_string(),
        "requirements.constraint.ac-membership-names-half".to_string(),
        "implementation.note.bootstrap-dogfood".to_string(),
        "implementation.note.worktree-safety".to_string(),
        "implementation.note.write-through-regression".to_string(),
        "domain.group.change-sets".to_string(),
        "domain.entity.project".to_string(),
        "domain.entity.graph-node".to_string(),
        "domain.entity.project-started".to_string(),
        "domain.entity.node-file-written".to_string(),
        "domain.value.node-name".to_string(),
        "domain.constraint.mutation-requires-project".to_string(),
        "domain.constraint.pairwise-edge-matching".to_string(),
        "domain.constraint.plan-covers-solution".to_string(),
        "domain.constraint.drift-is-error".to_string(),
        "solution.system.apg-cli".to_string(),
        "solution.container.project-commands".to_string(),
        "solution.container.mutation-guard".to_string(),
        "solution.container.layers-serializer".to_string(),
        "solution.container.plan-bridge".to_string(),
        "solution.container.init-version-gate".to_string(),
    ]);
    fqns
}

/// Opens the project worktree's repository, mutates one tracked path in a
/// new commit, and returns its head sha — the "project work in progress"
/// state a delete abandons.
fn wt_append_commit(wt: &Path, rel: &str, content: &str, msg: &str) -> String {
    let p = wt.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, content).unwrap();
    wt_commit(wt, &[rel], msg)
}

/// Asserts the project `name` of the fixture `repo` is fully present:
/// branch exists, worktree registered, worktree dir exists.
fn assert_project_present(repo: &testutil::Repo, name: &str) {
    let main_repo = git2_repo_test(repo);
    assert!(
        main_repo.find_branch(name, git2::BranchType::Local).is_ok(),
        "project `{name}` branch must exist"
    );
    assert!(
        main_repo.find_worktree(name).is_ok(),
        "project `{name}` worktree must be registered"
    );
    assert!(
        repo.project_worktree_dir(name).is_dir(),
        "project `{name}` worktree dir must exist"
    );
}

/// Asserts the project `name` of the fixture `repo` is fully gone:
/// branch deleted, worktree unregistered, worktree dir removed.
fn assert_project_gone(repo: &testutil::Repo, name: &str) {
    let main_repo = git2_repo_test(repo);
    assert!(
        main_repo
            .find_branch(name, git2::BranchType::Local)
            .is_err(),
        "project `{name}` branch must be deleted"
    );
    assert!(
        main_repo.find_worktree(name).is_err(),
        "project `{name}` worktree must be unregistered"
    );
    assert!(
        !repo.project_worktree_dir(name).exists(),
        "project `{name}` worktree dir must be removed"
    );
}

fn git2_repo_test(repo: &testutil::Repo) -> git2::Repository {
    git2::Repository::open(&repo.root).unwrap()
}

/// The main checkout's project-registry path, canonicalized the way the
/// production commands resolve it: `git::repo_identity` canonicalizes the
/// checkout root, so a `/var` → `/private/var` temp symlink must never split
/// the store into two files (one the fixture writes, one the binary reads).
fn registry_path_of(repo: &testutil::Repo) -> PathBuf {
    registry::registry_path(&repo.root.canonicalize().unwrap())
}

/// The project-context refusal contract: the caller's current branch is named,
/// exactly one `Fix:` line is present, and exactly one of `apg project start` /
/// `apg project claim` (as given by `fix`) appears.
fn assert_refusal_contract(stderr: &str, current_branch: &str, fix: &str) {
    assert!(
        stderr.contains(&format!("branch `{current_branch}`")),
        "the refusal must name the caller's current branch `{current_branch}`: {stderr}"
    );
    assert_eq!(
        stderr.matches("Fix:").count(),
        1,
        "exactly one fix line expected: {stderr}"
    );
    assert_eq!(
        stderr.matches(fix).count(),
        1,
        "exactly one `{fix}` expected: {stderr}"
    );
}

/// A scratch repo whose main checkout holds a real `db.lbug` and whose
/// registered `alpha` worktree holds none: the main checkout's registry carries
/// `alpha` on its branch, owned by `session-a`. Returns the repo, the canonical
/// worktree root and the worktree's (absent) database path. The main database
/// existing is what makes an empty stdout/read meaningful: a fall-through would
/// find it and answer.
fn missing_worktree_db_fixture(tag: &str) -> (Repo, PathBuf, PathBuf) {
    let repo = Repo::new(tag);
    repo.write(
        "code/seed.scan.jsonl",
        &testutil::code_payload(MOD, FILE, &["Store"]),
    );
    repo.commit_all("seed code");
    testutil::scan_checkout(&repo.root).unwrap();
    let main_db = repo.apg_root().join(specs::TRANS).join("db.lbug");
    assert!(
        main_db.exists(),
        "the main checkout must hold a real database: {}",
        main_db.display()
    );

    let wt_canon = repo.start_project("alpha").canonicalize().unwrap();
    let wt_db = wt_canon
        .join(specs::LAYOUT)
        .join(specs::TRANS)
        .join("db.lbug");
    assert!(
        !wt_db.exists(),
        "the alpha worktree must hold no database: {}",
        wt_db.display()
    );

    let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
    let mut row = registry::RegistryEntry::new("alpha", &wt_canon);
    row.branch = Some("alpha".to_string());
    row.owner = Some("session-a".to_string());
    reg.put(&row).unwrap();
    (repo, wt_canon, wt_db)
}

/// A scratch git repo with real Go sources + a versioned `apg/` layout,
/// driven by the REAL candidate binary. The isolated `home` is a sibling
/// OUTSIDE the repo, so the checkout stays clean for `project start`.
fn warm_scratch(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!("apg-warm-start-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo_dir = base.join("repo");
    let home = base.join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin")).unwrap();
    std::fs::create_dir_all(&repo_dir).unwrap();
    let mut opts = git2::RepositoryInitOptions::new();
    opts.initial_head("refs/heads/main");
    let repo = git2::Repository::init_opts(&repo_dir, &opts).unwrap();
    {
        let mut cfg = repo.config().unwrap();
        cfg.set_str("user.name", "apg warm test").unwrap();
        cfg.set_str("user.email", "apg-warm@example.com").unwrap();
    }
    std::fs::write(
        repo_dir.join(".gitignore"),
        "apg/.trans/\napg/.worktrees/\napg/.scratch/\n",
    )
    .unwrap();
    std::fs::create_dir_all(repo_dir.join(specs::LAYOUT).join(specs::TRANS)).unwrap();
    // `apg init` scaffolds the scratch dir too, and libgit2's dir-only ignore
    // entry (`apg/.scratch/`) only matches an existing directory — absent,
    // `project start`'s self-heal probe reads it as unignored and commits.
    std::fs::create_dir_all(repo_dir.join(specs::LAYOUT).join(specs::SCRATCH)).unwrap();
    std::fs::write(
        repo_dir.join(specs::LAYOUT).join("config.json"),
        format!(
            "{{\n  \"default\": \"src\",\n  \"types\": [],\n  \"version\": \"{}\"\n}}\n",
            env!("CARGO_PKG_VERSION")
        ),
    )
    .unwrap();
    std::fs::write(repo_dir.join("go.mod"), "module scratch\n\ngo 1.21\n").unwrap();
    let fixture = [
        (
            "a/a.go",
            "package a\n\ntype A struct {\n\tX int\n}\n\nfunc Leaf() int { return 1 }\n",
        ),
        (
            "b/b.go",
            "package b\n\nimport \"scratch/a\"\n\ntype B struct {\n\tA a.A\n}\n\nfunc Foo() int { return a.Leaf() }\n",
        ),
        (
            "c/c.go",
            "package c\n\nimport \"scratch/b\"\n\nfunc Bar() int { return b.Foo() }\n",
        ),
    ];
    for (rel, body) in fixture {
        let p = repo_dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }
    warm_commit_all(&repo_dir, "init source");
    (base, repo_dir, home)
}

fn warm_commit_all(dir: &Path, msg: &str) {
    let repo = git2::Repository::open(dir).unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    index.write().unwrap();
    let tree_id = index.write_tree().unwrap();
    let tree = repo.find_tree(tree_id).unwrap();
    let sig = repo.signature().unwrap();
    let head = repo.head().ok().map(|h| h.peel_to_commit().unwrap());
    let parents: Vec<&git2::Commit> = head.iter().collect();
    repo.commit(Some("HEAD"), &sig, &sig, msg, &tree, parents.as_slice())
        .unwrap();
}

/// Runs the candidate binary with the isolated `HOME`.
fn warm_run(repo_dir: &Path, home: &Path, args: &[&str]) -> std::process::Output {
    testutil::ApgCommand::new(args)
        .cwd(repo_dir)
        .env("HOME", &home.to_string_lossy())
        .output()
}

/// Every node and relationship row of the checkout's `db.lbug`, opened
/// **read-only**, as canonical `table`-qualified strings — the database-side
/// record set (code nodes/edges and the authored/transient rows) a full scan,
/// the warm-assembled branch database and an untouched main database must
/// agree on. The `Scan` control node (the export's former `scan_meta` lead)
/// and the database's `PendingRemoval` ledger are not graph records and are
/// skipped.
fn graph_records(dir: &Path) -> std::collections::BTreeSet<String> {
    let path = dir.join(specs::LAYOUT).join(specs::TRANS).join("db.lbug");
    let db = lbug::Database::new(&path, testutil::fixture_db_config().read_only(true))
        .unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    let conn = lbug::Connection::new(&db).unwrap();
    let rows = |query: &str| -> Vec<Vec<String>> {
        conn.query(query)
            .unwrap_or_else(|e| panic!("query `{query}` on {}: {e}", path.display()))
            .map(|row| row.iter().map(|v| v.to_string()).collect())
            .collect()
    };
    let mut records = std::collections::BTreeSet::new();
    for table in rows("CALL show_tables() RETURN name, type") {
        let (name, kind) = (&table[0], &table[1]);
        if name == "PendingRemoval" {
            continue;
        }
        match kind.as_str() {
            "NODE" if name == "Scan" => {}
            "NODE" => {
                for row in rows(&format!("MATCH (n:{name}) RETURN n.*")) {
                    records.insert(format!("node {name} {}", row.join("\u{1f}")));
                }
            }
            "REL" => {
                for row in rows(&format!(
                    "MATCH (a)-[r:{name}]->(b) RETURN a.fqn, b.fqn, r.*"
                )) {
                    records.insert(format!("rel {name} {}", row.join("\u{1f}")));
                }
            }
            _ => {}
        }
    }
    records
}

// ------------------------------------------------------------------
// project-start toolchain-cache seeder (phase 2) fixtures.
// ------------------------------------------------------------------

/// Seeds the main checkout's toolchain cache at `<apg_root>/.trans/cache` with
/// a Go build-cache shard and a Java class-cache surface of known bytes. The
/// `.trans` tree is gitignored, so writing it never dirties the checkout.
fn seed_main_cache(apg_root: &Path) {
    let cache = apg_root.join(specs::TRANS).join("cache");
    let shard = cache.join("go").join("0123456789ab-d");
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join("marker"), b"go build cache shard").unwrap();
    std::fs::create_dir_all(cache.join("java")).unwrap();
    std::fs::write(cache.join("java").join("surface.tsv"), b"Store\tstruct\n").unwrap();
}

/// Every regular file under `dir` as (relative path, bytes) — a byte-exact
/// tree view for the clone-versus-copy equivalence.
fn tree_contents(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                walk(root, &path, out);
            } else {
                out.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    std::fs::read(&path).unwrap(),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// Counts the directories named `name` anywhere under `root`.
fn count_dirs_named(root: &Path, name: &str) -> usize {
    fn walk(dir: &Path, name: &str, n: &mut usize) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                if entry.file_name().as_os_str() == std::ffi::OsStr::new(name) {
                    *n += 1;
                }
                walk(&entry.path(), name, n);
            }
        }
    }
    let mut n = 0;
    walk(root, name, &mut n);
    n
}

/// e2e tier -- real I/O: every test here creates/merges/deletes real git
/// worktrees and branches, or drives the candidate `apg` binary. Each is
/// `#[ignore]`d, so a plain `cargo test` never runs one; the only entry
/// point is the named guard `cargo test-e2e`
/// (= `cargo test tests::e2e:: -- --ignored`).
mod e2e {
    use super::*;

    /// `apg project start` at a
    /// freshly-scanned main copies main's `apg/.trans` into the branch
    /// verbatim — the branch `db.lbug` is byte-identical to main's, its row
    /// set equals a full scan's, and NO new frontend runs (the copied
    /// `apg-frontend.log` still carries main's single frontend run and
    /// nothing is appended).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn warm_cache_project_start_spawns_no_frontend_and_equals_a_full_scan() {
        let (base, repo_dir, home) = warm_scratch("warm");

        // Full scan on the main checkout: populates main's `.trans` (the
        // database + the frontend log) at the recorded HEAD.
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );
        // The baseline genuinely spawned the go frontend.
        let main_trans = repo_dir.join(specs::LAYOUT).join(specs::TRANS);
        let main_log = std::fs::read_to_string(main_trans.join("apg-frontend.log")).unwrap();
        assert!(
            main_log.contains("running go frontend"),
            "the baseline full scan must spawn the go frontend: {main_log}"
        );
        let main_db = std::fs::read(main_trans.join("db.lbug")).unwrap();
        let full_scan_records = graph_records(&repo_dir);
        assert!(
            !full_scan_records.is_empty(),
            "the full scan must emit a graph"
        );

        // Project start: worktree + branch + branch DB copied from main —
        // no frontend scan, no new frontend process.
        let start = warm_run(&repo_dir, &home, &["project", "start", "foo"]);
        assert!(
            start.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&start.stderr)
        );

        let wt = repo_dir.join(specs::LAYOUT).join(".worktrees").join("foo");
        let wt_trans = wt.join(specs::LAYOUT).join(specs::TRANS);
        assert!(
            wt_trans.join("db.lbug").exists(),
            "the branch db.lbug must be seeded"
        );

        // Byte-identical copy: the branch DB IS main's scan, and the copied
        // log is unchanged — start appended nothing, so no new frontend ran.
        assert_eq!(
            std::fs::read(wt_trans.join("db.lbug")).unwrap(),
            main_db,
            "the branch db.lbug must be byte-identical to main's"
        );
        assert_eq!(
            std::fs::read_to_string(wt_trans.join("apg-frontend.log")).unwrap(),
            main_log,
            "the copied frontend log must be byte-identical — no new frontend ran"
        );

        // Same database rows — code nodes/edges and authored/transient records
        // — as the full scan of the commit.
        assert_eq!(
            graph_records(&wt),
            full_scan_records,
            "the branch database rows must equal a full scan of the commit"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `apg project start` refuses when
    /// the main checkout has no scan OR a stale one, naming `apg scan` in
    /// the main checkout — or, when its database is present but unreadable,
    /// names the database and the underlying cause without claiming
    /// contention (a terminal first read never retried). Every refusal sits
    /// before the gitignore self-heal, so it leaves main (and its
    /// `.gitignore`) untouched and creates no branch/worktree.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn start_refuses_when_main_scan_is_stale_or_missing() {
        // (a) No main scan at all (no `.trans/db.lbug`). The worktrees
        // ignore entry is dropped too, so a refusal that reached the
        // self-heal would visibly mutate main's `.gitignore`.
        let repo = Repo::new("start-scan-missing");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.write(".gitignore", "apg/.trans/\n");
        repo.commit_all("seed code, drop worktrees ignore");

        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("stale or missing"), "{msg}");
        assert!(msg.contains("apg scan"), "{msg}");
        assert!(msg.contains("main checkout"), "{msg}");
        // The refusal precedes the self-heal: `.gitignore` is untouched and
        // main is still clean.
        let ignore = std::fs::read_to_string(repo.root.join(".gitignore")).unwrap();
        assert!(
            !ignore.contains("apg/.worktrees/"),
            "a freshness refusal must not run the gitignore self-heal: {ignore}"
        );
        assert!(repo.is_clean(), "the refusal must leave main untouched");
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "no project branch may be created"
        );
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "no project worktree may be created"
        );
        assert!(!repo.project_worktree_dir("foo").exists());
        testutil::remove(&repo);

        // (b) A stale recorded scan: a fresh scan, then a later commit on
        // main makes the recorded sha/key no longer match HEAD.
        let repo = Repo::new("start-scan-stale");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        start_scan(&repo.root).unwrap();
        assert!(
            git::is_fresh(&repo.apg_root()),
            "the fixture scan must be fresh"
        );
        repo.write(
            "code/more.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Later"]),
        );
        repo.commit_all("later change");
        assert!(
            !git::is_fresh(&repo.apg_root()),
            "the recorded scan is now stale for HEAD"
        );

        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("stale or missing"), "{msg}");
        assert!(msg.contains("apg scan"), "{msg}");
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "no project branch may be created"
        );
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "no project worktree may be created"
        );
        assert!(!repo.project_worktree_dir("foo").exists());
        testutil::remove(&repo);

        // (c) A present-but-unreadable scan: main's `db.lbug` exists (so this
        // is neither "missing" — (a)'s NotApplicable path — nor "stale"), but
        // its bytes no engine parses. That read fails terminally on the first
        // attempt (no retry), so start names the database and the underlying
        // cause and claims no contention — NOT a stale-graph `apg scan`. The
        // worktrees ignore entry is dropped, as in (a), so a refusal that
        // reached the self-heal would visibly mutate `.gitignore`.
        let repo = Repo::new("start-scan-contended");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.write(".gitignore", "apg/.trans/\n");
        repo.commit_all("seed code, drop worktrees ignore");
        start_scan(&repo.root).unwrap();
        assert!(
            git::is_fresh(&repo.apg_root()),
            "the fixture scan must be fresh"
        );
        // Present but unreadable: overwrite the database with bytes no engine
        // parses and drop any sidecars — never remove it (absence is (a)).
        let db_path = repo.apg_root().join(specs::TRANS).join("db.lbug");
        std::fs::write(&db_path, b"not a database").unwrap();
        for sidecar in ["db.lbug.wal", "db.lbug.shm"] {
            let _ = std::fs::remove_file(repo.apg_root().join(specs::TRANS).join(sidecar));
        }

        // The corrupt file fails terminally on the first read (no retry), so the
        // refusal must name the main database and the underlying cause — and
        // claim no contention (no wait, budget or another process).
        let cause = match git::freshness_snapshot(&repo.apg_root()) {
            git::FreshnessSnapshot::Contended {
                database, cause, ..
            } => {
                assert_eq!(
                    database, db_path,
                    "the snapshot must name the database it could not read"
                );
                cause
            }
            other => panic!("an unreadable database must read Contended, got {other:?}"),
        };
        assert!(
            !cause.is_empty(),
            "the read failure must carry an underlying cause"
        );

        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("unreadable"), "{msg}");
        assert!(msg.contains(&db_path.display().to_string()), "{msg}");
        assert!(
            msg.contains(&cause),
            "the refusal must name the underlying cause: {msg}"
        );
        for forbidden in [
            "waited",
            "budget",
            "contention",
            "another process holds it",
            "retry once that process finishes",
        ] {
            assert!(
                !msg.to_lowercase().contains(forbidden),
                "a terminal first read must not claim `{forbidden}`: {msg}"
            );
        }
        // The contention message says "is not stale or missing", so only the
        // stale guidance itself is absent — not the bare phrase.
        assert!(
            !msg.contains("Fix: run `apg scan` in the main checkout"),
            "a contended database must not ask for a stale-graph rescan: {msg}"
        );
        let ignore = std::fs::read_to_string(repo.root.join(".gitignore")).unwrap();
        assert!(
            !ignore.contains("apg/.worktrees/"),
            "a contention refusal must not run the gitignore self-heal: {ignore}"
        );
        assert!(repo.is_clean(), "the refusal must leave main untouched");
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "no project branch may be created"
        );
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "no project worktree may be created"
        );
        assert!(!repo.project_worktree_dir("foo").exists());
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // task-4 AC (int): one command yields worktree + branch + branch DB off
    // the DEFAULT branch; in-context re-run no-ops and prints the path;
    // identity correct in worktree vs main.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_creates_worktree_branch_and_branch_db() {
        let repo = Repo::new("start-ac");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        let main_sha = repo.commit_all("seed code");
        // start seeds the branch from main's scan, so main must be scanned.
        start_scan(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        assert_eq!(wt, repo.project_worktree_dir("foo").canonicalize().unwrap());
        assert!(wt.is_dir());

        // The branch exists, off the default branch (main), at main's tip.
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let branch = main_repo
            .find_branch("foo", git2::BranchType::Local)
            .unwrap();
        assert!(!branch.is_head());
        let branch_commit = branch.get().peel_to_commit().unwrap();
        assert_eq!(branch_commit.id().to_string(), main_sha);

        // The worktree's HEAD is the project branch.
        let wt_repo = git2::Repository::open(&wt).unwrap();
        assert_eq!(wt_repo.head().unwrap().shorthand(), Some("foo"));

        // The branch DB exists after start (AC-1).
        assert!(wt.join("apg").join(specs::TRANS).join("db.lbug").exists());
        // ... and the worktree carries its own scratch dir beside the seeded .trans.
        assert!(
            wt.join(specs::LAYOUT).join(specs::SCRATCH).is_dir(),
            "expected start to create {}",
            wt.join(specs::LAYOUT).join(specs::SCRATCH).display()
        );

        // Identity correct in worktree vs main (R7).
        let id_wt = git::repo_identity(&wt.join(specs::LAYOUT)).unwrap();
        assert!(id_wt.is_worktree);
        assert_eq!(id_wt.branch.as_deref(), Some("foo"));
        assert_eq!(id_wt.default_branch.as_deref(), Some("main"));
        let id_main = git::repo_identity(&repo.apg_root()).unwrap();
        assert!(!id_main.is_worktree);
        assert_eq!(id_main.branch.as_deref(), Some("main"));

        // In-context re-run: no-op, prints the path, still Ok.
        let again = project_start_at(&wt.join(specs::LAYOUT), "foo").unwrap();
        assert_eq!(again, wt);

        // From the main checkout the same name is a hard collision.
        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        assert!(format!("{err:#}").contains("already exists"), "{err:#}");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_branches_off_the_repo_default_not_literal_main() {
        // The default branch is the main checkout's symbolic HEAD (fallback:
        // main). The project branch must sit exactly on it.
        let repo = Repo::new("start-default");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        // Rename the default to `trunk` (like a repo whose default is trunk).
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let mut branch = main_repo
            .find_branch("main", git2::BranchType::Local)
            .unwrap();
        branch.rename("trunk", true).unwrap();
        main_repo.set_head("refs/heads/trunk").unwrap();
        // start copies main's scan, so scan after the rename (the sha is
        // unchanged, but scan on the checkout's current HEAD).
        start_scan(&repo.root).unwrap();

        let _wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let head = main_repo.head().unwrap().peel_to_commit().unwrap();
        let branch = main_repo
            .find_branch("foo", git2::BranchType::Local)
            .unwrap();
        assert_eq!(
            branch.get().peel_to_commit().unwrap().id(),
            head.id(),
            "project branch must sit on the default branch tip"
        );
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // task-6 AC (unit): every refusal exits 1 naming the actual state and
    // one actionable fix command; run-from-worktree hard-fails.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_refuses_non_git_with_apg_init_suggestion() {
        let dir = std::env::temp_dir().join(format!("apg-start-nongit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("apg").join(specs::TRANS)).unwrap();
        let err = project_start_at(&dir.join("apg"), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("git repository"), "{msg}");
        assert!(msg.contains("apg init"), "{msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_refuses_unborn_head() {
        let root = std::env::temp_dir().join(format!("apg-start-unborn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut opts = git2::RepositoryInitOptions::new();
        opts.initial_head("refs/heads/main");
        git2::Repository::init_opts(&root, &opts).unwrap();
        std::fs::create_dir_all(root.join("apg").join(specs::TRANS)).unwrap();
        let err = project_start_at(&root.join("apg"), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("unborn HEAD"), "{msg}");
        assert!(msg.contains("commit an initial state"), "{msg}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_refuses_inside_a_worktree() {
        let repo = Repo::new("start-wt-escape");
        repo.start_project("foo");
        let wt_apg = repo.project_apg_root("foo");
        let err = project_start_at(&wt_apg, "bar").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("one project at a time"), "{msg}");
        assert!(msg.contains("main checkout"), "{msg}");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_refuses_dirty_main() {
        let repo = Repo::new("start-dirty");
        repo.write("junk.txt", "untracked junk");
        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("dirty"), "{msg}");
        assert!(msg.contains("git status"), "{msg}");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_refuses_invalid_names_never_sanitized() {
        let repo = Repo::new("start-names");
        for bad in ["", "a/b", "bad name", "bad~name", "..", "HEAD", ".lock"] {
            let err = project_start_at(&repo.apg_root(), bad).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("refused") && (msg.contains("not a valid") || msg.contains("empty")),
                "name `{bad}` must refuse with a validity message: {msg}"
            );
        }
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_refuses_branch_without_worktree_collision() {
        let repo = Repo::new("start-collision-branch");
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let head = main_repo.head().unwrap().peel_to_commit().unwrap();
        main_repo.branch("foo", &head, false).unwrap();
        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("already exists"), "{msg}");
        assert!(msg.contains("no worktree hosts it"), "{msg}");
        assert!(msg.contains("git branch -D foo"), "{msg}");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_refuses_branch_checked_out_in_main_checkout() {
        // Bootstrap-style: the branch is the main checkout's HEAD.
        let repo = Repo::new("start-collision-head");
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let head = main_repo.head().unwrap().peel_to_commit().unwrap();
        main_repo.branch("foo", &head, false).unwrap();
        main_repo.set_head("refs/heads/foo").unwrap();
        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("already exists"), "{msg}");
        assert!(msg.contains("checked out in the main checkout"), "{msg}");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_refuses_branch_checked_out_in_another_worktree() {
        let repo = Repo::new("start-collision-wt");
        repo.start_project("foo");
        // From the main checkout, starting `foo` again: checked out in the
        // project's worktree.
        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("already exists"), "{msg}");
        assert!(msg.contains("checked out in worktree"), "{msg}");
        assert!(
            msg.contains(
                repo.project_worktree_dir("foo")
                    .display()
                    .to_string()
                    .as_str()
            ),
            "{msg}"
        );
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_refuses_dir_that_is_not_a_worktree() {
        let repo = Repo::new("start-collision-dir");
        // A plain directory at the worktree location (no branch, no worktree).
        std::fs::create_dir_all(repo.project_worktree_dir("foo")).unwrap();
        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("not a project worktree"), "{msg}");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_self_heals_missing_worktrees_gitignore_entry() {
        // Case A — both apg layout entries dropped (or the repo cloned before
        // they existed): start must scaffold them + commit the scaffold (the
        // main checkout stays clean), then proceed.
        let repo = Repo::new("start-selfheal");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.write(".gitignore", "apg/.trans/\n");
        repo.commit_all("drop worktrees ignore");
        // start seeds from main's scan, so main needs a fresh scan.
        start_scan(&repo.root).unwrap();
        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        assert!(wt.is_dir());
        // The entries are back in the main checkout's .gitignore — committed,
        // so the main checkout is clean again (a later start would refuse a
        // dirty main).
        let ignore = std::fs::read_to_string(repo.root.join(".gitignore")).unwrap();
        assert!(ignore.contains("apg/.worktrees/"), "{ignore}");
        assert!(ignore.contains("apg/.scratch/"), "{ignore}");
        assert!(repo.is_clean(), "self-heal must commit the scaffold");
        // The worktree (checked out from the scaffolded HEAD) carries them too,
        // plus its own scratch dir.
        let wt_ignore = std::fs::read_to_string(wt.join(".gitignore")).unwrap();
        assert!(wt_ignore.contains("apg/.worktrees/"), "{wt_ignore}");
        assert!(wt_ignore.contains("apg/.scratch/"), "{wt_ignore}");
        assert!(wt.join(specs::LAYOUT).join(specs::SCRATCH).is_dir());
        testutil::remove(&repo);

        // Case B — only the scratch entry dropped while `apg/.worktrees/`
        // stays: the dir-only entry (`apg/.scratch/`) matches the probe path
        // only because that dir exists, so start re-heals it — and commits the
        // scaffold ONCE, not once per missing entry.
        let repo2 = Repo::new("start-selfheal-scratch");
        repo2.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo2.write(".gitignore", "apg/.trans/\napg/.worktrees/\n");
        repo2.commit_all("drop scratch ignore");
        start_scan(&repo2.root).unwrap();
        let before = testutil::commit_count(&repo2.root);
        let wt2 = project_start_at(&repo2.apg_root(), "foo").unwrap();
        assert!(wt2.is_dir());
        let ignore2 = std::fs::read_to_string(repo2.root.join(".gitignore")).unwrap();
        assert!(ignore2.contains("apg/.scratch/"), "{ignore2}");
        assert_eq!(
            testutil::commit_count(&repo2.root),
            before + 1,
            "self-heal must commit the scaffold exactly once"
        );
        assert!(repo2.is_clean(), "self-heal must commit the scaffold");
        assert!(wt2.join(specs::LAYOUT).join(specs::SCRATCH).is_dir());
        let wt2_ignore = std::fs::read_to_string(wt2.join(".gitignore")).unwrap();
        assert!(wt2_ignore.contains("apg/.scratch/"), "{wt2_ignore}");
        testutil::remove(&repo2);
    }

    /// A gitignored directory is never cloned, so a fresh clone carries the
    /// committed `apg/.scratch/` entry but no directory — start heals the dir
    /// before probing, so all three states converge.
    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_proceeds_when_the_scratch_dir_is_absent() {
        // Case A — fresh-clone shape: the committed `apg/.scratch/` entry is
        // present, the directory is not. start heals the dir if needed, the
        // committed entry satisfies the probe, and no scaffold commit lands.
        let repo = Repo::new("start-scratch-clone");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        let main_scratch = repo.root.join(specs::LAYOUT).join(specs::SCRATCH);
        std::fs::remove_dir_all(&main_scratch).unwrap();
        // start seeds from main's scan, so main needs a fresh scan.
        start_scan(&repo.root).unwrap();
        let before = testutil::commit_count(&repo.root);
        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        assert!(wt.is_dir());
        assert!(
            wt.join(specs::LAYOUT).join(specs::SCRATCH).is_dir(),
            "expected start to provision the worktree scratch dir"
        );
        assert_eq!(
            testutil::commit_count(&repo.root),
            before,
            "the entry was already committed — start must commit nothing"
        );
        assert!(
            repo.is_clean(),
            "healing the (ignored) dir must leave the main checkout clean"
        );
        let ignore = std::fs::read_to_string(repo.root.join(".gitignore")).unwrap();
        assert!(ignore.contains("apg/.scratch/"), "{ignore}");
        assert!(
            main_scratch.is_dir(),
            "start must heal the main scratch dir"
        );
        testutil::remove(&repo);

        // Case B — neither state: entry and dir both absent, so the scaffold
        // writes the entries and commits the scaffold ONCE, then start proceeds.
        let repo2 = Repo::new("start-scratch-missing");
        repo2.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo2.write(".gitignore", "apg/.trans/\napg/.worktrees/\n");
        std::fs::remove_dir_all(repo2.root.join(specs::LAYOUT).join(specs::SCRATCH)).unwrap();
        repo2.commit_all("drop scratch ignore");
        start_scan(&repo2.root).unwrap();
        let before2 = testutil::commit_count(&repo2.root);
        let wt2 = project_start_at(&repo2.apg_root(), "foo").unwrap();
        assert!(wt2.is_dir());
        let ignore2 = std::fs::read_to_string(repo2.root.join(".gitignore")).unwrap();
        assert!(ignore2.contains("apg/.scratch/"), "{ignore2}");
        assert_eq!(
            testutil::commit_count(&repo2.root),
            before2 + 1,
            "the scaffold must commit exactly once"
        );
        assert!(
            repo2.is_clean(),
            "the scaffold commit must clean the main checkout"
        );
        assert!(
            wt2.join(specs::LAYOUT).join(specs::SCRATCH).is_dir(),
            "expected start to provision the worktree scratch dir"
        );
        testutil::remove(&repo2);
    }

    // ------------------------------------------------------------------
    // R10 version gate on start (task-3/task-5): blocks — never warns —
    // on missing version and on major/minor mismatch in either direction,
    // with upgrade guidance; a patch diff proceeds.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_blocks_unversioned_layout_with_init_guidance() {
        let repo = Repo::new("start-gate-unversioned");
        set_layout_version(&repo, None);
        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        for needle in [
            "no layout version",
            "apg init",
            "re-run `apg project start foo`",
            "apg-upgrade.md",
        ] {
            assert!(msg.contains(needle), "{msg}");
        }
        // Nothing was created.
        assert!(!repo.project_worktree_dir("foo").exists());
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_blocks_older_layout_with_upgrade_guidance() {
        let repo = Repo::new("start-gate-older");
        set_layout_version(&repo, Some(&older_minor_version()));
        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("predates"), "{msg}");
        assert!(msg.contains("apg init"), "{msg}");
        assert!(msg.contains("apg-upgrade.md"), "{msg}");
        assert!(!repo.project_worktree_dir("foo").exists());
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_blocks_newer_layout_with_upgrade_guidance() {
        let repo = Repo::new("start-gate-newer");
        set_layout_version(&repo, Some(&newer_minor_version()));
        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("NEWER apg"), "{msg}");
        assert!(msg.contains("upgrade apg"), "{msg}");
        assert!(msg.contains("apg init"), "{msg}");
        assert!(msg.contains("apg-upgrade.md"), "{msg}");
        assert!(!repo.project_worktree_dir("foo").exists());
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_proceeds_on_patch_diff_layout() {
        let repo = Repo::new("start-gate-patch");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        set_layout_version(&repo, Some(&patch_shifted_version()));
        start_scan(&repo.root).unwrap();
        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        assert!(wt.is_dir(), "same major.minor must proceed");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_round_trip_start_mutate_verify_merge_rebuild() {
        // Fold every scan (main pre-scan + the realize scan + the merge
        // rebuild) into ONE CWD_LOCK hold. Each scan would otherwise
        // re-queue on the process-wide lock behind every other scanning e2e
        // test, and that re-queueing — not the scan itself — is what pushed
        // this test past libtest's 60s warning.
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-e2e");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");

        // Main must carry a fresh scan: start seeds the branch from it.
        start_scan_locked(&repo.root).unwrap();

        // start -> worktree + branch + branch DB (payload has only Store).
        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);

        // mutate: author the durable spec in ONE per-invocation write — inside
        // the blocking worktree lock the invocation writes the node file, makes
        // exactly one commit and projects into the branch database, then exits
        // — and author the transient plan directly (`.trans` never commits).
        // This pins that a completed write leaves the branch settled for a
        // legitimate merge, with no save step and nothing pending behind.
        let home = repo.root.join("home");
        let commits_before = testutil::commit_count(&wt);
        let add = testutil::ApgCommand::new(&[
            "node",
            "add",
            "global",
            "constraint",
            "timer",
            "--body",
            "A workitem can be started",
            "--property",
            "id=R1",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            add.status.success(),
            "node add: {}",
            String::from_utf8_lossy(&add.stderr)
        );
        // The write is WHOLE: its node file is on disk and exactly one commit
        // landed — the invocation itself is the only durability point.
        assert!(
            layers::node_file_path(&wt_apg, layers::Layer::Global, "constraint", "timer").exists(),
            "the write invocation must land its node file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits_before + 1,
            "the write invocation must land exactly one commit"
        );

        let plan_path = wt_apg.join(specs::TRANS).join("plans").join("foo.jsonl");
        artifacts::write_jsonl_and_reingest(&wt_apg, &plan_path, "foo", &plan_records(true))
            .unwrap();
        // The write invocation's commit holds the spec node file; the plan
        // mutation committed nothing (R8 — .trans never commits).
        let wt_repo = git2::Repository::open(&wt).unwrap();
        let foo_tip = wt_repo.head().unwrap().peel_to_commit().unwrap();
        assert!(
            foo_tip
                .tree()
                .unwrap()
                .get_path(Path::new("apg/layers/global/constraint/timer.json"))
                .is_ok(),
            "spec node file must be committed on the project branch"
        );
        assert!(
            foo_tip
                .tree()
                .unwrap()
                .get_path(Path::new("apg/.trans/plans/foo.jsonl"))
                .is_err(),
            "plan JSONL must never be committed (.trans is transient)"
        );

        // verify rejects: unrealized planned node (dangling — no code at its
        // FQN yet) AND unresolved feedback, in one refusal listing both.
        let err = plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("Widget"), "unrealized planned node: {msg}");
        assert!(msg.contains("unresolved review feedback"), "{msg}");

        // resolve the feedback (writer action + reviewer resolve, via the
        // funnel on the transient plan).
        let mut recs = plan_records(false);
        recs.push(Record::Feedback {
            fqn: "foo/feedback-1".into(),
            body: "unresolved".into(),
            status: "resolved".into(),
            disposition: "fixed".into(),
        });
        recs.push(Record::Reviews {
            from: "foo/feedback-1".into(),
            to: "foo/plan.phase-01.task-1".into(),
        });
        artifacts::write_jsonl_and_reingest(&wt_apg, &plan_path, "foo", &recs).unwrap();

        // realize the planned node: the implementer's code lands on the
        // branch (payload gains Widget), is committed, and the branch DB is
        // rebuilt with a scan.
        let payload = testutil::code_payload(MOD, FILE, &["Store", "Widget"]);
        std::fs::write(wt.join("code/seed.scan.jsonl"), payload).unwrap();
        wt_commit(&wt, &["code/seed.scan.jsonl"], "implement Widget");
        start_scan_locked(&wt).unwrap();
        let foo_tip = git2::Repository::open(&wt)
            .unwrap()
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .id();

        // verify passes: planned node realized, all feedback resolved.
        plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap();

        // merge from the main checkout: verify gate -> ff merge -> main
        // rebuild (the rebuild is a plain unguarded scan on main).
        project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap();

        // The default branch now holds the project's tip.
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let main_tip = main_repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(
            main_tip.id(),
            foo_tip,
            "main must fast-forward to the project tip"
        );
        // The main checkout carries the merged content (the spec node file).
        assert!(
            repo.root
                .join("apg/layers/global/constraint/timer.json")
                .exists()
        );
        assert!(repo.is_clean(), "merged main must be clean");

        // Main rebuild: the main DB has the code (Store + Widget) and the
        // merged spec; the transient plan did not cross the merge.
        let main_apg = repo.apg_root();
        let db = artifacts::ArtifactDb::open(&main_apg).unwrap();
        assert!(db.has_node("global.constraint.timer"));
        assert!(db.has_node(format!("{MOD_FQN}.Store").as_str()));
        assert!(db.has_node(format!("{MOD_FQN}.Widget").as_str()));
        assert!(!db.has_node("foo/plan"), "transient plans never reach main");
        drop(db);
        // The main DB is fresh (scan_meta re-anchored by the rebuild scan).
        assert!(!git::is_stale(&main_apg));
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-5 task-4 (e2e): the FULL dogfood round trip — suite-tool
    // lookups and mutations with cwd inside the worktree (SPEC §6: walk-up
    // discovery finds the worktree's own apg/ + branch DB, even though the
    // worktree lives INSIDE the main checkout's apg/), verify, merge, main
    // rebuilds unguarded. The main checkout's apg/ is untouched by every
    // in-worktree operation.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn full_dogfood_round_trip_suite_tool_ops_inside_the_worktree() {
        // Fold the scans (main pre-scan, merge rebuild) into ONE CWD_LOCK
        // hold. Each scan would otherwise
        // re-queue on the process-wide lock behind every other scanning e2e
        // test, and that re-queueing — not the scan itself — is what pushed
        // this test past libtest's 60s warning.
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        // A main checkout whose scanned code carries the structs the solution
        // tier's implemented-by edges claim (resolves -> real), plus one
        // function so the branch-DB lookups assert the
        // module/struct/function triple from the scanned payload.
        let repo = Repo::new("dogfood-full-e2e");
        let mut payload = testutil::code_payload(
            MOD,
            FILE,
            &[
                "Store",
                "ProjectStart",
                "MutationGuard",
                "LayersSerializer",
                "PlanBridge",
                "InitVersionGate",
            ],
        );
        payload.push_str(&testutil::function_line("n7", MOD, "Lookup", FILE));
        repo.write("code/seed.scan.jsonl", &payload);
        repo.commit_all("seed code");

        // A main-checkout scan first: the "untouched" assertions compare
        // against a real main DB (its database rows must not move during
        // in-worktree operation).
        start_scan_locked(&repo.root).unwrap();
        let main_apg = repo.apg_root();
        let main_db = artifacts::ArtifactDb::open(&main_apg).unwrap();
        assert!(main_db.has_node(format!("{MOD_FQN}.Store").as_str()));
        assert!(main_db.has_node(format!("{MOD_FQN}.Lookup").as_str()));
        drop(main_db);
        let main_db_bytes = std::fs::read(main_apg.join(specs::TRANS).join("db.lbug")).unwrap();
        let main_rows = graph_records(&repo.root);
        let main_tip = repo.head_sha();

        // 1. start from main: one command yields worktree + branch + branch
        // DB. The worktree lives INSIDE main's apg/ (at
        // <main>/apg/.worktrees/round-trip), so walk-up discovery has a real
        // choice to make — the worktree's own apg/ vs main's apg/ above it.
        let wt = project_start_at(&repo.apg_root(), "round-trip").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);
        assert!(wt.is_dir());
        assert!(wt_apg.join(specs::TRANS).join("db.lbug").exists());
        let id_wt = git::repo_identity(&wt_apg).unwrap();
        assert!(id_wt.is_worktree);
        assert_eq!(id_wt.branch.as_deref(), Some("round-trip"));
        let id_main = git::repo_identity(&main_apg).unwrap();
        assert!(!id_main.is_worktree);
        assert_eq!(id_main.branch.as_deref(), Some("main"));

        // 2. operate in-worktree: the suite tools shell out to `apg` with cwd
        // inside the worktree, and the binary resolves the layout root by
        // walking up from current_dir. Simulated here by passing a deep
        // in-worktree cwd to the same walk-up (tests never mutate the
        // process-global cwd outside the scan lock).
        let deep_cwd = wt.join("code").join("deep");
        std::fs::create_dir_all(&deep_cwd).unwrap();
        let resolved = specs::find_apg_root(&deep_cwd)
            .expect("walk-up from an in-worktree cwd must find a layout root");
        assert_eq!(
            resolved, wt_apg,
            "walk-up must find the worktree's OWN apg/, not the main checkout's (its parent)"
        );
        assert_ne!(resolved, main_apg);
        // Negative control: from a cwd deep inside MAIN, the same walk-up
        // finds main's apg/ — the discovery is checkout-local, not global.
        let main_deep = repo.root.join("code").join("deep");
        std::fs::create_dir_all(&main_deep).unwrap();
        assert_eq!(specs::find_apg_root(&main_deep), Some(main_apg.clone()));

        // 2a. lookups — the `apg query`-equivalent: open the branch DB found
        // by walk-up and query it; the module/struct/function triple from the
        // scanned payload is there, and no authored tiers yet (the branch DB
        // is the fresh start-scan).
        let db = artifacts::ArtifactDb::open(&resolved).unwrap();
        assert!(db.has_node(MOD_FQN), "module from the scanned payload");
        assert!(
            db.has_node(format!("{MOD_FQN}.Store").as_str()),
            "struct from the scanned payload"
        );
        assert!(
            db.has_node(format!("{MOD_FQN}.Lookup").as_str()),
            "function from the scanned payload"
        );
        assert!(!db.has_node("requirements.requirement.r1"));
        let count = |q: &str| -> i64 {
            db.q(q)
                .unwrap()
                .lines()
                .last()
                .unwrap_or_default()
                .trim()
                .parse()
                .unwrap_or(0)
        };
        assert_eq!(count("MATCH (n:Function) RETURN count(*)"), 1);
        drop(db);

        // 2b. mutations — the `apg node add`-equivalent (the exact node_cmd
        // shape through layers::write_project) against the walk-up root:
        // membership guard -> validate -> atomic write -> auto-commit -> DB
        // re-merge, and a fresh query sees the new node. The note lives in the
        // implementation layer (`global.constraint.note-implementation-only`)
        // and names exactly one scanned CODE FQN via `details`
        // (`global.constraint.note-details-shape`) — a code endpoint has no
        // node file, so only the note's out-half exists.
        let mut dogfood_note = nf(
            "implementation",
            "note",
            "dogfood-log",
            "The task-4 dogfood node: authored through the apg node add-equivalent surface with cwd inside the worktree.",
            &[("kind", "background")],
        );
        dogfood_note
            .out
            .push(out_e("details", "go.fixture.mod.Store"));
        layers::write_project(&resolved, &[dogfood_note], &[]).unwrap();
        let node_file = wt_apg
            .join(layers::LAYERS_DIR)
            .join("implementation")
            .join("note")
            .join("dogfood-log.json");
        assert!(node_file.exists(), "{} must exist", node_file.display());
        let db = artifacts::ArtifactDb::open(&resolved).unwrap();
        assert!(
            db.has_node("implementation.note.dogfood-log"),
            "the mutation's DB re-merge must make the new node visible to a fresh query"
        );
        drop(db);
        // The node file auto-committed on the project branch (R8).
        let wt_repo = git2::Repository::open(&wt).unwrap();
        assert!(
            wt_repo
                .head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .tree()
                .unwrap()
                .get_path(Path::new("apg/layers/implementation/note/dogfood-log.json"))
                .is_ok(),
            "the node file must be committed on the project branch"
        );

        // 2c. author the re-materialized dogfood tiers (task-1 builder reused)
        // + the transient plan (task-1 builder, project name parametrized).
        layers::write_project(&resolved, &apg_projects_tier_nodes(), &[]).unwrap();
        let plan_path = resolved
            .join(specs::TRANS)
            .join("plans")
            .join("round-trip.jsonl");
        let tip_before_plan = wt_repo.head().unwrap().peel_to_commit().unwrap().id();
        artifacts::write_jsonl_and_reingest(
            &resolved,
            &plan_path,
            "round-trip",
            &apg_projects_plan_records("round-trip"),
        )
        .unwrap();
        // The plan mutation commits nothing (.trans is transient — R8): the
        // branch tip is unchanged and the plan JSONL never enters a commit.
        assert!(plan_path.exists(), "the plan JSONL lands under .trans");
        let wt_tip = wt_repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(
            wt_tip.id(),
            tip_before_plan,
            "plan mutations never commit on the project branch"
        );
        assert!(
            wt_tip
                .tree()
                .unwrap()
                .get_path(Path::new("apg/.trans/plans/round-trip.jsonl"))
                .is_err(),
            "the plan JSONL must never be committed"
        );

        // 2d. the MAIN checkout's apg/ is untouched by all of it: its db.lbug
        // is byte-identical, its database rows are unchanged, no apg/layers
        // was created there, and main's branch never moved.
        assert_eq!(
            std::fs::read(main_apg.join(specs::TRANS).join("db.lbug")).unwrap(),
            main_db_bytes,
            "main's db.lbug must be unchanged by the in-worktree operations"
        );
        assert_eq!(
            graph_records(&repo.root),
            main_rows,
            "main's database rows must be unchanged by the in-worktree operations"
        );
        assert!(
            !main_apg.join("layers").exists(),
            "no apg/layers may be created under the main checkout"
        );
        assert_eq!(repo.head_sha(), main_tip, "main's branch must not move");

        // 3. the branch DB already holds code + tiers + plan together: the
        // copied main scan supplied the code, and the step 2b/2c mutations
        // merged the durable tiers and the transient plan into the live DB
        // (`write_project`'s `ingest_tree` and `write_jsonl_and_reingest`'s
        // `merge_records`). Asserting here — without a redundant full
        // worktree rebuild — is the speedup; the merge rebuild below still
        // exercises a full scan of code + tiers.
        let db = artifacts::ArtifactDb::open(&wt_apg).unwrap();
        for f in expected_tier_fqns() {
            assert!(db.has_node(&f), "branch DB must hold tier node `{f}`");
        }
        assert!(db.has_node("implementation.note.dogfood-log"));
        for f in [
            "round-trip/plan",
            "round-trip/plan.phase-01",
            "round-trip/plan.phase-01.task-1",
            "round-trip/plan.phase-01.task-5",
        ] {
            assert!(
                db.has_node(f),
                "branch DB must hold transient plan node `{f}`"
            );
        }
        // The spine is real in the branch DB: 20 driven-by edges, the
        // Component→Service realises hop, the 5 implemented-by claims onto
        // scanned structs, the User→Requirement requires tree, and the four
        // implementation-layer notes each detailing one scanned struct.
        let count = |q: &str| -> i64 {
            db.q(q)
                .unwrap()
                .lines()
                .last()
                .unwrap_or_default()
                .trim()
                .parse()
                .unwrap_or(0)
        };
        assert_eq!(
            count("MATCH (:Service)-[:DrivenBy]->(:Requirement) RETURN count(*)"),
            20
        );
        assert_eq!(
            count("MATCH (:Component)-[:Realises]->(:Service) RETURN count(*)"),
            5
        );
        assert_eq!(
            count("MATCH (:Component)-[:SpecImplementedBy]->(:Struct) RETURN count(*)"),
            5
        );
        assert_eq!(
            count("MATCH (:User)-[:Requires]->(:Requirement) RETURN count(*)"),
            20
        );
        assert_eq!(
            count("MATCH (:Note)-[:Details]->(:Struct) RETURN count(*)"),
            4
        );
        drop(db);
        assert_eq!(
            std::fs::read(main_apg.join(specs::TRANS).join("db.lbug")).unwrap(),
            main_db_bytes,
            "in-worktree operations must not touch main's DB"
        );

        // 4. verify: the coherence gate passes green — no planned nodes, no
        // feedback, and derived solution coverage holds.
        plan_cmd::plan_verify_at(&wt_apg, "round-trip").unwrap();

        // 5. merge from the main checkout: verify gate -> fast-forward -> main
        // rebuilds unguarded (a plain scan of the main checkout).
        project_merge_at(&repo.apg_root(), "round-trip", Some(&start_scan_locked)).unwrap();

        // The default branch holds the project tip; the merged main checkout
        // carries the node files (the tiers + the dogfood node).
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert_eq!(
            main_repo.head().unwrap().peel_to_commit().unwrap().id(),
            wt_tip.id(),
            "main must fast-forward to the project tip"
        );
        assert!(
            repo.root
                .join("apg/layers/solution/container/project-commands.json")
                .exists(),
            "the merged main checkout carries the tier node files"
        );
        assert!(
            repo.root
                .join("apg/layers/implementation/note/dogfood-log.json")
                .exists(),
            "the merged main checkout carries the dogfood node"
        );
        assert!(repo.is_clean(), "merged main must be clean");

        // Main rebuild: the main DB has the code + the merged tiers, does NOT
        // hold the transient plan, and its scan_meta is fresh (not stale).
        let db = artifacts::ArtifactDb::open(&main_apg).unwrap();
        for f in [
            "requirements.requirement.r1",
            "requirements.requirement.r20",
            "implementation.note.dogfood-log",
            "domain.group.change-sets",
            "solution.system.apg-cli",
            "solution.container.project-commands",
            format!("{MOD_FQN}.Store").as_str(),
            format!("{MOD_FQN}.Lookup").as_str(),
            format!("{MOD_FQN}.ProjectStart").as_str(),
        ] {
            assert!(db.has_node(f), "main DB must hold `{f}` after the rebuild");
        }
        assert!(
            !db.has_node("round-trip/plan"),
            "transient plans never reach main"
        );
        drop(db);
        assert!(!git::is_stale(&main_apg), "main's scan_meta must be fresh");
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // SPEC §8.2/§9.2: the sole deferred obligation ends at the merge act.
    // Plan verification tolerates a Component with no `implemented-by` claim;
    // merge-strength validation does not — the whole-model check refuses
    // BEFORE the branch is merged and the main graph rebuilt. This pins the
    // whole refusal matrix over the branch model: a claimless Component, an
    // undriven Requirement, an unrealised Service, and a claim naming a
    // planned-only FQN (drift against the branch DB, because merge strength
    // resolves claims against real scanned code and discards the plan's
    // planned universe) are each refused, while a claim naming real
    // branch-database code passes. Every refusal leaves main's tip, the
    // worktree and the project branch untouched; the passing case runs LAST,
    // because a successful merge moves main and self-cleans the worktree and
    // branch.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_strength_refuses_a_component_without_an_implemented_by_claim() {
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-strength");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "strength").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);

        // A whole-model-consistent solution tier EXCEPT the Component's code
        // claim — the one obligation plan verify defers: owner → requirement →
        // service ← component, with System ⊃ Container ⊃ Component and the
        // Container/Component `is-role` classification.
        let mut nodes: Vec<NodeFile> = Vec::new();
        let mut idx: BTreeMap<String, usize> = BTreeMap::new();
        for n in [
            nf(
                "requirements",
                "stakeholder",
                "owner",
                "The stakeholder that owns the requirement.",
                &[],
            ),
            nf(
                "requirements",
                "requirement",
                "r1",
                "A workitem can be started.",
                &[],
            ),
            nf(
                "domain",
                "group",
                "g",
                "The domain boundary for workitems.",
                &[("attribute", "core")],
            ),
            nf("domain", "service", "s", "The workitem service.", &[]),
            nf(
                "solution",
                "system",
                "sys",
                "The system that hosts the workitem service.",
                &[],
            ),
            nf(
                "solution",
                "container",
                "c",
                "The application container.",
                &[("kind", "app")],
            ),
            nf(
                "solution",
                "component",
                "comp",
                "The component behind the container.",
                &[],
            ),
            nf(
                "solution",
                "role",
                "app",
                "The application role.",
                &[("applies-to", "both")],
            ),
        ] {
            tier_push(&mut nodes, &mut idx, n);
        }
        for (kind, from, to) in [
            (
                "requires",
                "requirements.stakeholder.owner",
                "requirements.requirement.r1",
            ),
            ("contains", "domain.group.g", "domain.service.s"),
            (
                "driven-by",
                "domain.service.s",
                "requirements.requirement.r1",
            ),
            ("contains", "solution.system.sys", "solution.container.c"),
            (
                "contains",
                "solution.container.c",
                "solution.component.comp",
            ),
            ("realises", "solution.component.comp", "domain.service.s"),
            ("is-role", "solution.container.c", "solution.role.app"),
            ("is-role", "solution.component.comp", "solution.role.app"),
        ] {
            tier_edge(&mut nodes, &idx, kind, from, to);
        }
        layers::write_project(&wt_apg, &nodes, &[]).unwrap();

        // The planned-only FQN: the same code identity as the scanned
        // `go.fixture.mod.Store`, rooted under a different language. Plan
        // verification's realization gate is language-root tolerant, so the
        // planned node below is treated as realized by the scanned `go.`
        // sibling; merge strength requires real branch-DB code at the claimed
        // FQN and discards the planned universe, so a claim on it is drift.
        let planned_fqn = "rust.fixture.mod.Store";
        let real_fqn = format!("{MOD_FQN}.Store");

        // The plan store: Satisfies the added requirement and touches both
        // possible claims — a `creates` of the planned-only FQN and a `modifies`
        // of the real scanned code — so derived coverage holds in every
        // variant (coverage is verb- and status-agnostic).
        let plan_path = wt_apg
            .join(specs::TRANS)
            .join("plans")
            .join("strength.jsonl");
        artifacts::write_jsonl_and_reingest(
            &wt_apg,
            &plan_path,
            "strength",
            &[
                Record::Plan {
                    fqn: "strength/plan".into(),
                    title: "Merge-strength plan".into(),
                    strategy: String::new(),
                },
                Record::PlanPhase {
                    fqn: "strength/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "the merged model".into(),
                    status: "pending".into(),
                },
                Record::Contains {
                    from: "strength/plan".into(),
                    to: "strength/plan.phase-01".into(),
                    properties: layers::NodeProperties::default(),
                },
                Record::Satisfies {
                    from: "strength/plan.phase-01".into(),
                    to: "requirements.requirement.r1".into(),
                },
                Record::Task {
                    fqn: "strength/plan.phase-01.task-1".into(),
                    title: "Create the planned node".into(),
                    status: "pending".into(),
                },
                Record::Contains {
                    from: "strength/plan.phase-01".into(),
                    to: "strength/plan.phase-01.task-1".into(),
                    properties: layers::NodeProperties::default(),
                },
                Record::StructCreate {
                    from: "strength/plan.phase-01.task-1".into(),
                    to: planned_fqn.into(),
                },
                Record::Task {
                    fqn: "strength/plan.phase-01.task-2".into(),
                    title: "Touch the real scanned code".into(),
                    status: "pending".into(),
                },
                Record::Contains {
                    from: "strength/plan.phase-01".into(),
                    to: "strength/plan.phase-01.task-2".into(),
                    properties: layers::NodeProperties::default(),
                },
                Record::StructModify {
                    from: "strength/plan.phase-01.task-2".into(),
                    to: real_fqn.clone(),
                },
                Record::PlannedNode {
                    fqn: planned_fqn.into(),
                    kind: "struct".into(),
                    name: "Store".into(),
                    parent: MOD_FQN.into(),
                },
            ],
        )
        .unwrap();

        // Variants of the SAME base node set: set the Component's claim and/or
        // drop both halves of one authored edge, then write only the files that
        // differ from the current on-disk model so pairing stays intact.
        let variant = |claim: Option<&str>, drop: Option<(&str, &str, &str)>| -> Vec<NodeFile> {
            let mut v = nodes.clone();
            if let Some((kind, from, to)) = drop {
                v[idx[from]]
                    .out
                    .retain(|e| !(e.kind == kind && e.target == to));
                v[idx[to]]
                    .in_edges
                    .retain(|e| !(e.kind == kind && e.source == from));
            }
            if let Some(target) = claim {
                v[idx["solution.component.comp"]]
                    .out
                    .push(out_e("implemented-by", target));
            }
            v
        };
        let mut current = nodes.clone();
        let mut write_variant = |next: Vec<NodeFile>| {
            let writes: Vec<NodeFile> = next
                .iter()
                .zip(current.iter())
                .filter(|(a, b)| a != b)
                .map(|(a, _)| a.clone())
                .collect();
            layers::write_project(&wt_apg, &writes, &[]).unwrap();
            current = next;
        };

        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let main_tip_before = main_repo.head().unwrap().peel_to_commit().unwrap().id();
        let assert_refused = |err: anyhow::Error, needles: &[&str]| {
            let msg = format!("{err:#}");
            for needle in needles {
                assert!(msg.contains(needle), "expected `{needle}` in: {msg}");
            }
            assert_eq!(
                main_repo.head().unwrap().peel_to_commit().unwrap().id(),
                main_tip_before,
                "a merge-strength refusal must not move the main checkout"
            );
            assert!(
                wt.is_dir(),
                "a merge-strength refusal must leave the worktree in place"
            );
            assert!(
                main_repo.find_worktree("strength").is_ok(),
                "a merge-strength refusal must leave the worktree registered"
            );
            assert!(
                main_repo
                    .find_branch("strength", git2::BranchType::Local)
                    .is_ok(),
                "a merge-strength refusal must leave the project branch in place"
            );
        };

        // 1. The deferred obligation: a Component with no `implemented-by`
        // claim. Plan verify is green (a claim-less solution node is only its
        // `no_claims` warning); the merge act refuses at merge strength.
        plan_cmd::plan_verify_at(&wt_apg, "strength").unwrap();
        let err =
            project_merge_at(&repo.apg_root(), "strength", Some(&start_scan_locked)).unwrap_err();
        assert_refused(
            err,
            &[
                "merge-strength",
                "solution.component.comp",
                "no `implemented-by` claim",
            ],
        );

        // 2. A claim naming the planned-only FQN is drift against the branch
        // database: plan verify tolerates the planned node (root-tolerant
        // realization), but merge strength resolves claims against the branch
        // DB's real code and discards the planned universe.
        write_variant(variant(Some(planned_fqn), None));
        plan_cmd::plan_verify_at(&wt_apg, "strength").unwrap();
        let err =
            project_merge_at(&repo.apg_root(), "strength", Some(&start_scan_locked)).unwrap_err();
        assert_refused(
            err,
            &[
                "merge-strength",
                planned_fqn,
                "spec drift: code FQN",
                "is gone from the scanned graph",
            ],
        );

        // 3. An undriven Requirement: drop `s —driven-by→ r1` from both
        // endpoint files; requirement coverage fails at merge strength.
        write_variant(variant(
            Some(&real_fqn),
            Some((
                "driven-by",
                "domain.service.s",
                "requirements.requirement.r1",
            )),
        ));
        plan_cmd::plan_verify_at(&wt_apg, "strength").unwrap();
        let err =
            project_merge_at(&repo.apg_root(), "strength", Some(&start_scan_locked)).unwrap_err();
        assert_refused(
            err,
            &[
                "merge-strength",
                "Requirement `requirements.requirement.r1` is `driven-by` no Service",
            ],
        );

        // 4. An unrealised Service: drop `comp —realises→ s`; service
        // realisation fails at merge strength.
        write_variant(variant(
            Some(&real_fqn),
            Some(("realises", "solution.component.comp", "domain.service.s")),
        ));
        plan_cmd::plan_verify_at(&wt_apg, "strength").unwrap();
        let err =
            project_merge_at(&repo.apg_root(), "strength", Some(&start_scan_locked)).unwrap_err();
        assert_refused(
            err,
            &[
                "merge-strength",
                "Service `domain.service.s` is realised by no Component",
            ],
        );

        // 5. A claim naming a real branch-database FQN passes — LAST, because a
        // successful merge moves main and self-cleans the worktree + branch.
        write_variant(variant(Some(&real_fqn), None));
        project_merge_at(&repo.apg_root(), "strength", Some(&start_scan_locked)).unwrap();
        assert_ne!(
            repo.head_sha(),
            main_tip_before.to_string(),
            "the passing merge moves the main tip"
        );
        assert!(!wt.is_dir(), "the passing merge removes the worktree");
        assert!(
            main_repo.find_worktree("strength").is_err(),
            "the passing merge removes the worktree registration"
        );
        assert!(
            main_repo
                .find_branch("strength", git2::BranchType::Local)
                .is_err(),
            "the passing merge deletes the project branch"
        );
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_keeps_worktree_and_branch_cleanup_deletes_no_branch() {
        // merge-self-cleanup: `apg project merge <name>` cleans up after
        // itself. AC (a): a full verify → merge → main rebuild round-trip
        // removes the merged project's worktree at
        // `<main>/apg/.worktrees/<name>` and deletes its branch
        // `refs/heads/<name>`; AC (b): a refused/failed merge leaves both
        // untouched; AC (c): the default branch and the main checkout are
        // preserved (never-touch-default-branch).
        //
        // Fold the scans (main pre-scan + the merge rebuild) into
        // ONE CWD_LOCK hold. Each scan would otherwise re-queue on the
        // process-wide lock behind every other scanning e2e test, and that
        // re-queueing — not the scan itself — is what pushed this test past
        // libtest's 60s warning.
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("self-cleanup");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");

        // Main must carry a fresh scan: both starts seed from it.
        start_scan_locked(&repo.root).unwrap();

        // Refusal path first (AC-b): a merge of a project whose verify gate
        // fails — a planned node that the branch scan never realized — must
        // refuse before anything is merged, leaving the worktree, the branch,
        // and the main checkout untouched.
        let wt = project_start_at(&repo.apg_root(), "fail").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);
        // A transient plan carrying an unrealized planned node makes the
        // verify gate refuse (`fixture.mod.Widget` never becomes real code —
        // the fixture payload only has `Store`).
        let plan_path = wt_apg.join(specs::TRANS).join("plans").join("fail.jsonl");
        artifacts::write_jsonl_and_reingest(
            &wt_apg,
            &plan_path,
            "fail",
            &[
                Record::Plan {
                    fqn: "fail/plan".to_string(),
                    title: "fail plan".to_string(),
                    strategy: String::new(),
                },
                Record::PlanPhase {
                    fqn: "fail/plan.phase-01".to_string(),
                    number: 1,
                    title: "P1".to_string(),
                    deliverable: "D".to_string(),
                    status: "pending".to_string(),
                },
                Record::Contains {
                    from: "fail/plan".to_string(),
                    to: "fail/plan.phase-01".to_string(),
                    properties: layers::NodeProperties::default(),
                },
                Record::PlannedNode {
                    fqn: format!("{MOD_FQN}.Widget"),
                    kind: "struct".into(),
                    name: "Widget".into(),
                    parent: MOD.into(),
                },
            ],
        )
        .unwrap();
        // No rebuild: `write_jsonl_and_reingest` already projected the plan
        // (including the planned node) into the live branch DB, so it is
        // fresh and complete.
        let err = plan_cmd::plan_verify_at(&wt_apg, "fail").unwrap_err();
        assert!(
            format!("{err:#}").contains("not realized"),
            "verify must report the unrealized planned node: {err:#}"
        );
        let main_tip_before_refusal = repo.head_sha();
        let err = project_merge_at(&repo.apg_root(), "fail", Some(&start_scan_locked)).unwrap_err();
        assert!(format!("{err:#}").contains("not realized"), "{err:#}");
        assert_eq!(
            repo.head_sha(),
            main_tip_before_refusal,
            "a refused merge must not move the main checkout"
        );
        assert!(
            wt.is_dir(),
            "a refused merge must leave the worktree at apg/.worktrees/fail in place"
        );
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo.find_worktree("fail").is_ok(),
            "a refused merge must leave the worktree registered"
        );
        assert!(
            main_repo
                .find_branch("fail", git2::BranchType::Local)
                .is_ok(),
            "a refused merge must leave the project branch in place"
        );

        // Success path (AC-a): a project with durable content + a minimal
        // plan (no planned nodes, no feedback) passes the verify gate, merges,
        // rebuilds main, and then cleans up after itself.
        let wt = project_start_at(&repo.apg_root(), "test").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);
        write_spec_node(&wt_apg, "go.fixture.mod.Store");
        let plan_path = wt_apg.join(specs::TRANS).join("plans").join("test.jsonl");
        artifacts::write_jsonl_and_reingest(
            &wt_apg,
            &plan_path,
            "test",
            &[
                Record::Plan {
                    fqn: "test/plan".to_string(),
                    title: "test plan".to_string(),
                    strategy: String::new(),
                },
                Record::PlanPhase {
                    fqn: "test/plan.phase-01".to_string(),
                    number: 1,
                    title: "P1".to_string(),
                    deliverable: "D".to_string(),
                    status: "pending".to_string(),
                },
                Record::Contains {
                    from: "test/plan".to_string(),
                    to: "test/plan.phase-01".to_string(),
                    properties: layers::NodeProperties::default(),
                },
                Record::Satisfies {
                    from: "test/plan.phase-01".to_string(),
                    to: "requirements.requirement.timer".to_string(),
                },
                Record::Task {
                    fqn: "test/plan.phase-01.task-1".to_string(),
                    title: "touch go.fixture.mod.Store".to_string(),
                    status: "pending".to_string(),
                },
                Record::StructModify {
                    from: "test/plan.phase-01.task-1".to_string(),
                    to: "go.fixture.mod.Store".to_string(),
                },
                Record::Contains {
                    from: "test/plan.phase-01".to_string(),
                    to: "test/plan.phase-01.task-1".to_string(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();
        // No rebuild: `write_spec_node` (durable tier) and
        // `write_jsonl_and_reingest` (plan) already projected their records
        // into the live branch DB and re-anchored scan_meta, so it is fresh
        // and complete.
        plan_cmd::plan_verify_at(&wt_apg, "test").unwrap();

        let tip_before_merge = main_repo.head().unwrap().peel_to_commit().unwrap().id();
        project_merge_at(&repo.apg_root(), "test", Some(&start_scan_locked)).unwrap();

        // The merge landed main at the project tip (fast-forward), the main
        // rebuild is fresh, and the merged project cleaned up after itself.
        assert_ne!(
            main_repo.head().unwrap().peel_to_commit().unwrap().id(),
            tip_before_merge,
            "the merge must advance the default branch to the project tip"
        );
        assert!(
            !wt.exists(),
            "the merged project's worktree apg/.worktrees/test must be removed (AC-a)"
        );
        assert!(
            main_repo.find_worktree("test").is_err(),
            "the merged project's worktree must be unregistered (AC-a)"
        );
        assert!(
            main_repo
                .find_branch("test", git2::BranchType::Local)
                .is_err(),
            "the merged project's branch refs/heads/test must be deleted (AC-a)"
        );
        assert!(
            !git::is_stale(&repo.apg_root()),
            "main's scan_meta must be fresh"
        );
        assert!(
            repo.is_clean(),
            "after merge self-cleanup the main checkout must be clean"
        );

        // AC (c): the default branch and the main checkout are preserved.
        assert!(
            main_repo
                .find_branch("main", git2::BranchType::Local)
                .is_ok(),
            "the default branch must survive merge self-cleanup"
        );
        assert!(repo.root.is_dir(), "the main checkout must survive");
        assert!(
            main_repo.head().unwrap().shorthand() == Some("main"),
            "the main checkout must stay on the default branch"
        );
        assert!(
            repo.root
                .join("apg/layers/requirements/requirement/timer.json")
                .exists(),
            "the merged main checkout carries the merged tier node file"
        );
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-04 task-2 (e2e): a post-merge rebuild that WRITES then fails
    // leaves the merge unlanded — main is back at its pre-merge HEAD, the
    // merged authored content is gone from the tree, and the derived index
    // the failed rebuild wrote (now recording the abandoned merge HEAD) is
    // discarded so nothing stale survives; the worktree and branch remain and
    // a retried merge lands and self-cleans.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_failed_rebuild_leaves_the_merge_unlanded_and_the_project_retryable() {
        // Fold every scan (main pre-scan + the write-then-fail rebuild + the
        // retried merge's rebuild) into ONE CWD_LOCK hold.
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-failed-rebuild");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");

        // Main must carry a fresh scan: start seeds the branch from it, and
        // the recorded scan anchors the pre-merge HEAD the rollback restores.
        start_scan_locked(&repo.root).unwrap();
        let pre_merge = repo.head_sha();

        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);

        // A merge-strength-valid durable spec + a verify-passing plan (no
        // planned node, no feedback) so the merge reaches the rebuild.
        write_spec_node(&wt_apg, "go.fixture.mod.Store");
        let plan_path = wt_apg.join(specs::TRANS).join("plans").join("foo.jsonl");
        artifacts::write_jsonl_and_reingest(
            &wt_apg,
            &plan_path,
            "foo",
            &[
                Record::Plan {
                    fqn: "foo/plan".to_string(),
                    title: "foo plan".to_string(),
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
                Record::Satisfies {
                    from: "foo/plan.phase-01".to_string(),
                    to: "requirements.requirement.timer".to_string(),
                },
                Record::Task {
                    fqn: "foo/plan.phase-01.task-1".to_string(),
                    title: "touch go.fixture.mod.Store".to_string(),
                    status: "pending".to_string(),
                },
                Record::StructModify {
                    from: "foo/plan.phase-01.task-1".to_string(),
                    to: "go.fixture.mod.Store".to_string(),
                },
                Record::Contains {
                    from: "foo/plan.phase-01".to_string(),
                    to: "foo/plan.phase-01.task-1".to_string(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap();
        let foo_tip = git2::Repository::open(&wt)
            .unwrap()
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .id();

        // The write-then-fail rebuild: a FULL scan at the merged HEAD writes the
        // derived index (its Scan row records the abandoned merge HEAD), then the
        // rebuild reports failure — the "scan ran, then the merge could not
        // finish" shape.
        let fail_after_scan = |dir: &Path| -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)?;
            anyhow::bail!("injected post-scan rebuild failure")
        };
        let err = project_merge_at(&repo.apg_root(), "foo", Some(&fail_after_scan)).unwrap_err();
        assert!(format!("{err:#}").contains("merge is unlanded"), "{err:#}");

        // Main is back at its pre-merge HEAD: the merge did not land.
        assert_eq!(
            repo.head_sha(),
            pre_merge,
            "main must be reset to the pre-merge commit"
        );
        assert!(repo.is_clean(), "the restored main checkout must be clean");
        assert!(
            !repo
                .root
                .join("apg/layers/requirements/requirement/timer.json")
                .exists(),
            "the merged authored node file must not survive the rollback"
        );
        // The derived index the failed rebuild wrote now records the abandoned
        // merge HEAD, so it is discarded rather than left fresh-but-wrong.
        let main_trans = repo.apg_root().join(specs::TRANS);
        assert!(
            !main_trans.join("db.lbug").exists(),
            "main's derived index must be discarded when it no longer matches the restored HEAD"
        );
        assert!(
            !git::is_fresh(&repo.apg_root()),
            "with no derived index main cannot serve as fresh"
        );
        // The project stays retryable: worktree + branch + branch DB remain.
        assert!(wt.is_dir(), "the worktree must remain for the retry");
        assert!(
            wt_apg.join(specs::TRANS).join("db.lbug").exists(),
            "the branch DB must remain"
        );
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo.find_worktree("foo").is_ok(),
            "the worktree must stay registered for the retry"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_ok(),
            "the project branch must stay for the retry"
        );

        // The retried merge, with a succeeding rebuild, lands the merge and
        // self-cleans.
        project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap();
        assert_eq!(
            repo.head_sha(),
            foo_tip.to_string(),
            "the retried merge must land the project tip"
        );
        assert!(!wt.exists(), "the merged worktree must be removed");
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "the merged worktree must be unregistered"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "the merged branch must be deleted"
        );
        let db = artifacts::ArtifactDb::open(&repo.apg_root()).unwrap();
        assert!(
            db.has_node("requirements.requirement.timer"),
            "the retried rebuild must land the merged spec"
        );
        assert!(
            db.has_node(format!("{MOD_FQN}.Store").as_str()),
            "the retried rebuild must land the code"
        );
        drop(db);
        assert!(
            !git::is_stale(&repo.apg_root()),
            "main's scan_meta must be fresh after the retried rebuild"
        );
        assert!(
            repo.is_clean(),
            "main must be clean after the retried merge"
        );
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-02 task-2 (e2e): a post-merge rebuild that PANICS *after* writing
    // its Scan row is caught and takes the SAME rollback as a returned error:
    // main is back at its pre-merge HEAD, the stale derived index is discarded,
    // the worktree and branch remain, and a retried merge lands and self-cleans.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_panicking_rebuild_leaves_the_merge_unlanded_and_the_project_retryable() {
        // Fold every scan (main pre-scan + the write-then-panic rebuild + the
        // retried merge's rebuild) into ONE CWD_LOCK hold.
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-panicking-rebuild");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");

        // Main must carry a fresh scan: start seeds the branch from it, and
        // the recorded scan anchors the pre-merge HEAD the rollback restores.
        start_scan_locked(&repo.root).unwrap();
        let pre_merge = repo.head_sha();

        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);

        // A merge-strength-valid durable spec + a verify-passing plan (no
        // planned node, no feedback) so the merge reaches the rebuild.
        write_spec_node(&wt_apg, "go.fixture.mod.Store");
        let plan_path = wt_apg.join(specs::TRANS).join("plans").join("foo.jsonl");
        artifacts::write_jsonl_and_reingest(
            &wt_apg,
            &plan_path,
            "foo",
            &[
                Record::Plan {
                    fqn: "foo/plan".to_string(),
                    title: "foo plan".to_string(),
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
                Record::Satisfies {
                    from: "foo/plan.phase-01".to_string(),
                    to: "requirements.requirement.timer".to_string(),
                },
                Record::Task {
                    fqn: "foo/plan.phase-01.task-1".to_string(),
                    title: "touch go.fixture.mod.Store".to_string(),
                    status: "pending".to_string(),
                },
                Record::StructModify {
                    from: "foo/plan.phase-01.task-1".to_string(),
                    to: "go.fixture.mod.Store".to_string(),
                },
                Record::Contains {
                    from: "foo/plan.phase-01".to_string(),
                    to: "foo/plan.phase-01.task-1".to_string(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap();
        let foo_tip = git2::Repository::open(&wt)
            .unwrap()
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .id();

        // The write-then-panic rebuild: a FULL scan at the merged HEAD writes
        // the derived index (its Scan row records the abandoned merge HEAD),
        // THEN unwinds — the "scan ran, then the merge process panicked" shape.
        let panic_after_scan = |dir: &Path| -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)?;
            panic!("injected main rebuild panic");
        };
        let err = project_merge_at(&repo.apg_root(), "foo", Some(&panic_after_scan)).unwrap_err();
        let err = format!("{err:#}");
        // The panic was caught and routed onto the same rollback as an error.
        assert!(err.contains("merge is unlanded"), "{err}");
        assert!(
            err.contains("main rebuild panicked: injected main rebuild panic"),
            "the panic must surface as the rebuild failure: {err}"
        );

        // Main is back at its pre-merge HEAD: the merge did not land.
        assert_eq!(
            repo.head_sha(),
            pre_merge,
            "main must be reset to the pre-merge commit"
        );
        assert!(repo.is_clean(), "the restored main checkout must be clean");
        assert!(
            !repo
                .root
                .join("apg/layers/requirements/requirement/timer.json")
                .exists(),
            "the merged authored node file must not survive the rollback"
        );
        // The derived index the panicking rebuild wrote now records the
        // abandoned merge HEAD, so it is discarded rather than left
        // fresh-but-wrong.
        let main_trans = repo.apg_root().join(specs::TRANS);
        assert!(
            !main_trans.join("db.lbug").exists(),
            "main's derived index must be discarded when it no longer matches the restored HEAD"
        );
        assert!(
            !git::is_fresh(&repo.apg_root()),
            "with no derived index main cannot serve as fresh"
        );
        // The project stays retryable: worktree + branch + branch DB remain.
        assert!(wt.is_dir(), "the worktree must remain for the retry");
        assert!(
            wt_apg.join(specs::TRANS).join("db.lbug").exists(),
            "the branch DB must remain"
        );
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo.find_worktree("foo").is_ok(),
            "the worktree must stay registered for the retry"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_ok(),
            "the project branch must stay for the retry"
        );

        // The retried merge, with a succeeding rebuild, lands the merge and
        // self-cleans.
        project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap();
        assert_eq!(
            repo.head_sha(),
            foo_tip.to_string(),
            "the retried merge must land the project tip"
        );
        assert!(!wt.exists(), "the merged worktree must be removed");
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "the merged worktree must be unregistered"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "the merged branch must be deleted"
        );
        let db = artifacts::ArtifactDb::open(&repo.apg_root()).unwrap();
        assert!(
            db.has_node("requirements.requirement.timer"),
            "the retried rebuild must land the merged spec"
        );
        assert!(
            db.has_node(format!("{MOD_FQN}.Store").as_str()),
            "the retried rebuild must land the code"
        );
        drop(db);
        assert!(
            !git::is_stale(&repo.apg_root()),
            "main's scan_meta must be fresh after the retried rebuild"
        );
        assert!(
            repo.is_clean(),
            "main must be clean after the retried merge"
        );
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-04 task-3 (e2e): a post-merge rebuild that fails BEFORE writing a
    // Scan row leaves main's pre-merge derived index intact — the rollback
    // restores the pre-merge HEAD, against which that DB is still fresh, so it
    // is KEPT rather than needlessly discarded; the worktree and branch remain
    // and a retried merge lands and self-cleans.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_failed_rebuild_before_writing_keeps_the_pre_merge_graph() {
        // Fold every scan (main pre-scan + the retried merge's rebuild) into ONE
        // CWD_LOCK hold; the failed rebuild writes nothing, so it takes none.
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-failed-rebuild-before-writing");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");

        // Main must carry a fresh scan: start seeds the branch from it, and the
        // recorded scan anchors the pre-merge HEAD the rollback restores.
        start_scan_locked(&repo.root).unwrap();
        let pre_merge = repo.head_sha();

        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);

        // A merge-strength-valid durable spec + a verify-passing plan (no
        // planned node, no feedback) so the merge reaches the rebuild.
        write_spec_node(&wt_apg, "go.fixture.mod.Store");
        let plan_path = wt_apg.join(specs::TRANS).join("plans").join("foo.jsonl");
        artifacts::write_jsonl_and_reingest(
            &wt_apg,
            &plan_path,
            "foo",
            &[
                Record::Plan {
                    fqn: "foo/plan".to_string(),
                    title: "foo plan".to_string(),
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
                Record::Satisfies {
                    from: "foo/plan.phase-01".to_string(),
                    to: "requirements.requirement.timer".to_string(),
                },
                Record::Task {
                    fqn: "foo/plan.phase-01.task-1".to_string(),
                    title: "touch go.fixture.mod.Store".to_string(),
                    status: "pending".to_string(),
                },
                Record::StructModify {
                    from: "foo/plan.phase-01.task-1".to_string(),
                    to: "go.fixture.mod.Store".to_string(),
                },
                Record::Contains {
                    from: "foo/plan.phase-01".to_string(),
                    to: "foo/plan.phase-01.task-1".to_string(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap();
        let foo_tip = git2::Repository::open(&wt)
            .unwrap()
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .id();

        // The fail-before-writing rebuild: no scan runs, so main's derived index
        // is never rewritten and still records the pre-merge HEAD.
        let fail_before_writing = |_dir: &Path| -> anyhow::Result<()> {
            anyhow::bail!("injected rebuild failure before writing a Scan row")
        };
        let err =
            project_merge_at(&repo.apg_root(), "foo", Some(&fail_before_writing)).unwrap_err();
        assert!(format!("{err:#}").contains("merge is unlanded"), "{err:#}");

        // Main is back at its pre-merge HEAD: the merge did not land.
        assert_eq!(
            repo.head_sha(),
            pre_merge,
            "main must be reset to the pre-merge commit"
        );
        assert!(repo.is_clean(), "the restored main checkout must be clean");
        assert!(
            !repo
                .root
                .join("apg/layers/requirements/requirement/timer.json")
                .exists(),
            "the merged authored node file must not survive the rollback"
        );
        // The rebuild never wrote, so the pre-merge index still matches the
        // restored HEAD and is KEPT — not discarded as a stale index.
        let main_trans = repo.apg_root().join(specs::TRANS);
        assert!(
            main_trans.join("db.lbug").exists(),
            "main's pre-merge derived index must be kept when it still matches the restored HEAD"
        );
        assert!(
            git::is_fresh(&repo.apg_root()),
            "the kept pre-merge index must be fresh against the restored HEAD"
        );
        assert!(
            !git::is_stale(&repo.apg_root()),
            "the kept pre-merge index must not be stale"
        );
        // Kept means the pre-merge graph: the scanned code is there, and the
        // abandoned merge's authored rows never entered it.
        let db = artifacts::ArtifactDb::open(&repo.apg_root()).unwrap();
        assert!(
            db.has_node("go.fixture.mod.Store"),
            "the kept index is the pre-merge scanned graph"
        );
        assert!(
            !db.has_node("requirements.requirement.timer"),
            "the abandoned merge's spec must not appear in the kept pre-merge graph"
        );
        drop(db);
        // The project stays retryable: worktree + branch + branch DB remain.
        assert!(wt.is_dir(), "the worktree must remain for the retry");
        assert!(
            wt_apg.join(specs::TRANS).join("db.lbug").exists(),
            "the branch DB must remain"
        );
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo.find_worktree("foo").is_ok(),
            "the worktree must stay registered for the retry"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_ok(),
            "the project branch must stay for the retry"
        );

        // The retried merge, with a succeeding rebuild, lands the merge and
        // self-cleans.
        project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap();
        assert_eq!(
            repo.head_sha(),
            foo_tip.to_string(),
            "the retried merge must land the project tip"
        );
        assert!(!wt.exists(), "the merged worktree must be removed");
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "the merged worktree must be unregistered"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "the merged branch must be deleted"
        );
        let db = artifacts::ArtifactDb::open(&repo.apg_root()).unwrap();
        assert!(
            db.has_node("requirements.requirement.timer"),
            "the retried rebuild must land the merged spec"
        );
        assert!(
            db.has_node(format!("{MOD_FQN}.Store").as_str()),
            "the retried rebuild must land the code"
        );
        drop(db);
        assert!(
            !git::is_stale(&repo.apg_root()),
            "main's scan_meta must be fresh after the retried rebuild"
        );
        assert!(
            repo.is_clean(),
            "main must be clean after the retried merge"
        );
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-02: `apg project delete <name>` — the abandon path. Every
    // refusal names the actual state + one fix command; success removes the
    // worktree + deletes the branch (commits discarded); never the default
    // branch or the main checkout.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn delete_refuses_invalid_name_and_default_branch() {
        // delete-refuses-unsafe AC-(a) + never-touch-default-branch: an
        // invalid project name and `<name>` equal to the default branch are
        // hard refusals naming the actual state + one fix command.
        let repo = Repo::new("del-invalid");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");

        let err = project_delete_at(&repo.apg_root(), "bad/name").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("not a valid project name"), "{msg}");
        assert!(msg.contains("apg project start"), "{msg}");

        let err = project_delete_at(&repo.apg_root(), "main").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("default branch"), "{msg}");
        assert!(msg.contains("never deleted"), "{msg}");

        // Nothing was removed.
        assert!(repo.is_clean(), "refusals must not dirty the main checkout");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn delete_refuses_missing_and_mismatched_projects() {
        // delete-refuses-unsafe AC-(c) and AC-(d): a project that does not
        // exist (no branch), and a leftover branch / mismatched-worktree
        // state, are refused with a manual fix — never guessed.
        let repo = Repo::new("del-missing");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");

        // AC-(c): no branch, no worktree at the fixed location.
        let err = project_delete_at(&repo.apg_root(), "ghost").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("branch `ghost` does not exist"), "{msg}");
        assert!(msg.contains("apg project start ghost"), "{msg}");

        // AC-(d): branch exists but no worktree dir at the fixed location
        // (leftover branch — the state refuse_start already reports).
        let main_repo = git2_repo_test(&repo);
        main_repo
            .branch(
                "leftover",
                &main_repo.head().unwrap().peel_to_commit().unwrap(),
                false,
            )
            .unwrap();
        let err = project_delete_at(&repo.apg_root(), "leftover").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("expected worktree"), "{msg}");
        assert!(msg.contains("apg project start leftover"), "{msg}");
        assert!(
            main_repo
                .find_branch("leftover", git2::BranchType::Local)
                .is_ok(),
            "a refused delete must leave the leftover branch in place"
        );

        // AC-(d): worktree dir exists but hosts a DIFFERENT branch (a
        // mismatched-worktree state). Start project `first`, then check out a
        // different branch inside its worktree so the worktree at the fixed
        // location for `first` holds `injected` instead.
        let wt_first = repo.start_project("first");
        let wt_repo = git2::Repository::open(&wt_first).unwrap();
        wt_repo
            .branch(
                "injected",
                &wt_repo.head().unwrap().peel_to_commit().unwrap(),
                false,
            )
            .unwrap();
        wt_repo.set_head("refs/heads/injected").unwrap();
        wt_repo
            .checkout_head(Some(&mut git2::build::CheckoutBuilder::new().force()))
            .unwrap();
        let err = project_delete_at(&repo.apg_root(), "first").unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("not branch `first`'s worktree"),
            "the mismatched-worktree refusal must name the actual state: {msg}"
        );
        assert!(msg.contains("never guessed"), "{msg}");
        assert_project_present(&repo, "first");
        assert!(
            repo.is_clean(),
            "the refusal must leave the main checkout clean"
        );
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn delete_refuses_dirty_worktree_naming_commit_or_stash() {
        // delete-refuses-unsafe AC-(e): a project worktree with tracked
        // uncommitted changes is refused (commit/stash first).
        let repo = Repo::new("del-dirty");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        let wt = repo.start_project("dirty");
        // A tracked uncommitted change: modify a committed file, do not commit.
        let p = wt.join("code/seed.scan.jsonl");
        let cur = std::fs::read_to_string(&p).unwrap();
        std::fs::write(&p, format!("{cur}\n// dirty\n")).unwrap();

        let err = project_delete_at(&repo.apg_root(), "dirty").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("tracked uncommitted changes"), "{msg}");
        assert!(msg.contains("commit or stash"), "{msg}");
        assert_project_present(&repo, "dirty");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn delete_abandons_an_unmerged_project() {
        // delete-subcommand AC-(b)/(c): delete is the abandon path — it
        // removes the worktree at <main>/apg/.worktrees/<name> and deletes
        // the branch, discarding the branch's unmerged commits; the default
        // branch and the main checkout are untouched.
        let repo = Repo::new("del-success");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        let wt = repo.start_project("abandon");
        // Seed the worktree's branch graph (a started project has a DB).
        testutil::scan_checkout(&wt).unwrap();
        // Make the project's branch DIVERGE from default (unmerged by design):
        // a committed project change that delete will discard.
        wt_append_commit(&wt, "code/extra.txt", "unmerged work\n", "project work");
        let main_tip_before = repo.head_sha();
        let main_repo = git2_repo_test(&repo);

        project_delete_at(&repo.apg_root(), "abandon").unwrap();

        // The project is gone: worktree unregistered + dir removed, branch
        // deleted (its unmerged commits discarded).
        assert_project_gone(&repo, "abandon");
        assert!(!wt.exists(), "the abandoned worktree dir must be removed");
        // The default branch and the main checkout survive untouched.
        assert_eq!(repo.head_sha(), main_tip_before, "main must not move");
        assert!(
            main_repo
                .find_branch("main", git2::BranchType::Local)
                .is_ok(),
            "the default branch must survive delete"
        );
        assert!(
            main_repo.head().unwrap().shorthand() == Some("main"),
            "the main checkout must stay on the default branch"
        );
        assert!(repo.is_clean(), "the main checkout must stay clean");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn delete_refuses_when_branch_is_main_checkouts_current() {
        // delete-refuses-unsafe AC-(b): a branch that is the main checkout's
        // current branch is refused (nothing to delete from here) — the
        // branch-without-worktree bootstrap state. origin/HEAD pins the
        // default to `main` while the main checkout holds `current` (like a
        // real remote-backed repo), so the refusal is the current-branch
        // refusal, not the default-branch one.
        let repo = Repo::new("del-current");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        let main_repo = git2_repo_test(&repo);
        let head = main_repo.head().unwrap().peel_to_commit().unwrap();
        main_repo
            .reference("refs/remotes/origin/main", head.id(), true, "origin main")
            .unwrap();
        main_repo
            .reference_symbolic(
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
                true,
                "origin head",
            )
            .unwrap();
        main_repo.branch("current", &head, false).unwrap();
        main_repo.set_head("refs/heads/current").unwrap();
        let mut checkout = git2::build::CheckoutBuilder::new();
        checkout.force();
        main_repo.checkout_head(Some(&mut checkout)).unwrap();

        let err = project_delete_at(&repo.apg_root(), "current").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("main checkout's current branch"), "{msg}");
        assert!(msg.contains("git checkout main"), "{msg}");
        assert!(
            main_repo
                .find_branch("current", git2::BranchType::Local)
                .is_ok(),
            "a refused delete must leave the current branch in place"
        );
        testutil::remove(&repo);
    }

    /// A durable write holds the branch worktree's blocking lock for its whole
    /// critical section (the node-file write, the one commit and the
    /// projection), and `project delete` takes the same lock before it removes
    /// anything: delete queues behind an in-flight write instead of racing it,
    /// then removes the settled project.
    ///
    /// Deterministic inverse hold: this process holds the cross-process
    /// `specs.lock` flock (the one a durable write holds) while a separate
    /// `apg project delete` child is spawned from the main checkout. A delete
    /// that did not take the lock would exit immediately; blocking on the flock
    /// is what proves it queues behind a write. Once released, the delete
    /// completes and leaves nothing behind.
    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/spec flock/spawned apg); run via cargo test-e2e"]
    fn delete_waits_for_a_write_under_the_blocking_lock() {
        let repo = Repo::new("del-lock-wait");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        let wt = repo.start_project("live");
        // The started project's branch DB — the state a durable write mutates.
        testutil::scan_checkout(&wt).unwrap();
        let wt_apg = wt.join(specs::LAYOUT);
        let home = repo.root.join("home");

        let hold = artifacts::acquire_spec_lock(&wt_apg).unwrap();
        let started = std::time::Instant::now();
        let mut child = testutil::ApgCommand::new(&["project", "delete", "live"])
            .cwd(&repo.root)
            .env("HOME", home.to_str().unwrap())
            .spawn();
        let mut exited_while_held = false;
        loop {
            if child.try_wait().unwrap().is_some() {
                exited_while_held = true;
                break;
            }
            if started.elapsed() >= std::time::Duration::from_secs(1) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let held_for = started.elapsed();
        // Nothing was removed while the write's critical section ran.
        assert_project_present(&repo, "live");
        drop(hold);
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !exited_while_held,
            "the delete must queue on the held write lock, not exit while it is held \
             (observed after {held_for:?}): {stderr}"
        );
        assert!(
            out.status.success(),
            "the released delete must succeed: {stderr}"
        );
        // Delete removed the settled project: worktree, branch and directory.
        assert_project_gone(&repo, "live");
        assert!(!wt.exists(), "the deleted worktree dir must be removed");

        testutil::remove(&repo);
    }

    /// A SPEC-ONLY `apg project
    /// merge` — no code change at all — must land the merged authored
    /// node/edge rows in main's `db.lbug`: the rebuild's one landing artifact,
    /// and the query index every later read resolves against.
    ///
    /// The defect path: `project start` seeds the branch DB from main's scan;
    /// the branch then authors a durable requirement + service + `driven-by`
    /// edge with per-invocation writes — each `apg node`/`apg edge` invocation
    /// writes its node files, makes exactly one commit and projects into the
    /// branch DB inside one blocking critical section — a SPEC-ONLY change,
    /// with NO worktree scan, so the branch DB still matches main's seed
    /// content identity. Merging fast-forwards main to the branch;
    /// its rebuild takes the splice fast path, whose `apply` writes no
    /// authored/transient row (it applies only the code delta). Main's database
    /// therefore silently loses the merged spec, and the splice stamps the
    /// merged HEAD so a later `apg scan` fast-paths as fresh and never corrects
    /// it.
    ///
    /// The authored-identity guard makes the seed ineligible (the
    /// assembled graph's authored rows are not represented in the seed DB), so
    /// the correctness-reference FULL LOAD runs and assembles every row of the
    /// branch's `apg/layers/**` model into main's database. The assertions
    /// below compare that database against the branch's own durable snapshot —
    /// database-side equality, with nothing compared against an export.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/node files/db.lbug); run via cargo test-e2e"]
    fn merge_spec_only_lands_authored_rows_in_main_db() {
        let req_fqn = "requirements.requirement.timer";
        let svc_fqn = "domain.service.tick-svc";

        // A real scratch git repo with Go sources + a versioned `apg/` layout,
        // driven by the REAL candidate binary (the frontends resolve relative
        // to the spawned binary, so the whole pipeline is genuinely exercised).
        let (base, repo_dir, home) = warm_scratch("spec-only-merge");
        let repo_apg = repo_dir.join(specs::LAYOUT);

        // Main must carry a fresh scan: `project start` seeds the branch DB
        // from it, AND the full scan records the SHARED content-addressed store
        // that the merge rebuild's splice seed is validated against.
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );

        // start -> worktree + branch + branch DB copied from main's scan.
        let start = warm_run(&repo_dir, &home, &["project", "start", "spec-only"]);
        assert!(
            start.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        let wt = repo_dir
            .join(specs::LAYOUT)
            .join(".worktrees")
            .join("spec-only");
        let wt_apg = wt.join(specs::LAYOUT);
        assert!(
            wt_apg.join(specs::TRANS).join("db.lbug").exists(),
            "start must seed the branch db.lbug"
        );

        // Author the durable authored nodes + edges with per-invocation writes:
        // each `apg node`/`apg edge` invocation writes its node files, makes
        // exactly one commit and projects into the branch DB inside one
        // blocking critical section, then exits — nothing is left pending.
        // SPEC-ONLY: no code edit and NO worktree scan follows, so the branch
        // DB stays at main's seed content identity (the eligibility the pre-fix
        // splice needs).
        let add_req = warm_run(
            &wt,
            &home,
            &[
                "node",
                "add",
                "requirements",
                "requirement",
                "timer",
                "--body",
                "A workitem can be started",
                "--property",
                "id=R1",
            ],
        );
        assert!(
            add_req.status.success(),
            "node add requirement: {}",
            String::from_utf8_lossy(&add_req.stderr)
        );
        let add_svc = warm_run(
            &wt,
            &home,
            &[
                "node", "add", "domain", "service", "tick-svc", "--body", "One tick",
            ],
        );
        assert!(
            add_svc.status.success(),
            "node add service: {}",
            String::from_utf8_lossy(&add_svc.stderr)
        );
        let add_edge = warm_run(&wt, &home, &["edge", "add", "driven-by", svc_fqn, req_fqn]);
        assert!(
            add_edge.status.success(),
            "edge add: {}",
            String::from_utf8_lossy(&add_edge.stderr)
        );
        // Keep the model whole-model-valid (SPEC §8.1): the new Requirement is
        // rooted by a Stakeholder, and the new Service is owned by a leaf Group.
        for args in [
            vec![
                "node",
                "add",
                "requirements",
                "stakeholder",
                "owner",
                "--body",
                "the owner",
            ],
            vec![
                "node",
                "add",
                "domain",
                "group",
                "billing",
                "--body",
                "the billing group",
            ],
            vec![
                "edge",
                "add",
                "requires",
                "requirements.stakeholder.owner",
                req_fqn,
            ],
            vec!["edge", "add", "contains", "domain.group.billing", svc_fqn],
            vec![
                "node",
                "add",
                "solution",
                "component",
                "tick-cmp",
                "--body",
                "tick component",
            ],
            vec![
                "node",
                "add",
                "solution",
                "role",
                "tick-role",
                "--property",
                "applies-to=component",
            ],
            vec![
                "edge",
                "add",
                "realises",
                "solution.component.tick-cmp",
                svc_fqn,
            ],
            vec![
                "edge",
                "add",
                "is-role",
                "solution.component.tick-cmp",
                "solution.role.tick-role",
            ],
            vec![
                "edge",
                "add",
                "implemented-by",
                "solution.component.tick-cmp",
                "go.scratch/a.A",
            ],
        ] {
            let argv: Vec<&str> = args.clone();
            let out = warm_run(&wt, &home, &argv);
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        // Every write above committed inside its own invocation; the node files
        // are on disk and the branch DB projects them, with no session to save
        // or end.

        // A minimal transient plan that passes `apg plan verify` with NO
        // planned node: one phase that `Satisfies` the changed requirement,
        // plus a `modifies` task that touches the component's `implemented-by`
        // code FQN — the two coverage obligations the spec-only delta creates
        // (requirement Satisfies + implemented-by touch) — so the verify gate
        // has nothing to block on.
        let plan_records = vec![
            Record::Plan {
                fqn: "spec-only/plan".into(),
                title: "Spec-only merge".into(),
                strategy: String::new(),
            },
            Record::PlanPhase {
                fqn: "spec-only/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "the merged spec".into(),
                status: "pending".into(),
            },
            Record::Contains {
                from: "spec-only/plan".into(),
                to: "spec-only/plan.phase-01".into(),
                properties: layers::NodeProperties::default(),
            },
            Record::Satisfies {
                from: "spec-only/plan.phase-01".into(),
                to: req_fqn.into(),
            },
            Record::Task {
                fqn: "spec-only/plan.phase-01.task-1".into(),
                title: "touch go.scratch/a.A".into(),
                status: "pending".into(),
            },
            Record::StructModify {
                from: "spec-only/plan.phase-01.task-1".into(),
                to: "go.scratch/a.A".into(),
            },
            Record::Contains {
                from: "spec-only/plan.phase-01".into(),
                to: "spec-only/plan.phase-01.task-1".into(),
                properties: layers::NodeProperties::default(),
            },
        ];
        let plan_path = wt_apg
            .join(specs::TRANS)
            .join("plans")
            .join("spec-only.jsonl");
        artifacts::write_jsonl_and_reingest(&wt_apg, &plan_path, "spec-only", &plan_records)
            .unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "spec-only").unwrap();

        // Snapshot the branch's durable authored model BEFORE the merge — the
        // merge self-cleans the worktree, so `apg/layers/**` must be read now.
        // These are exactly the rows the unconditional full-load rebuild must
        // assemble into main's database; every one is asserted after the merge.
        let authored = layers::read_existing_nodes(&wt_apg).unwrap();
        assert!(
            !authored.is_empty(),
            "the branch must carry the authored model to merge"
        );

        // Merge from the main checkout with a REAL rebuild: the rebuild seam
        // spawns the candidate binary's `apg scan .` on main (the binary is
        // what resolves the staged frontends; the in-process default cannot).
        // That is the production incremental path whose win-C splice the guard
        // must refuse.
        // The trait object requires `'static`, so the closure owns its copy of
        // the isolated HOME (the test keeps `home` for the later re-scan).
        let rebuild_home = home.clone();
        let rebuild = move |dir: &Path| -> anyhow::Result<()> {
            let out = testutil::ApgCommand::new(&["scan", "."])
                .cwd(dir)
                .env("HOME", &rebuild_home.to_string_lossy())
                .output();
            if !out.status.success() {
                anyhow::bail!(
                    "main rebuild scan failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            Ok(())
        };
        project_merge_at(&repo_apg, "spec-only", Some(&rebuild)).unwrap();

        // THE ASSERTION THAT ISOLATES THE DEFECT: main's `db.lbug` ITSELF (the
        // query index the rebuild assembles) must carry every merged authored
        // node and edge row exactly as the unconditional full-load rebuild
        // renders it from `apg/layers/**`. Pre-fix the splice applied only the
        // code delta and left the database without them.
        let main_apg = repo_dir.join(specs::LAYOUT);
        let db = artifacts::ArtifactDb::open(&main_apg).unwrap();
        assert!(
            db.has_node(req_fqn),
            "main's db.lbug must carry the merged authored requirement (the splice dropped it)"
        );
        assert!(
            db.has_node(svc_fqn),
            "main's db.lbug must carry the merged authored service"
        );
        let count = |q: &str| -> i64 {
            db.q(q)
                .unwrap()
                .lines()
                .last()
                .unwrap_or_default()
                .trim()
                .parse()
                .unwrap_or(0)
        };
        // The authored edge kind's DB rel table (`apg/layers/**` kind → the
        // table the rebuild loads it into); an unexpected kind fails loudly
        // rather than silently skipping a row.
        let rel_table = |kind: &str| -> &'static str {
            match kind {
                "contains" => "Contains",
                "requires" => "Requires",
                "driven-by" => "DrivenBy",
                "realises" => "Realises",
                "is-role" => "IsRole",
                "implemented-by" => "SpecImplementedBy",
                "applies-to" => "AppliesTo",
                "calls" => "Calls",
                "publishes" => "Publishes",
                "subscribes" => "Subscribes",
                "reads" => "Reads",
                "writes" => "Writes",
                "uses" => "Uses",
                "represents" => "Represents",
                "details" => "Details",
                other => panic!("unknown authored edge kind `{other}`"),
            }
        };
        assert_eq!(
            count(&format!(
                "MATCH (:Service {{fqn: '{svc_fqn}'}})-[:DrivenBy]->(:Requirement {{fqn: '{req_fqn}'}}) RETURN count(*)"
            )),
            1,
            "main's db.lbug must carry the merged authored driven-by edge"
        );
        // DATABASE-SIDE EQUALITY: every node in the branch's durable snapshot
        // resolves in main's database, and every authored out edge exists there
        // exactly once — the merged rows exactly as the full-load rebuild
        // assembles them.
        for node in &authored {
            let fqn = format!("{}.{}.{}", node.layer, node.node_type, node.name);
            assert!(
                db.has_node(&fqn),
                "main's db.lbug must carry every merged authored node; `{fqn}` is missing"
            );
            for edge in &node.out {
                let table = rel_table(&edge.kind);
                assert_eq!(
                    count(&format!(
                        "MATCH (a)-[r:{table}]->(b) WHERE a.fqn = {} AND b.fqn = {} RETURN count(*)",
                        artifacts::lit(&fqn),
                        artifacts::lit(&edge.target)
                    )),
                    1,
                    "main's db.lbug must carry the merged `{}` edge `{fqn}` -> `{}` exactly once",
                    edge.kind,
                    edge.target
                );
            }
        }
        drop(db);

        // A subsequent scan must not MASK the loss: pre-fix the splice stamped
        // the merged HEAD, so an `apg scan` fast-pathed as fresh and never
        // corrected the missing row. The database must still carry the merged
        // authored rows after the re-scan.
        let rescan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            rescan.status.success(),
            "post-merge re-scan: {}",
            String::from_utf8_lossy(&rescan.stderr)
        );
        let db = artifacts::ArtifactDb::open(&main_apg).unwrap();
        assert!(
            db.has_node(req_fqn),
            "a subsequent scan must not mask the authored-row loss"
        );
        assert!(
            db.has_node(svc_fqn),
            "a subsequent scan must not mask the authored service loss"
        );
        let count = |q: &str| -> i64 {
            db.q(q)
                .unwrap()
                .lines()
                .last()
                .unwrap_or_default()
                .trim()
                .parse()
                .unwrap_or(0)
        };
        assert_eq!(
            count(&format!(
                "MATCH (:Service {{fqn: '{svc_fqn}'}})-[:DrivenBy]->(:Requirement {{fqn: '{req_fqn}'}}) RETURN count(*)"
            )),
            1,
            "a subsequent scan must not mask the merged authored driven-by edge"
        );
        drop(db);

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The MINIMAL success run of the project lifecycle
    /// SPAWNED from the main checkout's CLI — `apg project start` exits 0 and
    /// creates the worktree, branch and branch DB; after exactly one branch
    /// commit (a whole-model-valid spec plus a verify-passing plan: one
    /// Satisfies'd phase and one task over the implemented-by target),
    /// `apg project merge` exits 0 and fast-forwards the default branch to the
    /// branch tip. No session/mutate/realize/resolve lifecycle; the verify
    /// gate's refusal halves are pinned separately from the merge round trip.
    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/db.lbug/git/spawned apg); run via cargo test-e2e"]
    fn project_start_and_merge_from_the_main_cli_succeed() {
        let (base, repo_dir, home) = warm_scratch("merge-cli");

        // Main must carry a fresh scan: `project start` seeds the branch DB
        // from it, and the merge rebuild re-scans main.
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );

        // `apg project start` from the MAIN checkout's CLI.
        let start = warm_run(&repo_dir, &home, &["project", "start", "mini"]);
        assert!(
            start.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        let wt = repo_dir.join(specs::LAYOUT).join(".worktrees").join("mini");
        let wt_apg = wt.join(specs::LAYOUT);
        let main_repo = git2::Repository::open(&repo_dir).unwrap();
        assert!(
            main_repo
                .find_branch("mini", git2::BranchType::Local)
                .is_ok(),
            "start must create the project branch"
        );
        assert!(
            main_repo.find_worktree("mini").is_ok(),
            "start must register the worktree"
        );
        assert!(
            wt_apg.join(specs::TRANS).join("db.lbug").exists(),
            "start must seed the branch db.lbug"
        );

        // One branch commit: a whole-model-valid spec whose Component claims a
        // real scanned-code `implemented-by` target (`go.scratch/a.A`, the warm
        // fixture's `type A struct`), written through the node-file funnel.
        write_spec_node(&wt_apg, "go.scratch/a.A");

        // The verify-passing plan: one phase Satisfies'ing the authored
        // requirement, one `modifies` task touching the implemented-by target.
        // The transient store never commits.
        let plan_path = wt_apg.join(specs::TRANS).join("plans").join("mini.jsonl");
        artifacts::write_jsonl_and_reingest(
            &wt_apg,
            &plan_path,
            "mini",
            &[
                Record::Plan {
                    fqn: "mini/plan".into(),
                    title: "Mini plan".into(),
                    strategy: String::new(),
                },
                Record::PlanPhase {
                    fqn: "mini/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "the landed spec".into(),
                    status: "pending".into(),
                },
                Record::Contains {
                    from: "mini/plan".into(),
                    to: "mini/plan.phase-01".into(),
                    properties: layers::NodeProperties::default(),
                },
                Record::Satisfies {
                    from: "mini/plan.phase-01".into(),
                    to: "requirements.requirement.timer".into(),
                },
                Record::Task {
                    fqn: "mini/plan.phase-01.task-1".into(),
                    title: "touch go.scratch/a.A".into(),
                    status: "pending".into(),
                },
                Record::StructModify {
                    from: "mini/plan.phase-01.task-1".into(),
                    to: "go.scratch/a.A".into(),
                },
                Record::Contains {
                    from: "mini/plan.phase-01".into(),
                    to: "mini/plan.phase-01.task-1".into(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();

        // The branch is exactly one commit beyond the default branch.
        let main_tip = main_repo.head().unwrap().peel_to_commit().unwrap();
        let branch_tip = main_repo
            .find_branch("mini", git2::BranchType::Local)
            .unwrap()
            .get()
            .peel_to_commit()
            .unwrap();
        assert_eq!(
            main_repo
                .merge_base(main_tip.id(), branch_tip.id())
                .unwrap(),
            main_tip.id(),
            "the branch must sit directly on the default branch"
        );
        let mut walk = main_repo.revwalk().unwrap();
        walk.push(branch_tip.id()).unwrap();
        walk.hide(main_tip.id()).unwrap();
        assert_eq!(
            walk.count(),
            1,
            "the phase authors exactly one branch commit"
        );

        // `apg project merge` from the MAIN checkout's CLI: verify gate ->
        // fast-forward -> main rebuild -> self-cleanup. It takes the branch
        // worktree's blocking lock before its verify read, so it queues behind
        // an in-flight durable write's critical section instead of reading a
        // half-written branch graph: hold that lock here and the merge must not
        // exit while it is held, then complete once it is released.
        let hold = artifacts::acquire_spec_lock(&wt_apg).unwrap();
        let started = std::time::Instant::now();
        let mut merge = testutil::ApgCommand::new(&["project", "merge", "mini"])
            .cwd(&repo_dir)
            .env("HOME", &home.to_string_lossy())
            .spawn();
        let mut exited_while_held = false;
        loop {
            if merge.try_wait().unwrap().is_some() {
                exited_while_held = true;
                break;
            }
            if started.elapsed() >= std::time::Duration::from_secs(1) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let held_for = started.elapsed();
        drop(hold);
        let merge = merge.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&merge.stderr);
        assert!(
            !exited_while_held,
            "the merge must queue on the held write lock, not exit while it is held \
             (observed after {held_for:?}): {stderr}"
        );
        assert!(merge.status.success(), "project merge: {stderr}");
        let after = git2::Repository::open(&repo_dir).unwrap();
        assert_eq!(
            after.head().unwrap().peel_to_commit().unwrap().id(),
            branch_tip.id(),
            "merge must fast-forward the default branch to the branch tip"
        );
        assert!(
            !wt.exists(),
            "the merged project's worktree must be removed"
        );
        assert!(
            after.find_branch("mini", git2::BranchType::Local).is_err(),
            "the merged project's branch must be deleted"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    // ------------------------------------------------------------------
    // phase-02 task-1 (e2e, real candidate binary + in-test hermetic
    // agent-only fixture): a merge that adds `.opencode/agents/rebuild-extra.md`
    // lands with no panic and a current main graph. The rebuild re-scans main
    // through the REAL pipeline (structfrontend + agentfrontend only — no code
    // sources), and the coverage claim is a File-modify because the branch
    // rescan made the agent File FQN real BEFORE the spec claimed it.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_with_agent_definitions_lands_a_current_main_graph() {
        // In-test hermetic fixture — NOT `warm_scratch`, whose `go.mod` + `.go`
        // files would need a per-language frontend and drop this scenario from
        // the hermetic `--e2e` selection. README.md + config.json keep the
        // structural scanner non-empty; `.opencode/agents/` feeds the bundled
        // agent frontend; every code frontend detects nothing.
        let base =
            std::env::temp_dir().join(format!("apg-agent-merge-{}-agents", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        std::fs::create_dir_all(&repo_dir).unwrap();
        let mut opts = git2::RepositoryInitOptions::new();
        opts.initial_head("refs/heads/main");
        let repo = git2::Repository::init_opts(&repo_dir, &opts).unwrap();
        {
            let mut cfg = repo.config().unwrap();
            cfg.set_str("user.name", "apg agent merge test").unwrap();
            cfg.set_str("user.email", "apg-agent-merge@example.com")
                .unwrap();
        }
        std::fs::write(
            repo_dir.join(".gitignore"),
            "apg/.trans/\napg/.worktrees/\napg/.scratch/\n",
        )
        .unwrap();
        std::fs::create_dir_all(repo_dir.join(specs::LAYOUT).join(specs::TRANS)).unwrap();
        // `apg init` scaffolds the scratch dir too, and libgit2's dir-only
        // ignore entry (`apg/.scratch/`) only matches an existing directory.
        std::fs::create_dir_all(repo_dir.join(specs::LAYOUT).join(specs::SCRATCH)).unwrap();
        std::fs::write(
            repo_dir.join(specs::LAYOUT).join("config.json"),
            format!(
                "{{\n  \"default\": \"src\",\n  \"types\": [],\n  \"version\": \"{}\"\n}}\n",
                env!("CARGO_PKG_VERSION")
            ),
        )
        .unwrap();
        std::fs::write(
            repo_dir.join("README.md"),
            "# Agent merge fixture\n\nAn agent-definition-only repo.\n",
        )
        .unwrap();
        std::fs::write(
            repo_dir.join("config.json"),
            "{\n  \"name\": \"agent-merge-fixture\"\n}\n",
        )
        .unwrap();
        // One pre-existing definition on main so the rebuild re-scans two.
        let agents_dir = repo_dir.join(".opencode/agents");
        std::fs::create_dir_all(&agents_dir).unwrap();
        std::fs::write(
            agents_dir.join("seed-agent.md"),
            "# Seed agent\n\nA pre-existing definition.\n",
        )
        .unwrap();
        warm_commit_all(&repo_dir, "init agent fixture");

        // Main must carry a fresh scan: `project start` seeds the branch DB
        // from it, and the merge rebuild re-scans main.
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );

        let start = warm_run(&repo_dir, &home, &["project", "start", "agents"]);
        assert!(
            start.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        let wt = repo_dir
            .join(specs::LAYOUT)
            .join(".worktrees")
            .join("agents");
        let wt_apg = wt.join(specs::LAYOUT);

        // Commit the added definition on the project branch, then rescan so the
        // File FQN `.opencode/agents/rebuild-extra.md` is real in the branch
        // scanned universe before the spec claims it.
        std::fs::create_dir_all(wt.join(".opencode/agents")).unwrap();
        std::fs::write(
            wt.join(".opencode/agents/rebuild-extra.md"),
            "# Rebuild extra\n\nAdded by the merged change-set.\n",
        )
        .unwrap();
        warm_commit_all(&wt, "add rebuild-extra agent definition");
        let branch_scan = warm_run(&wt, &home, &["scan", "."]);
        assert!(
            branch_scan.status.success(),
            "branch scan: {}",
            String::from_utf8_lossy(&branch_scan.stderr)
        );

        // A whole-model spec whose Component claims the now-real agent File FQN
        // as its `implemented-by` target (`write_project` validates it against
        // the branch DB's scanned universe).
        write_spec_node(&wt_apg, ".opencode/agents/rebuild-extra.md");

        // The verify-passing plan: one phase Satisfies'ing the authored
        // requirement, one `modifies` task covering that claim with a File
        // modify edge — never a create (the File is already real, so a planned
        // node at its FQN would be realize-dead).
        let plan_path = wt_apg.join(specs::TRANS).join("plans").join("agents.jsonl");
        artifacts::write_jsonl_and_reingest(
            &wt_apg,
            &plan_path,
            "agents",
            &[
                Record::Plan {
                    fqn: "agents/plan".into(),
                    title: "Agent merge plan".into(),
                    strategy: String::new(),
                },
                Record::PlanPhase {
                    fqn: "agents/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "the landed agent definition".into(),
                    status: "pending".into(),
                },
                Record::Contains {
                    from: "agents/plan".into(),
                    to: "agents/plan.phase-01".into(),
                    properties: layers::NodeProperties::default(),
                },
                Record::Satisfies {
                    from: "agents/plan.phase-01".into(),
                    to: "requirements.requirement.timer".into(),
                },
                Record::Task {
                    fqn: "agents/plan.phase-01.task-1".into(),
                    title: "touch .opencode/agents/rebuild-extra.md".into(),
                    status: "pending".into(),
                },
                Record::FileModify {
                    from: "agents/plan.phase-01.task-1".into(),
                    to: ".opencode/agents/rebuild-extra.md".into(),
                },
                Record::Contains {
                    from: "agents/plan.phase-01".into(),
                    to: "agents/plan.phase-01.task-1".into(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();

        let main_repo = git2::Repository::open(&repo_dir).unwrap();
        let branch_tip = main_repo
            .find_branch("agents", git2::BranchType::Local)
            .unwrap()
            .get()
            .peel_to_commit()
            .unwrap()
            .id();

        // `apg project merge` from the MAIN checkout's CLI: verify -> ff ->
        // unguarded main rebuild (the real pipeline, agentfrontend included) ->
        // self-cleanup. The rebuild must report success, never a caught panic.
        let merge = warm_run(&repo_dir, &home, &["project", "merge", "agents"]);
        let merge_err = String::from_utf8_lossy(&merge.stderr);
        assert!(merge.status.success(), "project merge: {merge_err}");
        assert!(
            !merge_err.contains("panicked"),
            "the post-merge rebuild must not panic: {merge_err}"
        );

        let after = git2::Repository::open(&repo_dir).unwrap();
        assert_eq!(
            after.head().unwrap().peel_to_commit().unwrap().id(),
            branch_tip,
            "merge must fast-forward the default branch to the branch tip"
        );
        assert!(
            !wt.exists(),
            "the merged project's worktree must be removed"
        );
        assert!(
            after
                .find_branch("agents", git2::BranchType::Local)
                .is_err(),
            "the merged project's branch must be deleted"
        );

        // Main's rebuilt graph carries both agent definitions (File + Agent
        // nodes) and the merged requirement.
        let main_apg = repo_dir.join(specs::LAYOUT);
        let db = artifacts::ArtifactDb::open(&main_apg).unwrap();
        assert!(
            db.has_node(".opencode/agents/rebuild-extra.md"),
            "main's rebuild must carry the added agent File FQN"
        );
        assert!(
            db.has_node("agent.rebuild-extra"),
            "main's rebuild must carry the rebuild-extra Agent node"
        );
        assert!(
            db.has_node("agent.seed-agent"),
            "the rebuild must re-scan the pre-existing definition too"
        );
        assert!(
            db.has_node("requirements.requirement.timer"),
            "main's rebuild must carry the merged requirement"
        );
        drop(db);
        assert!(
            git::is_fresh(&main_apg),
            "main's rebuilt index must be fresh for the restored HEAD"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    // ------------------------------------------------------------------
    // phase-2 task-6: the project-start toolchain-cache seeder.
    // ------------------------------------------------------------------

    /// Both `copy` and `auto` materialise the main
    /// checkout's `.trans/cache` byte-for-byte into the new worktree.
    ///
    /// This is the observable clone-or-copy equivalence on this filesystem:
    /// `auto` attempts a CoW clone (`clonefile` on macOS, `FICLONE` on Linux)
    /// and falls back to a full recursive copy where the filesystem cannot
    /// clone, and both policies must land the same tree. The CoW-unsupported
    /// *classification* is unit-tested (`src/project_cmd/tests.rs`),
    /// so no non-CoW filesystem is fabricated here.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/cache tree); run via cargo test-e2e"]
    fn project_start_cache_copy_policies_materialise_the_same_cache() {
        for (tag, policy) in [("start-cache-copy", "copy"), ("start-cache-auto", "auto")] {
            let repo = Repo::new(tag);
            repo.write(
                "code/seed.scan.jsonl",
                &testutil::code_payload(MOD, FILE, &["Store"]),
            );
            repo.commit_all("seed code");
            start_scan(&repo.root).unwrap();
            seed_main_cache(&repo.apg_root());
            assert!(
                git::is_fresh(&repo.apg_root()),
                "{policy}: the gitignored cache tree must not make the main scan stale"
            );

            let main_cache = repo.apg_root().join(specs::TRANS).join("cache");
            let main_contents = tree_contents(&main_cache);

            let wt = project_start_at_with(&repo.apg_root(), "demo", Some(policy)).unwrap();
            let wt_cache = wt.join(specs::LAYOUT).join(specs::TRANS).join("cache");
            assert!(
                wt_cache.is_dir(),
                "{policy}: the worktree cache must be materialised at {}",
                wt_cache.display()
            );
            assert_eq!(
                tree_contents(&wt_cache),
                main_contents,
                "{policy}: the worktree cache must be byte-identical to main's"
            );

            // The `.trans` seed copy skips the top-level `cache`, so the
            // destination carries exactly one cache subtree — the materialised
            // one — not a second copy under a nested path.
            assert_eq!(
                count_dirs_named(&wt.join(specs::LAYOUT).join(specs::TRANS), "cache"),
                1,
                "{policy}: the seed copy must not duplicate main's cache subtree"
            );

            testutil::remove(&repo);
        }
    }

    /// The `skip` policy creates no cache subtree in
    /// the new worktree (and leaves main's cache in place).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/cache tree); run via cargo test-e2e"]
    fn project_start_cache_copy_skip_leaves_no_cache_subtree() {
        let repo = Repo::new("start-cache-skip");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        start_scan(&repo.root).unwrap();
        seed_main_cache(&repo.apg_root());
        let main_cache = repo.apg_root().join(specs::TRANS).join("cache");
        assert!(main_cache.is_dir(), "the fixture must seed main's cache");

        let wt = project_start_at_with(&repo.apg_root(), "demo", Some("skip")).unwrap();
        let wt_cache = wt.join(specs::LAYOUT).join(specs::TRANS).join("cache");
        assert!(
            !wt_cache.exists(),
            "skip must create no cache subtree at {}",
            wt_cache.display()
        );
        assert!(
            main_cache.is_dir(),
            "skip must leave main's cache untouched"
        );

        testutil::remove(&repo);
    }

    /// A clone or copy failure leaves no partial
    /// `cache/` behind and the error names the destination path and the OS
    /// error. A regular FILE as the destination's parent makes
    /// `create_dir_all(parent)` fail deterministically with a real OS error on
    /// every platform and uid — no chmod and no root caveat.
    #[test]
    #[ignore = "e2e tier: real I/O (real directories/files); run via cargo test-e2e"]
    fn materialise_failure_leaves_no_partial_cache_and_names_the_os_error() {
        let base = std::env::temp_dir().join(format!("apg-cache-copy-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        std::fs::create_dir_all(src.join("go").join("shard-d")).unwrap();
        std::fs::write(src.join("go").join("shard-d").join("marker"), b"bytes").unwrap();
        let blocker = base.join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let dst = blocker.join("cache");

        for policy in [CacheCopyPolicy::Copy, CacheCopyPolicy::Clone] {
            let err = cache_copy::materialise(&src, &dst, policy).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains(&dst.display().to_string()),
                "{policy:?}: the error must name the destination {}: {msg}",
                dst.display()
            );
            assert!(
                msg.contains("(os error "),
                "{policy:?}: the error must carry the OS error: {msg}"
            );
            assert!(
                !dst.exists(),
                "{policy:?}: no partial cache may remain at {}",
                dst.display()
            );
            // The temp sibling is `.<dst name>.tmp-<pid>` beside `dst`; the
            // blocker file cannot host it, and nothing may be left in `base`.
            assert!(
                !blocker
                    .join(format!(".cache.tmp-{}", std::process::id()))
                    .exists(),
                "{policy:?}: a temp sibling must not survive"
            );
            let leftovers: Vec<_> = std::fs::read_dir(&base)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .filter(|name| name.to_string_lossy().starts_with(".cache.tmp-"))
                .collect();
            assert!(
                leftovers.is_empty(),
                "{policy:?}: temp cache leftovers survived: {leftovers:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `project start` takes the spec lock BEFORE it
    /// judges freshness, so it waits out a running `--force` scan instead of
    /// reading a half-written scan as stale.
    ///
    /// Deterministic inverse hold: a committed-but-unscanned source change
    /// makes main genuinely stale; this process holds the cross-process
    /// `specs.lock` flock (the one a running scan holds for its whole rebuild)
    /// while a separate `apg project start` child is spawned. A start that
    /// judged freshness first would exit immediately with the stale refusal;
    /// blocking on the flock is what proves the lock precedes the gate. Once
    /// released, the child judges the same still-stale graph and refuses
    /// unchanged — the fail-closed predicate is not weakened.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/spec flock); run via cargo test-e2e"]
    fn project_start_waits_on_the_spec_lock_before_the_freshness_gate() {
        let repo = Repo::new("start-lock-before-freshness");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        start_scan(&repo.root).unwrap();
        repo.write(
            "code/more.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Later"]),
        );
        repo.commit_all("later change");
        assert!(
            !git::is_fresh(&repo.apg_root()),
            "the recorded scan must now be stale for HEAD"
        );

        let hold = artifacts::acquire_spec_lock(&repo.apg_root()).unwrap();
        let started = std::time::Instant::now();
        let mut child = testutil::ApgCommand::new(&["project", "start", "demo"])
            .cwd(&repo.root)
            .spawn();
        let mut exited_while_held = false;
        loop {
            if child.try_wait().unwrap().is_some() {
                exited_while_held = true;
                break;
            }
            if started.elapsed() >= std::time::Duration::from_secs(1) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let held_for = started.elapsed();
        drop(hold);
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !exited_while_held,
            "the start must block on the held spec lock, not exit while it is held \
             (observed after {held_for:?}): {stderr}"
        );
        assert!(
            !out.status.success(),
            "a genuinely stale main must still refuse after the lock is released: {stderr}"
        );
        assert!(
            stderr.contains("stale or missing"),
            "the released start must carry the unchanged stale refusal: {stderr}"
        );
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo
                .find_branch("demo", git2::BranchType::Local)
                .is_err(),
            "no project branch may be created"
        );
        assert!(
            main_repo.find_worktree("demo").is_err(),
            "no project worktree may be created"
        );
        assert!(!repo.project_worktree_dir("demo").exists());

        testutil::remove(&repo);
    }

    /// `apg project start` seeds the new worktree's
    /// per-worktree fact-store rows (refs/manifest, scan record, deps,
    /// signatures, overloads) from the main checkout's. A cold main scan, then
    /// start, then a one-file commit in the worktree, must make the worktree's
    /// FIRST scan a one-file delta over the copied database — `[scan]
    /// incremental:` and a `[load] splice: … full load skipped` — instead of
    /// the cold `no recorded scan/manifest — full scan` the absent per-worktree
    /// rows produce. Fails without the start-time seeding.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/spawned apg/db.lbug); run via cargo test-e2e"]
    fn project_start_seeds_fact_rows_so_the_worktree_first_scan_is_incremental() {
        let (base, repo_dir, home) = warm_scratch("seed-rows");

        // (1) Cold full scan of main: records main's refs/manifest, scan record
        // and deps/signatures/overloads rows — and lands the `db.lbug` the
        // worktree's start copies.
        let main_scan = warm_run(&repo_dir, &home, &["scan", "."]);
        let main_err = String::from_utf8_lossy(&main_scan.stderr);
        assert!(main_scan.status.success(), "main scan: {main_err}");
        assert!(
            !main_err.contains("[scan] incremental:"),
            "the main checkout's cold scan must be a full scan: {main_err}"
        );

        // (2) Project start: branch + worktree + the copied `.trans` scan, plus
        // the seeded per-worktree store rows.
        let start = warm_run(&repo_dir, &home, &["project", "start", "demo"]);
        assert!(
            start.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        let wt = repo_dir.join(specs::LAYOUT).join(".worktrees").join("demo");
        let wt_trans = wt.join(specs::LAYOUT).join(specs::TRANS);
        assert!(wt.is_dir(), "the worktree must exist at {}", wt.display());
        assert!(
            wt_trans.join("db.lbug").exists(),
            "the branch db.lbug must be seeded from main's scan"
        );

        // (3) One tracked source file changes and is committed in the worktree:
        // HEAD advances by exactly one file relative to the seeded manifest.
        std::fs::write(
            wt.join("c/c.go"),
            "package c\n\nimport \"scratch/b\"\n\nfunc Bar() int { return b.Foo() + 1 }\n",
        )
        .unwrap();
        warm_commit_all(&wt, "edit one file");

        // (4) The worktree's first scan must be the delta against the SEEDED
        // rows — one target file, spliced onto the copied database (no full
        // load) — proving the per-worktree manifest/scan/deps rows were seeded,
        // not re-derived from a cold full scan.
        let scan = warm_run(&wt, &home, &["scan", "."]);
        let stderr = String::from_utf8_lossy(&scan.stderr);
        assert!(scan.status.success(), "worktree scan: {stderr}");
        assert!(
            stderr.contains("[scan] incremental: 1 target file(s),"),
            "the worktree's first scan must be a one-file delta: {stderr}"
        );
        assert!(
            stderr.contains("[load] splice:") && stderr.contains("full load skipped"),
            "the delta must splice onto the seeded database instead of a full load: {stderr}"
        );
        assert!(
            !stderr.contains("no recorded scan/manifest — full scan"),
            "the worktree's per-worktree store rows were not seeded — the scan fell back to a cold full scan: {stderr}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    // ------------------------------------------------------------------
    // project-registry (e2e): the main checkout's `apg/.trans/projects.db`
    // maps a project name to its worktree/branch/owner. `apg init` seeds the
    // built-in `main` row, `project start` records the caller's session as
    // owner, merge/delete remove the row, and resolve/reconstruct read and
    // rebuild the index from the worktree list.
    // ------------------------------------------------------------------

    /// `apg init` writes exactly one `main` row — the canonical main root, the
    /// checkout's branch, no owner and a creation time — and a second init keeps
    /// that one row with its original creation time.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/registry); run via cargo test-e2e"]
    fn registry_init_registers_one_main_row() {
        let (base, repo_dir, home) = warm_scratch("registry-init");
        let reg_path = registry::registry_path(&repo_dir.canonicalize().unwrap());
        assert!(
            !reg_path.exists(),
            "a fresh checkout carries no registry: {}",
            reg_path.display()
        );

        let first = warm_run(&repo_dir, &home, &["init", "."]);
        assert!(
            first.status.success(),
            "init: {}",
            String::from_utf8_lossy(&first.stderr)
        );

        let created_at = {
            let reg = registry::Registry::open(&reg_path).unwrap();
            let rows = reg.entries().unwrap();
            assert_eq!(rows.len(), 1, "init writes exactly one row: {rows:?}");
            let main = &rows[0];
            assert_eq!(main.name, "main");
            assert_eq!(
                main.worktree,
                repo_dir.canonicalize().unwrap(),
                "the main row's worktree is the canonical main root"
            );
            assert_eq!(main.branch.as_deref(), Some("main"));
            assert_eq!(main.owner, None, "main has no owning session");
            assert!(main.created_at > 0, "the row carries a creation time");
            main.created_at
        };

        // A second init keeps the one `main` row and its original creation time.
        let second = warm_run(&repo_dir, &home, &["init", "."]);
        assert!(
            second.status.success(),
            "second init: {}",
            String::from_utf8_lossy(&second.stderr)
        );
        let reg = registry::Registry::open(&reg_path).unwrap();
        let rows = reg.entries().unwrap();
        assert_eq!(rows.len(), 1, "init stays at one `main` row: {rows:?}");
        assert_eq!(rows[0].name, "main");
        assert_eq!(
            rows[0].created_at, created_at,
            "re-init keeps the `main` row's original creation time"
        );
        drop(reg);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `apg project start <name>` records the calling `APG_CALLER_SESSION` as
    /// the row's owner, beside the branch and the project worktree.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/worktree/registry); run via cargo test-e2e"]
    fn registry_start_records_the_caller_session_as_owner() {
        let repo = Repo::new("registry-owner");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        start_scan(&repo.root).unwrap();

        let out = testutil::ApgCommand::new(&["project", "start", "owned"])
            .cwd(&repo.root)
            .env("APG_CALLER_SESSION", "session-xyz")
            .output();
        assert!(
            out.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
        let row = reg
            .get("owned")
            .unwrap()
            .expect("start must register the project");
        assert_eq!(row.owner.as_deref(), Some("session-xyz"));
        assert_eq!(row.branch.as_deref(), Some("owned"));
        assert_eq!(
            row.worktree,
            repo.project_worktree_dir("owned").canonicalize().unwrap()
        );
        drop(reg);
        testutil::remove(&repo);
    }

    /// A name that already has a registry row is refused by the registry path
    /// (its branch and worktree do not exist), naming the project, the registry
    /// path and the row's worktree — and no worktree or branch is created.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/registry); run via cargo test-e2e"]
    fn registry_start_refuses_an_existing_registry_row() {
        let repo = Repo::new("registry-dup-start");
        let reg_path = registry_path_of(&repo);
        let ghost_wt = repo.root.join("phantom-worktree");
        {
            let reg = registry::Registry::open(&reg_path).unwrap();
            let mut row = registry::RegistryEntry::new("ghost", &ghost_wt);
            row.branch = Some("ghost".to_string());
            reg.put(&row).unwrap();
        }

        let out = testutil::ApgCommand::new(&["project", "start", "ghost"])
            .cwd(&repo.root)
            .output();
        assert!(
            !out.status.success(),
            "a registered name must refuse a second start"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("ghost"), "{stderr}");
        assert!(
            stderr.contains(&reg_path.display().to_string()),
            "the refusal must name the registry path: {stderr}"
        );
        assert!(
            stderr.contains(&ghost_wt.display().to_string()),
            "the refusal must name the row's worktree: {stderr}"
        );

        // The refusal is before any git side effect.
        assert!(!repo.project_worktree_dir("ghost").exists());
        let main_repo = git2_repo_test(&repo);
        assert!(
            main_repo
                .find_branch("ghost", git2::BranchType::Local)
                .is_err(),
            "a refused start must create no branch"
        );
        assert!(
            main_repo.find_worktree("ghost").is_err(),
            "a refused start must create no worktree"
        );
        testutil::remove(&repo);
    }

    /// One worktree belongs to exactly one project: `Registry::put` refuses a
    /// second name claiming an already-registered worktree, naming both names,
    /// and leaves the first row intact.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/registry); run via cargo test-e2e"]
    fn registry_put_refuses_a_worktree_registered_to_another_name() {
        let repo = Repo::new("registry-one-worktree");
        let shared = repo.root.join("shared-worktree");
        let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
        let first = registry::RegistryEntry::new("alpha", &shared);
        reg.put(&first).unwrap();

        let err = reg
            .put(&registry::RegistryEntry::new("beta", &shared))
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("alpha"),
            "the refusal must name the holder: {msg}"
        );
        assert!(
            msg.contains("beta"),
            "the refusal must name the claimant: {msg}"
        );
        assert!(
            msg.contains(&shared.display().to_string()),
            "the refusal must name the worktree: {msg}"
        );

        // The first row survives; the refused name was never written.
        assert_eq!(reg.get("alpha").unwrap().as_ref(), Some(&first));
        assert!(reg.get("beta").unwrap().is_none());
        assert_eq!(reg.entries().unwrap().len(), 1);
        drop(reg);
        testutil::remove(&repo);
    }

    /// A damaged *sibling* row does not block `apg project start`: `Registry::put`
    /// treats a row it cannot decode under another name as absent, so `beta`
    /// registers with a decodable row naming its worktree and branch while the
    /// undecodable `alpha` bytes stay exactly as planted.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/worktree/registry); run via cargo test-e2e"]
    fn registry_start_ignores_an_undecodable_sibling_row() {
        use redb::{ReadableDatabase, ReadableTable};

        let repo = Repo::new("registry-damaged-sibling");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        start_scan(&repo.root).unwrap();

        let reg_path = registry_path_of(&repo);
        let planted: &[u8] = b"\xa5\xa5\xa5 not a postcard row";
        // Create the store, then plant bytes that are not a postcard-encoded
        // `RegistryEntry` under `alpha` — the sibling a `beta` write must
        // tolerate rather than refuse.
        drop(registry::Registry::open(&reg_path).unwrap());
        {
            let db = redb::Database::open(&reg_path).unwrap();
            let txn = db.begin_write().unwrap();
            {
                let mut table = txn
                    .open_table(redb::TableDefinition::<&str, &[u8]>::new("projects"))
                    .unwrap();
                table.insert("alpha", planted).unwrap();
            }
            txn.commit().unwrap();
        }
        // The plant is real: the bytes are not a postcard-encoded row, so only
        // the write path's tolerant sibling lookup can let `beta` through.
        assert!(
            postcard::from_bytes::<registry::RegistryEntry>(planted).is_err(),
            "the planted bytes must not decode as a registry row"
        );

        let out = testutil::ApgCommand::new(&["project", "start", "beta"])
            .cwd(&repo.root)
            .output();
        assert!(
            out.status.success(),
            "a damaged sibling row must not block start: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        {
            let reg = registry::Registry::open(&reg_path).unwrap();
            let row = reg
                .get("beta")
                .unwrap()
                .expect("start must register the project");
            assert_eq!(row.branch.as_deref(), Some("beta"));
            assert_eq!(
                row.worktree,
                repo.project_worktree_dir("beta").canonicalize().unwrap()
            );
        }

        // The undecodable bytes are untouched — `Registry::get("alpha")` refuses
        // them by design, so read the raw value back out of the store.
        {
            let db = redb::Database::open(&reg_path).unwrap();
            let txn = db.begin_read().unwrap();
            let table = txn
                .open_table(redb::TableDefinition::<&str, &[u8]>::new("projects"))
                .unwrap();
            let raw = table
                .get("alpha")
                .unwrap()
                .expect("alpha bytes must survive");
            assert_eq!(raw.value(), planted, "the undecodable sibling bytes stay");
        }

        testutil::remove(&repo);
    }

    /// A merged project's registry row is removed on the successful merge path,
    /// after the merge and self-cleanup; the built-in `main` row stays.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/merge/registry); run via cargo test-e2e"]
    fn registry_merge_removes_the_project_row() {
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("registry-merge");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(
                MOD,
                FILE,
                &[
                    "Store",
                    "ProjectStart",
                    "MutationGuard",
                    "LayersSerializer",
                    "PlanBridge",
                    "InitVersionGate",
                ],
            ),
        );
        repo.commit_all("seed code");
        start_scan_locked(&repo.root).unwrap();

        // The built-in `main` row must survive the project's removal.
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            reg.put(&registry::RegistryEntry::new(
                "main",
                repo.root.canonicalize().unwrap(),
            ))
            .unwrap();
        }

        let wt = project_start_at(&repo.apg_root(), "reg-merge").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);
        layers::write_project(&wt_apg, &apg_projects_tier_nodes(), &[]).unwrap();
        let plan_path = wt_apg
            .join(specs::TRANS)
            .join("plans")
            .join("reg-merge.jsonl");
        artifacts::write_jsonl_and_reingest(
            &wt_apg,
            &plan_path,
            "reg-merge",
            &apg_projects_plan_records("reg-merge"),
        )
        .unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "reg-merge").unwrap();

        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            assert!(
                reg.get("reg-merge").unwrap().is_some(),
                "start must register the project before the merge"
            );
        }

        // A stub rebuild reaches the merge success path without a real scan:
        // the assertion is the registry row's removal, not the graph contents.
        let stub_rebuild = |_dir: &Path| -> anyhow::Result<()> { Ok(()) };
        project_merge_at(&repo.apg_root(), "reg-merge", Some(&stub_rebuild)).unwrap();

        let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
        assert!(
            reg.get("reg-merge").unwrap().is_none(),
            "a merged project's registry row must be removed"
        );
        assert!(
            reg.get("main").unwrap().is_some(),
            "the built-in `main` row must stay"
        );
        drop(reg);
        assert_project_gone(&repo, "reg-merge");
        testutil::remove(&repo);
    }

    /// A deleted (abandoned) project's registry row is removed after the
    /// worktree and branch are gone.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/delete/registry); run via cargo test-e2e"]
    fn registry_delete_removes_the_project_row() {
        let repo = Repo::new("registry-delete");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        start_scan(&repo.root).unwrap();

        project_start_at(&repo.apg_root(), "doomed").unwrap();
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            assert!(
                reg.get("doomed").unwrap().is_some(),
                "start must register the project before the delete"
            );
        }

        project_delete_at(&repo.apg_root(), "doomed").unwrap();

        let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
        assert!(
            reg.get("doomed").unwrap().is_none(),
            "a deleted project's registry row must be removed"
        );
        drop(reg);
        assert_project_gone(&repo, "doomed");
        testutil::remove(&repo);
    }

    /// `apg project resolve <name>` prints exactly the registered worktree path;
    /// an unknown name exits non-zero naming the project, the registry and the
    /// registered names (`<none>` on an empty registry).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/registry); run via cargo test-e2e"]
    fn registry_resolve_prints_exactly_the_registered_worktree() {
        let repo = Repo::new("registry-resolve");
        let reg_path = registry_path_of(&repo);
        assert!(!reg_path.exists(), "the fixture starts with no registry");

        // An absent registry reads as empty: `<none>`.
        let empty = testutil::ApgCommand::new(&["project", "resolve", "nope"])
            .cwd(&repo.root)
            .output();
        assert!(
            !empty.status.success(),
            "an unknown name must exit non-zero"
        );
        let stderr = String::from_utf8_lossy(&empty.stderr);
        assert!(stderr.contains("nope"), "{stderr}");
        assert!(
            stderr.contains(&reg_path.display().to_string()),
            "the refusal must name the registry path: {stderr}"
        );
        assert!(
            stderr.contains("<none>"),
            "an empty registry must report `<none>`: {stderr}"
        );

        let wt = repo.root.join("phantom-worktree");
        {
            let reg = registry::Registry::open(&reg_path).unwrap();
            reg.put(&registry::RegistryEntry::new("alpha", &wt))
                .unwrap();
        }

        let found = testutil::ApgCommand::new(&["project", "resolve", "alpha"])
            .cwd(&repo.root)
            .output();
        assert!(
            found.status.success(),
            "resolve alpha: {}",
            String::from_utf8_lossy(&found.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&found.stdout).trim(),
            wt.display().to_string(),
            "resolve must print exactly the registered worktree path"
        );

        // A registered registry lists its names on an unknown lookup.
        let unknown = testutil::ApgCommand::new(&["project", "resolve", "nope"])
            .cwd(&repo.root)
            .output();
        assert!(!unknown.status.success());
        let stderr = String::from_utf8_lossy(&unknown.stderr);
        assert!(
            stderr.contains("alpha"),
            "the refusal must list the registered names: {stderr}"
        );
        testutil::remove(&repo);
    }

    /// Four simultaneous read-only `apg project resolve` calls over one
    /// registered project all resolve: every child succeeds and prints exactly
    /// the registered worktree path, so the registry read class serves
    /// concurrent readers.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/registry); run via cargo test-e2e"]
    fn registry_resolve_serves_four_concurrent_read_only_calls() {
        let repo = Repo::new("registry-resolve-concurrent");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        testutil::scan_checkout(&repo.root).unwrap();

        // The registry holds the canonicalised worktree, so the `/var` →
        // `/private/var` temp symlink cannot split the store from the path
        // `resolve` prints.
        let wt_canon = repo.start_project("shared").canonicalize().unwrap();
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            reg.put(&registry::RegistryEntry::new("shared", &wt_canon))
                .unwrap();
        }

        // Spawn all four before waiting on any: every child is live at the
        // same time, so the reads genuinely overlap rather than run one after
        // another.
        let mut children: Vec<_> = (0..4)
            .map(|_| {
                testutil::ApgCommand::new(&["project", "resolve", "shared"])
                    .cwd(&repo.root)
                    .spawn()
            })
            .collect();

        let expected = wt_canon.display().to_string();
        for (i, child) in children.drain(..).enumerate() {
            let out = child.wait_with_output().unwrap();
            assert!(
                out.status.success(),
                "concurrent resolve #{i} must succeed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                expected,
                "concurrent resolve #{i} must print exactly the registered worktree path"
            );
        }

        testutil::remove(&repo);
    }

    /// `apg project reconstruct` rebuilds the rows from the git worktree list —
    /// the main checkout as `main` plus each live project, both ownerless — and
    /// drops a stale row that no worktree backs.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/reconstruct/registry); run via cargo test-e2e"]
    fn registry_reconstruct_rebuilds_rows_from_the_worktree_list() {
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("registry-reconstruct");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "live").unwrap();
        // A stale row no worktree backs: reconstruct must drop it.
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            reg.put(&registry::RegistryEntry::new(
                "ghost",
                repo.root.join("bogus-worktree"),
            ))
            .unwrap();
        }

        let out = testutil::ApgCommand::new(&["project", "reconstruct"])
            .cwd(&repo.root)
            .output();
        assert!(
            out.status.success(),
            "project reconstruct: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
        let mut rows = reg.entries().unwrap();
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            ["live", "main"],
            "reconstruct rebuilds from the worktree list"
        );
        let main = rows.iter().find(|r| r.name == "main").unwrap();
        assert_eq!(main.worktree, repo.root.canonicalize().unwrap());
        assert_eq!(main.branch.as_deref(), Some("main"));
        assert_eq!(main.owner, None);
        assert!(main.created_at > 0);
        let live = rows.iter().find(|r| r.name == "live").unwrap();
        assert_eq!(live.worktree, wt.canonicalize().unwrap());
        assert_eq!(live.branch.as_deref(), Some("live"));
        assert_eq!(live.owner, None, "a reconstructed project is ownerless");
        assert!(
            reg.get("ghost").unwrap().is_none(),
            "reconstruct must drop a row no worktree backs"
        );
        drop(reg);
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // project-binding (e2e): with `APG_PROJECT` present a read binds to the
    // registered project's worktree. `apg plan render <project> --out -` is the
    // driver — it calls `require_project` before touching any store and needs
    // no `db.lbug`, so every refusal is proven without a database.
    // ------------------------------------------------------------------

    /// A valid row resolves the bound read to its own worktree: with
    /// `APG_PROJECT=alpha` and the caller on the main checkout, `plan render`
    /// reads the registered worktree's plan store (its title), never main's.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/process); run via cargo test-e2e"]
    fn project_binding_valid_row_resolves_to_its_worktree() {
        let repo = Repo::new("bind-valid");
        let wt = repo.start_project("alpha");

        // Distinct titles prove which store the bound read touched.
        specs::write_jsonl(
            &specs::plan_jsonl_path(&repo.apg_root(), "alpha"),
            &plan_with_title("alpha", "Main alpha plan"),
        )
        .unwrap();
        specs::write_jsonl(
            &specs::plan_jsonl_path(&repo.project_apg_root("alpha"), "alpha"),
            &plan_with_title("alpha", "Worktree alpha plan"),
        )
        .unwrap();

        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", wt.canonicalize().unwrap());
            row.branch = Some("alpha".to_string());
            row.owner = Some("session-owner".to_string());
            reg.put(&row).unwrap();
        }

        let out = testutil::ApgCommand::new(&["plan", "render", "alpha", "--out", "-"])
            .cwd(&repo.root)
            .env("APG_PROJECT", "alpha")
            .env("APG_CALLER_SESSION", "session-owner")
            .output();
        assert!(
            out.status.success(),
            "a valid bound read must succeed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("# Plan — Worktree alpha plan"),
            "the bound read must render the registered worktree's store: {stdout}"
        );
        assert!(
            !stdout.contains("Main alpha plan"),
            "the bound read must never render main's store: {stdout}"
        );

        testutil::remove(&repo);
    }

    /// A stale row is refused before any store is read: a wrong worktree path
    /// and a wrong branch each refuse naming the project, the worktree and the
    /// branch (the row's, and for the branch case the actual checkout).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/process); run via cargo test-e2e"]
    fn project_binding_mismatched_worktree_and_branch_refuse() {
        let repo = Repo::new("bind-mismatch");
        let wt = repo.start_project("alpha");
        let wt_canon = wt.canonicalize().unwrap();
        let reg_path = registry_path_of(&repo);
        let render = || {
            testutil::ApgCommand::new(&["plan", "render", "alpha", "--out", "-"])
                .cwd(&repo.root)
                .env("APG_PROJECT", "alpha")
                .output()
        };

        // (a) The row's worktree is not the live linked worktree of that name.
        let bogus_wt = repo.root.join("not-a-worktree");
        {
            let reg = registry::Registry::open(&reg_path).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", &bogus_wt);
            row.branch = Some("alpha".to_string());
            row.owner = Some("session-owner".to_string());
            reg.put(&row).unwrap();
        }
        let out = render();
        assert!(!out.status.success(), "a mismatched worktree must refuse");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("alpha"), "{stderr}");
        assert!(
            stderr.contains(&bogus_wt.display().to_string()),
            "the refusal must name the row's worktree: {stderr}"
        );
        assert!(
            stderr.contains("branch `alpha`"),
            "the refusal must name the row's branch: {stderr}"
        );

        // (b) The row's branch differs from the linked worktree's checkout.
        {
            let reg = registry::Registry::open(&reg_path).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", &wt_canon);
            row.branch = Some("wrong-branch".to_string());
            row.owner = Some("session-owner".to_string());
            reg.put(&row).unwrap();
        }
        let out = render();
        assert!(!out.status.success(), "a mismatched branch must refuse");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("alpha"), "{stderr}");
        assert!(
            stderr.contains(&wt_canon.display().to_string()),
            "the refusal must name the worktree: {stderr}"
        );
        assert!(
            stderr.contains("wrong-branch"),
            "the refusal must name the row's recorded branch: {stderr}"
        );
        assert!(
            stderr.contains("checked out"),
            "the refusal must name the actual branch mismatch: {stderr}"
        );

        testutil::remove(&repo);
    }

    /// With the registry file lost a bound read refuses, naming the registry
    /// path, and prints nothing from the main checkout's store — there is no
    /// fallback.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/registry/process); run via cargo test-e2e"]
    fn project_binding_lost_registry_refuses_with_no_fallback_to_main() {
        let repo = Repo::new("bind-lost-registry");
        // Main holds a renderable plan; a fallback would print it.
        specs::write_jsonl(
            &specs::plan_jsonl_path(&repo.apg_root(), "main"),
            &plan_with_title("main", "Main fallback plan"),
        )
        .unwrap();
        let reg_path = registry_path_of(&repo);
        {
            let reg = registry::Registry::open(&reg_path).unwrap();
            reg.put(&registry::RegistryEntry::new(
                "main",
                repo.root.canonicalize().unwrap(),
            ))
            .unwrap();
        }
        std::fs::remove_file(&reg_path).unwrap();
        assert!(!reg_path.exists(), "the registry file must be gone");

        let out = testutil::ApgCommand::new(&["plan", "render", "main", "--out", "-"])
            .cwd(&repo.root)
            .env("APG_PROJECT", "main")
            .output();
        assert!(
            !out.status.success(),
            "a lost registry must refuse a bound read"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&reg_path.display().to_string()),
            "the refusal must name the registry path: {stderr}"
        );
        assert!(stderr.contains("does not exist"), "{stderr}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.trim().is_empty(),
            "a refused bound read must print nothing from main's store: {stdout}"
        );

        testutil::remove(&repo);
    }

    /// A row owned by another session refuses a caller whose session differs
    /// and whose ancestor chain is empty, naming the project and the owner.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/process); run via cargo test-e2e"]
    fn project_binding_unauthorised_session_refuses() {
        let repo = Repo::new("bind-unauthorised");
        let wt = repo.start_project("alpha");
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", wt.canonicalize().unwrap());
            row.branch = Some("alpha".to_string());
            row.owner = Some("other-session".to_string());
            reg.put(&row).unwrap();
        }

        let out = testutil::ApgCommand::new(&["plan", "render", "alpha", "--out", "-"])
            .cwd(&repo.root)
            .env("APG_PROJECT", "alpha")
            .env("APG_CALLER_SESSION", "caller-session")
            .output();
        assert!(
            !out.status.success(),
            "a non-owning session must be refused"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("alpha"), "{stderr}");
        assert!(
            stderr.contains("other-session"),
            "the refusal must name the owner: {stderr}"
        );
        assert!(
            stderr.contains("apg project claim alpha"),
            "the refusal must carry the claim fix line: {stderr}"
        );

        testutil::remove(&repo);
    }

    /// The built-in `main` row (ownerless) stays readable by every session —
    /// including from inside a project worktree — so `APG_PROJECT=main` reads
    /// the main checkout's store from any caller identity.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/process); run via cargo test-e2e"]
    fn project_binding_main_row_readable_from_every_session_and_worktree() {
        let repo = Repo::new("bind-main-readable");
        let wt = repo.start_project("alpha");
        specs::write_jsonl(
            &specs::plan_jsonl_path(&repo.apg_root(), "main"),
            &plan_with_title("main", "Main home plan"),
        )
        .unwrap();
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let mut row = registry::RegistryEntry::new("main", repo.root.canonicalize().unwrap());
            row.branch = Some("main".to_string());
            reg.put(&row).unwrap();
        }

        // Run inside the project worktree (its own `apg/.trans` marker makes
        // walk-up resolve the worktree layout) under two session identities and
        // with no session at all.
        for session in [Some("session-a"), Some("session-b"), None] {
            let mut cmd = testutil::ApgCommand::new(&["plan", "render", "main", "--out", "-"])
                .cwd(&wt)
                .env("APG_PROJECT", "main");
            if let Some(s) = session {
                cmd = cmd.env("APG_CALLER_SESSION", s);
            }
            let out = cmd.output();
            assert!(
                out.status.success(),
                "main must stay readable for session {session:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                stdout.contains("# Plan — Main home plan"),
                "main's store must render from inside the worktree for {session:?}: {stdout}"
            );
        }

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // project-claim (e2e): `apg project claim` replaces the row's single
    // owner. Reconstruct leaves every row ownerless (so any bound use is
    // refused until claimed); a claim reports the previous owner and ends
    // the previous owner's authorisation.
    // ------------------------------------------------------------------

    /// `apg project reconstruct` rebuilds the live project's row ownerless, and
    /// every bound use is refused until it is claimed: the refusal names the
    /// project, the ownerless state, the caller's branch and one claim fix line.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/reconstruct/registry/process); run via cargo test-e2e"]
    fn project_claim_ownerless_reconstructed_project_refuses_every_use_until_claimed() {
        let repo = Repo::new("claim-ownerless");
        let wt = repo.start_project("alpha");

        // Seed an owned row so the reconstruct's owner reset is observable.
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", wt.canonicalize().unwrap());
            row.branch = Some("alpha".to_string());
            row.owner = Some("session-a".to_string());
            reg.put(&row).unwrap();
        }
        let rebuilt = testutil::ApgCommand::new(&["project", "reconstruct"])
            .cwd(&repo.root)
            .output();
        assert!(
            rebuilt.status.success(),
            "project reconstruct: {}",
            String::from_utf8_lossy(&rebuilt.stderr)
        );
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let row = reg
                .get("alpha")
                .unwrap()
                .expect("reconstruct must register the live linked worktree");
            assert_eq!(row.owner, None, "a reconstructed project is ownerless");
            assert_eq!(row.branch.as_deref(), Some("alpha"));
            assert_eq!(row.worktree, wt.canonicalize().unwrap());
        }

        let out = testutil::ApgCommand::new(&["plan", "render", "alpha", "--out", "-"])
            .cwd(&repo.root)
            .env("APG_PROJECT", "alpha")
            .env("APG_CALLER_SESSION", "session-a")
            .output();
        assert!(
            !out.status.success(),
            "an ownerless project must refuse every bound use until it is claimed"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("project `alpha`"), "{stderr}");
        assert!(
            stderr.contains("registered with no owner"),
            "the refusal must name the ownerless state: {stderr}"
        );
        assert!(
            stderr.contains("until it is claimed"),
            "the refusal must say no session may use it until it is claimed: {stderr}"
        );
        assert!(
            stderr.contains("branch `main`"),
            "the refusal must name the caller's branch: {stderr}"
        );
        assert_eq!(
            stderr.matches("apg project claim alpha").count(),
            1,
            "the refusal must carry exactly one claim fix line: {stderr}"
        );

        testutil::remove(&repo);
    }

    /// A claim replaces the single owner: the first claim reports
    /// `previous owner: none`, a second claim reports the first session, and the
    /// row carries exactly the latest owner.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/process); run via cargo test-e2e"]
    fn project_claim_replaces_the_single_owner_and_reports_the_previous_owner() {
        let repo = Repo::new("claim-replaces");
        let wt = repo.start_project("alpha");
        // The row a reconstruct leaves: live worktree, its branch, no owner.
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", wt.canonicalize().unwrap());
            row.branch = Some("alpha".to_string());
            reg.put(&row).unwrap();
        }
        let claim = |session: &str| {
            testutil::ApgCommand::new(&["project", "claim", "alpha"])
                .cwd(&repo.root)
                .env("APG_CALLER_SESSION", session)
                .output()
        };
        let owner_of = || {
            registry::Registry::open(&registry_path_of(&repo))
                .unwrap()
                .get("alpha")
                .unwrap()
                .expect("alpha must stay registered")
                .owner
        };

        let first = claim("session-a");
        assert!(
            first.status.success(),
            "the first claim: {}",
            String::from_utf8_lossy(&first.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&first.stdout).trim(),
            "Project `alpha` claimed by session `session-a` (previous owner: none).",
            "the first claim must report the previous owner as none"
        );
        assert_eq!(owner_of(), Some("session-a".to_string()));

        let second = claim("session-b");
        assert!(
            second.status.success(),
            "the second claim: {}",
            String::from_utf8_lossy(&second.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&second.stdout).trim(),
            "Project `alpha` claimed by session `session-b` (previous owner: session-a).",
            "the second claim must report the session it replaced"
        );
        assert_eq!(
            owner_of(),
            Some("session-b".to_string()),
            "the row must carry exactly the latest owner"
        );

        testutil::remove(&repo);
    }

    /// A claim ends the previous owner's authorisation: after `session-b`
    /// claims, `session-a` is refused naming `session-b` and the claim fix line,
    /// while `session-b` reads the registered worktree's plan store.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/process); run via cargo test-e2e"]
    fn project_claim_ends_the_previous_owners_authorisation() {
        let repo = Repo::new("claim-authorisation");
        let wt = repo.start_project("alpha");
        // Distinct titles prove which store an authorised read touched.
        specs::write_jsonl(
            &specs::plan_jsonl_path(&repo.apg_root(), "alpha"),
            &plan_with_title("alpha", "Main alpha plan"),
        )
        .unwrap();
        specs::write_jsonl(
            &specs::plan_jsonl_path(&repo.project_apg_root("alpha"), "alpha"),
            &plan_with_title("alpha", "Worktree alpha plan"),
        )
        .unwrap();
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", wt.canonicalize().unwrap());
            row.branch = Some("alpha".to_string());
            reg.put(&row).unwrap();
        }
        for session in ["session-a", "session-b"] {
            let out = testutil::ApgCommand::new(&["project", "claim", "alpha"])
                .cwd(&repo.root)
                .env("APG_CALLER_SESSION", session)
                .output();
            assert!(
                out.status.success(),
                "claim by {session}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let render = |session: &str| {
            testutil::ApgCommand::new(&["plan", "render", "alpha", "--out", "-"])
                .cwd(&repo.root)
                .env("APG_PROJECT", "alpha")
                .env("APG_CALLER_SESSION", session)
                .output()
        };

        let refused = render("session-a");
        assert!(
            !refused.status.success(),
            "the previous owner's authorisation must end after the claim"
        );
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains("owned by session `session-b`"),
            "the refusal must name the new owner: {stderr}"
        );
        assert!(
            !stderr.contains("owned by session `session-a`"),
            "the refusal must not name the previous owner: {stderr}"
        );
        assert!(
            stderr.contains("apg project claim alpha"),
            "the refusal must carry the claim fix line: {stderr}"
        );

        let allowed = render("session-b");
        assert!(
            allowed.status.success(),
            "the new owner must be authorised: {}",
            String::from_utf8_lossy(&allowed.stderr)
        );
        let stdout = String::from_utf8_lossy(&allowed.stdout);
        assert!(
            stdout.contains("# Plan — Worktree alpha plan"),
            "the authorised read must render the registered worktree's store: {stdout}"
        );
        assert!(
            !stdout.contains("Main alpha plan"),
            "the authorised read must never render main's store: {stdout}"
        );

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // missing-worktree-database (e2e): a bound read and a durable write
    // target the registered worktree's own `db.lbug`; its absence is that
    // project's refusal, named with the database path and the scan fix, never
    // a fall-through to the main checkout's database.
    // ------------------------------------------------------------------

    /// A bound `apg query` on a worktree with no database refuses, naming the
    /// project, the worktree, the worktree's database path and the `apg scan`
    /// fix line — and prints nothing, though the main checkout's database
    /// exists and would answer the same query.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/spawned apg); run via cargo test-e2e"]
    fn missing_worktree_database_query_refuses_named_without_falling_through() {
        let (repo, wt_canon, wt_db) = missing_worktree_db_fixture("missing-db-query");

        let out = testutil::ApgCommand::new(&["query", "MATCH (n:Scan) RETURN n.git_sha"])
            .cwd(&repo.root)
            .env("APG_PROJECT", "alpha")
            .env("APG_CALLER_SESSION", "session-a")
            .output();
        assert!(
            !out.status.success(),
            "a bound read on a worktree with no database must refuse"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("project `alpha`"), "{stderr}");
        assert!(
            stderr.contains(&wt_canon.display().to_string()),
            "the refusal must name the worktree: {stderr}"
        );
        assert!(
            stderr.contains(&wt_db.display().to_string()),
            "the refusal must name the worktree's database path: {stderr}"
        );
        assert!(
            stderr.contains(&format!(
                "Fix: run `apg scan` inside `{}`",
                wt_canon.display()
            )),
            "the refusal must carry the scan fix line: {stderr}"
        );
        // Main's database exists and answers this query; an empty stdout proves
        // the read never fell through to it.
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.trim().is_empty(),
            "a refused bound read must not answer from main's database: {stdout}"
        );

        testutil::remove(&repo);
    }

    /// A bound durable write on the same missing worktree database refuses
    /// immediately, naming the worktree's missing `db.lbug` and the `apg scan`
    /// fix line, and creates no database (it never falls through to the main
    /// checkout's, and there is no session to start).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/spawned apg); run via cargo test-e2e"]
    fn missing_worktree_database_write_refuses_named_without_creating_one() {
        let (repo, wt_canon, wt_db) = missing_worktree_db_fixture("missing-db-write");

        // A per-invocation write opens read-only, then upgrades under the
        // blocking lock and opens the database write-capable; the missing
        // database is refused before any node file is written or committed.
        let out = testutil::ApgCommand::new(&[
            "node",
            "add",
            "requirements",
            "requirement",
            "timer",
            "--body",
            "A workitem can be started",
        ])
        .cwd(&wt_canon)
        .env("APG_PROJECT", "alpha")
        .env("APG_CALLER_SESSION", "session-a")
        .output();
        assert!(
            !out.status.success(),
            "a durable write on a worktree with no database must refuse"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&wt_db.display().to_string()),
            "the refusal must name the missing database: {stderr}"
        );
        assert!(
            stderr.contains("run `apg scan` first"),
            "the refusal must carry the scan fix line: {stderr}"
        );
        assert!(
            !wt_db.exists(),
            "a refused write must create no database: {}",
            wt_db.display()
        );
        let wt_apg = wt_canon.join(specs::LAYOUT);
        assert!(
            !layers::node_file_path(&wt_apg, layers::Layer::Requirements, "requirement", "timer")
                .exists(),
            "a refused write must land no node file"
        );

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // project-context refusals (e2e): every guarded mutation on the default
    // branch, and every bound mutation/read refused by the registry binding,
    // names the caller's current branch plus exactly one fix line.
    // ------------------------------------------------------------------

    /// A guarded plan mutation on the default branch refuses naming `main` and
    /// one `apg project start` fix line (`require_project_context`'s
    /// default-branch arm).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg); run via cargo test-e2e"]
    fn project_context_refusal_plan_add_on_default_branch_names_main_and_start() {
        let repo = Repo::new("refusal-plan-add-main");
        let out =
            testutil::ApgCommand::new(&["plan", "add", "demo", "--title", "T", "--strategy", "S"])
                .cwd(&repo.root)
                .output();
        assert!(
            !out.status.success(),
            "a plan mutation on the default branch must refuse"
        );
        assert_refusal_contract(
            &String::from_utf8_lossy(&out.stderr),
            "main",
            "apg project start",
        );
        testutil::remove(&repo);
    }

    /// A guarded review mutation on the default branch refuses on the same
    /// context arm, before any argument or store resolution (`apg review add`
    /// carries no target here).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg); run via cargo test-e2e"]
    fn project_context_refusal_review_add_on_default_branch_names_main_and_start() {
        let repo = Repo::new("refusal-review-add-main");
        let out = testutil::ApgCommand::new(&["review", "add"])
            .cwd(&repo.root)
            .output();
        assert!(
            !out.status.success(),
            "a review mutation on the default branch must refuse"
        );
        assert_refusal_contract(
            &String::from_utf8_lossy(&out.stderr),
            "main",
            "apg project start",
        );
        testutil::remove(&repo);
    }

    /// A guarded node mutation on the default branch refuses on the same
    /// context arm, before the per-invocation session opens.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg); run via cargo test-e2e"]
    fn project_context_refusal_node_add_on_default_branch_names_main_and_start() {
        let repo = Repo::new("refusal-node-add-main");
        let out = testutil::ApgCommand::new(&[
            "node",
            "add",
            "requirements",
            "requirement",
            "x",
            "--body",
            "y",
        ])
        .cwd(&repo.root)
        .output();
        assert!(
            !out.status.success(),
            "a node mutation on the default branch must refuse"
        );
        assert_refusal_contract(
            &String::from_utf8_lossy(&out.stderr),
            "main",
            "apg project start",
        );
        testutil::remove(&repo);
    }

    /// A bound mutation whose caller stands on `main` rather than in the
    /// registered row's worktree refuses naming the caller's branch, the row's
    /// worktree and branch, and exactly one `apg project start alpha`.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/spawned apg); run via cargo test-e2e"]
    fn project_context_refusal_bound_mutation_outside_the_worktree_names_main_and_start() {
        let repo = Repo::new("refusal-bound-mutation-main");
        let wt = repo.start_project("alpha");
        let wt_canon = wt.canonicalize().unwrap();
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", &wt_canon);
            row.branch = Some("alpha".to_string());
            row.owner = Some("session-a".to_string());
            reg.put(&row).unwrap();
        }

        let out =
            testutil::ApgCommand::new(&["plan", "add", "alpha", "--title", "T", "--strategy", "S"])
                .cwd(&repo.root)
                .env("APG_PROJECT", "alpha")
                .env("APG_CALLER_SESSION", "session-a")
                .output();
        assert!(
            !out.status.success(),
            "a bound mutation from outside the row's worktree must refuse"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_refusal_contract(&stderr, "main", "apg project start alpha");
        assert!(
            stderr.contains(&wt_canon.display().to_string()),
            "the refusal must name the row's worktree: {stderr}"
        );
        assert!(
            stderr.contains("branch `alpha`"),
            "the refusal must name the row's branch: {stderr}"
        );

        testutil::remove(&repo);
    }

    /// A bound read of an ownerless row refuses naming the caller's branch and
    /// exactly one `apg project claim alpha` (`require_owner`'s ownerless arm).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/spawned apg); run via cargo test-e2e"]
    fn project_context_refusal_bound_read_ownerless_names_main_and_claim() {
        let repo = Repo::new("refusal-bound-ownerless");
        let wt = repo.start_project("alpha");
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", wt.canonicalize().unwrap());
            row.branch = Some("alpha".to_string());
            reg.put(&row).unwrap();
        }

        let out = testutil::ApgCommand::new(&["plan", "render", "alpha", "--out", "-"])
            .cwd(&repo.root)
            .env("APG_PROJECT", "alpha")
            .output();
        assert!(
            !out.status.success(),
            "a bound read of an ownerless row must refuse"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_refusal_contract(&stderr, "main", "apg project claim alpha");
        assert!(
            stderr.contains("no owner"),
            "the refusal must name the ownerless state: {stderr}"
        );

        testutil::remove(&repo);
    }

    /// A bound read of a row owned by another session refuses naming the
    /// caller's branch, the owner, and exactly one `apg project claim alpha`.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/spawned apg); run via cargo test-e2e"]
    fn project_context_refusal_bound_read_other_owner_names_main_and_claim() {
        let repo = Repo::new("refusal-bound-other-owner");
        let wt = repo.start_project("alpha");
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", wt.canonicalize().unwrap());
            row.branch = Some("alpha".to_string());
            row.owner = Some("other-session".to_string());
            reg.put(&row).unwrap();
        }

        let out = testutil::ApgCommand::new(&["plan", "render", "alpha", "--out", "-"])
            .cwd(&repo.root)
            .env("APG_PROJECT", "alpha")
            .env("APG_CALLER_SESSION", "session-a")
            .output();
        assert!(
            !out.status.success(),
            "a bound read owned by another session must refuse"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_refusal_contract(&stderr, "main", "apg project claim alpha");
        assert!(
            stderr.contains("other-session"),
            "the refusal must name the owner: {stderr}"
        );

        testutil::remove(&repo);
    }

    /// The detached/unborn-HEAD refusal is the one project-context family with
    /// no branch clause — a checkout with no branch cannot name the caller's
    /// current branch — so it asserts the fix contract alone.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg); run via cargo test-e2e"]
    fn project_context_refusal_unborn_head_has_one_fix_and_no_branch_clause() {
        let root = std::env::temp_dir().join(format!("apg-refusal-unborn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut opts = git2::RepositoryInitOptions::new();
        opts.initial_head("refs/heads/main");
        git2::Repository::init_opts(&root, &opts).unwrap();
        std::fs::create_dir_all(root.join(specs::LAYOUT).join(specs::TRANS)).unwrap();

        let out =
            testutil::ApgCommand::new(&["plan", "add", "demo", "--title", "T", "--strategy", "S"])
                .cwd(&root)
                .output();
        assert!(
            !out.status.success(),
            "a mutation on an unborn HEAD must refuse"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("detached or unborn HEAD"), "{stderr}");
        assert!(stderr.contains("no project context"), "{stderr}");
        assert_eq!(
            stderr.matches("Fix:").count(),
            1,
            "exactly one fix line expected: {stderr}"
        );
        assert_eq!(
            stderr.matches("apg project start").count(),
            1,
            "exactly one `apg project start` expected: {stderr}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
