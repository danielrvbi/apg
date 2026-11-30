# APG Agent Guide

## Pipeline

Scanner (per language) → Rust ingestor → `apg/.trans/db.lbug`, the one derived
database (assembled from the scanned code and the durable `apg/layers/**` node
files — the system of record at rest).

- The **scanner** (Go: `src/golib/main.go`, Java: `src/javalib/CallGraphBuilder.java`,
  C++: `src/cpplib/main.cpp`, Rust: `src/rustlib/src/main.rs` — a standalone
  `rustfrontend` binary built on rust-analyzer's `ra_ap_*`-era engine crates,
  pulled from the rust-analyzer repo at a pinned release tag, TypeScript:
  `src/tslib/scanner.mjs` — a Node script using the official `typescript`
  compiler API, npm-installed with a committed `package-lock.json`, C#:
  `src/csharplib/Program.cs` — a standalone single-file `csharpfrontend` binary
  built on Roslyn `Microsoft.CodeAnalysis.CSharp` plus the Razor compiler: it is
  project-aware and Razor-compiling, claiming `.cs`/`.csx`/`.cshtml`/`.razor`,
  modelling each `.sln` and project as a module, resolving restored references
  offline and qualifying cross-project duplicate types (`CollisionQualifier`),
  Python: `src/pylib` — a
  standalone `pyfrontend` built on Astral's `ty`/Ruff engine crates, COBOL:
  `src/cobollib` — a standalone `cobolfrontend` binary with a hand-written
  COBOL parser, T-SQL: `src/sqllib/Program.cs` — a standalone single-file
  `sqlfrontend` binary built on `Microsoft.SqlServer.TransactSql.ScriptDom`
  (`TSql170Parser`), claiming `.sql` in any letter case and reading `.sqlproj`
  membership statically, PowerShell: `src/pslib` — a standalone `psfrontend`
  binary on the pinned `woodruffw-trough-tree-sitter-powershell` grammar,
  claiming `.ps1`/`.psm1`/`.psd1` in any letter case, the bundled
  structural scanner: `src/structlib` — a standalone `structfrontend` binary
  that graphs every tracked text/config/packaging file the code frontends don't
  claim, serving the Markdown stream (absorbing the retired `src/mdlib`
  Markdown frontend) plus the per-format structural streams — shell, YAML, JSON,
  TOML, XML (also claiming the MSBuild/.NET `.csproj`/`.vbproj`/`.vcxproj`/
  `.sqlproj`/`.props`/`.targets`/`.config`/`.resx` files), Dockerfile, Makefile,
  INI, the `.sln` solution-file stream `sln` — and residual `misc`, and the agent
  frontend: `src/agentlib` — a standalone `agentfrontend` binary that graphs the
  `.opencode/agents/` definition files (the distributed agents are `*.md`) as one
  `Agent` node per file, keyed by the extension-stripped file stem) parses a
  codebase and streams one JSON object per line to stdout — the **unified JSONL
  schema** (see `SPEC.md` §2). It emits
  *facts only*: declarations, references, edges. It never computes FQNs and
  never does graph assembly.
- The **ingestor** (`src/ingest.rs`) spawns the scanner, resolves identity
  (canonical FQN), builds the graph, and bulk-loads LadybugDB. The durable
  `apg/layers/**` node files are the system of record at rest;
  `apg/.trans/db.lbug` is the one derived representation — the query index and
  the code-identity/freshness source — rebuilt from the node files and the
  scanned code.
- Build: `build.rs` compiles the frontends (`gcc`/`g++` tree-sitter for C++,
  `go build` for Go, `javac` for Java, `cargo build` for the Rust frontend —
  `src/rustlib`, a separate Cargo project, pinned to a rust-analyzer release
  tag, `npm ci` for the TypeScript frontend — `src/tslib`, `cargo build` for
  the Python (`src/pylib`), COBOL (`src/cobollib`), PowerShell (`src/pslib`),
  bundled structural
  (`src/structlib`) and bundled agent (`src/agentlib`) crates, `dotnet publish`
  (self-contained single-file) for the T-SQL frontend — `src/sqllib`) and stages them to
  `target/<profile>/frontends`. The base `apg` binary itself is
  built against a prebuilt static liblbug plus `openssl@3` (no bundled
  LadybugDB and no `cmake`); the Homebrew `scanner` formula installs it together
  with the bundled `structfrontend` and `agentfrontend`, while the
  per-language frontends ship as their own formulae. Run a scan with
  `apg scan <dir>` (or the `apg_scan` tool). `apg` resolves frontends at
  runtime relative to the binary (`<exe_dir>/frontends` or
  `<exe_dir>/../libexec/frontends`) or via `APG_FRONTEND_DIR`.
  `APG_BUILD_FRONTENDS` (comma-separated: `go`, `java`, `cpp`, `rust`, `ts`,
  `csharp`, `struct`, `py`, `agent`, `cobol`, `sql`, `ps`; `0` to skip) limits what build.rs
  compiles — `struct` and `agent` are the bundled structural and
  agent-definition scanners.
- **Frontend dependency baseline.** Each frontend's build-time deps, scan-time
  deps (what must be on `PATH` when a user runs `apg scan`), and the engine pin
  that sets its language-version ceiling are declared on its solution container
  in the durable spec, and restated per frontend in README.md's *Frontend
  dependency contract* table. In brief: Go builds with Go ≥ 1.25 + network
  (`golang.org/x/tools v0.48.0`), needs `go` on `PATH`, and is bounded by
  `x/tools v0.48.0` jointly with the compiling toolchain's `go/types`; Java
  builds with `javac --release 21`, needs `java` (JDK ≥ 21), and is bounded by
  the runtime JDK's `javac`; C++ builds with `gcc`/`g++` and vendored
  tree-sitter, needs nothing at scan time, and is bounded by the vendored
  tree-sitter language ABI v15 + tree-sitter-cpp grammar content; Rust builds
  with stable Rust + network, needs `cargo`/`rustc`, and is bounded by
  rust-analyzer tag `2026-08-17` (0.0.348); TypeScript builds with `node` +
  `npm ci`, needs `node`, and is bounded by `typescript 5.9.3`; C# builds with a
  .NET SDK (`net9.0`) + NuGet, is self-contained at scan time, and is bounded by
  Roslyn `4.12.0` beside Razor `6.0.36` (`Microsoft.AspNetCore.Mvc.Razor.Extensions`,
  `Microsoft.AspNetCore.Razor.Language`, `Microsoft.CodeAnalysis.Razor`) — the
  Razor 6.0 language ceiling, with MVC5 `.cshtml` views compiled under the
  ASP.NET Core MVC configuration; it needs no tool at scan time and never runs
  MSBuild, `dotnet` or NuGet, reading restored references offline in order —
  `obj/project.assets.json`, then `HintPath` / the solution `packages/` folder,
  then the NuGet global packages folder — and framework packs from the dotnet
  root with the embedded net9 reference assemblies as fallback. Two variables
  override the framework roots: `APG_CSHARP_DOTNET_ROOT` (the dotnet root for
  framework packs) and `APG_CSHARP_REFASM_ROOT` (the .NET Framework Reference
  Assemblies root). Set non-empty, only the named root is read for that root
  lookup — no fallback to `DOTNET_ROOT`, `~/.dotnet`, the platform dotnet dirs
  or the Reference Assemblies dirs (a .NET Framework version missing under the
  named Reference Assemblies root still falls back to the
  `microsoft.netframework.referenceassemblies` package in the NuGet global
  packages folder, then the embedded reference assemblies); unset or empty keeps
  the default lookup (precedence: env var > default lookup); Python builds with stable Rust + network (git-pinned Ruff/ty
  crates) and needs no runtime at scan time, bounded by Ruff/ty tag `0.16.6`
  (`salsa 0.27`); COBOL (`src/cobollib`) builds with stable Rust + crates.io
  (`serde`/`serde_json`), needs nothing at scan time (a self-contained binary
  that never shells out), has no engine pin (hand-written parser), and is
  bounded by its dialect table — `cobol85` (default), `cobol2002`,
  `cobol2014`, `ibm`, with `cobol2023` refused; T-SQL (`src/sqllib`) builds
  with a .NET SDK (`net9.0`) + NuGet, is self-contained at scan time (it never
  runs MSBuild, `dotnet` or a database), and is bounded by ScriptDom
  `180.140.0`'s `TSql170Parser` (the SQL Server 2025 / Azure SQL ceiling);
  PowerShell (`src/pslib`) builds with stable Rust `1.100.0` + crates.io + a C
  compiler (which compiles the tree-sitter runtime and the woodruffw-trough
  grammar's generated C sources), needs nothing at scan time (the parser is
  statically linked, it never shells out, and its preflight tool set is
  empty), links exactly one crate exporting the C symbol
  `tree_sitter_powershell`, and is bounded by
  `woodruffw-trough-tree-sitter-powershell =0.1.6` on `tree-sitter =0.26.13`
  at parser ABI 15 (the grammar's PowerShell 7.5 syntax, workflow and DSC
  configuration syntax included). The bundled structural scanner (`structfrontend`,
  `src/structlib`, absorbing the retired `src/mdlib` Markdown frontend) builds
  with stable Rust + crates.io and needs nothing at scan time (it never shells
  out), bounded by `serde`/`serde_json`/`unicode-normalization` 0.1 with no
  language-version ceiling; it is not a per-language formula — the base
  `scanner` package ships it. The bundled agent frontend (`agentfrontend`,
  `src/agentlib`) also builds with stable Rust + crates.io (`serde`/
  `serde_json`), needs nothing at scan time (it never shells out), and has no
  language-version ceiling; like the structural scanner, it is not a
  per-language formula — the base `scanner` package ships it. The build
  toolchains are pinned in repo-visible files consumed by every
  frontend-compiling path, exact where the mechanism can enforce it: Rust
  `1.100.0` (the repo-root `rust-toolchain.toml`, covering the main build and every
  cargo frontend crate — `src/rustlib`, `src/pylib`, `src/structlib`,
  `src/agentlib`, `src/cobollib`, `src/pslib`) and Node on the `26.x` line
  (`src/tslib/package.json` `engines.node` range `>=26.8.1 <27`, enforced
  fail-closed by `engine-strict=true` in `src/tslib/.npmrc`; CI pins the exact
  `26.9.0`). Go is exact on the release Linux CI path (`GOTOOLCHAIN` +
  `actions/setup-go`, `1.27.1`) and a documented floor elsewhere —
  `src/golib/go.mod`'s `toolchain go1.27.1` directive bounds the bottle/ambient
  path, whose formula `depends_on "go"` is unversioned. The Homebrew `bottle`
  path's unversioned `rust`/`node` are the same shape: `rust` is not rustup and
  ignores the root `rust-toolchain.toml`, and `node` floats within the `26.x`
  line `engine-strict` admits — matching the pins in
  `.github/workflows/release.yml`.

### Development artifacts across worktrees (dev/test)

Point every development worktree of a checkout at one shared
`CARGO_TARGET_DIR`, so the frontends and their staging are built once per
checkout instead of once per worktree:

