//! Deserialization of the unified scanner JSONL schema (SPEC §2).
//!
//! One JSON object per line; the `type` field discriminates the record. Node
//! records carry scanner-local opaque `id`s (for `struct`/`function`) or a
//! verbatim `fqn` (`module`/`unresolved`). Edge records reference endpoints by
//! `id` (project node) or `fqn` (unresolved target).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::layers::NodeProperties;

/// The FQN of the DB's `Scan` node (the git state of the scan that built the
/// live DB). One per database — every scan replaces it.
pub const SCAN_HEAD: &str = "scan/HEAD";

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Record {
    /// `{"type":"module","fqn":"github.com/foundry/flow"}`
    Module {
        fqn: String,
    },

    /// `{"type":"struct","id":"n12","parent":"...","name":"Error","path":"/abs/error.go","start":12,"end":300,"start_line":12,"end_line":45}`
    Struct {
        id: String,
        parent: String,
        name: String,
        path: String,
        start: u32,
        end: u32,
        start_line: u32,
        end_line: u32,
        /// Optional per-node metadata (string → string). Only the structural
        /// `json` stream emits it today (`pointer`, `type`, `value`, `items`,
        /// `truncated`); every other frontend omits it, so it defaults empty.
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        properties: std::collections::BTreeMap<String, String>,
    },

    /// `{"type":"function","id":"n13","parent":"...","name":"ComputeContentHash","params":["[]byte","int"],"file":"/abs/store.go","path":"/abs/store.go","start":1,"end":99,"start_line":34,"end_line":99}`
    Function {
        id: String,
        parent: String,
        name: String,
        #[serde(default)]
        params: Vec<String>,
        #[serde(default)]
        file: String,
        path: String,
        start: u32,
        end: u32,
        start_line: u32,
        end_line: u32,
    },

    /// `{"type":"file","path":"/abs/store.go","parent":"github.com/foundry/flow","start_line":1,"end_line":142}`
    File {
        path: String,
        #[serde(default)]
        parent: String,
        start_line: u32,
        end_line: u32,
    },

    /// Parse-only `agent` stream record, emitted by `agentfrontend` per
    /// `.opencode/agents/` definition:
    /// `{"type":"agent","name":"go-frontend-implementer","path":".opencode/agents/go-frontend-implementer.md","start_line":1,"end_line":274}`.
    /// `name` is the extension-stripped file stem; the agent's FQN is rendered
    /// ingestor-side from it. The ingestor's admission is deferred.
    Agent {
        name: String,
        path: String,
        start_line: u32,
        end_line: u32,
    },

    /// `{"type":"unresolved","fqn":"fmt.Errorf","category":"stdlib"}`
    Unresolved {
        fqn: String,
        #[serde(default)]
        category: Option<String>,
    },

    /// Pipeline-internal control record, emitted by `apg scan` (never by a
    /// scanner) between frontend streams when a scan covers multiple
    /// languages: `{"type":"lang_switch","language":"go"}`. The ingestor uses
    /// the current language for code_type classification and FQN rendering
    /// (e.g. Go `init`), so a merged multi-language stream classifies and
    /// renders each record under its own frontend's language.
    LangSwitch {
        language: String,
    },

    /// Pipeline-internal control record, emitted by `apg scan` at the front of
    /// the merged stream:
    /// `{"type":"scan_meta","git_sha":"...","git_clean":true,"scanned_at":"..."}`.
    /// Carries the git state the scan ran under — HEAD sha plus whether
    /// `git status --porcelain` was empty — so a later mutation gate can tell
    /// whether the live DB matches the tree. The git fields are absent when the
    /// scanned dir is not a git repo. The ingestor records it as the DB's
    /// `Scan` row (fqn [`SCAN_HEAD`]).
    ///
    /// `content_key` is the **content-identity** half of that state (win A):
    /// a digest over the working tree + index + untracked file *content*, never
    /// mtime. It is absent on a pre-hardening record, in which case freshness
    /// cannot be verified (the fast-path/gate treats the DB as stale).
    ScanMeta {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        git_sha: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        git_clean: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_key: Option<String>,
        /// The resolved `--module` selection the scan ran with, canonicalised:
        /// deduplicated, sorted absolute subtree roots joined by `\n` — empty
        /// for a whole-tree scan. Recorded beside the git state so a later scan
        /// can tell whether the selection the frontends received still matches.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        modules: String,
        scanned_at: String,
    },

    Contains {
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },
    Calls {
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },
    Uses {
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },

    UnresolvedCall {
        from: String,
        to: String,
        #[serde(default)]
        target_type: String,
    },
    UnresolvedUse {
        from: String,
        to: String,
    },

    // --- Spec/plan graph records (SPEC R1/R20; canonical FQNs, no ids) ---
    /// `{"type":"requirement","fqn":"<project>/spec.<id>","id":"R1","title":"...","body":"...","feature":"..."}`
    Requirement {
        fqn: String,
        id: String,
        title: String,
        #[serde(default)]
        body: String,
        #[serde(default)]
        feature: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },

    /// `{"type":"planned_node","fqn":"github.com/x/y.Store","kind":"struct","name":"Store","parent":"github.com/x/y"}`
    /// A plan-writer-authored tier-4 addition (GraphModel-SPEC.md): an
    /// Implementation node (module/file/struct/function) marked
    /// `status: planned` at the FQN where the code will land. The scanner never
    /// emits planned nodes; a scan that finds real code at a planned FQN
    /// **replaces** the planned node and re-points its incident edges (the
    /// scanner-replace, PlanExecution-SPEC.md). `name` is the simple name,
    /// `parent` the containing node FQN (both optional — the FQN is the
    /// identity).
    PlannedNode {
        fqn: String,
        kind: String,
        #[serde(default)]
        name: String,
        #[serde(default)]
        parent: String,
    },

    // --- Tier-1/2/3 graph-native spec nodes (GraphModel-SPEC.md) ---
    // The 4-tier taxonomy: tier 1 Requirements (Stakeholder), tier 2 Domain
    // (DDD), tier 3 Solution (C4), tier 4 Implementation (scanner code nodes).
    // These are authored via the spec tools, never scanned. FQNs are
    // project-scoped (`<project>/<slug>.<name>`). `name` is the concept's short
    // name; `body` its description.
    /// `{"type":"stakeholder","fqn":"<project>/stakeholder.<name>","name":"...","body":"..."}`
    Stakeholder {
        fqn: String,
        name: String,
        #[serde(default)]
        body: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },

    /// `{"type":"entity","fqn":"<project>/entity.<name>","name":"...","body":"..."}`
    Entity {
        fqn: String,
        name: String,
        #[serde(default)]
        body: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },

    /// `{"type":"system","fqn":"<project>/system.<name>","name":"...","body":"..."}`
    /// The C4 system-context root of the solution.
    System {
        fqn: String,
        name: String,
        #[serde(default)]
        body: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },

    /// `{"type":"container","fqn":"<project>/container.<name>","name":"...","kind":"app","body":"..."}`
    /// `kind` ∈ app|service|db|queue (the C4 deployable-unit kinds).
    Container {
        fqn: String,
        name: String,
        #[serde(default)]
        kind: String,
        #[serde(default)]
        body: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },

    /// `{"type":"component","fqn":"<project>/component.<name>","name":"...","body":"..."}`
    Component {
        fqn: String,
        name: String,
        #[serde(default)]
        body: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },

    // --- New-model tier catalog (apg-projects SPEC §3.1). FQNs are now
    // `<layer>.<type>.<name>` (no project prefix) — derived from the node-file
    // path by `ingest_tree`, never carried on the wire. ---
    /// `{"type":"user","fqn":"requirements.user.<name>","name":"...","body":"..."}`
    /// `User` ⊂ Stakeholder — "a thing that uses the system" (requirements).
    User {
        fqn: String,
        name: String,
        #[serde(default)]
        body: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },

    /// `{"type":"group","fqn":"domain.group.<name>","name":"...","attribute":"core","root":"...","body":"..."}`
    /// `Group` — the hierarchical domain container. `attribute` ∈
    /// core|supporting|generic; `root` is the optional aggregate-group root.
    Group {
        fqn: String,
        name: String,
        #[serde(default)]
        attribute: String,
        #[serde(default)]
        root: String,
        #[serde(default)]
        body: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },

    /// `{"type":"value","fqn":"domain.value.<name>","name":"...","body":"..."}`
    /// `Value` — immutable (was ValueObject).
    Value {
        fqn: String,
        name: String,
        #[serde(default)]
        body: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },

    /// `{"type":"service","fqn":"domain.service.<name>","name":"...","body":"..."}`
    /// `Service` — stateless behaviour (was DomainProcess).
    Service {
        fqn: String,
        name: String,
        #[serde(default)]
        body: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },

    /// `{"type":"person","fqn":"solution.person.<name>","name":"...","body":"..."}`
    /// `Person` — the C4 view of User/Stakeholder (solution).
    Person {
        fqn: String,
        name: String,
        #[serde(default)]
        body: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },

    /// `{"type":"actor","fqn":"domain.actor.<name>","name":"...","body":"..."}`
    /// `Actor` — a domain participation identity representing Users.
    Actor {
        fqn: String,
        name: String,
        #[serde(default)]
        body: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },

    /// `{"type":"role","fqn":"solution.role.<name>","name":"...","body":"..."}`
    /// `Role` — an architectural classification assigned to Containers and
    /// Components.
    Role {
        fqn: String,
        name: String,
        #[serde(default)]
        body: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },

    /// `{"type":"constraint","fqn":"<layer>.constraint.<name>","name":"...","body":"..."}`
    /// `Constraint` — declarative prose ("X must hold"); its layer declares
    /// its tier scope, so it carries no attachment property.
    Constraint {
        fqn: String,
        name: String,
        #[serde(default)]
        body: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },

    /// `{"type":"note","fqn":"<project>/note-<n>","body":"...","kind":"background"}`
    Note {
        fqn: String,
        body: String,
        #[serde(default)]
        kind: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },

    /// `{"type":"feedback","fqn":"<project>/feedback-<n>","body":"...","status":"open","disposition":""}`
    Feedback {
        fqn: String,
        body: String,
        #[serde(default)]
        status: String,
        #[serde(default)]
        disposition: String,
    },

    /// `{"type":"plan","fqn":"<project>/plan","title":"...","strategy":"..."}`
    Plan {
        fqn: String,
        title: String,
        #[serde(default)]
        strategy: String,
    },

    /// `{"type":"plan_phase","fqn":"<project>/plan.phase-<n>","number":1,"title":"...","deliverable":"...","status":"pending|done"}`
    /// `status` is the durable phase milestone: `pending` until `apg plan
    /// complete` marks the phase `done` (PlanExecution-SPEC.md) — a completed
    /// phase is distinguishable from an uncompleted one whose tasks are all
    /// done and feedback resolved.
    PlanPhase {
        fqn: String,
        number: u32,
        title: String,
        #[serde(default)]
        deliverable: String,
        #[serde(default)]
        status: String,
    },

    /// `{"type":"task","fqn":"<project>/plan.phase-<n>.task-<k>","title":"...","status":"pending"}`
    /// A task's own storage is its title+status record; its owning
    /// classification, the Agent it is assigned to, the Component it
    /// implements and its operation verbs/targets are the SCHEMA.md task
    /// edges (`assigned-to`, `implements`, `target` and the per-kind
    /// create/modify/delete/move/rename records).
    Task {
        fqn: String,
        title: String,
        #[serde(default)]
        status: String,
    },

    // --- Task edges (SCHEMA.md, transient plan tier). A task's own storage is
    // its title+status record; the Agent it is assigned to, the Component it
    // implements and the code it touches are these edges. `assigned-to` is the
    // one hyphenated wire spelling, so it carries an explicit rename; the
    // underscore compounds follow `rename_all = "snake_case"`. ---
    /// `{"type":"assigned-to","from":"<project>/plan.phase-01.task-1","to":"agent.<stem>"}`
    #[serde(rename = "assigned-to")]
    AssignedTo {
        from: String,
        to: String,
    },
    /// `{"type":"implements","from":"<project>/plan.phase-01.task-1","to":"solution.component.<name>"}`
    Implements {
        from: String,
        to: String,
    },
    /// `{"type":"target","from":"<project>/plan.phase-01.task-1","to":"<planned destination fqn>"}`
    /// The renames/moves destination; a creates carries its planned target on
    /// the operation edge instead.
    Target {
        from: String,
        to: String,
    },
    ModuleCreate {
        from: String,
        to: String,
    },
    ModuleModify {
        from: String,
        to: String,
    },
    ModuleDelete {
        from: String,
        to: String,
    },
    ModuleMove {
        from: String,
        to: String,
    },
    ModuleRename {
        from: String,
        to: String,
    },
    FileCreate {
        from: String,
        to: String,
    },
    FileModify {
        from: String,
        to: String,
    },
    FileDelete {
        from: String,
        to: String,
    },
    FileMove {
        from: String,
        to: String,
    },
    FileRename {
        from: String,
        to: String,
    },
    StructCreate {
        from: String,
        to: String,
    },
    StructModify {
        from: String,
        to: String,
    },
    StructDelete {
        from: String,
        to: String,
    },
    StructMove {
        from: String,
        to: String,
    },
    StructRename {
        from: String,
        to: String,
    },
    FunctionCreate {
        from: String,
        to: String,
    },
    FunctionModify {
        from: String,
        to: String,
    },
    FunctionDelete {
        from: String,
        to: String,
    },
    FunctionMove {
        from: String,
        to: String,
    },
    FunctionRename {
        from: String,
        to: String,
    },

    Details {
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },
    /// `{"type":"applies-to","from":"implementation.constraint.<name>","to":"<language id>"}`
    /// Implementation Constraint → Language: the languages the constraint
    /// binds. An implementation constraint binds **all** of tier 4 unless it
    /// carries one `applies-to` edge per Language it binds. The target is a
    /// scan Language identity `code_refs::LANGUAGE_ROOTS` names (the
    /// structural stream ids and `agent` included) — neither an authored-node
    /// FQN nor another code FQN — and the ingestor materialises that bare id
    /// as a real `Language` node.
    #[serde(rename = "applies-to")]
    AppliesTo {
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },
    Reviews {
        from: String,
        to: String,
    },
    Gates {
        from: String,
        to: String,
    },
    Satisfies {
        from: String,
        to: String,
    },

    // --- Spine edges (GraphModel-SPEC.md) ---
    // End-to-end traceability from why to code. The target-model matrix keeps
    // `DrivenBy` (Service → Requirement) and `Represents` (Actor → User,
    // Person → Actor).
    #[serde(rename = "driven-by")]
    DrivenBy {
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },
    Represents {
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },

    // --- New-model §3.3 spec edges (apg-projects). `implemented-by` is not
    // the §3.3 spelling `Record`'s `snake_case` rename would give, so it
    // carries an explicit rename. `contains`/`driven-by`/`represents`/`details`/
    // `calls`/`uses` reuse the existing record variants and are routed by
    // endpoint node-kind at load time. ---
    /// `{"type":"implemented-by","from":"solution.component.<name>","to":"<code fqn>"}`
    /// Solution Component → code FQN (validated vs the scanned graph by
    /// `layers::validate_code_refs`).
    #[serde(rename = "implemented-by")]
    SpecImplementedBy {
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },
    /// `{"type":"publishes","from":"domain.service.<name>","to":"domain.entity.<name>"}`
    /// Service → Entity (kind: event).
    Publishes {
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },
    /// `{"type":"subscribes","from":"domain.service.<name>","to":"domain.entity.<name>"}`
    /// Service → Entity (kind: event).
    Subscribes {
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },

    // --- Target-model relationships (schema-rework SPEC §4). Single-word
    // kinds take `rename_all = "snake_case"`; the hyphenated spellings carry
    // explicit renames. `requires`/`reads`/`writes` are reused across tiers
    // and routed by endpoint node-kind at load time. ---
    /// `{"type":"requires","from":"requirements.stakeholder.<name>","to":"requirements.requirement.<name>"}`
    /// Stakeholder/User → Requirement.
    Requires {
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },
    /// `{"type":"reads","from":"domain.service.<name>","to":"domain.entity.<name>"}`
    /// Service → Entity (own leaf Group only).
    Reads {
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },
    /// `{"type":"writes","from":"domain.service.<name>","to":"domain.entity.<name>"}`
    /// Service → Entity (own leaf Group only).
    Writes {
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },
    /// `{"type":"is-role","from":"solution.container.<name>","to":"solution.role.<name>"}`
    /// Container/Component → Role.
    #[serde(rename = "is-role")]
    IsRole {
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },
    /// `{"type":"realises","from":"solution.component.<name>","to":"domain.service.<name>"}`
    /// Component → Service.
    Realises {
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        properties: NodeProperties,
    },
}

#[cfg(test)]
mod tests;
