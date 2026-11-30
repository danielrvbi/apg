# Changelog

All notable changes to apg are recorded here, newest version first. Versions are
`X.Y.Z`.

A release that changes the durable-spec model adds an **`### Migration`**
subsection to its version: a bullet list of the tasks a layout must perform to
move from the previous model to the new one. `apg init` slices those sections for
the `(old layout version, running binary version]` range and writes them into the
repo's `apg/migration-guide.md`, which the **migration-agent** reads and works.

## v0.32.0

Minor release: feedback follows its target (a breaking change to the plan and
review feedback cycle), complete reuse scans that no longer replay a partial
graph, and an `apg init` that refreshes an existing opencode plugin install.

**Feedback follows its target (headline, breaking).** Feedback is no longer
retained past the artifact it reviews. An explicit removal — `apg node rm`,
`apg plan rm phase|task|planned`, or `apg plan rm --force` — deletes every
Feedback whose `Reviews` edge points at a removed FQN together with its
`Reviews` edges, and reports how many it removed. A whole-tree scan prunes the
Feedback of only those targets the previous whole-tree scan emitted and the new
one no longer does — a real deletion prunes, an `apg/config.json` scope
exclusion does not — while a restricted `--module` scan reports and never
prunes. The retained `global.constraint.feedback-persists-until-reviewed` law
and the requirements that encoded it are retired, and `apg plan add` no longer
raises the misleading refusal when the surviving store holds no `Plan` record.