- `build.rs` resolves each standalone-crate frontend from
  `$CARGO_TARGET_DIR/release/<bin>` when that variable is set and non-empty,
  falling back to `src/<lib>/target/release/<bin>` otherwise. The
  `OUT_DIR`-based engines (Go, C++, Java, TS, C#, SQL) follow the shared
  target dir because their `OUT_DIR` lives inside it; staging lands in
  `<target-dir>/<profile>/frontends`, so `target/<profile>/…` in this guide
  means `$CARGO_TARGET_DIR/<profile>/…` when the shared dir is set.
- `APG_REBUILD_FRONTENDS=1` (or `true`, case-insensitive) forces replacement
  of each resolved artifact and its staged copy, so a shared target dir is
  refreshed without a manual `cargo clean`. Current limit: cargo may re-uplift
  a cached `deps/` binary rather than recompile when it considers the crate's
  inputs unchanged — the variable removes the artifact, it does not force
  `rustc` to re-run.
- Re-staging is driven by each frontend's **production** source tree only: the
  walk prunes every frontend's `tests/` directory and test-suffixed files
  (`tests.rs`, `*_test.go`, `*Test.java`, `*.test.ts`, `*_test.rs`), while a
  production file whose name merely contains "test" (e.g.
  `src/cpplib/self_test.h`) stays watched. The rerun set also carries
  `build.rs` and every production `src/ingest/*.rs` (`tests.rs` excluded); a
  changed `APG_BUILD_FRONTENDS` also re-runs the build script.
- `APG_FRONTEND_DIR` remains the runtime override for frontend lookup.

This is a dev/test arrangement only — the release install path and the
packaging formulae are unchanged.

## The installed binary is the contract — never self-host a change-set

`apg plan verify` and `apg project merge` are executed by the **installed** `apg`
binary. That binary is fixed, and its checks are **exact-match** against the graph
*it* builds. The change-set must therefore be expressible in the running binary's
vocabulary — **the parent can never depend on its future child**:

- **Never point a branch-built `apg` at the apg repo** — not to `scan`, not to
  `verify`, not to `merge`. The apg repo's own graph is (re)built by the installed
  release only, and only the installed release runs `project merge` on it.
  "Build the new binary and use it to finalise" is the oroboros — do not do it.
- **The plan and the durable spec use the running binary's FQNs.** Task targets,
  planned-node FQNs and `implemented-by` targets are the *language-agnostic code
  identities the installed binary renders* (`apg.cmd_scan`,
  `ts.apg-tsfrontend.declarations.collectFile`), never a rendering only the next binary
  produces. A change-set that alters how the *next* binary
  renders FQNs (e.g. language rooting) must not make the *current* plan or spec
  depend on that rendering; the next binary's tolerance
  (`layers::classify_code_ref`) resolves the same identities once it is released.
- **A durable artifact only the next binary can read is broken, not advanced** —
  fix it to the running vocabulary.
- **Realize planned nodes in the running binary's graph.** The verify gate
  realizes a planned node by the FQN the installed binary renders; once the code
  exists, the planned node is obsolete and must be removed — a child-rendered FQN
  (`rust.X`) will never realize against the bare graph (`X`) the installed binary
  builds.
- **Verify a change-set by tests, not by scanning the repo** — the unit/int
  default suite plus the opt-in e2e tier against scratch `/tmp` repos; the apg
  repo's own graph is a navigation aid.

### CLI

The project builds a single `apg` binary (package `apg`):

- `apg init [dir]` — create `apg/` (committed `config.json` carrying the
  binary-managed `version` field + gitignored `apg/.trans/`, `apg/.worktrees/`
  and `apg/.scratch/`), scaffold the repo `.gitignore` for `apg/.trans/`,
  `apg/.worktrees/` and `apg/.scratch/` (added if missing, other lines
  untouched), and install/update the opencode apg tool suite files into
  `~/.config/opencode/plugins/` + `~/.config/opencode/lib/`, merge
  `~/.config/opencode/package.json`'s `@opencode/plugin` dependency to this
  binary's embedded version (other entries preserved), and re-run
  `bun install` when the installed plugin version differs, plus the **nine
  distributed agents** — `codebase-navigator` (explore code
  structure through the graph and delegate spec/plan/agent work), `spec-writer`
  (author the durable spec through `apg_node`/`apg_edge`), `plan-writer` (author
  the phased plan through the `apg_plan_*` tools), `spec-review` (review the
  spec and attach Feedback), `plan-review` (review plan phases and their
  implementations), `implementation-phase-reviewer` (review a phase's code
  against its plan and spec), `agent-builder` (scaffold a repo's code-writer
  agents), `migration-agent` (migrate `apg/layers/**` to the running
  durable-spec model), and `researcher` (investigate a research question
  read-only and return a markdown result under `apg/.scratch/`) — into
  `~/.config/opencode/agents/`.
  Project-specific implementer/reviewer agents are installed into the project's
  `.opencode/agents/` by the **`agent-builder`** agent, never by init. If the
  project's `.opencode/` holds files that duplicate the installed suite
  (`~/.config/opencode/`), init prints a **loud warning** listing
  them — it never deletes anything. `apg init` is a main-checkout operation: it
  refuses a target inside a linked worktree, naming the main checkout to run it
  from.
- `apg scan [dir] [--language L[,L...]] [--exclude-path G]* [--module M]* [--no-build-scripts]
  [--no-progress] [--force] [--std D] [--copy-path P]* [blacklist...]`
  — run the pipeline; produces `apg/.trans/db.lbug` (derived from the durable
  `apg/layers/**` node files and the scanned code) and
  `apg/.trans/apg-frontend.log`. `--language` accepts one or more comma-separated
  languages (`java`, `go`, `cpp`, `rust`, `ts`, `csharp`, `py`, `cobol`, `sql`, `ps`); when omitted, `apg` auto-detects **every** language present and
  scans them all, merging their graphs into one database (a multi-language repo
  like a Go backend + TS frontend gets a single `apg/.trans/db.lbug`). Each frontend's
  opaque ids are namespaced per language (`--id-prefix`), and the ingestor
  classifies `code_type` and renders FQNs per record (a `lang_switch` control
  record precedes each frontend's stream). `--module` restricts the scan to the
  named directory and its subtree (repeatable): a relative value resolves
  against the canonicalised scan root, while an absolute value passes through
  unchanged; a value naming a missing directory or a non-directory fails the
  scan with a named error. Every frontend apg ships honours the flag — the code
  languages (`java`, `go`, `cpp`, `rust`, `ts`/`js`, `csharp`, `py`, `cobol`,
  `sql`, `ps`), the agent-definition frontend and every bundled structural
  stream (`md`, `sh`, `yaml`, `json`, `toml`, `xml`, `dockerfile`, `makefile`,
  `ini`, `sln`, `misc`). TypeScript is the one granularity exception: its arm
  selects whole npm packages, so a value at or above a package root selects
  that package's subtree, while a value inside a package (e.g.
  `packages/app/src`) selects nothing. `--no-build-scripts` is Rust-only
  (skip cargo build scripts and the proc-macro server); the Rust frontend
  requires a Cargo manifest (C++ tolerates bare dirs; Rust scans nothing
  without one; TS needs a `package.json`/`.ts`/`.tsx` sources, and `node_modules`
  is always skipped; C# claims `.cs`, `.csx`, `.cshtml` and `.razor` sources;
  COBOL claims `.cob`, `.cbl`, `.cobol` and `.cpy` sources in any case; SQL claims `.sql` sources in any case; PowerShell claims
  `.ps1`, `.psm1` and `.psd1` sources in any case). `--std <dialect>` is the COBOL dialect: `cobol85` (default),
  `cobol2002`, `cobol2014` or `ibm` (overrides `cobol.dialect` in
  `apg/config.json`; `cobol2023` is refused); `--copy-path <dir>` is a COBOL
  copybook search directory (repeatable). `--force` is a true rebuild: it discards `db.lbug` (with
  its `wal`/`shm` sidecars) before scanning, and bypasses
  the two reuse paths — the unchanged-tree fast path and the shared fact
  store's warm-cache and incremental fact reuse — so every frontend re-runs
  rather than assembling from recorded facts; the store itself and
  `apg/layers/**` (the system of record) are left untouched, and without the
  flag both reuse paths behave exactly as before.
  When stderr is a terminal, scan streams live progress to
  stderr (never `apg-frontend.log`): a `Scan running...` start line, one kind
  symbol per node — 🌍 Language, 📦 Module, 📄 File, 🧱 Struct, ⚙️ Function — and
  a closing per-language/per-kind summary carrying that legend inline; piped or
  redirected stderr is silent, and `--no-progress` silences the start line, the
  symbols and the summary.
- `apg query [--json] "<cypher>"` — read-only Cypher over `apg/.trans/db.lbug`
  (found by walking up from cwd); CSV with header row by default, `--json` for
  JSON rows.
- `apg node <sub> …` / `apg edge <sub> …` — the durable mutation surface:
  `node add|update|rm <layer> <type> <name>` writes/updates/removes one node
  file under `apg/layers/` (the file name is the identity; `add` refuses an
  existing FQN, `update` merges body/properties and is edge-preserving — the
  name is immutable); `edge add|update|rm <kind> <from> <to>` writes **both**
  endpoint files as one mutation (the out half in the source's file, the
  matching in half in the target's; `add` refuses a duplicate, `update` is
  properties-only). Guarded — requires a project context (a project worktree on
  its branch) and never runs on the repo's default branch. A durable mutation
  writes its node file, makes exactly one git commit and projects into the
  worktree database inside the blocking critical section of that one invocation
  — see *Sessions: per-invocation, read-only by default* below.
- `apg plan <sub> …` — the phased execution plan (transient, serialized to
  `apg/.trans/plans/<project>.jsonl`, branch-local): `add`
  (`add <project>` creates the plan, refusing when it exists; then
  `phase`/`task`/`planned` refuse an existing entity), `update` (`<project>
  [--title] [--strategy]`, or `phase <n>`/`task <phase> <k>`/`planned <fqn>`;
  edge-preserving, and sets/replaces a phase's `Satisfies`/`Gates` via
  `--satisfies`/`--prereq`), `rm`
  (`<project>|phase|task|planned [--force]`; refuses while dependents exist),
  `done`/`undone` (assertion-only), `note` (task notes — **banned**, see
  *Plan notes are banned* below), `complete`
  (milestone-only), `render`, `verify` (the pre-merge coherence gate; the
  binary applies nothing). A task's edge set is set with
  `--assigned-to <agent-fqn>` (exactly one Agent from the branch graph's
  roster), `--implements <component-fqn>`, and one repeated
  `--<kind>-<verb> <fqn>` flag per operation (`kind` is
  module/file/struct/function; `verb` is create/modify/delete/move/rename —
  `--module-create`, `--function-rename`, …), with
  `--target <destination-fqn>` supplying a renames/moves destination; `add`
  requires `--assigned-to`, while `update` takes the same task flags and leaves
  an omitted dimension unchanged (see *Plans, tasks & feedback*).
- `apg project <sub> …` — project contexts (worktrees, git2-operated), resolved
  through the main checkout's binary-owned project registry
  (`<main>/apg/.trans/projects.db`):
  `start <name>` (from the main checkout: worktree + branch + branch DB off
  the default branch, prints `apg/.worktrees/<name>`), `merge <name>` (from
  the main checkout: verify gate → merge → unguarded main rebuild; a rebuild
  that fails — a returned error or a panic — unlands the merge rather than
  leaving a stale main graph: the default branch is hard-reset to the
  pre-merge commit, the stale main derived index is discarded, and the project
  branch and worktree stay so re-running `apg project merge <name>` retries,
  with no manual main scan; a verify-gate staleness refusal names every
  differing freshness input as `differing: …`),
  `delete <name>` (from the main checkout: abandon a project — remove its
  worktree and delete its branch, discarding the branch's commits; refuses an
  invalid name, the default branch, a branch the main checkout has checked
  out, a missing project or mismatched worktree, and tracked uncommitted
  changes in the worktree),
  `claim <name>` (transfer an ownerless — or taken-over — project row's
  ownership to the calling session and print the previous owner, `none` when
  absent; an ownerless project refuses every project-bound use until claimed;
  refuses `main` and an unregistered name),
  `resolve <name>` (print exactly the registered worktree path for `<name>` and
  nothing else, suitable for shell capture; reads the main checkout's registry,
  so it works from the main checkout or inside any project worktree),
  `reconstruct` (rebuild the registry from the repository's `git worktree
  list` — the main checkout as `main` plus each linked worktree under its
  worktree name, each carrying its checked-out branch, no owner and a fresh
  creation time, replacing every stale row in one write).
- `apg review <sub> …` — the closed, coordinator-mediated writer↔reviewer
  feedback cycle over the transient `.trans` mirrors: `add`, `action`,
  `resolve`, `reject`, `list`. The owning writer returns an ACTIONED/WONT-FIX
  claim; the coordinator runs `action` after the shallow consistency check;
  only the reviewer resolves/rejects.
- `apg spec <sub> …` — the deterministic, read-only durable-spec lint:
  `lint [--tier requirements|domain|solution]` reads the durable node files
  and reports, as errors, the R3 rule (a node holds at most one note), the R4
  rule (a note's `details` edge names exactly one code FQN — never another
  note and never an authored-node FQN), the note-confinement rule (a note
  attaches only to implementation-layer code), the tier-1-3 body budget (one
  sentence of at most 244 characters), and the shared structural validator set
  the write path itself calls (the SPEC §4 edge-kind matrix, the event-only
  `publishes`/`subscribes` target rule, and the whole-model cardinalities);
  non-blocking R1/R5 wording advisories are emitted for tier-1-3 bodies
  (constraints exempt). `--tier` is cumulative: the named tier is checked
  together with every tier above it, including each coverage rule whose
  supplying tier is in scope; omitted, it checks every tier. It never writes,
  never reads the merge-base tree, and leaves the plan change-set
  delta/coverage gates to `apg plan verify`.
- `apg --version`, `apg --help`.

`apg init` also installs the **apg opencode tool suite** into the user-level
`~/.config/opencode/` (single-sourced from this repo's `opencode-suite/`, embedded in
`src/install.rs` via `include_str!`): `apg_scan`, `apg_query`, plus curated
abstractions over common lookups — `apg_find_symbol`, `apg_modules`,
`apg_module_files`, `apg_module_structs`, `apg_file_units`, `apg_file_path`,
`apg_methods`, `apg_struct`, `apg_json`, `apg_callers`, `apg_callees`, `apg_uses`,
`apg_unresolved`, `apg_hunk` — and the project/spec/plan/review suite:
`apg_project` (start/verify/merge/claim), `apg_node` / `apg_edge` (durable
node-file add/update/rm mutations), `apg_plan_add`
(the plan add/update/rm
authoring surface), `apg_plan` (+ phases/tasks/verify/done/undone/note/complete/
render), `apg_review` (+ add/action/resolve/reject), and the path-scoped
filesystem tools `apg_rm` / `apg_mv` / `apg_cp` (remove/move/copy that
self-enforce the acting agent's granted path scope and the project/worktree
boundary).
Shared plumbing
lives in `~/.config/opencode/lib/apg.ts`
(project resolution, `apg query`/`apg project`/`apg node`/`apg edge`/`apg plan`/`apg review` subprocess,
Cypher literal escaping). The suite's plugin dependency is `@opencode/plugin`
(opencode 2.x), installed with `bun install` (the suite's lockfile is
`bun.lock`); `apg init` writes the plugin's `package.json` naming that
dependency and runs `bun install` if needed.

Every suite tool, read and mutation alike, requires a `project` argument — a
**registered project name** — and has no `directory` or other path selector.
The shared plumbing resolves the name through the binary's
`apg project resolve <name>` and runs the real command with that worktree as its
working directory (the filesystem tools resolve their paths against it),
leaving the caller's cwd unchanged; an unregistered name is
refused, naming the registry and the registered projects. `apg_project`'s
`start` and `merge` are the one exception to that resolve step: both are
main-checkout operations and run from the main root the caller's load location
resolves. The curated lookup tools resolve a stored repo-relative identity
(`File.fqn`, a symbol's `path`) to an absolute path under the resolved worktree
at the tool boundary — the raw `apg_query` returns the stored form unchanged —
and the lookup tools that filter by code type take an optional `codeType`
(default: all code); exact-FQN tools hint when a lookup comes up empty
(overloads carry `(params)` suffixes).

The suite targets opencode **2.x** and installs at the opencode 2.x global
config root `~/.config/opencode/`; `apg init` neither reads nor writes the V1
user-level root. Each apg release line supports exactly one opencode major:
**apg 0.21.x** pairs with opencode **v1** only, and **apg 0.22.x and later** pairs with
opencode **v2** only — the `~/.config/opencode/` layout and the
`@opencode/plugin` dependency belong to the opencode-v2 line (0.22.x and later).

The `apg` binary is brew-installable via split formulae (tap
`https://github.com/antz29/apg.git`): the base `scanner` formula (the binary
plus the bundled structural scanner), and the per-language frontend formulae —
`apg-go`, `apg-java`, `apg-cpp`, `apg-rust`, `apg-ts`, `apg-csharp`, `apg-py`,
`apg-cobol`, `apg-sql`, `apg-ps` —
each dropping its artifacts into `$(brew --prefix)/share/apg/frontends` (the
`scanner` formula's `bin/apg` wrapper sets `APG_FRONTEND_DIR` to that dir).
On Linux there's a `curl | sh` installer (`install.sh` — installs the base
`apg` scanner binary and/or separate language frontends to `/usr/local` or `--user`'s
`~/.local`, layout `bin/apg` + `libexec/apg/`); the linux-release workflow
builds individual packages (`apg-linux-*.tar.gz`, `apg-<lang>-linux-*.tar.gz`)
plus `sha256sums.txt` per tag.
In the repo itself, run it via `cargo run -- scan <dir>` or
`target/debug/apg scan <dir>`.

The **project registry** (`<main>/apg/.trans/projects.db`) is the main
checkout's binary-owned, local, disposable index mapping a project name → its
worktree, branch, owning session and creation time. `apg init` registers the
built-in `main` row (a re-init refreshes it in place, clearing the owner and
keeping its original creation time); `apg project start` records the new
project's row with the caller's `APG_CALLER_SESSION` as owner and refuses a
name that already has a row, naming the registered worktree (repair stale rows
with `apg project reconstruct`); `merge` and `delete` remove the row once they
succeed — an absent row is a no-op, and a removal failure is only a warning, so
a completed operation is never turned red. One worktree belongs to at most one
name. The registry is an index, not the authority: the git worktree and branch,
and the project's own `apg/` layout, remain what sessions operate on, and a
stale row is repaired with `apg project reconstruct`. The registry also
authorises project-bound use: a project-bound call is authorised only for the
row's owning session or a session in that session's parentID chain; the
built-in `main` row is readable by every session, and an ownerless row refuses
project-bound use until `apg project claim`.

#### Sessions: per-invocation, read-only by default

Every database access goes through a **per-invocation session**: each `apg`
invocation opens the worktree `apg/.trans/db.lbug` **read-only**, does its work
and exits. There is no daemon, no socket and no `apg session` subcommand — the
invocation itself is the session, and it is the only opener.

- **A durable write upgrades the same invocation.** `apg node add|update|rm` /
  `apg edge add|update|rm` reopens the database for writing under the
  **blocking** worktree flock: if another writer holds it the command **waits**
  (never `EAGAIN`/fail-fast), so concurrent writers queue instead of failing.
- **One critical section.** Inside the lock the invocation performs the
  node-file write, then **exactly one git commit**, then the database
  projection — in that order — and releases the lock, dropping back to
  read-only (or exiting). Nothing is written to `apg/layers/**` or the database
  outside that critical section, and there is no save/pending state to flush
  later.
- **No lifecycle.** There is no `apg session start|save|end|abort`, no
  `apg_session` suite tool, and `apg session save` is removed (not a no-op):
  the commit is part of the write. A write with no "started session" is
  impossible by construction, because the session is the only opener.
- **Scan and merge run between writes.** `apg scan` and `apg project merge`
  need no save+end — they simply run between writes, and the branch graph's
  freshness check is against the last commit.

## Test tiers & the tier-separable harness

Every test in the repo belongs to exactly one of three tiers, defined by the law
`global.constraint.test-tier-boundaries`:

- **unit** — exactly **one** unit under test, everything else faked; **pure
  in-memory** (no filesystem, database, git or process).
- **int** — **two or more** units wired together; still **pure in-memory**
  (filesystem/database/git/process faked).
- **e2e** — one or more units with **real I/O of any kind**. By definition:
  any filesystem access (**including `std::env::temp_dir()`/`TempDir`**), opening
  `db.lbug`, any git operation, or any process spawn is **e2e**, whatever the
  test is named or wherever it lives. The body wins over any name or evidence
  list — if it does real I/O, it is e2e.

**Test layout.** The **unit/int** tiers live in a sibling `src/<module>/tests.rs`
(or `src/tests.rs` for the crate root), reached by a `#[cfg(test)] mod tests;`
declaration in the production module — the frontend crates' library roots
included (`src/structlib/src/tests.rs`, `src/pylib/src/tests.rs`,
`src/agentlib/src/tests.rs`, `src/cobollib/src/tests.rs`,
`src/pslib/src/tests.rs`). Every
unit/int test still sits in an inner `unit` or `int` submodule, so libtest's
path filter selects a tier (`…::tests::unit::`, `…::tests::int::`). The **e2e**
tier moved OUT of the production module tree into the crate's own top-level
`tests/<module>_e2e.rs` integration crate — the root crate's `tests/*_e2e.rs`
(e.g. `tests/main_e2e.rs`, `tests/splice_e2e.rs`) plus the frontend crates'
`src/structlib/tests/structlib_e2e.rs`, `src/pylib/tests/pylib_e2e.rs`,
`src/agentlib/tests/agentlib_e2e.rs`, `src/cobollib/tests/*_e2e.rs` and
`src/pslib/tests/pslib_e2e.rs`. Each
is wrapped in `mod e2e`, so its libtest paths are `e2e::…` (no longer
`tests::e2e::…`); the root, structlib and pylib e2e files share their crate's
`tests/common/mod.rs`, while the agentlib, cobollib and pslib e2e files hold their
helpers in the same file, outside `mod e2e`. Every **e2e** test also
carries `#[ignore = "e2e tier: …; run via cargo test-e2e"]`, so a plain
`cargo test` can never reach it. Each tier submodule starts with `use super::*;`.

**Helpers stay out of tiers.** Only `#[test]` functions move into a tier. Every
non-test helper/fixture/builder/test-util is never moved into a tier and never
duplicated per tier; a helper that sibling tiers — or the relocated e2e
integration crate — must reach now lives on the shared public library harness
`apg::testutil` (`src/testutil.rs`, an unconditional public module) or — for
the root, structlib and pylib crates — the crate's `tests/common/mod.rs`, and —
for the agentlib, cobollib and pslib crates — the e2e file itself, outside `mod e2e`;
never stranded in a production module's inline
`mod tests`. Clippy `-D warnings` is what catches a stranded or unused helper.

**A tier may select ZERO tests.** The repo has few genuine pure unit tests, and
no genuine 2+-unit pure tests at all, so an empty selection is a valid, named
invocation; a module with no test of a given tier simply omits that submodule.

**The four documented invocations** (aliases live in `.cargo/config.toml`):

```sh
cargo test --lib    # DEFAULT GATE: unit+int only, seconds, e2e unreachable
cargo test-unit     # unit tier only     (= cargo test tests::unit::)
cargo test-int      # int tier only      (= cargo test tests::int::)
cargo test-e2e      # e2e tier only, opt-in (= cargo test e2e:: -- --ignored --test-threads=4)
```

The `--test-threads=4` bound is **required**, not cosmetic: lbug reserves ~8 TiB
of virtual address space per `Database`, and the heavy `tests/splice_e2e.rs`
exhausts the process address space at libtest's default thread count (`Buffer manager exception: Mmap for size 8796093022208 failed`) while
passing at `--test-threads=4` with byte-identical test bodies. The alias is one
libtest process; the gate's e2e step is the per-binary runner described below,
which keeps the same thread default (4) and caps the heavy binaries lower.

`cargo test --lib` runs the lib target's **unit+int** tiers only and stays
seconds-fast: the e2e tests are `#[ignore]`d and live in the per-crate
`tests/*_e2e.rs` integration crates under `mod e2e` (`e2e::…`), so they are
excluded from and unreachable through the default gate (the lib target links no
test target under `tests/`). **e2e is the FINAL gate only** and obeys
`global.constraint.no-real-project-test`: the candidate binary is exercised
against a scratch `/tmp` git repo, never a real project (see below).

**The repo gate is `scripts/gate.sh`** — the single gate command. It runs,
stopping at the first failure: `actionlint` over `.github/workflows/*.yml`
(skipped with a warning where the dev-machine tool is absent), a per-file
`ruby -c` over `Formula/*.rb`, the shell syntax check (`sh -n install.sh`
plus `bash -n` over each `scripts/*.sh`, the shell chosen per file by its
shebang), `cargo fmt --check` → `cargo check --all-targets` → `cargo clippy
--all-targets -- -D warnings` → `cargo build` → `cargo test --lib` (the default
unit+int suite) → the `opencode-suite/node_modules` bootstrap from the
committed `opencode-suite/bun.lock` (run when the directory is absent or lacks
the type-check toolchain — typescript 5.9.3, @types/bun 1.4.5; skipped when
the toolchain is present) → the type check (the suite-local `tsc --noEmit -p
opencode-suite/tsconfig.json` over `opencode-suite/tools/**`) → `bun test` (in
`opencode-suite/`) → `node --test` (in `src/tslib/`). `scripts/gate.sh --e2e`
and `scripts/gate.sh --e2e-full` both append the e2e tier through the per-binary
runner `bash scripts/test-e2e.sh`, and differ only in that runner's selection.
`--e2e` is the **hermetic** selection — the built `apg` binary alone — so a
scenario that needs a per-language frontend (an acceptance scan spawning
`gofrontend`/`pyfrontend`/…) or the pinned-scale 50k-file rescan is excluded;
`--e2e-full` is the **complete** selection, running every e2e scenario (the
real-frontend acceptance scans and the pinned-scale rescan included). The runner
builds every discovered `*_e2e` test binary once (`cargo test --no-run`, so a
new `tests/foo_e2e.rs` joins automatically) and runs each as its own process
under a bounded pool: `E2E_JOBS` concurrent binaries (default `min(8, CPU
cores)`) at `E2E_THREADS` libtest threads each (default 4), heavy binaries
(`splice_e2e`) capped at `min(2, E2E_THREADS)`, one log per binary under
`target/e2e-logs/`, and a non-zero exit if any binary fails — and the
opencode-suite boundary e2e (`bun test tests/boundary.e2e.test.ts` against the
`cargo build` candidate; the boundary cases self-skip unless `APG_SUITE_E2E=1`)
on scratch `/tmp` repos only, never a real project. Unlike the single-process
`cargo test-e2e` alias (one libtest pool at `--test-threads=4`), the runner
gives each binary its own process and log; its bounded pool is also what keeps
concurrent `db.lbug` opens in check — many at once have been observed to flake
with LadybugDB `Mmap ... failed`. It is **run-only for
every agent except `build-implementer`, which owns `scripts/**`** and may
change a step — the safety property is that no *other* agent can rewrite the
gate beneath itself while it is running.

**The frontend crates are separate cargo projects** (there is no root
`[workspace]`), so their tiers are run from their own directories, never by the
root gate: `(cd src/structlib && cargo test)` /
`(cd src/structlib && cargo test e2e:: -- --ignored --test-threads=4)`, and
likewise `src/pylib`, `src/agentlib`, `src/cobollib` and `src/pslib`
(`cargo test --manifest-path src/cobollib/Cargo.toml` /
`cargo test --manifest-path src/cobollib/Cargo.toml e2e:: -- --ignored --test-threads=4`,
and `cargo test --manifest-path src/pslib/Cargo.toml` /
`cargo test --manifest-path src/pslib/Cargo.toml e2e:: -- --ignored --test-threads=4`).
The opt-in COBOL cobc agreement and budget e2e
(`src/cobollib/tests/cobollib_cobc_e2e.rs`) needs
`cargo build --release --manifest-path src/cobollib/Cargo.toml` first (it
fails when the release `cobolfrontend` is missing) and GnuCOBOL `cobc` on
`PATH` or named by `APG_COBC`; it skips only when `cobc` is missing or
unrunnable. The T-SQL frontend's test project is a .NET project, not a cargo
crate: `dotnet run --project src/sqllib/tests/SqlFrontend.Tests.csproj` runs
its tiers, likewise outside `scripts/gate.sh`. Wiring those invocations into
`scripts/gate.sh` has not been done (`scripts/**` is **run-only for every
agent except `build-implementer`, which owns it** and may change a step), so the
root `scripts/gate.sh` does NOT run them — invoke them yourself when a change
touches a frontend crate.

Listing quirks (verified): `cargo test -- --list` **includes `#[ignore]`d
tests**, and `cargo test-e2e -- --list` mis-composes to a double `--` and
*executes* the e2e tier instead of listing it — to list the e2e tier use the raw
form `cargo test e2e:: -- --ignored --list`.

**Release gate note.** The release-version guard tests
(`cargo_manifest_and_lockfile_declare_release_version`,
`readme_documents_release_version`) read `Cargo.toml`/`Cargo.lock`/`README.md`
from disk, so they are **e2e** and are **no longer run by a plain `cargo test --lib`**.
The default gate stays fast and the guard is exercised by the opt-in e2e tier.
The release gate is therefore `scripts/gate.sh --e2e-full` — the complete e2e
selection, which runs the guard; see the release section below.

**Self-contained e2e.** The whole test suite is self-contained
(`global.constraint.self-contained-tests`): every e2e scenario builds its own
scratch `/tmp` git repo (or synthetic `target/`/DB tree) and drives the candidate
binary against it. No test reads `$HOME`, an external checkout, or any other
developer-local path, so `cargo test-e2e` needs no `cargo build --release` —
`cargo build` (debug) is enough.

**Tests are graph-visible.** `apg/config.json` now carries an explicit `test`
type whose globs (`tests/**`, `**/tests/**`, `**/tests.rs`, `**/*.test.ts`,
`**/*.test.tsx`, `**/*_test.go`, `**/*Test.java`, `**/*Tests.java`,
`**/*_test.rs`) classify the relocated tests as `code_type = 'test'`, so tests
are queryable with `WHERE f.code_type = 'test'` while production modules stay
`src`.

**Fixture database configuration.** The engine default reserves ~8 TiB of
virtual address space per `Database`, which a fixture does not need and a test
process cannot afford many times over, so an in-process test fixture that opens
a database directly uses a fixture-sized config:

- The production `SystemConfig` builder is
  `apg::artifacts::db::system_config(read_only)`: it reads `APG_DB_MAX_SIZE` (a
  byte size — a plain integer or a binary `K`/`M`/`G` suffix in either case,
  which must be a power of two and at least 8 MiB), `APG_DB_BUFFER_POOL` (bytes)
  and `APG_DB_THREADS` (count) and folds them in through `apply_db_overrides`.
  With all three unset it returns the engine default unchanged (the caller's
  `read_only` flag included), so production behaviour is identical. The one
  exception is the scan pipeline's full-load `Database::new`, which
  `run_pipeline` always opens at the engine default.
- In-process test fixtures never touch the process environment (a process-wide
  `set_var` is banned under edition 2024 and would leak across parallel tests):
  `apg::testutil::fixture_db_config()` is a process-wide `OnceLock` built once
  from `apply_db_overrides(SystemConfig::default(), "1G", 128 MiB, 2)` — a
  1 GiB ceiling, a 128 MiB buffer pool and 2 threads. A read-only fixture open
  adds `.read_only(true)`.
- A spawned CLI child inherits the same fixture-sized overrides per child:
  `ApgCommand::command` sets all three on the child unless the variable is
  already present in the parent, and an explicit `ApgCommand::env` still wins.
- Never reopen an existing database with a ceiling below its current size; test
  databases stay far below the 1 GiB ceiling. All of this is test-only — the
  production default is not lowered.

### Pre-change e2e baseline (dated snapshot — 2026-11-24)

This is the **pre-change** baseline for the test-speed work: later phases record
their own dated results rather than amending this one. It was taken at commit
`4ce88d08` (branch `test-speed`, toolchain pin Rust 1.100.0) over the gate
invocation `scripts/gate.sh --e2e` as it behaved at that commit — the cargo e2e
tier run as `cargo test e2e:: -- --ignored --test-threads=1` (`E2E_THREADS`,
default 1). Per-test wall times required `RUSTC_BOOTSTRAP=1` and `-Z
unstable-options --report-time` (stable refuses `--report-time`).

**Tier total.** 472 e2e tests, 452 passed; **≈1080 s (18.0 min)** at
`--test-threads=1`. That figure is a **floor**: 20 tests short-circuited because
the staged `frontends/` directory lacked `rustfrontend`/`pyfrontend` (main_e2e
14, splice_e2e 5, plan_cmd_e2e 1). The frontend-crate e2e tiers
(`src/{structlib,pylib,agentlib,cobollib,pslib}`) run outside the root gate and
are not counted.

**Top 20 by wall time** — 391.4 s total, ≈36 % of the run:

| test (binary: name) | s |
|---|---|
| main_e2e: `acceptance_one_file_rescan_stays_under_the_value_threshold` | 76.305 |
| ps_scan_e2e: `parity_cross_file_collision_rerenders` | 42.276 |
| main_e2e: `scan_then_immediate_plan_verify_treats_the_branch_graph_as_fresh` | 39.729 |
| sql_scan_e2e: `incremental_scan_equals_full_scan` | 23.730 |
| ps_scan_e2e: `parity_new_exporter_resolves_unchanged_caller` | 20.934 |
| ps_scan_e2e: `parity_renamed_unit_callers_reresolve` | 20.915 |
| ingest_e2e: `splice_path_is_taken_and_equals_a_full_rebuild` | 19.845 |
| main_e2e: `scan_and_query_recover_a_pending_state_or_shape_changed_database` | 16.592 |
| sql_scan_e2e: `tracked_sql_only_and_deletion_equal_full_scan` | 15.227 |
| main_e2e: `acceptance_targeted_rescan_equivalence_leaf_body_signature_rename` | 14.242 |
| ps_scan_e2e: `file_dependency_edges_survive_full_and_spliced_builds` | 13.257 |
| csharp_scan_e2e: `global_namespace_types_scan_end_to_end` | 11.899 |
| ps_scan_e2e: `parity_removed_collision_drops_suffix` | 11.376 |
| git_e2e: `staleness_line_agrees_with_is_fresh` | 11.198 |
| project_cmd_e2e: `merge_strength_refuses_a_component_without_an_implemented_by_claim` | 10.419 |
| git_e2e: `refusal_message_names_each_differing_freshness_input` | 10.183 |
| splice_e2e: `batched_dml_statement_count_is_bounded_and_size_independent` | 8.679 |
| main_e2e: `metadata_mutations_are_immediately_queryable_without_a_scan` | 8.297 |
| git_e2e: `staleness_line_names_each_differing_freshness_input` | 8.207 |
| node_cmd_e2e: `node_rm_warns_on_outstanding_feedback_and_keeps_the_record` | 8.123 |

**Per-binary totals (tests / s):**

| binary | tests | s |
|---|---|---|
| main_e2e | 82 | 253.65 |
| ps_scan_e2e | 8 | 117.57 |
| plan_cmd_e2e | 56 | 115.12 |
| node_cmd_e2e | 45 | 102.06 |
| splice_e2e | 36 | 88.62 |
| project_cmd_e2e | 33 | 75.17 |
| git_e2e | 43 | 56.19 |
| artifacts_e2e | 26 | 52.56 |
| sql_scan_e2e | 6 | 48.80 |
| ingest_e2e | 29 | 31.87 |
| csharp_scan_e2e | 4 | 23.55 |
| layers_e2e | 33 | 22.97 |
| review_cmd_e2e | 11 | 21.67 |
| cobol_scan_e2e | 8 | 17.47 |
| spec_lint_e2e | 7 | 15.01 |
| progress_e2e | 5 | 14.58 |
| testutil_e2e | 2 | 8.73 |
| load_e2e | 8 | 6.26 |
| cache_e2e | 6 | 3.08 |
| incremental_e2e | 6 | 2.54 |
| degree_query_e2e | 1 | 2.15 |
| delta_e2e | 7 | 0.67 |
| version_gate_e2e | 8 | 0.01 |
| specs_e2e | 2 | 0.00 |

Batch-contended rows are inflated ~10–25 %, except main_e2e/splice_e2e, which
ran alone.

**Build vs run.** A clean `cargo build --tests` took **142 s** in an isolated
scratch target (a lower bound — frontend caches warm); the no-rebuild build was
**0.17 s** and `cargo test --no-run` **0.29 s**. The split is ≈**11.6 % build /
88.4 % run** against the ~1080 s run, so run dominates. There is **no shared
`CARGO_TARGET_DIR`** — the worktree uses its own `target/`.

**Fixture costs.** `touch_db` (`Database::new` + `create_schema`) ≈**0.6 s**,
upper bound **0.70 s** (the no-DB fixture floor is 0.016 s; a later
`ArtifactDb::open` ≈0.15 s each). One full in-process `scan_checkout`
≈**0.74–0.82 s** (fixture floor ≈0.02 s); the closest real-scan test —
`tests/main_e2e.rs`'s
`acceptance_scan_emits_per_phase_timing_report_with_fast_path_skip_marker`
(4-file fixture, 3 scans) — **3.75–3.89 s** total. The
`[timing]`/`[timing-json]` breakdown (contended) is that test's frontend-running
content-edit third scan (a warm re-scan of the unchanged fixture is the
freshness fast path and reports `frontend=0.000 s … frontend-skipped`):
**startup 0.879 s / frontend 0.163 s / ingest-assembly 0.0025 s / db-load
0.542 s**; the cold first scan's
`db-load` is a full load and is a **floor** at 0.54 s. The fixture timings above
are wall-clock measurements around `touch_db`/`scan_checkout`/the real scan
itself, not `[timing]` output, except the breakdown line which is read from that
scan's `[timing]`/`[timing-json]` records.

## Testing a new binary (scratch repo in /tmp)

**Never point a freshly built `apg` at the apg repo** (or any project you care
about). A candidate binary is exercised against a throwaway git repo under
`/tmp`, so `init` / `scan` / `project` / `merge` mutations never touch real
state; the apg repo's own graph is only ever rebuilt by the installed (released)
binary. This covers generated agents too: the apg repo's own
`.opencode/agents/**` are (re)generated with the installed release, not by an
in-tree project.

This is the **parent-cannot-depend-on-the-child** rule: the change-set is
finalised with the installed binary, so nothing it must read — plan targets,
planned nodes, `implemented-by` targets — may be written in a future binary's
FQN rendering. See *The installed binary is the contract* above.

1. **Build the candidate.** `cargo build` produces `target/debug/apg` and
   stages the frontends to `target/debug/frontends`, so the binary finds them
   automatically (no `APG_FRONTEND_DIR` needed). Always invoke it by full path
   (`"$BIN"`) — never a bare `apg`, which resolves to the brew-installed
   release:

   ```sh
   BIN="$PWD/target/debug/apg"
   ```

2. **Spin up a scratch repo with at least one real source file.** The source
   matters: `apg project merge` rebuilds the main graph after merging and
   **self-cleans only on success**. A rebuild that fails — a returned error or
   a panic — unlands the merge instead of leaving a stale main graph: the
   default branch is hard-reset to the pre-merge commit, the stale main derived
   index (`apg/.trans/db.lbug`) is discarded, and the project branch and
   worktree stay so re-running `apg project merge <name>` retries — no manual
   main scan. A source-less repo therefore fails the rebuild and keeps the
   worktree and branch (the retry fails the same way until a source exists).

   ```sh
   BASE=/tmp/apg-spin              # throwaway; rm -rf when done
   rm -rf "$BASE"; mkdir -p "$BASE"; cd "$BASE"
   git init -q -b main
   git config user.email apg@localhost; git config user.name apg
   printf 'package main\n\nfunc main() {}\n' > main.go
   git add -A && git commit -q -m init
   ```

3. **Init with an isolated HOME** so the suite install `apg init` performs
   lands in a scratch `~/.config/opencode` instead of your real one, then commit
   the scaffold:

   ```sh
   HOME=/tmp/apg-home "$BIN" init .   # writes apg/config.json at the binary's version
   git add -A && git commit -q -m "apg init"
   ```

   The new `apg/config.json` carries the binary's version; the version gate
   (`apg scan` / `apg project start`) **blocks unless layout and binary share
   major.minor**, so re-run `apg init` after a version bump.

4. **Exercise the lifecycle** — the scratch repo is a real project:

   ```sh
   "$BIN" scan .                             # main must have a current scan: start copies it
   "$BIN" project start demo                 # worktree + branch + branch DB copied from main's scan
   cd apg/.worktrees/demo
   "$BIN" node add requirements requirement demo-req --body "…"
   "$BIN" node add domain service demo-svc --body "…"
   "$BIN" edge add driven-by domain.service.demo-svc requirements.requirement.demo-req
   "$BIN" node add requirements requirement demo-req --body dup  # must refuse (use update/rm)
   "$BIN" plan add demo --title Demo --strategy "…"
   "$BIN" plan add demo phase 1 --title P1 --deliverable "…" --satisfies demo-req
   "$BIN" plan verify demo                   # pre-merge coherence gate
   cd ../..
   "$BIN" project merge demo                 # verify → merge → main rebuild → self-clean
   ```

5. **Clean up.** `rm -rf /tmp/apg-spin /tmp/apg-home` — nothing in the apg repo
   was touched.

Traps the gate enforces that surprise first-timers: `project merge` refuses with
*"no plan for project …"* until `apg plan add <project>` has run; durable
`node`/`edge` mutations refuse on the default branch (author **inside** the
worktree); and a refused merge leaves the worktree and branch untouched, while a
merge that fails **after** landing is unlanded the same way — the default branch
is hard-reset to the pre-merge commit, the stale main derived index is
discarded, and the worktree and branch stay so `apg project merge <name>`
retries with no manual main scan. A staleness refusal and the scan preamble name
every differing freshness input as `differing: …`.

## Deploying a release (cutting a tag)

Releases are cut by pushing an annotated `vX.Y.Z` tag; `release.yml` builds the
ARM bottles and the x86_64/aarch64 tarballs, then a single publish job creates
the release as a draft, attaches every asset, and publishes it.

**Published releases are immutable.** A release's tag and its assets are final
once published: never move the tag, and never overwrite, re-upload, or otherwise
mutate a published release's assets. If a release is wrong or incomplete — a
failed build, a missing platform, a bad artifact — cut a new patch version
through the normal flow; `latest` moves to it and the superseded release is left
exactly as published.

**Order matters — the formulae must point at the new version before the tag.**
The Linux job checks out the tag and builds its source, so the tarballs are
always correct. The **bottle** job does *not* build from the tag: it builds via
the Homebrew tap formulae on `main`, so the formulae must already point at the
new version *before* the tag is pushed. Tagging first, with the formulae still
on the old version, ships stale `OLD-version` bottles.

Forward release (the `scripts/release.sh <version>` helper automates steps 4–5):

1. **Gate green**: run `scripts/gate.sh --e2e-full` — the single gate command and
   the runnable entry point (the gate is one granted command; env-prefixed
   variants of a step match no allow rule). It provisions the untracked
   `opencode-suite/node_modules` — which the `bun test` step's
   `@opencode/plugin` dependency needs — from the committed
   `opencode-suite/bun.lock` when the directory is absent or lacks the
   type-check toolchain (typescript 5.9.3, @types/bun 1.4.5), so no prior
   install is required; to run the JS suites outside the gate, `bun install`
   inside `opencode-suite/` is the documented alternative. The gate runs,
   stopping at the first failure: `actionlint` over `.github/workflows/*.yml`
   (skipped with a warning where the dev-machine tool is absent) → a per-file
   `ruby -c` over `Formula/*.rb` → the shell syntax check (`sh -n install.sh`
   plus `bash -n` over each `scripts/*.sh`, per shebang) → `cargo fmt --check`
   → `cargo check --all-targets` → `cargo clippy --all-targets -D warnings` →
   `cargo build` → `cargo test --lib` (the unit+int default suite) → the
   `opencode-suite/node_modules` bootstrap (when the directory is absent or
   lacks the type-check toolchain) → the type check (the suite-local
   `tsc --noEmit -p opencode-suite/tsconfig.json` over
   `opencode-suite/tools/**`) → `bun test` (in `opencode-suite/`) →
   `node --test` (in `src/tslib/`), and
   `--e2e-full` appends the complete e2e tier (run by the `scripts/test-e2e.sh`
   per-binary runner — every e2e scenario, the real-frontend acceptance scans
   and the pinned-scale rescan included) and the opencode-suite boundary e2e. In
   practice that means `cargo build` first, then the default unit+int suite and
   the **complete e2e tier** pass (not just `cargo check`). `cargo test --lib` is the fast unit+int default gate
   and does **not** run the release-version guard: those tests read
   `Cargo.toml`/`Cargo.lock`/`README.md` from disk and are therefore **e2e**, so
   the guard runs only under the complete e2e tier
   (`cargo test-e2e`, `cargo test e2e:: -- --ignored`, or the gate's
   `--e2e-full`) — a stale `RELEASE_VERSION` literal ships the release HEAD red
   unless the complete e2e tier is run (the const lives in `tests/main_e2e.rs`).
   Build first because the cross-process tests spawn
   `target/<profile>/apg` (`src/testutil.rs`), which `cargo test --lib` alone does not
   rebuild: a stale artifact makes the session/lock tests fail against an old CLI
   with misleading errors.
2. **Bump the version** in `Cargo.toml`, `Cargo.lock`, the `RELEASE_VERSION`
   const in `tests/main_e2e.rs`, and README.md's `apg X.Y.x` / `--version X.Y.x`
   pins — the four surfaces the release-version guard tests read
   (`env!("CARGO_PKG_VERSION")` ties Cargo.toml to the const) — and write the
   release's `CHANGELOG.md` entry: a `## v<X.Y.Z>` heading above the existing
   highest version (newest-first), summarizing the release; add a
   `### Migration` subsection only when the release changes the durable-spec
   model (`apg init` slices those sections into `apg/migration-guide.md`).
   Once the new binary is installed, re-run `apg init` so the repo's own
   `apg/config.json` layout `version` shares its major.minor (the version gate
   blocks otherwise).
3. **Commit the release content** (the version bump + whatever ships in it).
   This commit is the **release HEAD**.
4. **Repoint every formula (the base `scanner` plus each per-language formula)** (`Formula/scanner.rb`, `apg-go`, `apg-java`,
   `apg-cpp`, `apg-rust`, `apg-ts`, `apg-csharp`, `apg-py`, `apg-cobol`, `apg-sql`,
   `apg-ps`):
   `tag:` → `vX.Y.Z`,
   `revision:` → the release-HEAD SHA, `root_url` →
   `releases/download/vX.Y.Z`, and bump each `rebuild N` by 1. Commit as
   *"Point formula revisions at the vX.Y.Z release HEAD"*.
5. **Annotated tag** pointing at the **release HEAD** (not the
   formula-revision commit): `git tag -a vX.Y.Z -m "apg X.Y.Z" <release-sha>`.
6. **Push (human-approved)**: `git push origin main` then
   `git push origin vX.Y.Z`. CI builds the bottles and the tarballs, then a
   single publish job commits the bottle sha256s to `main`, creates the release
   as a draft, attaches every asset, and publishes it.
7. **Verify the assets are the new version**: `gh release view vX.Y.Z` must list
   `*-X.Y.Z.arm64_sequoia.bottle.*.tar.gz` (NOT the previous version) plus the
   `apg-linux-*` tarballs. If the bottles show the old version, you tagged
   before step 4.

`scripts/release.sh` automates steps 4–5: it verifies the version is already
bumped and the tree is clean, rewrites every `Formula/*.rb`, commits the formula
revisions, and creates the annotated tag at the release HEAD. It **never
pushes** — push/tag remain human-approved acts (it prints the exact commands).

### Unified JSONL schema (abridged)

Node records:

```jsonl
{"type":"module","fqn":"github.com/foundry/flow"}
{"type":"file","path":"/abs/store.go","parent":"github.com/foundry/flow","start_line":1,"end_line":142}
{"type":"struct","id":"n12","parent":"...v1","name":"Error","path":"/abs/error.go","start":12,"end":300,"start_line":12,"end_line":45}
{"type":"function","id":"n13","parent":"...Store","name":"ComputeContentHash","params":["[]byte","int"],"file":"/abs/store.go","path":"/abs/store.go","start":1,"end":99,"start_line":34,"end_line":99}
{"type":"unresolved","fqn":"fmt.Errorf","category":"stdlib"}
```

Edge records:

```jsonl
{"type":"contains","from":"n12","to":"n13"}
{"type":"calls","from":"n13","to":"n14"}
{"type":"uses","from":"n13","to":"n12"}
{"type":"unresolved_call","from":"n13","to":"fmt.Errorf","target_type":"context.CancelFunc"}
{"type":"unresolved_use","from":"n13","to":"protoimpl.Pointer"}
```

- `id` is a scanner-local opaque counter (`n1`, `n2`, …); edges reference
  project nodes by `id`, unresolved targets by `fqn`. The ingestor maps `id`s
  to canonical FQNs. `code_type` is **not** emitted by scanners — the ingestor
  computes it from `path` + `apg/config.json` (`src/classify.rs`).
- `apg scan` injects a control record before each frontend's stream in a
  multi-language scan: `{"type":"lang_switch","language":"go"}`. The ingestor
  uses the current language for `code_type` classification and FQN rendering,
  and `--id-prefix` (per-frontend, `g1`/`t1`/…) keeps opaque ids unique across
  merged streams.
- Line numbers (`start_line`/`end_line`) are computed by the scanners (Go and
  C++ from byte offsets, Java from javac's UTF-16 char positions), never
  derived from bytes ingestor-side. `file` nodes (emitted one per scanned
  source file, including files with no declarations) carry `1..total-lines`;
  the scanner also sets the file's `parent` module.

### FQN convention (rendered ingestor-side, SPEC §4)

Every code FQN is **language-rooted** (PHASE_09): the ingestor materialises one
`Language` node per `lang_switch` stream (its FQN is the bare language id, e.g.
`rust`) and roots every module FQN under it. `<language-id>` is the stream's
declared id verbatim: the code frontends' `go`/`java`/`cpp`/`rust`/`ts`/`js`/
`csharp`/`py`/`cobol`/`sql`/`ps`, the agent frontend's `agent`, and the bundled structural
scanner's `md`/`sh`/`yaml`/`json`/`toml`/`xml`/`dockerfile`/`makefile`/`ini`/
`sln`/`misc` — the twenty-three ids `layers::LANGUAGE_ROOTS` names (see
`src/layers/code_refs.rs`, mirrored by `src/ingest/` and
`src/incremental/language.rs`).

| kind | FQN |
|---|---|
| language root | `<language-id>` — the bare `lang_switch` id (e.g. `rust`); `Language —Contains→ Module`, plus `Language —Contains→ File` for a namespace-less C# file |
| module | `<language-id>.<module-identity>` — the frontend emits the identity verbatim, the ingestor roots it (`rust.apg`, `py.pkg.sub`, `ts.@co/ui`, `md.<repo-relative-dir>`; a path identity is rendered repo-relative to the git toplevel / scan root) |
| struct | `parent.name` — `parent` is the rooted module/scope FQN |
| function (unique in scope) | `parent.name` |
| function (overloaded) | `parent.name(T1,T2,...)` — erased, comma-separated params |
| Go `init` | `parent.init#<file-basename>` |
| TypeScript | `<language-id>.<pkg.relpath.name>` — the rooted npm package + dot-path prefix per ES-module file (`ts.@co/ui.src.components.Button.Button`); TS getters/setters land as overloads (`diameter()` / `diameter(number)`) |
| C# | solution module `csharp.<repo-relative .sln path>`; project module `csharp.<repo-relative project path>` (path kept whole, contained by every listing solution; an unlisted project sits at the `csharp` root); declarations keep namespace-based FQNs, a cross-project duplicate only taking the collision-qualified `csharp.<project path>.<Namespace>.<Type>`; a global-namespace type is `csharp.<Type>` (members `csharp.<Type>.<member>`), and one declared in more than one compilation is qualified directly under its project module as `csharp.<repo-relative project path>.<Type>`, no namespace segment (projectless members keep `csharp.<Type>`); a file several projects compile is emitted once under one owning project; a namespace-less C# file (declaring no namespace, owned by no project module) is contained directly by the `csharp` Language root; the first listed target framework is compiled |
| PowerShell | module `ps.<identity>` rendered verbatim — a manifest module is its whole repo-relative `.psd1` path, extension included; any other file's module is its repo-relative directory, the repository root rendering as `ps.`, so a script Struct directly in the root module is `ps..<name>`; each `.ps1`/`.psm1` file is one script Struct named by its path relative to its module's base directory, and a script Struct whose base-relative FQN equals another script Struct's or a PowerShell Module's is named `<base-relative path>//<repo-relative path>`; a script's top-level statements are one Function named `<script>` under its script Struct; each function/filter/workflow is a Function and each class/enum a Struct under the script Struct, a class method a Function under its class Struct and a constructor its Function named `new`; every member of a same-name class-member group of two or more renders the overloaded form `M(T1,T2)` — each typed parameter as the type written inside its brackets, an untyped parameter as `object`; a class/enum Struct whose FQN equals another PowerShell Struct's or Module's, and a Function whose FQN equals another Function's or any PowerShell Struct's or Module's (or either one that already ends in `//<repo-relative path>:<digits>`), appends `//<repo-relative path>:<unit ordinal>` — so for `class Foo` and `function Foo` in one script only the Function is suffixed and the Struct stays plain — the unit ordinal being its 1-based position among its file's class/enum Structs and Functions (methods included) by start offset, with `<script>` first |
| agent | `agent.<file-stem>` — one per `.opencode/agents/` definition file, at its repo-relative path and line span |

A `File` FQN is its repo-relative path (relative to the git toplevel, or the
scan root outside a repo) and an `UnresolvedTarget` FQN is a foreign symbol
name, or a `<nameless@…>` site sentinel for a nameless callee — neither is
language-rooted.

Because the language roots are disjoint, a cross-language module/symbol FQN
collision is impossible by construction (`rust.apg` and `py.apg` both survive).

Overloads are grouped by `(parent, name)`; any group of size > 1 renders every
member with the `(params)` suffix. A code identity a source path repeats is one
declaration streamed twice and is admitted once; a residual same-kind FQN
collision between two source paths fails loudly (panics), naming both
contributing source paths, rather than silently overwriting.

## LadybugDB Tooling

> **LadybugDB is a real, actively-developed project** — the successor to
> [KuzuDB](https://github.com/kuzudb/kuzu) (formerly known as Kuzu; ~6k commits,
> MIT-licensed, live releases). Do **not** assume it's fake or obsolete. Before
> dismissing it, read https://github.com/LadybugDB/ladybug (README, releases,
> docs at https://docs.ladybugdb.com) for current info — installable via
> `pip install ladybug`, `npm install @ladybugdb/core`, `cargo add lbug`, or the
> Go/Java/C++/CLI binaries.

The workspace has a LadybugDB graph database at `apg/.trans/db.lbug` containing the parsed codebase. Interact via the `apg_query` tool — a Cypher-like query interface. The dialect below is the pinned `lbug = "=0.22.3"` engine's (`Cargo.toml`); an installed binary may link an older engine.

### Query syntax

- Only `MATCH/RETURN` Cypher (no raw SQL). End with `;` (tool adds it if missing).
- Backtick parser-reserved words used as identifiers — `end` and `group` are the
  two that collide with APG's schema: `` n.`end` ``. The reserved set is much
  larger (`order`, `all`, `any`, `case`, `exists`, `index`, `table`, `null`,
  `true`, `false`, `starts`, `ends`, `where`, `when`, `then`, `else`, `union`,
  `with`, `optional`, `profile`, …), while ordinary keywords (`limit`, `match`,
  `return`, `set`, `count`, `skip`) are legal identifiers and need none.
- `labels(n)` works but returns a **string**, not a list (`size(labels(n))` is the
  string length); use `label(n)`, or `collect(DISTINCT label(x))` for a list.
  `n._LABEL` or `r._LABEL` does **NOT** work.
- `count(*)` works. Prefer it over `count(r)`.
- `ORDER BY`, `SKIP`, `LIMIT` work; there is no `OFFSET`.
- **No `GROUP BY`** — grouping is implicit (every non-aggregate in the projection
  is a grouping key); `GROUP BY` is a parse error.
- `collect()` over zero rows is `[]` on the pinned engine, not NULL — the NULL
  result belongs to the older 0.19.1 engine.
- `ORDER BY` takes an alias or expression, **never a position** — `ORDER BY 2`
  silently sorts by the constant. After `WITH`, `ORDER BY` must be followed by
  `SKIP` or `LIMIT`.
- No `JOIN` keyword (joins are implicit through shared variables) and no
  free-standing subqueries; `EXISTS { … }` / `COUNT { … }` pattern subqueries do
  work. Introspection is `CALL show_tables()`, `CALL table_info('X')`,
  `CALL show_functions()` — there is no `db_info()`.
- Comparisons use `=`/`<>` — `!=` is a parse error.
- List indexing is **1-based**; slices are inclusive at both ends and accept
  `[a:b]` or `[a..b]` — treating a slice end as exclusive is a Neo4j habit, not
  this engine's.
- `list_has_any`, `list_min`, and `list_max` exist on the pinned engine.
- `PROFILE` and `EXPLAIN` work for debugging plans.
- Scope every `MATCH` by label and confirm columns with `table_info('X')`: an
  unknown property is a binder error, while an unlabeled `MATCH (n) RETURN n.name`
  returns **zero rows silently**.
- **Aggregating over an unlabelled destination you sort by** — e.g. `MATCH
  (f:File)-[:Contains]->(c) RETURN f.fqn, count(c) AS n ORDER BY n DESC LIMIT
  12` — segfaults a LadybugDB engine older than **v0.21.0** (exit 139, empty
  output) when the bound node's table has a **STRING** primary key, because a
  degree-count optimizer rewrite projected raw storage offsets as the group
  key, a failure mode the pinned engine (above that floor) does not have.
- **The database is derived and disposable** — a database written by a pre-0.21
  engine may be rejected or loudly warned about stale string hash indexes;
  rebuild it with `apg scan`, never upgrade it in place.

### Quirks

- **Stderr is silenced** by `2>/dev/null` — if a query fails, you'll only see a parser/binder error.
- **`_LABEL` is internal** — you see it in raw output like `{_LABEL: Module, fqn: ...}` but you cannot filter/return on it. Use `label(n)` instead.
- **Node IDs encode the label index**: `0:29` = label 0 entry 29, `1:5` = label 1, `2:8265` = label 2.

### Data model

- 6 code node types:
  - `Module` — property: `fqn`
  - `File` — properties: `fqn` (the repo-relative path from the git toplevel / scan root), `start_line`, `end_line` (`1..total-lines`), `code_type`
  - `Struct` — properties: `fqn`, `path`, `start`, `end`, `start_line`, `end_line`, `code_type`
  - `Function` — properties: `fqn`, `path`, `start`, `end`, `start_line`, `end_line`, `code_type`
  - `Agent` — properties: `fqn`, `path`, `start_line`, `end_line`, `code_type` — one per definition file under `.opencode/agents/`, with the FQN `agent.<file-stem>` (the extension-stripped file name, e.g. `agent.go-frontend-implementer`) located at that definition file's path and line span; this identity is what a task's `assigned-to` edge names
  - `UnresolvedTarget` — properties: `fqn`, `category` (a call/type reference the scanner could not resolve to a project symbol; deduplicated by name)
- 5 code edge types:
  - `Contains` — Language→Module, Language→File (namespace-less C# files only), Module↔Module, Module→File, File→Struct, File→Function, Struct→Struct, Struct→Function
  - `Calls` — Function→Function
  - `Uses` — Function→Struct, Struct→Struct, Struct→File. Rust `impl X for Y` is a `Uses`
    edge `Y → X` (the type implements the trait); a foreign trait lands as an
    `UnresolvedUse` instead. Rust impl methods (inherent and trait) hang under
    the **self type** (`Type.method`); trait declarations/defaults under the
    trait. Struct→File is present only for a COBOL `COPY` (one per program and
    copybook, from the program Struct to the copybook File, rel property
    `properties` = `{"kind":"copy"}`): the file dependency through which a
    copybook change reaches each program that COPYs it — and for a PowerShell
    dot-source or import-module (from the script Struct to the File, whose FQN
    is the unrooted repo-relative path, `properties` =
    `{"kind":"dot-source"}` or `{"kind":"import-module"}`): a script holds at
    most one `Uses` edge to a given File, of kind `dot-source` when any of its
    sites dot-sources that File and `import-module` otherwise, whatever the
    order and count of its sites. SQL `Uses` edges
    carry `properties` = `{"kind":"read"|"write"|"trigger"|"type"}`:
    `read`/`write` from a procedure/function/trigger (Function) to the
    table/view/sequence/synonym (Struct) it reads or writes,
    only `read` from a view (Struct) to the table/view/sequence/synonym
    (Struct) it reads, only `read` from a synonym (Struct), and only to a
    table, view or sequence, `trigger` from a DML trigger to its table/view,
    `type` from a routine or column to the user-defined type/table type it
    names. Every other `Uses` edge stores `properties` = `{}`.
  - `UnresolvedCall` — Function→UnresolvedTarget; rel-table property `target_type` (function type of a func-value call, Go-only, empty otherwise)
  - `UnresolvedUse` — Function→UnresolvedTarget, Struct→UnresolvedTarget
- Authored node labels (the `apg/layers/` node files): `Requirement` (fqn,
  body, feature), `Stakeholder`, `User`, `DomainGroup` (the `domain.group`
  type — `Group` is a reserved word; `attribute` core/supporting/generic,
  optional `root`), `Actor` (the `domain.actor` type), `Entity`, `Value`,
  `Service`, `System`, `Container` (`kind` app/service/db/queue),
  `Component`, `Person`, `Role` (the `solution.role` type; `applies-to`
  container|component|both), `Constraint` (prose; tier-scoped — its layer
  is its scope, it names no node), `Note`. Transient labels: `Plan`,
  `PlanPhase`, `Task` (title/status — see *Plans, tasks & feedback*),
  `Feedback` (body/status/disposition). The four Implementation kinds may
  carry `status: planned` for not-yet-built code (see "Planned Implementation
  nodes" below).
- Authored edge labels: `Contains` (hierarchy), `Requires` (Stakeholder/User →
  Requirement), `DrivenBy` (Service → Requirement), `Reads`/`Writes` (Service
  → Entity of its leaf Group), `Calls` (Actor/Service → Service),
  `Publishes` (Service → event Entity), `Subscribes` (Service/Actor → event
  Entity), `Realises` (Component → Service), `IsRole` (Container/Component →
  Role), `Uses` (Person → Component), `Represents` (Actor → User, Person →
  Actor), `SpecImplementedBy` (the DB rel-table name for the authored
  `implemented-by` kind: Component → code), `AppliesTo` (the DB rel-table name
  for the authored `applies-to` kind: implementation constraint → Language),
  `Details` (a note → exactly one
  code FQN — the single implementation-layer code identity the note deepens).
  Transient: `Gates` (PlanPhase→PlanPhase), `Satisfies` (PlanPhase→
  Requirement), `Reviews` (Feedback→any). `contains` trees are
  acyclic; a dangling FQN is a write-time error (see the layers section
  below).

### `UnresolvedTarget.category`

One of `builtin` (Go predeclared func/type), `stdlib`, `external`, `func-value` (call through a function-valued variable or IIFE), `interface-method` (method on a universe-scope interface, e.g. `error.Error`), or `unknown` (fallback / frontend omitted it). Go populates this exactly from the type checker; Java classifies stdlib (`java.*`/`javax.*`/`jdk.*`) vs `external`; C++ is heuristic (`external` for qualified names, `func-value` for bare identifiers). Rust classifies a resolved declaration or macro by crate origin (sysroot `std`/`core`/`alloc` → `stdlib`, dependency crates → `external`, project `macro_rules!` → `unknown`), and a nameless callee — a closure or other non-path expression — gets a site-keyed `<nameless@repo-relative:offset>` sentinel categorized `unknown`, never `func-value`. PowerShell classifies on a PowerShell 7.6 basis: `stdlib` for a command of the 7.6 engine or the in-box `Microsoft.PowerShell.*` modules or a 7.6 default alias of any platform, an in-box `Microsoft.PowerShell.*` module, and a System type (`System`, `System.*`, or a 7.6 type accelerator whose full name begins with `System.`); `external` for any other out-of-scan command, module or type — a static method call on a type outside the scan included, `stdlib` for a System type (`[System.IO.Path]::Combine()` → `System.IO.Path.Combine`) and `external` otherwise; `unknown` for an ambiguous match, an instance method call other than a selected `$this.M()`, or a static call on a scanned enum or one selecting no single member of its scanned class, each named as written, and for a dynamic dot-source, a computed `Import-Module` argument or an `Import-Module` path outside the scanned `.psm1`/`.psd1` files, each keyed `<nameless@repo-relative:offset>`; `func-value` for a `&` on a script block/variable/computed expression or a `.` on a script block, keyed `<nameless@repo-relative:offset>`; each name is emitted once per scan carrying the first of `unknown`, `func-value`, `external`, `stdlib` that any site assigns.

Type conversions in Go (`[]byte(x)`, `protoimpl.Pointer(x)`, `(*T)(nil)`) are routed to `Uses`/`UnresolvedUse` edges, not `UnresolvedCall`. The `target_type` property only carries data on `UnresolvedCall` edges whose target is `func-value`.

### The authored graph: layers, spine, plans, feedback

The **durable spec** is a node-file store, not a JSONL: one file per node under
`apg/layers/`, authored via `apg node add|rm` / `apg edge add|rm` (never by
editing files by hand — the binary validates the schema, the pairings, and the
references; each durable mutation writes its node file, makes exactly one git
commit and projects into the worktree database inside the blocking critical
section of the one invocation). FQN = **`<layer>.<type>.<name>`**,
no project prefix, no `spec.<id>` vocabulary; the **file name IS the identity**
and the node-file's `layer`/`type`/`name` fields must match the path. Both
halves of every edge live in the node files (out in the source's file, the
matching in in the target's); a pairing mismatch fails at scan. The six layers:

| layer | types |
|---|---|
| `requirements` | `stakeholder`, `user`, `requirement`, `constraint` |
| `domain` | `group` (attribute core/supporting/generic, optional `root`; a group is either a container of child groups or a leaf holding services and entities — the two modes are exclusive), `actor`, `entity` (kind `entity`\|`event`), `value`, `service`, `constraint` |
| `solution` | `system`, `container` (kind app/service/db/queue), `component`, `person`, `role` (requires `applies-to` container/component/both), `constraint` |
| `implementation` | `note`, `constraint` (attach-only — the real nodes are scanned code) |
| `global` | `constraint` (the laws) |
| `plans` (transient) | `PlanPhase`, `Task`, planned Implementation nodes — `.trans/plans/` only |

**Constraints are prose**: the binary validates structure + references at write
time; whether the prose holds is assessed by review, never executed. A
`domain-rule`-style law is a `constraint` node, not an invariant. An
`implementation`-layer constraint binds **all of tier 4** unless it carries one
`applies-to` edge per Language it binds — every `applies-to` target is a
Language node.

The **spine** threads the tiers end to end:
`Stakeholder/User —requires→ Requirement ←driven-by— Service ←realises—
Component —implemented-by→ code`; the why-side hops (requires, driven-by,
realises) point from the concrete tier toward the abstract one. Authored
edge kinds: `requires`
(Stakeholder/User → Requirement), `contains` (hierarchy), `driven-by`
(Service → Requirement — every Service is driven by at least one Requirement
and every Requirement is driven by at least one Service), `reads`/`writes`
(Service → Entity of its leaf Group), `calls` (Actor/Service → Service),
`publishes` (Service → event Entity), `subscribes` (Service/Actor → event
Entity), `realises` (Component → Service — every Service is realised by at
least one Component), `is-role` (Container/Component → Role), `uses` (Person
→ Component), `represents` (Actor → User, Person → Actor), `implemented-by`
(target is a code FQN, validated against the
scanned graph: resolves → real; planned → pending, not an error; gone →
drift, an error — exactly one Component claims each code node), `details`
(a note → exactly one code FQN — the single
implementation-layer code identity the note deepens). Any requirement
traces down to the code that
implements it; any code traces up to the why. A requirement is `delivered`
when review concludes the spine reaches it — satisfaction is by review, not
asserted by the binary.

### Planned Implementation nodes

- Code a plan will build exists in the graph *before* it is written: the
  plan-writer declares it as a **planned Implementation node** — a
  `Module`/`File`/`Struct`/`Function` record at its **real code FQN** carrying
  `status: planned` (`apg plan add <project> planned <kind> <fqn>`). A planned
  node has no location and is the target of a `creates` operation edge.
- When the code actually exists, the next **branch scan replaces the planned
  node**: the scanner finds the FQN, clears `status`, fills in the location,
  and re-points incident edges. On `main` there are no planned nodes — every
  Implementation node is real code and the spine resolves straight through to
  it.
- The plan-writer never authors spec tiers 1–3 and the spec-writer never
  authors planned code.

### Plans, tasks & feedback (transient)

- `Task {fqn, title, status}` carries `title` and `status` as its own
  properties; its model is edges: exactly one `assigned-to` Agent, an optional
  `implements` Component, and its per-kind operation edges —
  `creates`/`modifies`/`deletes`/`renames`/`moves`, each rendered
  `module_`/`file_`/`struct_`/`function_`-prefixed (`module_create`, …).
  `creates` targets a planned node; `modifies` targets existing code, or a
  planned node licensed at verify by a `creates` of the same FQN in an earlier
  plan phase; `deletes` targets existing code only; `renames`/`moves` carry the
  live source plus a `target` edge to the planned destination; a target-less
  activity carries an empty edge set. Every task is
  implementer-workable — the human's decision point is plan end: the verify
  gate + merge act are the single delivery moment.
- `Feedback {fqn, body, status, disposition}` is a review item;
  `status` ∈ open/actioned/resolved. An artifact is done only when every
  `Feedback` on it is `resolved` — `apg plan complete` and the verify gate
  refuse otherwise. Feedback (and the plan itself) lives in the `.trans`
  mirrors and dies with the branch.
- Query patterns: the spine `MATCH (r:Requirement)<-[:DrivenBy]-(:Service)<-[:Realises]-(c:Component)-[:SpecImplementedBy]->(code) RETURN r.fqn, code.fqn`; plan health via the suite tools (`apg_plan`, `apg_plan_phases`, `apg_plan_tasks`, `apg_review`).
- `agent-builder` scaffolds agents **into the repo it is run against**. When
  that repo is the apg repo itself, its `.opencode/agents/**` are consumer
  artifacts refreshed out-of-band with the **installed (released)** binary —
  never as a task in a feature change-set, and never by pointing a candidate
  build at the apg repo. **The regenerate-after-RELEASE follow-up** is: cut the
  release → install the released binary → re-run `apg init` (writes the current
  version + suite into `~/.config/opencode/`) → **restart opencode** (to load
  the new/updated suite and agents) → dispatch `agent-builder` **on the main
  checkout** to regenerate the
  repo's own `.opencode/agents/**`. Regeneration follows a **release**, never an
  `apg project merge`. A change-set that changes the agent-builder template
  edits `opencode-suite/agents/**` (product source, embedded via `include_str!`);
  it does not regenerate the repo's own agents.

### Plan notes are banned

**Never call `apg_plan_note`** (and never create a plan `Note` by any other
route).

- **The mechanism.** `apg plan note` stores a plan note in the graph under a
  **project-prefixed** FQN (e.g. `typed-records/plan.note-1`), but every durable
  spec write (`apg_node` / `apg_edge add|update|rm`) validates **all** `Note`
  nodes against the spec FQN form `<layer>.<type>.<name>` — and
  `typed-records/plan.note-1` does not match that form. The write refuses with:

  ```
  apg: Note `typed-records/plan.note-1`: `typed-records/plan.note-1` is not a
  node FQN of the form <layer>.<type>.<name>
  ```

- **Why it is catastrophic, not cosmetic.** The validation is **not scoped to
  the note's target**. Once a single plan note exists, every spec mutation in the
  worktree is refused, whatever node it targets — one plan note poisons the
  entire durable-spec write surface for that worktree, so spec-writer,
  plan-writer, and any other authoring agent all become unable to write.
- **The rules.**
  - **NEVER** call `apg_plan_note`, and never create a plan `Note` by any other
    route.
  - Record a deviation / concern / decision / commit hash in your **returned
    report to the coordinator** instead — the coordinator carries it into the
    final human-gate summary. Don't store it in the plan.
  - `apg_plan_done` is fine and is still how a task is marked done (call it with
    `project` and `task`, as every plan tool requires).
  - If a plan note already exists and spec writes are refused with that message —
    **stop and tell the coordinator**; don't work around it.
- **Recovery** (coordinator/builder only). Plan files are transient and
  gitignored, so recovery changes no commit: delete every `"type":"note"` record
  and every `"type":"details"` record whose `from` contains `.note-` from
  `apg/.trans/plans/<project>.jsonl` (back it up first), then run `apg_scan` for
  that project.
- **Current state.** The graph has no plan notes right now — nor any spec
  `Note` at all: under `global.constraint.note-implementation-only` a note lives
  only in the implementation layer (attach-only). The failure condition
  (`MATCH (n:Note) WHERE n.fqn STARTS WITH '<project>/'` non-zero) is not
  present — the ban is simply respected proactively, which is the intended
  posture.

### `Struct.code_type` / `Function.code_type`

Classifies what kind of code a node lives in: `src` (default), `test`, `generated`, `external`, `lib`, or a user-defined value. All code is included in the graph; this column is how you filter it. Example: `MATCH (n:Function) WHERE n.code_type = 'test' RETURN n.fqn`.

Built-in defaults (per language):
- **Go**: `test` = `_test.go` or `test`/`tests` path segment; `generated` = `*.pb.go` or `gen`/`generated` segment; `external` = `vendor` segment.
- **Java**: `test` = `*Test.java`/`*Tests.java` or `test`/`tests` segment; `generated` = `gen`/`generated` segment; `external` = `vendor`/`third_party`.
- **C++**: `test` = `*_test.cpp`/`test_*.cpp` or `test`/`tests` segment; `generated` = `*.pb.cc`/`*.pb.h` or `gen`/`generated` segment; `external` = `vendor`/`third_party`/`external`.
- **Rust**: `test` = `*_test.rs` or `test`/`tests` segment; `generated` = `gen`/`generated` segment; `external` = `vendor`; else `src`.
- **COBOL**: `test` = a `test`/`tests` path segment or a `test_*`, `*_test.*` or `*-test.*` filename (case-insensitive); `generated` = `gen`/`generated` segment; `external` = `vendor`/`third_party`/`thirdparty` segment; else `src` — copybooks (`.cpy`) included.
- **SQL**: `test` = `test`/`tests` segment; `generated` = `gen`/`generated`/`obj` segment; `external` = `vendor`/`third_party`/`thirdparty` segment; else `src`.
- **PowerShell**: `test` = a `test`/`tests` segment or a Pester `*.Tests.ps1` filename; `generated` = `gen`/`generated` segment; `external` = `vendor`/`third_party`/`thirdparty` segment; else `src` — case-insensitive.

An `apg/config.json` at the project root **replaces** the defaults. Shape:

```json
{
  "default": "src",
  "types": [
    { "name": "test", "globs": ["**/test/**", "**/*_test.go"], "names": ["Test*"] },
    { "name": "generated", "globs": ["**/*.pb.go", "**/gen/**"] },
    { "name": "external", "globs": ["vendor/**"] }
  ]
}
```

`globs` match the full path; `names` match the node simple name or FQN. First matching type (list order) wins, else `default`.
- Nodes without locations (Modules, UnresolvedTargets) have no `path`/`start`/`end` (and no `code_type`).
- `start` and `end` are **0-based byte indices**, not line numbers. Every
  located node also carries `start_line`/`end_line`, **1-based inclusive line
  numbers**; use them (not byte offsets) when joining against diffs, hunks, or
  anything line-oriented.
- `path` is the **repo-relative source-file identity** — the `/`-separated path from the git toplevel (or the scan root outside a repo), the same identity as a `File` FQN, never an absolute checkout path (the absolute path is reconstructed at the suite-tool boundary). Read those files with `read`, `grep`, or `shell` (resolving the relative path against the project directory) to **confirm and anchor** a graph result (open the file at its `start_line`/`end_line`) or to read artifacts the graph does not model — never to discover a fact the graph carries.

### Fidelity & noise

- **Java, Go, Rust, TypeScript, and C# edges are exact** — resolved via the
  compiler's type checker (javac attribution / `types.Info`), rust-analyzer,
  the official TypeScript compiler API, or Roslyn. A `Calls` edge always points
  at the real declared method.
- **C++ edges are heuristic** (tree-sitter + scope/type tracking). Unresolvable calls/types are recorded as `UnresolvedCall`/`UnresolvedUse` rather than guessed.
- **The scanner never guesses**: if a call/type can't be resolved to a project symbol, it becomes an `UnresolvedTarget` edge, never a fabricated FQN.
- **All code is included** — tests, generated, and vendored code are scanned like everything else (the only exclusions are user `--exclude-path` patterns, `node_modules`, and files the compiler/frontend can't process). Filter by `code_type` instead.
- **Multi-module repos**: Go workspaces (`go.work`), C++ monorepos, Cargo
  workspaces, npm workspaces, and C# solutions/projects are supported. Each
  module is a top-level `Module` node, except that a C# project module nests
  under each solution module listing it; FQNs are module-prefixed so they stay unique
  across modules.
  Pass `modules: "dir1,dir2"` to `apg_scan` to restrict scanning to specific
  directories and their subtrees; the values are passed as `--module` under the
  same rule — a relative value resolves against the canonicalised scan root, an
  absolute value passes through unchanged, and a missing directory or a
  non-directory fails the scan with a named error — and every frontend apg
  ships honours it, not just the monorepo languages: the code languages
  (`java`, `go`, `cpp`, `rust`, `ts`/`js`, `csharp`, `py`, `cobol`, `sql`, `ps`),
  the agent-definition frontend and every bundled structural stream. TypeScript
  selects whole npm packages: a value at or above a package root selects that
  package's subtree, while a value inside a package (e.g. `packages/app/src`)
  selects nothing.
- **Multi-language repos** (a Go backend + TS frontend, say): `apg scan`
  auto-detects every language present and merges their graphs into one
  database. Opaque ids are namespaced per language (`--id-prefix`, `g1`/`t1`/…);
  a `lang_switch` control record before each stream drives per-record
  `code_type` classification and FQN rendering.
- To see what the scanner couldn't resolve: `MATCH (f)-[:UnresolvedCall]->(u) RETURN u.fqn AS target, count(f) AS n ORDER BY n DESC LIMIT 20`

### Other tools

- `read`, `grep`, `glob`, `shell` — standard file operations. They **confirm and
  anchor** a graph result (open the returned `path` at its
  `start_line`/`end_line`) or read artifacts the graph does not model — they
  do not discover graph facts. For ANY code or structure question — discovery
  and enumeration included ("what is in this file/module?", "what does this
  unit depend on?") — the first tool call is a graph query (the `apg_*` suite,
  or `apg_query`); reach for a file tool second.
- **In the graph:** the tracked source every code frontend claims, and now also
  the tracked text/config/packaging files the bundled structural scanner claims
  (`Cargo.toml`, `install.sh`, `.github/workflows/release.yml`, Markdown,
  shell/YAML/JSON/TOML/XML — MSBuild `.csproj`/`.vbproj`/`.vcxproj`/`.sqlproj`/
  `.props`/`.targets`/`.config`/`.resx` included — Dockerfile/Makefile/INI, the
  `sln` solution-file stream and residual `misc`) plus the
  `.opencode/agents/` definition files the agent frontend claims as `Agent`
  nodes (the structural scanner leaves that tree to it).
  **Not in the graph (no symbols, not no node):** Ruby sources (no frontend yet
  — `apg-ruby` is pending) and binaries have no frontend, so they appear only
  as residual `misc` `File` nodes with no symbols. The only paths with no node
  at all are those excluded by the config scope (the structural scanner's
  include/exclude globs, `--exclude-path`, and the `.gitignore`/`target`/
  `node_modules` prunes). The graph-first ordering above is unchanged: for a
  fact either class carries, query first.
- Extract byte ranges with: `dd if=<file> bs=1 skip=<start> count=<end-start> 2>/dev/null`
- Use `rg` (ripgrep) via the `shell` tool for fast content search **of artifacts
  the graph does not model** — for in-graph facts, a graph query comes first.
- `subagent` — spawn sub-agents for complex multi-file exploration.