**Complete reuse scans.** A full scan no longer reuses a fact-store record that
cannot reproduce every node its language's stream emits, which could leave a
partial graph (a main rebuild dropping C# modules, e.g. 11 → 4). A reuse scan
now rejects a warm record that cannot reproduce its language's module
components, a non-warm full scan replaces its scaffolding record before
recording, and the files of a non-reproducing record are re-emitted rather than
promoted unchanged. Module scaffolding now records a file-less module component
— the C# namespace/solution/project chain, which carries no `File` of its own —
under its language root. An e2e pins each reuse path's five code tables —
`Language`, `Module`, `File`, `Struct` and `Function` — row for row against a
`--force` rebuild of the same tree.

**`apg init` refreshes the opencode plugin.** `apg init` now updates an existing
`~/.config/opencode/package.json` instead of writing it only when absent: it
read-merge-writes the embedded `@opencode/plugin` pin into `dependencies` and
preserves every other key and dependency; an unparseable or unreadable manifest
is left intact with a warning. It re-runs `bun install` only when the installed
plugin directory is absent or its known version differs from the embedded pin
(an unknown version skips the install), and a failed install warns rather than
failing `init`. The suite's `opencode-suite/package.json`,
`opencode-suite/bun.lock` and the embedded manifest move `@opencode/plugin` from
2.0.29 to 2.4.3.

## v0.31.1

Patch release: a registry read/write split with delegated session authorisation,
deterministic structural reuse, concurrent-read safety for the project registry,
agent-template spine-query corrections, and a C++ module-identity change that
moves the repo's C++ FQNs.

**Project registry.** Registry reads and writes run on separate paths, and
`apg init` orders its registration writes so a re-init never publishes a
half-updated row. Concurrent read-only opens of the registry retry within a
bounded window instead of failing on the first collision, and exhaust as a
named refusal that names the registry; a read overlapping a write now succeeds
rather than racing it. An acceptance test proves the read-concurrency
guarantee.

**Delegated session authorisation.** The opencode suite forwards the calling
session's ancestor chain, so a delegated (child) session is authorised for a
project through its parent's ownership instead of being refused.

**Structural reuse.** Cached structural facts are reused only when every
determining input matches: the unit and scaffolding keys cover the full input
set, a missing record is promoted rather than treated as a match, and
collection is digest-addressed. The uncalled `FactStore::put_scaffolding_all`
was removed, and the unit-key test was renamed to match the key it exercises.

**Agent templates.** The `Realises` spine query in the shipped `spec-writer`,
`codebase-navigator` and `implementation-phase-reviewer` templates named an
edge direction the graph cannot satisfy; it now traverses the spine in the
direction the model stores.

**C++ module identity.** C++ module identities are path-based under the `cpp`
language root (`cpp.cpplib*` moves to `cpp.src/cpplib*`), so the repo's C++
FQNs change; see Migration.

### Migration

- **Re-scan the layout.** C++ module and member FQNs move from `cpp.cpplib*` to
  `cpp.src/cpplib*`. Run `apg scan` with the new binary so the derived graph
  carries the new identities.
- **Rewrite C++ code references in durable nodes and plans.** Any
  `implemented-by` target, note `details` target, or plan task/planned-node FQN
  naming a `cpp.*` code identity must be updated to its new path-based
  rendering; a durable reference to the old rendering is drift.

## v0.31.0

Minor release: per-invocation sessions (a breaking CLI change), a source-comment
law with a repo-wide discipline sweep, repo-gate and opencode-suite hardening, a
bounded freshness verdict with accurate refusals, and the shared redb fact
store, project registry and `--module` selection work.

**Per-invocation sessions (headline, breaking).** Sessions are now
per-invocation and read-only by default. A durable `apg node`/`apg edge`
mutation upgrades the *same* invocation: it takes the blocking worktree `flock`
first — it waits, never fails with `EAGAIN` — then performs the node-file write,
exactly one git commit, and the database projection in one critical section,
and drops back to read-only on exit. Concurrent writers queue with no lock
error and no lost update; a read that overlaps a write never observes an empty
or partial database; a write with no session is impossible by construction; and
`apg scan` / `apg project merge` need no save+end — they simply run between
writes. **Removed:** the `apg session start|save|end|abort` subcommand and the
`apg_session` suite tool, the session daemon (`src/session.rs` coordinator,
protocol, socket and forward surface), `session_cmd`,
`write_through_with_deletes`, `Session::upgrade_to_write`/`release_write`, and
the dead `ArtifactDb` pending-ledger reads. The legacy
`PendingRemoval`/`updated` schema is retained only so a database left pending by
the retired save model is detected and rebuilt. Two named Model C acceptance
tests were added (concurrent writers queue; a read during a write sees a
complete committed state) and 11 session-contract e2e suites converted.

**Comment law.** Two new durable constraints:
`global.constraint.source-comments-state-only-api-or-directive` — a source
comment states only what the code does: an API fact, or an
implementation/behaviour directive, never plans, history or reviewer notes —
and `implementation.constraint.source-limit-is-one-implementation-note`, with
six `applies-to` language edges (rust, java, cpp, go, csharp, ts), which records
a source limit as one implementation note rather than an inline `shortcut:`
comment.

**Comment-discipline sweep.** A repo-wide source-comment cleanup against that
law (P1–P6, 40 tasks), the opencode-suite prompts included, adding four new
implementation notes.

**Gate and suite hardening.** The repo gate now type-checks the opencode-suite
test sources (bootstrapping the toolchain from the committed `bun.lock`) and
enforces the suite-test type-check requirement; suite failures name the worktree
they ran against; and `findApgRoot` root resolution was repaired (the Rust
structural-guard fix included).

**Freshness refusals.** The stale-graph refusal and the scan preamble now name
every differing freshness input as `differing: …`.

**Plan-review assignment coverage.** The plan-review, plan-writer and
implementation-phase-reviewer prompts require the assigned agent's grants to
cover every target a task names.

**Scan, graph and project plumbing.** The shared fact store moved onto a redb
database at `<git-common-dir>/apg/facts.db` behind a bounded-wait external lock,
with per-worktree manifests and scan intents and reachability GC; each worktree
gets its own toolchain cache. The project registry gains `apg project claim`,
`resolve` and `reconstruct`, and `apg init`/`start`/`merge`/`delete` maintain
it. `--module` selection is documented and honoured by every frontend (resolved
against the canonicalised scan root, refused when it is not a directory) and
participates in the freshness verdict. C++ module identities are path-based
(the base module roots as `cpp`), a planned-node `modifies` is licensed by an
earlier phase's `creates`, and the gate prints a per-step summary.

No durable-spec model change.

## v0.30.0

Minor release: merge failure atomicity, scan/graph reliability fixes, a faster
test harness, plan-phase sizing guidance and docs.

**Merge failure atomicity (headline).** `apg project merge`'s post-merge main
rebuild now unlands the merge whenever the rebuild fails — a returned error
**or a panic**. The default branch is hard-reset to the pre-merge commit, the
stale main derived index (`apg/.trans/db.lbug`) is discarded, and the project
branch and worktree stay so re-running `apg project merge <name>` retries with
no manual main scan. This fixes the `project merge` panic on a zero-target
rebuild (`duplicate project node FQN: agent.<stem>`) and the split-brain where
the merge landed beside a stale graph. Duplicate code identities are admitted
once when a source repeats the same declaration, and a genuine cross-source
collision is reported naming both contributing source paths instead of
silently overwriting.

**Scan/graph reliability.** A zero-target incremental scan keeps the Agent
roster — and every task's `assigned-to` edge — from a single emitter; a reused
stream replays its `Language` root and `Module` rows; a skipped language with no
scaffolding record replays its modules; an FQN label move no longer leaves an
orphan row behind; and both the stale-DB refusal and the scan preamble name
every differing freshness input as `differing: …`.

**Test infrastructure.** The default gate is the lib-only unit+int suite; the
e2e tier runs through a per-binary runner with a hermetic (`--e2e`) and a
complete (`--e2e-full`) selection; database fixtures use a fixture-sized config
(the `APG_DB_*` overrides folded in through `system_config`) built from one
per-process schema template; development worktrees share one
`CARGO_TARGET_DIR`, with a forced frontend-rebuild switch
(`APG_REBUILD_FRONTENDS`); and the dev profile keeps its line tables.

**Plan tooling.** The plan-writer and plan-review prompts state a rough ~15-task
phase scale and add a phase-decomposition check.

**Docs.** AGENTS.md and README document the merge unlanded/retry contract and
the `differing:` freshness diagnostics.

No durable-spec model change.

## v0.29.2

Patch release: two new frontends (T-SQL and PowerShell), a project-aware C#
frontend, a general incremental-scan fix, a pinned Rust toolchain, and a
stronger repo gate.

**T-SQL frontend.** A standalone single-file `sqlfrontend` (`src/sqllib`, a
.NET `net9.0` build on `Microsoft.SqlServer.TransactSql.ScriptDom` `180.140.0`,
`TSql170Parser`) graphs T-SQL schemas under the `sql` language root. It claims
`.sql` sources in any letter case, reads `.sqlproj` membership statically
(SDK-style and legacy projects; loose directories share one loose database
scope), neutralises SQLCMD lines, splits `GO` batches with per-batch parse
recovery, and resolves `EXEC`/function calls, synonyms and object/type
references into `Uses` edges carrying a `read`/`write`/`trigger`/`type` kind
(a view and a synonym carry only `read`) and categorised unresolved targets.
Any `.sql` or `.sqlproj` change re-scans the whole `sql` stream. It is
self-contained at scan time (never runs MSBuild, `dotnet` or a database) and
ships as the new `apg-sql` formula and `apg-sql-linux-*` package.

**PowerShell frontend.** A standalone `psfrontend` (`src/pslib`, language id
`ps`) on the pinned `woodruffw-trough-tree-sitter-powershell =0.1.6` grammar
over `tree-sitter =0.26.13` claims `.ps1`/`.psm1`/`.psd1` in any letter case.
It models manifest and directory modules, one script Struct per file with its
functions, classes, enums and methods, resolves commands, calls and types
against PowerShell 7.6 built-in tables, and records dot-source/`Import-Module`
dependencies as Struct→File `Uses` edges (kinds `dot-source`/`import-module`).
A ps-touching incremental scan re-emits every ps file. It needs nothing at
scan time and ships as the new `apg-ps` formula and Linux package.

**Project-aware C# frontend.** The C# frontend now claims
`.cs`/`.csx`/`.cshtml`/`.razor`, models each `.sln` and project as a module,
compiles per project in project-reference order, resolves restored references
offline (`obj/project.assets.json`, `HintPath`/`packages/`, the NuGet global
packages folder; framework packs with embedded net9 reference assemblies as
fallback; `APG_CSHARP_DOTNET_ROOT`/`APG_CSHARP_REFASM_ROOT` root overrides),
qualifies cross-project duplicate types (`CollisionQualifier`), compiles Razor
views and components (Razor `6.0.36` beside Roslyn `4.12.0`) with `#line`-mapped
locations, and roots a namespace-less file directly under the `csharp`
Language. The structural scanner gains an `sln` stream and routes MSBuild/.NET
XML files (`.csproj`, `.props`, `.targets`, `.config`, `.resx`, …) to `xml`.

**Incremental-scan fix (every language).** A spliced scan in which an FQN moved
to a node of another label (e.g. Function→Struct, Struct→Module) no longer
leaves the old-label node behind as an orphan row until the next `--force`:
`splice::apply` now tracks seed and kept code nodes by (FQN, label), matching a
full rebuild. The splice path also carries every `Uses` edge's properties, and
cached facts apply the struct-beats-function and type-shadows-module rules
like a full load.

**Toolchain.** Rust is pinned to `1.100.0` (the repo-root `rust-toolchain.toml`
and the Linux release CI's `dtolnay/rust-toolchain@1.100.0`); pylib's e2e
harness now locates `pyfrontend` via `CARGO_BIN_EXE` because cargo 1.100.0 runs
integration tests from a different directory.

**Repo gate.** `scripts/gate.sh` ends every run with a per-step
`=== gate summary ===`, adds a shell syntax-check step (`sh -n install.sh`,
`bash -n` over `scripts/*.sh`, by shebang) and a type-check step over
`opencode-suite/tools/**` with pinned TypeScript `5.9.3` and `@types/bun`
`1.4.5`; the opencode-suite tools' inputs are now typed (type-only, no
behaviour change).

**Build and docs.** `build.rs` stages the C# and SQL frontends through one
shared helper (no behaviour change). AGENTS.md and README document the new
frontends, the C# project model, the SQL `Uses` edge kinds and the pinned
toolchain.

No durable-spec model change.

## v0.29.1

Patch release: faster and more correct incremental scans. No new features and
no user-visible interface change — no CLI flag, config key or output format
changed.

**Incremental delta splice.** A scanned target set now assembles a
**target-only delta graph** (`ingest::ingest_delta`) and lands it as splice DML
against the seed `db.lbug`, instead of re-assembling the full fact-spliced graph
in memory. Unchanged code stays in the seed and is never rewritten; the assembly
dispatch is now explicit (warm cache-fact splice, delta splice, or full scan).

**Correctness across the delta.** Cleanup recognises far endpoints that live
only in the seed (`previous.scanned` ∪ `previous.planned`); newly-real
declarations re-resolve the seed's unresolved edges; authored and Agent-roster
rows are carried so the seed's authored digest stays represented; and every
full-load fallback re-assembles the full graph from the buffered spool plus the
unchanged-file reuse plan. `State::merge_delta` merges a delta's index entries
into the persisted record.

**Tests and docs.** New unit, integration and e2e coverage pins the delta
against a full rebuild (equivalence on every table, one-file rescan under the
value threshold, partial-module re-election, planned-node realization), plus
comment and documentation fixes.

No durable-spec model change.

## v0.29.0

Minor release: a new COBOL frontend, `src/cobollib`, joins the languages `apg
scan` auto-detects and merges into the same graph as every other language, and
ships through the Homebrew tap and the Linux installer.

**COBOL frontend.** A standalone `cobolfrontend` built on a hand-written COBOL
parser graphs programs, copybooks, sections, paragraphs and data declarations;
`--language cobol` selects it explicitly. The dialect is chosen with `--std` or
`cobol.dialect` in `apg/config.json`: `cobol85` (the default), `cobol2002`,
`cobol2014` or `ibm` — `cobol2023` is refused. `--copy-path <dir>` (repeatable)
supplies copybook search directories, and a `COPY` dependency is recorded as a
Struct→File `Uses` edge (rel kind `copy`), so a copybook change reaches every
program that copies it. `.cob`, `.cbl`, `.cobol` and `.cpy` sources are claimed
in any case, and the frontend is self-contained at scan time — it needs nothing
on `PATH` and never shells out.

**Language integration.** COBOL joins the language roots, the identity/FQN
rendering, code-type classification and impact analysis, the ingest load
tables, and the splice path, so a COBOL graph merges into the same
`apg/.trans/db.lbug` as the other languages.

**Packaging and docs.** A new `apg-cobol` formula ships the frontend into
`$(brew --prefix)/share/apg/frontends`, the Linux release builds an
`apg-cobol-linux-*` tarball, and `install.sh`, `.github/workflows/release.yml`,
`scripts/release.sh`, AGENTS.md and README document the new frontend, its
dialect table and its scan-time flags.

The merge adds durable spec nodes recording the new frontend and its dialect
constraints; the durable-spec model itself is unchanged.

**Release follow-up.** Agent regeneration is the post-0.29.0 release follow-up.

No durable-spec model change.

## v0.28.4

Patch release: query-engine pinning and dialect correctness, a faster scan path,
more stable unresolved-target identities, and two guardrail fixes. No new
features.

**LadybugDB pinned to an exact engine.** `lbug` is pinned to `=0.22.3` (prebuilt
liblbug resources v0.22.3). The query dialect is documented and corrected across
AGENTS.md, README, the navigator agent and the `apg_query` tool, including the
PARQUET-reader rule, the v0.21.0 STRING-primary-key aggregate-crash floor (with a
regression test), and the Cypher grammar fixes.

**Scan performance.** The gitignore probe (`IgnoreProbe`) is built once per scan
and held for its duration (`ScanProbeGuard`); `Manifest::build` derives from the
git index plus status-reported paths (including symlink and gitlink modes); and
freshness is content-only (`is_fresh_with_state`) — a touched but byte-identical
file is fresh, and durable save shares the change identity.

**Unresolved-target identity for Rust and TypeScript.** Callee names are stable
and uncapped, a nameless callee gets a site-keyed sentinel, and the category
follows the identity.

**Guardrails.** `apg project delete` refuses while a live session owns the branch
DB, and the spec-lint wording advisories classify on whole whitespace-delimited
tokens.

**Release follow-up.** Agent regeneration is the post-0.28.3 release follow-up.

No durable-spec model change.

## v0.28.3

Patch release: the release workflow's CI substrate is pinned to an explicit
linux runner image and current action majors, so GitHub's `ubuntu-latest`
image migration cannot turn a tag build into a scheduling failure.

**Explicit linux x86_64 runner image.** The linux matrix's x86_64 leg moves from
`ubuntu-latest` to `ubuntu-24.04` for the duration of the `ubuntu-latest`
24.04→26.04 migration; the arm leg stays `ubuntu-24.04-arm`. Every job in the
workflow now resolves to a named image, including the `macos-15` bottle and
publish jobs.

**Action majors whose runtime the hosted runners provide.**
`actions/setup-go` v5 → v7, `actions/setup-node` v4 → v7, and
`actions/setup-java` v4 → v6 — three majors that declare a node24 runtime —
with `node-version 26.9.0` and `java-version 21` (temurin) unchanged. The Go
job's `cache-dependency-path` now names `src/golib/go.sum`: the repo root holds
neither `go.mod` nor `go.sum`, so the Go module's own dependency file is what
the cache key must resolve.

**Durable delta.** One solution constraint,
`solution.constraint.release-ci-substrate-pinned`, records the law — an explicit
runner image per job, action majors whose runtime the hosted runner provides,
and a Go cache key on the module's dependency file — and the
`implementation.note.workflow-shellcheck-findings-deferred` note was updated to
match the shipped workflow.

No durable-spec model change.

## v0.28.2

Patch release: the gate validates the workflow and formula files it ships and
bootstraps its own suite dependencies, the release pipeline stops relying on
Homebrew's deprecated tap-trust variable, and the agent-builder scaffold gains
two generic Build-gate rules.

**The gate validates what it ships.** `scripts/gate.sh` runs `actionlint` over
`.github/workflows/*.yml` (skipped with a warning where the dev-machine tool is
absent) and a per-file `ruby -c` over `Formula/*.rb`, so a malformed workflow or
formula fails locally instead of at tag time.

**The gate bootstraps its suite dependencies.** The `bun test` step's
`@opencode/plugin` dependency needs an untracked `opencode-suite/node_modules`;
the gate now installs it from the committed `opencode-suite/bun.lock` when the
directory is absent, so a fresh or clean worktree's gate needs no prior
`bun install`.

**Explicit tap trust in the release pipeline.** `.github/workflows/release.yml`
drops the deprecated `HOMEBREW_NO_REQUIRE_TAP_TRUST` and runs
`brew trust antz29/apg` after `brew tap` in both macOS jobs. The `publish` job
needs it specifically because `brew bottle --merge` reaches the formula trust
check with no install-time auto-trust. **This release run is the first to
exercise the `brew trust` change** — that job has no prior produced-bottle run
on this path.

**Two generic Build-gate rules in the agent-builder scaffold.**
`opencode-suite/agents/agent-builder.md` now requires an exact validation-command
grant for file types the gate does not reach, and requires that an untracked
dependency directory be bootstrapped in the gate or granted as its own exact
command. **These regenerated rules take effect only after a repo re-runs
`apg init` and then `agent-builder` on this version** — existing projects keep
their previously generated agents until they do.

**Gate prose reconciled.** `README.md` and `AGENTS.md` now describe the gate's
workflow/formula validation and suite-dependency bootstrap steps, and the apg
repo's own `apg/config.json` layout version was brought to 0.28.1 ahead of this
release.

No durable-spec model change.

## v0.28.1

Patch release: republishes the v0.28.0 content, which was tagged but never
published, on a runner image GitHub does not retire the next day, and stops
shipping a bottle checksum the publish job now writes itself.

**Why v0.28.1 exists.** `v0.28.0` was tagged and pushed on 2026-10-31 but never
published: its `Bottle (macos-14)` job was cancelled by GitHub's scheduled
macOS 14 runner brownout, and the `publish` job also ran on `macos-14` *and*
gated on `needs: [bottle, linux]`, so no asset was ever attached and
`releases/latest` remained `v0.27.0`. Because a tag-triggered run uses the
workflow file at the tag — and that file still names `macos-14` — the v0.28.0
run could not be re-run successfully. The v0.28.0 content carries forward
unchanged (see its entry below); this release ships it plus the runner fix.

**Release pipeline on `macos-15`.** `.github/workflows/release.yml` runs both
the bottle matrix and the `publish` job on `macos-15`. GitHub retires the
macOS 14 images on 2026-11-02 (actions/runner-images#13518).

**Bottle tag is `arm64_sequoia`.** A `macos-15` bottle is tagged for the Sequoia
ABI, so the release assets are `*-0.28.1.arm64_sequoia.bottle.*.tar.gz`;
`AGENTS.md`'s release-verification step now names `arm64_sequoia`.

**Checksumless bottle blocks.** All eight `Formula/*.rb` `bottle do` blocks
carry only `root_url` and `rebuild` — the stale `arm64_sonoma` checksum is
gone, since the asset it described was never built. The publish job's
`brew bottle --merge --write` writes the new `arm64_sequoia` checksums from the
build JSON, and `scripts/release.sh`'s formula-revision commit message states
that split (the revision commit writes no bottle sha256).

**COBOL frontend implementer agent.** `.opencode/agents/cobollib-implementer.md`
ships in this release — the implementer for a future `src/cobollib/` COBOL
frontend crate (hand-written parser, no external COBOL grammar or runtime). The
crate itself is not part of this release. The agent was added on the remote
(c40cd7fdc) after the v0.28.0 entry was written, so this entry records it.

No durable-spec model change.

## v0.28.0

Minor release: the derived graph is one database — `graph.jsonl` is retired —
the session database is the live working state (the in-memory node-file buffer
is gone), `apg spec lint --tier` is cumulative, `apg_plan_tasks` reports
truncated pages, and validated authoring always resolves `implemented-by`
against the scanned database.

**One derived database.** `apg/.trans/graph.jsonl` is retired: `apg scan` writes
only `db.lbug` — the graph assembled from the durable `apg/layers/**` node files
plus the scanned code — the export module and every `*_from_export` reader are
deleted, and freshness is judged from the database's own `Scan` row rather than
an export lead. `apg scan --force` now discards only the derived database and
its `wal`/`shm` sidecars, and the e2e oracle suite reads its graph state from the
database.

**The session database is the working state.** Each `apg node`/`apg edge`
mutation is applied to the worktree `db.lbug` at admission — projected so a
routed read sees it, with exactly the node files it changes marked dirty and a
deleted node's row gone with its identity on a pending-removal ledger — while
`apg/layers/**` and git stay at the last saved state. The in-memory node-file
overlay and `Context::Save` are deleted. `apg session save` writes exactly the
dirty rows at their node-file paths and removes each pending-deletion file in
one atomic write plus exactly one commit; `apg session end` refuses while the
database carries pending state (which it lists), and `apg session abort`
discards it.

**Save-boundary scope.** `apg session save` validates the dirty rows' structure
and the held model's edge pairing — never the whole model — so an unchanged
row's pre-existing violation cannot refuse an unrelated save, and the
whole-model cardinalities belong to `apg spec lint` and `apg project merge`.
Admission no longer pairs edges (pairing is enforced at the save boundary), so a
cross-endpoint write whose matching half lands in a later mutation is admitted,
and an already-absent delete path is idempotent.

**Pending-state recovery and freshness.** `apg session start` recovers a database
left with pending state or an unrecognised shape (discarding it rather than
migrating it), direct `apg query` runs the same recovery, and `is_fresh` fails
closed on pending state and shape so stale or in-flight state is never reported
fresh.

**Cumulative `apg spec lint --tier`.** The named tier is now checked together
with every tier above it, and each coverage rule runs when its supplying tier is
in scope; the cardinalities are gated on the supplying tier as well.

**Plan and suite tooling.** `apg_plan_tasks` filters task status in the
phase-prefix predicate before `ORDER BY`/`LIMIT` and reports a truncated or
zero-match page from a `LIMIT+1` probe; `apg_plan_add` forwards `--assigned-to`
when adding a task; and the shipped suite tools' descriptions are pinned to the
live SPEC §4 edge-kind vocabulary (`driven-by`, not the retired `drives`).

**Validated authoring requires a scanned database.** `apg node`/`apg edge`
resolve `implemented-by` against the worktree database's scanned/planned code
universes and refuse an absent one with its own *run `apg scan` first* error
instead of recording code refs unvalidated; e2e fixtures author pre-scan nodes
through the single-file writer and seed a minimal database where a write path
needs one.

**Planned-node realisation.** A nested package's planned nodes are realised on
the incremental splice as well as on a full scan, and separate-crate realisation
is pinned for every implementation kind.

**Documentation.** README, AGENTS.md, SCHEMA.md and the distributed agent
templates state the two-representation model (the node files are the system of
record at rest; `db.lbug` is the one derived representation), and
`opencode.json` is untracked and gitignored.

No durable-spec model change.

## v0.27.0

Minor release: `apg scan` now graphs the agent definitions apg distributes, the
plan task record is edge-modelled, planned nodes are realised on every build
path, `apg scan --force` is a true rebuild, and `apg init` installs a ninth
(researcher) agent with a gitignored `apg/.scratch/` workspace.

**Agent frontend and `Agent` nodes.** A new bundled frontend (`agentfrontend`,
`src/agentlib` — stable Rust + `serde`/`serde_json`, nothing needed on `PATH` at
scan time) graphs each definition file under `.opencode/agents/` as exactly one
`Agent` node per file, keyed by the extension-stripped file stem at its
repo-relative path and line span (`agent.<file-stem>`). It joins the scan driver
as the `agent` language id with its own non-fallback `--id-prefix`, ships in the
base `scanner` package beside `structfrontend` (formula, Linux tarball and
installer alike), and is carried through ingest, the DB projection, the
`graph.jsonl` export, the fact cache and the incremental splice fast path; the
structural scanner no longer claims `.opencode/agents/`, so the tree is claimed
exactly once. `Agent` is the identity a plan task's `assigned-to` edge names.

**Edge-modelled plan tasks.** A `Task` now carries only `title` and `status`; its
model is its edges — exactly one `assigned-to` `Agent`, an optional `implements`
`Component`, and one per-kind operation edge per operation
(`creates`/`modifies`/`deletes`/`renames`/`moves`, rendered
`module_`/`file_`/`struct_`/`function_`-prefixed) with `--target` naming a
renames/moves destination. The task-only `kind`/`tier`/`verb`/`target`/`new_fqn`
fields are retired from the wire schema, ingest, projection and export.
`apg plan add`/`update` author the edges, `apg plan render` groups tasks by their
assigned agent and prints one line per operation edge, the plan overview derives
its targets column from them, `apg_plan_tasks` reports an assigned agent missing
from the branch graph as drift, and the verify gate's coverage check reads every
operation-edge destination.

**Planned-node realisation is total.** A planned node is replaced by the real
declaration at its FQN on both build paths — full scan and incremental splice —
for all four implementation kinds, across crate boundaries, with its incident
edges re-pointed and its kind preserved; a node that is still planned survives
both paths unchanged, and the verify gate now judges realisation.

**`apg scan --force`.** A true rebuild: it discards `db.lbug` (with its
`wal`/`shm` sidecars) and `graph.jsonl` before scanning, and bypasses both reuse
paths — the unchanged-tree fast path and the shared fact store's warm cache and
incremental fact reuse — so every frontend re-runs. The store itself and
`apg/layers/**` are left untouched, and without the flag both reuse paths behave
exactly as before. The `apg_scan` suite tool exposes the same flag.

**Ninth agent, research escalation and the scratch surface.** `apg init` now
installs nine distributed agents — the read-only `researcher` joins the roster —
and scaffolds a gitignored `apg/.scratch/` (created by `apg init` and
`apg project start`, its `.gitignore` entry added exactly once) where the
researcher writes its result markdown. Spec-writer, plan-writer, spec-review and
plan-review return a RESEARCH REQUEST when research blocks them; the navigator
triages it and re-dispatches that stage fresh rather than guessing.

**Guards, locking and schema documentation.** Node/edge, plan and review
mutations run their project-context guard before resolving the session, plan
store or target, and every refusal names the current branch and the fix;
`apg init` refuses a target inside a linked worktree; `apg session start`
requires a project context; a scan holds the extended write lock across the whole
pipeline; spec freshness is judged under that lock; and `apg session end`/`abort`
wait for the server to remove its socket. A new normative `SCHEMA.md` states the
edge-kind matrix, the whole-model cardinalities, the tier-4 `Agent` class and the
edge-modelled task record; the scan `Language` vocabulary covers every structural
stream id; an implementation-layer constraint may now carry one `applies-to` edge
per Language it binds (without one it binds all of tier 4), round-tripped through
merge and the export reader; and the `apg spec lint` documentation now states it
blocks R3/R4 (R2 is enforced at write time, not linted).

No durable-spec model change.

## v0.26.0

Minor release: the distributed navigator can now dispatch the `migration-agent`,
and every distributed agent template states the shell rule explicitly.

The navigator prompt gains one `subagent` allow plus the roster/purpose prose at
three body sites, so the eight-agent roster `apg init` installs is fully
dispatchable from the navigator — including `migration-agent` for
`apg/migration-guide.md` work. Every distributed agent template now states the
shell rule: one command per call, and a chained (`&&`, `;`, `|`) or redirected
command is refused; the agent-builder template also states that the
implementer/test-implementer bodies it generates carry that rule, and
`opencode-suite/PERMISSIONS.md` records the whole-value consequence. The spec
records the corresponding requirements: the navigator prompt is a third roster
documentation surface alongside the `apg init` roster and the README, exactly
two frontmatter deltas (the `subagent` allow and the prose) are sanctioned, and
three requirements cover the shell rule and its propagation.

No durable-spec model change.

## v0.25.0

Minor release: filesystem-operation permission scoping now works from a code
writer's worktree. `fsScopeDecision` asserts every fs-operation resource — and
every `save` always-allow pattern — in opencode's main-anchored frame through one
injectable seam, so `apg_rm` / `apg_mv` / `apg_cp` match the code-writer's
worktree globs instead of being refused by the broad `*` deny. A single denial
still refuses the whole operation, and `save` patterns canonicalise their literal
prefix while preserving a glob tail. Adds unit/int/e2e regression coverage, a
real linked-worktree e2e fixture/scenario, and a repaired stale `apg_session`
e2e; `scripts/gate.sh --e2e` now also runs the opencode-suite boundary e2e (the
only agent-grant-reachable entry point). No durable-spec model change.

## v0.24.1

Patch release: the structural scanner no longer graphs the repo's own top-level
`apg/` tool-owned layout. The layout is pruned in the discovery walk, excluded
from the structural scope, and ingest drops any residual records, so a self-scan
stops treating the tool's own state as project source. Adds structlib e2e and
ingest unit coverage. No durable-spec model change.

## v0.24.0

Re-worked the durable-spec spine direction and its cardinalities. The `drives`
edge (Requirement → Service) is replaced by `driven-by` (Service → Requirement),
so spine edges point from the concrete tier toward the abstract one;
`driven-by` must now reach both ends (every Service is driven by at least one
Requirement, and every Requirement is driven by at least one Service). A
Component may now claim many code nodes, but each code node is claimed by
exactly one Component. Every Service must be realised by at least one Component;
every `role` requires `applies-to` (`container`|`component`|`both`), must be
`is-role`-ed by at least one Container/Component, and that user's level must
match; and a Person's `uses` Component must realise a Service the Actor it
represents reaches through `calls`. Group `attribute`/`root` and Container
`kind` are now unvalidated metadata, requiring no layout change.

### Migration

- **`drives` becomes `driven-by` (renamed and reversed).** Rewrite every
  `drives` node-file edge (Requirement → Service) as `driven-by`
  (Service → Requirement): rename the edge kind and swap `from`/`to`. `drives`
  is no longer an accepted edge kind.
- **Every Requirement needs a `driven-by` Service.** A Requirement with no
  Service driving it fails `save`/`scan` (requirement coverage).
- **Every Service needs a `realises` Component.** Point at least one
  `solution.component` at each realised Service.
- **Every `solution.role` needs `applies-to`.** Set it to
  `container`|`component`|`both`; each Role must be `is-role`-ed by at least one
  Container/Component, and the value must match that user's level.
- **Each code node has exactly one `implemented-by` Component.** A Component may
  claim many code nodes, but a code node claimed by two Components must be
  reduced to a single claimant.
- **Person → Actor → Service coherence.** Where a Person `uses` a Component, the
  Actor it represents must `call` — directly or through `calls` — a Service that
  Component realises.

## v0.23.2

Re-cut of v0.23.1 (same fix) with correctly-versioned bottles; the v0.23.1 bottles
were accidentally built at v0.23.0. No durable-spec model change.

## v0.23.1

Patch release: `apg init` writes the migration guide only when the layout version
actually advances, so a same-version re-init no longer overwrites a still-pending
migration guide with "no migration required". No durable-spec model change.

## v0.23.0

Re-worked the durable-spec model: the domain → solution spine runs through
`realises` (Component → Service), constraints are tier-scoped, and an event is an
`Entity` kind rather than a type of its own. A layout written by an earlier apg
does not satisfy the new cardinalities and must be migrated before `apg scan`
accepts it.

### Migration

- **`realised-by` becomes `realises` (reversed direction).** The old
  `realised-by` edge (Domain Group/Entity/Service → Solution
  System/Container/Component) is gone; the new edge is `realises`, directed
  **Component → Service**. For each realised Service, invent a
  `solution.component`, invent the `solution.container` and `solution.system`
  that contain it, and re-point every `implemented-by` edge that hung off the old
  Group/Entity/Service target onto that Component.
- **`depends-on` is removed.** A Requirement's dependency on another Requirement
  becomes `contains` decomposition (a Requirement contained by the Requirement it
  depended on).
- **`drives` targets `Service` only.** A `drives` edge whose target is a Group,
  Entity, or Value must be re-pointed at the Service that owns or represents that
  node.
- **`represents` is re-shaped; invent `domain.actor`.** `User —represents→ Entity`
  becomes `Actor —represents→ User` (invent the `domain.actor`); `Entity
  —represents→ Person` becomes `Person —represents→ Actor`.
- **`Person uses System` becomes `Person uses Component`.**
- **`Group contains Value` becomes `Entity contains Value`.**
- **An event is an `Entity`.** A separate event type becomes an `Entity` with
  `kind = event`.
- **Constraints are tier-scoped.** An `attaches-to` constraint becomes a
  tier-scoped constraint: the constraint's **layer is its scope**
  (`requirements`/`domain`/`solution`/`implementation`/`global`), `attaches-to`
  is gone, and a constraint names no node.
- **New node types `domain.actor` and `solution.role`; new edges `requires`,
  `reads`, `writes`, `is-role`, and `realises`.**
- **The whole model must satisfy the new cardinalities** before `save`/`scan`
  accepts it — for example a leaf Group needs at least one Service, an Entity
  needs at least one Value, and a Component needs exactly one `is-role` Role and
  at least one `realises`.

## v0.22.2

Patch release: no durable-spec model change.
