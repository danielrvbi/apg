# apg

**Program graph scanner + LadybugDB query CLI for opencode.**

`apg` parses a codebase (Go, Java, C++, Rust, TypeScript, C#, Python, COBOL, T-SQL, PowerShell), builds
a program graph of its types, functions, and call/use relationships, and
stores it in a LadybugDB graph database that you can query with Cypher from
inside opencode. The bundled structural scanner also graphs the tracked
text/config/packaging files the code frontends don't claim — Markdown, shell,
YAML, JSON, TOML, XML (including MSBuild `.csproj`/`.vbproj`/`.vcxproj`/
`.sqlproj`/`.props`/`.targets` and `.config`/`.resx`), `.sln` solutions,
Dockerfile, Makefile, INI, and residual files.

```
Scanner (per language / structural) → Rust ingestor → apg/.trans/db.lbug
```

## Features

- **Per-language scanner frontends** installed separately via brew — install
  only the languages you scan (Go, Java, C++, Rust, TypeScript, C#, Python,
  COBOL, T-SQL, PowerShell; the C# frontend is project-aware and Razor-compiling,
  claiming `.cs`/`.csx`/`.cshtml`/`.razor`; the T-SQL frontend claims `.sql` in
  any letter case and reads `.sqlproj` membership statically; the PowerShell
  frontend claims `.ps1`/`.psm1`/`.psd1` in any letter case),
  plus a **bundled structural scanner** in the base package that graphs the
  tracked text/config/packaging files the code frontends don't claim (Markdown,
  shell, YAML, JSON, TOML, XML — MSBuild `.csproj`/`.vbproj`/`.vcxproj`/
  `.sqlproj`/`.props`/`.targets` and `.config`/`.resx` included — `.sln`,
  Dockerfile, Makefile, INI, and residual files),
  and a **bundled agent frontend** that graphs `.opencode/agents/*.md`
  definitions as `Agent` nodes.
- **Exact edges for Go, Java, Rust, TypeScript, and C#** — call resolution uses
  the compiler's type checker (go/types, javac, rust-analyzer, the official
  TypeScript compiler, or Roslyn); C++ is heuristic (tree-sitter), and
  unresolvable refs become
  `UnresolvedTarget` nodes rather than guessed FQNs.
- **Multi-language codebases in one graph** — `apg scan` auto-detects every
  language present and merges their graphs into a single `apg/.trans/db.lbug` (a Go
  backend + TS frontend repo is one database, not two).
- **Everything is included** — tests, generated, and vendored code are scanned;
  filter by `code_type` (`src`, `test`, `generated`, `external`, and the
  structural `config`/`docs`) in queries.
- **`apg init`** installs an opencode tool suite (find symbols, list methods,
  trace callers/callees, map diff hunks, …), so you can query the graph from
  chat without writing Cypher.
- **`apg query`** is self-contained — it uses the `lbug` crate directly, no
  separate LadybugDB shell needed.
- **Brew-installable** via the tap `antz29/apg`, plus a `curl | sh` installer
  for Linux (prebuilt x86_64 + aarch64 tarballs on each release).

## Requirements

- macOS (brew) or Linux (curl installer)
- [Homebrew](https://brew.sh/) (for the brew install)
- [opencode](https://opencode.ai) **2.x** (for the chat plugin — the plugin depends on `@opencode/plugin`)

The `scanner` formula builds the `apg` binary and ships the bundled
**structural scanner** (`structfrontend`) and the bundled **agent-definition
frontend** (`agentfrontend`); the per-language frontends are separate formulae
(`apg-go`, `apg-java`, `apg-cpp`, `apg-rust`, `apg-ts`, `apg-csharp`,
`apg-py`, `apg-cobol`, `apg-sql`, `apg-ps`). Install the base plus the frontends for the
languages you scan. Prebuilt bottles (macOS
arm64) are
published to each GitHub release by CI; if no bottle matches your system,
Homebrew falls back to building from source. The Go, Java, TypeScript and Rust
frontends carry a **scan-time** dependency — the tool must be on your `PATH` when you run
`apg scan`, because the frontend shells out to it: Go projects need `go`; Java
projects need `java` (JDK 21+, see [below](#java-projects)); TypeScript
projects need `node`; and Rust projects need `cargo` **and** `rustc`. Rust
projects also need a valid Cargo manifest (unlike C++, which tolerates bare
directories), and the `apg-rust` formula builds the frontend with the pinned
stable toolchain (see [Building from source](#building-from-source)). A
TypeScript repo's `node_modules` is always skipped, and workspace-package
imports resolve even before `npm install`.

The remaining frontends need no runtime at scan time: the C++ frontend is a
native tree-sitter binary, the C# frontend (`apg-csharp`) is a self-contained
single-file publish (its .NET SDK is build-time only) that never runs MSBuild,
`dotnet` or NuGet — it reads restored references offline, in order
`obj/project.assets.json`, then `HintPath` / the solution `packages/` folder,
then the NuGet global packages folder, and framework packs from the dotnet
root with its embedded net9 reference assemblies as fallback; a reference not
restored locally becomes an unresolved target named as written in source, with
category `unknown`. Two variables override the framework roots:
`APG_CSHARP_DOTNET_ROOT` (the dotnet root for framework packs) and
`APG_CSHARP_REFASM_ROOT` (the .NET Framework Reference Assemblies root). Set
non-empty, the variable replaces only that root lookup — no fallback to
`DOTNET_ROOT`, `~/.dotnet`, the platform dotnet dirs or the Reference
Assemblies dirs — while the later fallbacks remain: a .NET Framework version
missing under the named root falls back to the
`microsoft.netframework.referenceassemblies` package in the NuGet global
packages folder, then the embedded net9 reference assemblies, and a named
dotnet root lacking a matching `Microsoft.NETCore.App` pack falls back to the
embedded set; unset or empty keeps the default lookup. The Python
(`apg-py`) frontend resolves from filesystem markers and never shells out, and
the COBOL frontend (`apg-cobol`) is a self-contained binary that never shells
out, the T-SQL frontend (`apg-sql`) is a self-contained single-file publish
(its .NET SDK is build-time only) that never runs MSBuild, `dotnet`, a database
or the network, and the PowerShell frontend (`apg-ps`) is a self-contained
binary, its parser statically linked, that never shells out. The
bundled structural scanner and agent-definition frontend are likewise
self-contained and never shell out — they need nothing on `PATH`. On Linux the
base `apg` binary links OpenSSL dynamically, so `libssl.so.3` must be present
(the installer warns if it is missing — see
[below](#install-linux-curl--sh)).

### Frontend dependency contract

Per frontend: what it needs **at build time**, what it needs **on `PATH` at
scan time**, and the **pinned engine** whose version sets the language-version
ceiling.

| Frontend | Build-time deps | Scan-time deps | Engine pin (ceiling) |
|---|---|---|---|
| Go (`apg-go`) | Go ≥ 1.25 + network (`golang.org/x/tools v0.48.0`); build toolchain pinned exact `1.27.1` on the release Linux CI path (`GOTOOLCHAIN` + `actions/setup-go`) and floored by `src/golib/go.mod`'s `toolchain go1.27.1` on the bottle/ambient path (formula `depends_on "go"` is unversioned) | `go` on `PATH` (`go list` / `go/packages`) | `golang.org/x/tools v0.48.0` jointly with the compiling toolchain's `go/types` (ceiling = the installed Go toolchain) |
| Java (`apg-java`) | JDK ≥ 21 (`javac --release 21`) | `java` (JDK ≥ 21), spawned `java -Xmx5g -cp <dir> CallGraphBuilder` | the runtime JDK's `javac` via `ToolProvider` (ceiling = the installed JDK ≥ 21) |
| C++ (`apg-cpp`) | `gcc` (`-std=c11`) + `g++` (`-std=c++17`); vendored tree-sitter | none (native) | vendored tree-sitter language ABI v15 + vendored tree-sitter-cpp grammar content |
| Rust (`apg-rust`) | stable Rust + network (git-pinned rust-analyzer crates) | `cargo` + `rustc` | rust-analyzer tag `2026-08-17` (0.0.348) |
| TypeScript (`apg-ts`) | `node` + `npm ci` | `node` on `PATH`, spawned `node <dir>/scanner.mjs` | `typescript 5.9.3` |
| C# (`apg-csharp`) | .NET SDK (`net9.0`) + NuGet | none (self-contained single-file; reads restored references offline — `obj/project.assets.json`, then `HintPath` / the solution `packages/` folder, then the NuGet global packages folder; framework packs from the dotnet root, else the embedded net9 reference assemblies; `APG_CSHARP_DOTNET_ROOT` / `APG_CSHARP_REFASM_ROOT`, when non-empty, replace only the dotnet / Reference Assemblies root lookup (no `DOTNET_ROOT`, `~/.dotnet`, platform dotnet dirs or Reference Assemblies dirs) — a .NET Framework version missing there still falls back to the NuGet `microsoft.netframework.referenceassemblies` package, then the embedded net9 assemblies, and a missing `Microsoft.NETCore.App` pack to the embedded set; a reference not restored locally becomes an unresolved target named as written, category `unknown`) | Roslyn `Microsoft.CodeAnalysis.CSharp 4.12.0` + Razor `6.0.36` (`Microsoft.AspNetCore.Mvc.Razor.Extensions`, `Microsoft.AspNetCore.Razor.Language`, `Microsoft.CodeAnalysis.Razor`); ceiling = Razor 6.0 (MVC5 `.cshtml` views compile under the ASP.NET Core MVC configuration) |
| Python (`apg-py`) | stable Rust + network (git-pinned Ruff/ty crates) | none (filesystem markers, never shells out) | Ruff/ty tag `0.16.6` (`salsa 0.27`) |
| COBOL (`apg-cobol`) | stable Rust `1.100.0` + crates.io (`serde`, `serde_json`) | none (self-contained binary, never shells out) | no engine pin (hand-written parser); ceiling = the dialect table: `cobol85` (default), `cobol2002`, `cobol2014`, `ibm` (`cobol2023` is refused) |
| T-SQL (`apg-sql`) | .NET SDK (`net9.0`) + NuGet | none (self-contained single-file ReadyToRun publish; reads `.sqlproj` files statically, never runs MSBuild, `dotnet` or a database) | `Microsoft.SqlServer.TransactSql.ScriptDom 180.140.0` (`TSql170Parser`); ceiling = the SQL Server 2025 / Azure SQL T-SQL grammar |
| PowerShell (`apg-ps`) | stable Rust `1.100.0` + crates.io + a C compiler (compiles the tree-sitter runtime and the woodruffw-trough grammar's generated C sources) | none (self-contained binary, parser statically linked, never shells out, no network) | `woodruffw-trough-tree-sitter-powershell =0.1.6` on the `tree-sitter =0.26.13` runtime, parser ABI 15; ceiling = the grammar's PowerShell 7.5 syntax, workflow and DSC configuration syntax included |
| Structural (`structfrontend`, in base `scanner`) | stable Rust + crates.io | none (self-contained binary, never shells out) | `serde` / `serde_json` / `unicode-normalization` 0.1 (no language-version ceiling) |
| Agent definitions (`agentfrontend`) | stable Rust + crates.io | none (self-contained binary reading `.opencode/agents/`, never shells out) | `serde` / `serde_json` 1 (no language-version ceiling) |
| opencode chat plugin (`apg init`) | `bun install` (`@opencode/plugin`) | opencode 2.x (tool plugins into `~/.config/opencode/plugins/`) | `@opencode/plugin` (opencode 2.x plugin API) |

## Install (Homebrew)

```sh
brew tap antz29/apg https://github.com/antz29/apg.git
brew install antz29/apg/scanner \
             antz29/apg/apg-go \
             antz29/apg/apg-java \
             antz29/apg/apg-cpp \
             antz29/apg/apg-rust \
             antz29/apg/apg-ts \
             antz29/apg/apg-csharp \
             antz29/apg/apg-py \
             antz29/apg/apg-cobol \
             antz29/apg/apg-sql \
             antz29/apg/apg-ps
```

Install only the frontends you need:

```sh
brew install antz29/apg/scanner antz29/apg/apg-go   # Go only
```

Verify:

```sh
apg --version   # apg 0.32.x
apg --help
```

The stable install tracks the current `0.32.x` release tag. If you want the
latest unreleased code instead, pass `--HEAD`:

```sh
brew install antz29/apg/scanner --HEAD
```

## Install (Linux, `curl | sh`)

On Linux (x86_64 or aarch64), install the core `apg` scanner system-wide (requires root):

```sh
curl -fsSL https://raw.githubusercontent.com/antz29/apg/main/install.sh | sudo sh -s --
```

Or install to `~/.local` without root:

```sh
curl -fsSL https://raw.githubusercontent.com/antz29/apg/main/install.sh | sh -s -- --user
```

Like the Homebrew setup, language frontends can be installed individually to keep installations lightweight:

```sh
# Install specific frontends only (e.g. Go and Rust):
curl -fsSL https://raw.githubusercontent.com/antz29/apg/main/install.sh | sh -s -- --user go rust

# Or use the --frontends flag:
curl -fsSL https://raw.githubusercontent.com/antz29/apg/main/install.sh | sh -s -- --user --frontends go,ts

# Install everything (scanner + all frontends):
curl -fsSL https://raw.githubusercontent.com/antz29/apg/main/install.sh | sh -s -- --user all
```

The installer verifies sha256 checksums for each component against `sha256sums.txt`.

Options:
- `--version 0.32.x`: pin a specific release tag
- `--user`: install under `~/.local` (no root required)
- `--prefix DIR`: choose a custom install location (default `/usr/local`)
- `--frontends L,L...`: comma-separated list of frontends to install (`go`, `rust`, `cpp`, `csharp`, `java`, `ts`, `py`, `cobol`, `sql`, `ps`)
- `--all`: install scanner and all frontends
- `--force`: overwrite existing files without prompting
- `--uninstall [component...]`: remove specific components or the entire install

The binary links OpenSSL dynamically, so `libssl.so.3` must be present (it is on Ubuntu 22.04+/Debian 12+/Fedora 36+; the installer warns if it is missing). Java scan projects still need `java` (JDK 21+) on your PATH at scan time. TypeScript scan projects need `node` on your PATH.

Verify:

```sh
apg --version   # apg 0.32.x
apg --help
```

## Quick start

In your project directory:

```sh
apg init    # creates apg/ (committed config + gitignored .trans/), installs the opencode apg tool suite + nine agents
apg scan    # scans the project, writes apg/.trans/db.lbug
apg query "MATCH (m:Module) RETURN m.fqn LIMIT 10"
```

### 1. `apg init [dir]`

Sets up the project:

- creates `apg/` with a default `config.json` (classification rules + a
  binary-managed `version` field) and the gitignored `apg/.trans/`,
  `apg/.worktrees/` and `apg/.scratch/`, and scaffolds the repo `.gitignore`
  for all three (`apg/.trans/`, `apg/.worktrees/`, `apg/.scratch/`; added if
  missing, other lines untouched),
- installs the **apg tool suite** into `~/.config/opencode/plugins/` (query tools +
  `apg_scan` + the spec/plan/review suite, shared plumbing in
  `~/.config/opencode/lib/`) and installs `~/.config/opencode/package.json`
  naming the `@opencode/plugin` dependency — an existing manifest is merged to
  this binary's embedded plugin version (other entries preserved) — and re-runs
  `bun install` when the installed plugin version differs,
- installs the **nine distributed agents** into `~/.config/opencode/agents/` —
  the `codebase-navigator` plus eight, each with a one-line purpose:
  - `codebase-navigator` — navigates the graph and dispatches the other agents.
  - `spec-writer` — authors the four-tier spec and spine as durable nodes.
  - `plan-writer` — turns a spec into a phased plan with tasks and planned nodes.
  - `spec-review` — reviews the durable spec via Feedback; never authors it.
  - `plan-review` — reviews the plan and each phase's work via Feedback.
  - `implementation-phase-reviewer` — reviews a phase's code against plan and spec.
  - `agent-builder` — scaffolds a repo's implementer/reviewer agents.
  - `migration-agent` — rewrites `apg/layers/**` for a migration, then validates.
  - `researcher` — investigates one research question read-only and returns a markdown result in `apg/.scratch/`.

`apg init` is a **main-checkout operation**: run it from the repo's main
checkout, never inside a project worktree (`apg/.worktrees/<name>`) — it
refuses there and names the main checkout.

The suite installs the first time and is then kept in sync (files are
re-written only when their contents change), so running `apg init` again after
upgrading `apg` updates the tools and agents where required.

Installing to `~/.config/opencode/` makes the tools and agents available to every
project's opencode session (not just this one). Project-specific implementer and
reviewer agents are installed into the project's `.opencode/agents/` by the
`agent-builder` agent, never by init. If the project's `.opencode/` holds files
that duplicate the installed suite, `apg init` prints a loud warning listing
them — it never deletes anything. The `agent-builder` may also generate an
optional per-repo `release-agent` — a hidden subagent the `codebase-navigator`
dispatches only after explicit user consent, and the only agent granted
push/tag (as `ask`). The plugin and agents are auto-discovered by opencode.
**Restart opencode** after running `apg init` so the tools and agents are
available in chat.

The suite targets opencode **2.x** and installs at the opencode 2.x global
config root `~/.config/opencode/`; `apg init` neither reads nor writes the V1
user-level root. Each apg release line supports exactly one opencode major:
**apg 0.21.x** pairs with opencode **v1** only, and **apg 0.22.x and later** pairs with
opencode **v2** only — the `~/.config/opencode/` layout and the
`@opencode/plugin` dependency belong to the opencode-v2 line (0.22.x and later).

### 2. `apg scan [dir] [options]`

Runs the scanner + ingestor for the project in `dir` (default: current
directory). Language is auto-detected from the source files — **every language
present** in a multi-language repo is scanned and merged into one graph. A scan
always includes the bundled structural streams when `structfrontend` is
installed, and an auto-detected scan (no `--language`) also includes every
`.opencode/agents/` definition when `agentfrontend` is installed — the
definitions landing as `Agent` nodes. `--language` accepts one or more
comma-separated values: `java`, `go`, `cpp`, `rust`, `ts`, `csharp`, `py`,
`cobol`, `sql`, `ps`; PowerShell (`ps`) claims `.ps1`/`.psm1`/`.psd1` in any
letter case.

`--module` restricts the scan to the named directory and its subtree
(repeatable): a relative value resolves against the scan root, while an
absolute value passes through unchanged. A value naming a missing directory or
a non-directory fails the scan with a named error. Every frontend apg ships
honours the flag — the code languages (`java`, `go`, `cpp`, `rust`, `ts`/`js`,
`csharp`, `py`, `cobol`, `sql`, `ps`), the agent-definition frontend and every
bundled structural stream (`md`, `sh`, `yaml`, `json`, `toml`, `xml`,
`dockerfile`, `makefile`, `ini`, `sln`, `misc`) — so it is not confined to the
monorepo languages. TypeScript is the one granularity exception: its arm
selects whole npm packages, so a value at or above a package root selects that
package's subtree, while a value inside a package (e.g. `packages/app/src`)
selects nothing.

```
apg scan
apg scan --language go /path/to/project
apg scan --language go,ts /path/to/project   # mixed repo, one graph
apg scan --exclude-path "**/*_test.go" --exclude-path "vendor/**"
apg scan --module dir1 --module dir2     # restrict the scan to the dir1 and dir2 subtrees
apg scan --no-build-scripts              # Rust only: skip build scripts + proc-macro server
apg scan --language cobol --std ibm --copy-path copybooks --copy-path shared/cpy
                                         # COBOL: --std <dialect> overrides cobol.dialect in apg/config.json for this run
                                         # (cobol85 default; cobol2002, cobol2014, ibm; cobol2023 refused);
                                         # --copy-path <dir> is a repeatable copybook search directory
apg scan --no-progress                   # silence the live progress stream
apg scan --force                         # true rebuild: discard db.lbug, bypass the fast path and fact cache, re-run every frontend (sources and apg/layers untouched)
apg scan . example.com/pkg other.prefix  # blacklist FQN prefixes (after the dir)
```

While it runs, `apg scan` streams live progress on **stderr** (never into
`apg-frontend.log`): a `Scan running...` start line, one kind symbol per node as
it enters the graph — 🌍 Language, 📦 Module, 📄 File, 🧱 Struct, ⚙️ Function —
and a closing summary line carrying that legend inline with a per-kind count and
one count per scanned language:

```
🌍 Language: 2, 📦 Module: 12, 📄 File: 341, 🧱 Struct: 88, ⚙️ Function: 1204 | go: 1540, ts: 107
```

Progress is on by default when stderr is a terminal and off when it is piped or
redirected; `--no-progress` turns it off.

A stale index is diagnosed by input, never a bare refusal: a staleness refusal
and the scan preamble name every differing freshness input as `differing: …`
(e.g. `sha`, `content key`, `authored digest`; the scan preamble's line also
prints its `Git state:` verdict).

Outputs (all under the gitignored `apg/.trans/` directory; the committed
`apg/` dir holds `config.json` plus the durable `apg/layers/` node files —
one JSON file per authored spec node, FQN `<layer>.<type>.<name>` — the
system of record at rest):

| File | Contents |
|---|---|
| `db.lbug` | Derived LadybugDB graph index, rebuilt by a scan from `apg/layers/**` and the scanned code (queryable) |
| `apg-frontend.log` | Full scanner + ingestor log |

### 3. `apg query "<cypher>"`

Runs a read-only Cypher query against `apg/.trans/db.lbug` (located by walking up
from the current directory). Default output is CSV with a header row; pass
`--json` for pretty-printed JSON objects:

```sh
apg query "MATCH (s:Struct) RETURN s.fqn, s.code_type"
apg query "MATCH (f:Function)-[:Calls]->(t:Function) RETURN f.fqn, t.fqn"
apg query "MATCH (f)-[:UnresolvedCall]->(u) RETURN u.fqn AS target, count(f) AS n ORDER BY n DESC LIMIT 20"
apg query --json "MATCH (s:Struct) RETURN s.fqn, s.code_type LIMIT 5"
```

Query syntax: `MATCH`/`RETURN` only (no raw SQL) — the CLI's read-only contract,
against the pinned engine's dialect (the build section pins `liblbug` 0.22.3; an
installed binary may link an older engine):

- `ORDER BY`, `SKIP`, `LIMIT`, `labels()` and `count(*)` work, and `labels(n)`
  returns a **string**, not a list. `ORDER BY` takes an alias or expression,
  never a position (`ORDER BY 2` silently sorts by the constant), and after
  `WITH` it must be followed by `SKIP`/`LIMIT`. There is no `OFFSET` and no
  `NULLS FIRST/LAST`.
- Aggregation groups **implicitly** — every non-aggregate in the projection is a
  grouping key, so `GROUP BY` is a parse error — and `collect()` over zero rows
  is `[]` on the pinned engine.
- Backtick a reserved word used as an identifier: `end` is the canonical APG
  column (`` n.`end` ``), and `group` needs it when naming a property or label.
  The reserved set is much larger (`order`, `all`, `any`, `case`, `exists`,
  `index`, `table`, `null`, `true`, `false`, `starts`, `ends`, `where`, `when`,
  `then`, `else`, `union`, `with`, `optional`, `profile`, …), while ordinary
  keywords (`limit`, `match`, `return`, `set`, `count`, `skip`) are legal
  identifiers.
- `EXISTS { … }` / `COUNT { … }` pattern subqueries and read-only `CALL` table
  functions (`show_tables()`, `table_info('X')`, `show_functions()`,
  `db_version()`) work; there is no `CALL {}` and no `JOIN` keyword.
- Comparisons use `=`/`<>` (`!=` is a parse error). List indexing is 1-based;
  slices are inclusive at both ends and accept `[a:b]` or `[a..b]`.
  `list_has_any`, `list_min` and `list_max` exist on the pinned engine.
- Unknown properties are binder errors, so scope every `MATCH` by label. The
  database is derived and disposable: one written by a pre-0.21 engine may be
  rejected or warned about stale string hash indexes — rebuild it with
  `apg scan`, never upgrade in place.

## Querying from opencode

`apg init` installs the **apg tool suite** as an opencode **2.x** plugin (into
`~/.config/opencode/plugins/`). In an opencode session, ask the
agent to explore the graph directly — it will pick the right tool:

> *"List the methods of the `Transaction` type in `sdk/go`."*
> *"Who calls `ComputeContentHash`?"*
> *"What functions touch lines 190–240 of `store.go`?"*

Every suite tool takes a required `project` argument — a **registered project
name** (as recorded by `apg project start` / `apg init`) — and none takes a
`directory` or any other path selector. For a project-bound call the shared
plumbing resolves the name through the binary's `apg project resolve <project>`
and runs the real command with the resolved worktree as its working directory
(the caller's cwd is never changed), re-basing stored repo-relative identities
to absolute paths at the tool boundary; `apg_project`'s `start` and `merge` are
main-checkout operations and run from the resolved main checkout instead. An
unregistered name is refused naming the registry and the registered projects,
and an ownerless registered project refuses every project-bound use until a
session claims it with `apg project claim <name>` (the `apg_project` tool's
`claim` action).

| Tool | What it returns |
|---|---|
| `apg_find_symbol` | symbols whose FQN contains a string |
| `apg_modules` | list modules/packages |
| `apg_module_files` / `apg_module_structs` | files / types under a module |
| `apg_file_units` / `apg_file_path` | what a file contains; path → module |
| `apg_methods` / `apg_struct` | methods of a type; type + nested types |
| `apg_json` | a JSON/JSONC file's tree (`fqn,lines,pointer,type,value`), optionally under a pointer prefix |
| `apg_callers` / `apg_callees` | incoming / outgoing `Calls` |
| `apg_uses` | `Uses` edges in/out of a unit |
| `apg_unresolved` | unresolvable calls/uses for a unit or file |
| `apg_hunk` | units overlapping a line range (diff/review join) |
| `apg_query` | ad-hoc read-only Cypher (power users) |
| `apg_scan` | rebuild `apg/.trans/db.lbug` |
| `apg_project` | project lifecycle — `start` (main → worktree + branch + branch DB), `verify`, `merge`, `claim` (take ownership of an ownerless registered project) |
| `apg_node` / `apg_edge` | durable spec mutations — node files under `apg/layers/`, paired edges (each write takes the blocking worktree lock inside its own invocation; no started session) |
| `apg_plan` / `apg_plan_*` | plan phases/tasks/planned nodes, verify gate |
| `apg_review` / `apg_review_*` | coordinator-mediated writer↔reviewer feedback cycle (transient mirrors) |
| `apg_rm` | path-scoped remove — resolves each path against the required registered project's worktree and self-enforces the acting agent's granted globs + the project/worktree boundary |
| `apg_mv` | path-scoped move/rename — source and destination each resolved against the required registered project's worktree and scope-checked (agent globs + worktree boundary; both ends) |
| `apg_cp` | path-scoped copy — source and destination each resolved against the required registered project's worktree and scope-checked (agent globs + worktree boundary; both ends) |

The code-graph tools above return location data; the `apg_project`/`apg_node`/
`apg_edge`/`apg_plan_*`/`apg_review_*` tools operate on the project's spec/plan
graph (see [Graph-native specs and plans](#graph-native-specs-and-plans)).
Every invocation opens the worktree database read-only; a durable
`apg_node`/`apg_edge` write upgrades its own invocation under the blocking
worktree lock and commits inside that critical section — no started session and
no save step (see [Sessions](#sessions-per-invocation-read-only-by-default)).

Every row carries `fqn`, `path`, and `start_line`/`end_line` where relevant, so
the agent can jump straight to source. All suite tools accept an optional
`codeType` (`src`/`test`/`generated`/`external`, plus the structural
`config`/`docs`); omitted = all code, matching the raw graph.

## Graph data model

Node types:

| Label | Properties |
|---|---|
| `Module` | `fqn` |
| `File` | `fqn` (path relative to the git toplevel / scan root — the file's identity), `start_line`, `end_line`, `code_type` |
| `Struct` | `fqn`, `path`, `start`, `end`, `start_line`, `end_line`, `code_type` |
| `Function` | `fqn`, `path`, `start`, `end`, `start_line`, `end_line`, `code_type` |
| `Agent` | `fqn`, `path`, `start_line`, `end_line`, `code_type` |
| `UnresolvedTarget` | `fqn`, `category` (`builtin`/`stdlib`/`external`/`func-value`/`interface-method`/`unknown`) |

One `Agent` node exists per definition file under `.opencode/agents/`: its FQN is
the extension-stripped file name (`agent.go-frontend-implementer`), located at
that definition file's path and line span beside the file's `File` node.

Edge types: `Contains` (Language→Module, Language→File — C# only, for a
namespace-less C# file — Module→Module, Module→File, File→Struct,
File→Function, Struct→Struct, Struct→Function), `Calls` (Function→Function), `Uses`
(Function|Struct→Struct), `UnresolvedCall` (Function→UnresolvedTarget, prop
`target_type`), `UnresolvedUse` (Function|Struct→UnresolvedTarget).

Containment is a strict tree: a module — or, for a namespace-less C# file, the
`csharp` language root — contains files, and a file contains the
structs and functions declared in it. For review workflows, this gives you the
file scope directly: `MATCH (f:File {fqn:'...'})-[:Contains]->(n) RETURN n.fqn`
lists a file's units, and every node's `start_line`/`end_line` joins against
diff hunks (which are line-based).

FQN convention: every code FQN is **language-rooted** — the ingestor materialises
one `Language` node per `lang_switch` stream (its FQN is the bare language id,
e.g. `rust`) and renders a module as `<language-id>.<module-identity>`, so
symbols inherit the root: `parent.name` for structs and unique functions;
`parent.name(T1,T2)` for overloads; Go `init` → `parent.init#<file.go>`. Rust
impl methods hang under their self type (`rust.crate.Type.method`), trait
declarations and default methods under the trait; `Uses` edges record
`impl Trait for Type` relationships (`Type → Trait`). TypeScript FQNs are the
rooted npm-package + file-path-prefixed form: a class `Button` in
`src/components/Button.tsx` of package `@co/ui` is
`ts.@co/ui.src.components.Button.Button`, and its method `onClick` is
`ts.@co/ui.src.components.Button.Button.onClick` (each ES module file is its own
namespace, so same-named symbols in different files never collide). In C#,
each `.sln` is a module and each project a module (its path kept whole),
contained by every solution listing it; an unlisted project is a module at the
`csharp` root. Declarations keep namespace-based FQNs; only a cross-project
duplicate gets the collision qualifier `csharp.<project path>.<Namespace>`. A
global-namespace type has the `csharp` root as its parent (type `Alpha` is
`csharp.Alpha`, its members `csharp.Alpha.<member>`); one declared in more than
one compilation is qualified directly under its project module as
`csharp.<repo-relative project path>.<Type>`, with no namespace segment
(projectless members keep `csharp.<Type>`). A file several projects compile has
one owning project, the first listed target framework is the one compiled, and
a namespace-less C# file (a projectless `.cs` or Razor file declaring no
namespace) sits directly under the `csharp` root. The language
roots are disjoint, so a cross-language collision (`rust.apg` vs `py.apg`) is
impossible by construction. Files and foreign references are NOT rooted: a
`File.fqn` is its repo-relative path (relative to the git toplevel, or the scan
root outside a repo) and an `UnresolvedTarget` FQN stays verbatim.

The bundled structural scanner contributes `File` nodes — and `Struct` nodes for
the structures each format exposes (Markdown headings, shell functions, YAML
keys, TOML tables, …) — for the tracked text/config/packaging files the code
frontends don't claim. They are rooted under the structural stream ids (`md`,
`sh`, `yaml`, `json`, `toml`, `xml`, `dockerfile`, `makefile`, `ini`, `sln`,
`misc`)
and their `code_type` is `config`, except Markdown (`md`), which keeps the
built-in `docs`.

`start`/`end` are **0-based byte offsets**; `start_line`/`end_line` are
**1-based inclusive line numbers**; `path` is the repo-relative source-file
identity (the absolute path is reconstructed at the suite-tool boundary). (Java
and TypeScript scanners report `start`/`end` as UTF-16 code-unit offsets,
matching their compilers' native positions.)

## Graph-native specs and plans (the project model)

A change-set is a **project**: a git branch + its worktree. `apg project start
<name>` — run from the main checkout — branches off the default branch, creates
the worktree at `apg/.worktrees/<name>`, copies the main checkout's current
scan into it (`apg scan` must be current on main first — start refuses a stale
or missing scan), and **prints the worktree path**; sessions then work in that
worktree — the suite resolves it from the registered project name, and CLI
invocations run with cwd inside it (walk-up discovery finds the worktree's own
`apg/` and its branch DB). Main is never a mutation place —
`apg node`/`apg edge`/`apg plan`/`apg review` refuse outside
a project context (the default branch is never a mutation place).

`apg project start <name> --cache-copy auto|clone|copy|skip` (both
`--flag=value` and `--flag value` are accepted) seeds the new worktree's
toolchain cache from the main checkout's. `auto` (the default) attempts a
copy-on-write clone and falls back to a full recursive copy where the
filesystem cannot clone; `clone` fails there with a named error naming the
path and the OS error; `copy` always copies; `skip` creates no cache subtree.
`APG_CACHE_COPY` and the `apg/config.json` key `cache.project-start` supply
the same choice, resolved `--cache-copy` > `APG_CACHE_COPY` >
`cache.project-start` > `auto`.

That cache is **per-worktree**: each frontend's native build cache lives under
the checkout's own `apg/.trans/cache/<language>/` — Go at `<…>/go` (its
`GOCACHE`), Java at `<…>/java/{classes,surface.tsv}`, TypeScript at
`<…>/ts/tsconfig.tsbuildinfo`. It is not the shared fact store: it is
checkout-local, never read from the git common dir, and a fact-store format or
config change leaves it intact.

The **shared fact store** is one redb database per repository at
`<git-common-dir>/apg/facts.db`, shared by every worktree and branch. The
`<git-common-dir>/apg/facts.lock` writer gate serialises writers: a scan that
finds another process writing the store waits a bounded ~30 s and then **exits
non-zero** with an error naming the contention. The gate is held for the
record transaction alone, never while a frontend runs. The legacy
`<git-common-dir>/apg/facts/` directory is retired on the first successful
open and deleted best-effort — the bytes reclaimed are reported, and a failure
is warned and the scan continues.

`apg project delete <name>` — also run from the main checkout — is the abandon
path for a project that is not merged: it removes the project's worktree and
deletes its branch, discarding that branch's commits. It refuses unsafe states
(a worktree with tracked uncommitted changes, a branch not hosted at
`apg/.worktrees/<name>`, the main checkout's current branch) and never touches
the default branch.

The main checkout also keeps a **project registry** at
`<main>/apg/.trans/projects.db` — a binary-owned, local, disposable index
(outside version control) mapping a project name to its worktree path, branch,
owning session and creation time; one worktree belongs to at most one name.
`apg init` registers the built-in `main` row (a re-init refreshes it in place —
one row, the original creation time preserved), and `apg project start <name>`
records the new project's row with the calling `APG_CALLER_SESSION` as owner
(none for a raw CLI call); a name that already has a row is refused, naming the
worktree it resolves to. `apg project merge <name>` and `apg project delete
<name>` remove the row on their success paths (an absent row is a no-op). `apg
project resolve <name>` prints exactly the registered worktree path — the
name → worktree lookup — and `apg project reconstruct` rebuilds every row from
`git worktree list` (the main checkout as `main` plus each linked worktree,
owner cleared, fresh creation time), the repair path for a stale row; nothing
durable lives only in the registry. Ownership gates use: a project-bound caller
is authorised only for the project's owning session or a session whose parentID
chain contains the owner, while the built-in `main` row is readable by every
session; an ownerless row refuses every project-bound use until a session claims
it with `apg project claim <name>` — the claim transfers ownership and reports
the previous owner, and refuses `main` and an unregistered name.

The durable spec is a **node-file store** under `apg/layers/` — one JSON file
per node, authored with `apg node add|rm <layer> <type> <name>` and
`apg edge add|rm <kind> <from> <to>` (see
[Sessions](#sessions-per-invocation-read-only-by-default)); the files are never
hand-edited — the binary validates schema, pairings, and references, and each
write commits its node files inside the same blocking critical section.
The FQN is **`<layer>.<type>.<name>`** — the file name IS the identity, no
project prefix. Six layers:

| layer | node types |
|---|---|
| `requirements` | `stakeholder`, `user`, `requirement`, `constraint` |
| `domain` | `group` (core/supporting/generic; either nests subgroups or holds leaf contents, never both), `actor`, `entity` (`entity`/`event`), `value`, `service`, `constraint` |
| `solution` | `system`, `container` (app/service/db/queue), `component`, `person`, `role` (requires `applies-to` container/component/both), `constraint` |
| `implementation` | `note`, `constraint` (attach-only — a note attaches only to implementation-layer code and its `details` edge names exactly one code FQN) |
| `global` | `constraint` (the laws) |
| `plans` (transient) | `PlanPhase`, `Task`, planned Implementation nodes — `.trans/plans/` only |

Node files carry both halves of every edge (the out half in the source's file,
the matching in half in the target's). Constraints are **prose** — the binary
validates structure and references at write time; whether the prose holds is
assessed by review, never executed. An `implementation`-layer constraint binds
the whole implementation tier unless it carries one `applies-to` edge per
`Language` it binds — every `applies-to` target is a `Language` node naming any
scan language id (a code language, a structural stream, or `agent`). The
**spine** threads the tiers end to end:
`Stakeholder/User —requires→ Requirement ←driven-by— Service
←realises— Component —implemented-by→ code`; every code node is claimed by
exactly one Component (no shared claims), any requirement traces down to the
code that implements it, any code traces up to the why.

`apg spec lint [--tier requirements|domain|solution]` is the deterministic,
read-only integrity check over that node-file store: it reports the mechanical
R3/R4 violations, the tier-1-3 body-budget rule, and the shared mechanical
validator set — the edge-kind matrix, the event-only `publishes`/`subscribes`
target rule, and the model cardinalities, the same functions the write path
calls — as blocking errors, plus the non-blocking tier-1-3 wording advisories.
It never writes. `--tier` is cumulative: the named tier is checked together
with every tier above it, including each coverage rule whose supplying tier is
in scope; omitted, it checks all tiers. Change-set delta coverage is not a lint
rule — that is the `apg plan verify` gate.

### Sessions (per-invocation, read-only by default)

Every database access goes through a **per-invocation session**: each `apg`
invocation opens the worktree `apg/.trans/db.lbug` **read-only**, does its work,
and exits. There is no daemon, no socket and no `apg session` subcommand — the
invocation itself is the only opener, so a durable write with no started
session is impossible by construction.

- **A durable write upgrades the same invocation.** `apg node add|update|rm` /
  `apg edge add|update|rm` reopens the database for writing under the
  **blocking** worktree flock: if another writer holds it the command
  **waits** (never `EAGAIN`/fail-fast), so concurrent writers queue instead of
  failing.
- **One critical section.** Inside the lock the invocation writes the node
  file(s), makes **exactly one git commit**, then projects into the database,
  and releases the lock — dropping back to read-only (or exiting). Nothing is
  written to `apg/layers/**` or the database outside that critical section, and
  there is no save/pending state to flush later.
- **No lifecycle.** There is no `apg session start|save|end|abort` and no
  `apg_session` suite tool; `apg session save` is removed (not a no-op) — the
  commit is part of the write.
- **Scan and merge run between writes.** `apg scan` and `apg project merge`
  need no save+end; they simply run between writes, and freshness is judged
  against the last commit. `apg plan verify` and `apg project merge` are still
  run by the installed binary.

### Planned Implementation nodes (the pre-build bridge)

Code a plan will build exists in the graph *before* it is written: the
plan-writer declares it as a **planned Implementation node** — a
`Module`/`File`/`Struct`/`Function` record at its **real code FQN** carrying
`status: planned` (`apg plan add <project> planned <kind> <fqn>`). When the
code actually exists, the next **branch scan replaces the planned node**: the
scanner finds the FQN, clears `status`, fills in the location, and re-points
its incident edges. On `main` there are no planned nodes — every Implementation
node is real code, and the spine resolves straight through to it.

### Plans & feedback (transient)

The plan serializes to the gitignored, branch-local
`apg/.trans/plans/<project>.jsonl`; feedback lives in the `.trans/<tier>/`
mirrors (in the tier dir of the attached node). Both die with the branch —
nothing is committed. A task's own properties are **title** and **status**;
everything else about it is edges: exactly one **assigned-to** Agent, an
optional **implements** Component, and its per-kind operation edges —
`creates` (a planned node), `modifies` (existing code, or a planned node
licensed at verify by a `creates` of the same FQN in an earlier plan phase),
`deletes` (existing code only), `renames`/`moves` (the live source, plus a
`target` edge to the planned destination). A target-less activity carries no
operation edge.

- `apg plan done` is an **implementer assertion** — no graph verification.
- `apg plan complete` is a **milestone only** — the plan survives until verify.
- `apg plan verify <project>` runs the **pre-merge coherence gate** (every
  planned node **realized** — a branch scan found real code at its FQN; all
  feedback resolved; every `implemented-by` claim and added/changed requirement
  in the change-set delta is covered by a task or phase; every `modifies` of a
  planned node licensed by a `creates` of the same FQN in an earlier phase) and
  prints the merge handoff. `apg project merge <name>` (from the main checkout)
  then runs verify → merge → unguarded main rebuild. A post-merge rebuild that
  fails — a returned error or a panic — unlands the merge instead of leaving a
  stale main graph: the default branch is hard-reset to the pre-merge commit,
  the stale main derived index (`apg/.trans/db.lbug`) is discarded, and the
  project branch and worktree stay so re-running `apg project merge <name>`
  retries with no manual main scan. Push/tag remain human-approved acts.

## Configuration

`apg/config.json` (or a legacy `apg.json` at the project root) customizes
code-type classification and the structural scanner's file scope. Built-in
defaults per language (test/generated/external) apply when no config is
present. For Rust: `test` = `*_test.rs` or a `test`/`tests` path segment;
`generated` = `gen`/`generated` segment; `external` = `vendor`. Shape:

```json
{
  "default": "src",
  "types": [
    { "name": "test", "globs": ["**/test/**", "**/*_test.go"], "names": ["Test*"] },
    { "name": "generated", "globs": ["**/*.pb.go", "**/gen/**"] },
    { "name": "external", "globs": ["vendor/**"] }
  ],
  "structural": {
    "include": ["docs/**", "src/**"],
    "exclude": ["**/*.min.js"],
    "code_type": "config",
    "json": {
      "max_depth": 3,
      "max_items": 50,
      "max_nodes": 2000,
      "overrides": [{ "glob": "deploy/**", "max_depth": 6 }]
    }
  }
}
```

First matching `types` rule wins; otherwise `default`. `globs` match the full
path; `names` match the node simple name or FQN.

The optional **`structural`** section is orthogonal to `default`/`types`: it
scopes *which files the bundled structural scanner claims* and the `code_type`
it assigns them. `include`/`exclude` are globs matched against the repo-relative
path (`*` matches any run including `/`, `?` a single character); an empty
`include` claims everything the extension taxonomy routes, a non-empty `include`
is an allowlist, and `exclude` always wins. The section is **on by default** —
with no `structural` section, every tracked text/config/packaging file the code
frontends don't claim is graphed. Structural records take the `code_type`
`config` unless `code_type` overrides it — except Markdown (`md`), which keeps
the built-in `docs` classification; a matching `types` rule still takes
precedence over this structural fallback.

**JSON trees.** The `json` stream (`.json`, `.jsonc`, `package-lock.json`,
`composer.lock`) parses JSONC — `//` and `/* */` comments and trailing commas
are accepted — and graphs a bounded tree: each object member is a `Struct`
named by its key, recursed to `max_depth` (a top-level key is depth 1); a
scalar is a leaf carrying its `value`; a list of scalars, of lists or of mixed
values is one leaf carrying the compact JSON of its first `max_items` elements
as `items`; a list of objects becomes one `Struct` per element, a sibling of
its key, named `<key>[id=foo]` (keyed by the first of `id`, `name` or `key`,
else `<key>[<index>]`) and capped at `max_items`. Every node's `properties`
column carries its RFC 6901 `pointer` and JSON `type`, and `truncated`
(`depth`/`items`/`nodes`/`value`/`parse`) marks where a limit or a syntax error
cut the tree. `structural.json` sets the limits (defaults 3 / 50 / 2000 nodes
per file); the first `overrides` entry whose `glob` matches the repo-relative
path overrides them; lockfiles (`package-lock.json`, `*.lock.json`,
`composer.lock`) default to depth 1. A JSON file over 50 MB gets its `File`
node only. `apg_json` lists a file's tree in line order.

### Cache materialisation at project start

`apg/config.json` may carry a `cache` section selecting how `apg project start`
seeds the new worktree's toolchain cache:

```json
{
  "cache": { "project-start": "auto" }
}
```

`project-start` is `auto` | `clone` | `copy` | `skip`; the clone fallback
matrix is described under
[the project model](#graph-native-specs-and-plans-the-project-model).
`--cache-copy` and `APG_CACHE_COPY` override it — `--cache-copy` >
`APG_CACHE_COPY` > config > `auto` — and an unknown value is rejected with
`invalid cache-copy policy … — accepted values: auto, clone, copy, skip`.

## Java projects

`apg` scans Java via a `java` process using javac's public compiler API. It
requires **JDK 21 or newer** on your PATH; older JDK releases are not
supported. The brew formula depends on `openjdk`, but openjdk is keg-only, so
`java` is not on your PATH by default. Either link it or export it:

```sh
export PATH="$(brew --prefix openjdk)/bin:$PATH"
# or
brew link --force openjdk
```

## Building from source

Requires: a Rust toolchain and the native build deps — `gcc`/`g++` (the C++
frontend), Go ≥ 1.25 (the Go frontend), `javac` 21 (the Java frontend),
`node`/`npm` (the TypeScript frontend; `build.rs` runs `npm ci` in
`src/tslib`), and a .NET SDK (the C# and T-SQL frontends; `build.rs` runs
`dotnet publish` for `src/csharplib` and `src/sqllib`), plus a C compiler for
the PowerShell frontend (`src/pslib` compiles the tree-sitter runtime and the
grammar's generated C sources). Network is needed at
build time to fetch the pinned rust-analyzer and Ruff/ty engine crates,
`golang.org/x/tools`, the structural scanner's crates.io dependencies, the
PowerShell frontend's crates.io tree-sitter crates (`tree-sitter` and
`woodruffw-trough-tree-sitter-powershell`), and
NuGet packages (including `Microsoft.SqlServer.TransactSql.ScriptDom
180.140.0`).

The base binary does **not** bundle LadybugDB and needs no `cmake`: it links a
**prebuilt static `liblbug`** (0.22.3, fetched from the LadybugDB release and
pointed at with `LBUG_LIBRARY_DIR` / `LBUG_INCLUDE_DIR`) and links OpenSSL
(`openssl@3` on macOS; `pkg-config` + `libssl-dev` on Linux) dynamically. The
base scanner's build deps are therefore Rust + network + that prebuilt static
library; at scan time it needs nothing. The bundled structural scanner
(`src/structlib`, a standalone non-workspace crate) is built the same way and
is equally self-contained at scan time.

The toolchains that compile or stage a frontend are pinned in repo-visible
files consumed by every build path that compiles a frontend, exact where the
mechanism can enforce it: Rust `1.100.0` (the repo-root `rust-toolchain.toml`,
whose `channel` rustup's parent-walk applies to the main crate and every
cargo frontend crate — `src/rustlib`, `src/pylib`, `src/structlib`,
`src/agentlib`, `src/cobollib`, `src/pslib`), Node on the
`26.x` line (`src/tslib/package.json`'s `engines.node` range `>=26.8.1 <27`,
enforced fail-closed by `engine-strict=true` in `src/tslib/.npmrc`; CI pins the
exact `26.9.0`), and Go on the release Linux CI path (`GOTOOLCHAIN` +
`actions/setup-go`, `1.27.1`). Where a path cannot enforce an exact version the
requirement is a documented floor or line, not a floating latest:
`src/golib/go.mod`'s `toolchain go1.27.1` directive bounds the bottle/ambient
path (whose formula `depends_on "go"` is unversioned), so an ambient newer Go is
used as-is; the Homebrew `bottle` path's unversioned `rust`/`node` follow the
same model — its `rust` is not rustup and ignores the root `rust-toolchain.toml`,
and its `node` floats within the `26.x` line that `engine-strict` admits.

```sh
git clone git@github.com:antz29/apg.git
cd apg
cargo build --release
./target/release/apg --version
```

`build.rs` compiles the scanner frontends and stages them to
`target/<profile>/frontends`, which the binary finds at runtime relative to
itself (`<exe_dir>/frontends` or `<exe_dir>/../libexec/frontends`). Set
`APG_FRONTEND_DIR` to override, or `APG_BUILD_FRONTENDS` (comma-separated
allowlist: `go`, `java`, `cpp`, `rust`, `ts`, `csharp`, `struct`, `py`, `agent`, `cobol`, `sql`, `ps`;
`0` to skip all; `struct` is the bundled structural scanner and `agent` the
agent-definition frontend) to
limit what build.rs compiles — the split brew formulae rely on this.

The test suite is split into three tiers (`global.constraint.test-tier-boundaries`):
**unit** (exactly one unit) and **int** (2+ units) are pure in-memory tests that
fake filesystem/database/git/process; **e2e** is any test that does real I/O (a
temp dir, `db.lbug`, git, or a spawned process) and is `#[ignore]`d by definition.
Unit and int tests live in a sibling `src/<module>/tests.rs` (or `src/tests.rs`
for a crate root) reached by a `#[cfg(test)] mod tests;` declaration, in inner
`unit` and `int` submodules; e2e tests live in each crate's top-level
`tests/<module>_e2e.rs` integration crate, wrapped in `mod e2e` (libtest paths
`e2e::…`) and `#[ignore]`d; only the root, structlib and pylib crates share a
`tests/common/mod.rs`; so the tiers run separately:

```sh
cargo test --lib    # fast default gate: unit+int only, seconds, no e2e
cargo test-unit     # unit tier only       (cargo test tests::unit::)
cargo test-int      # int tier only        (cargo test tests::int::)
cargo test-e2e      # e2e tier only, opt-in (cargo test e2e:: -- --ignored --test-threads=4)
```

The e2e tier is the opt-in final gate; it exercises a scratch `/tmp` git repo and
also runs the release-version guard (which reads `Cargo.toml`/`Cargo.lock`/
`README.md` and is therefore e2e), so the release gate is
`scripts/gate.sh --e2e-full` — the complete e2e selection (`cargo build` +
`cargo test --lib` + every e2e scenario).

The gate is `scripts/gate.sh` — the single command that runs, stopping at the
first failure, `actionlint` over `.github/workflows/*.yml` (skipped with a
warning where the dev-machine tool is absent), a per-file `ruby -c` over
`Formula/*.rb`, `cargo fmt --check`, `cargo check --all-targets`,
`cargo clippy --all-targets -- -D warnings`, `cargo build`, `cargo test --lib`
(the fast unit+int default), the `opencode-suite/node_modules` bootstrap from
the committed `opencode-suite/bun.lock` (skipped when the directory is
present), `bun test` (in `opencode-suite/`) and `node --test` (in
`src/tslib/`). `scripts/gate.sh --e2e` and `scripts/gate.sh --e2e-full` both
append the e2e tier through the per-binary runner `bash scripts/test-e2e.sh`,
and differ only in that runner's selection: `--e2e` is the **hermetic**
selection — the built `apg` binary alone, so a scenario that spawns a
per-language frontend (an acceptance scan) or the pinned-scale 50k-file rescan
is excluded — while `--e2e-full` is the **complete** selection, running every
e2e scenario (the real-frontend acceptance scans and the pinned-scale rescan
included). The runner builds every `*_e2e` test binary once and runs each as
its own process under a bounded pool: `E2E_JOBS` concurrent binaries (default
`min(8, CPU cores)`) at `E2E_THREADS` libtest threads each (default 4), heavy
binaries (`splice_e2e`) capped lower, one log per binary under
`target/e2e-logs/`, and a non-zero exit on any failure — and the opencode-suite
boundary e2e. It is run-only for every agent except `build-implementer`, which
owns `scripts/**`.

## Project layout

```
src/main.rs          apg CLI (init / scan / query / node / edge / plan / project / review) + pipeline driver
src/ingest.rs        two-pass ingestion, canonical FQN rendering
src/load/            PARQUET load files → db.lbug
src/classify.rs      code_type classification
src/layers.rs        node-file model: layers, validation, ingestion of apg/layers/
src/node_cmd.rs      durable node-file mutations (apg node / apg edge)
src/plan_cmd.rs      phased execution plan (apg plan, incl. the verify gate)
src/project_cmd.rs   project contexts (apg project start / merge, git2)
src/review_cmd.rs    coordinator-mediated writer↔reviewer feedback cycle (apg review)
src/specs.rs         plan/feedback JSONL serialization + re-ingest on scan
src/git.rs           git2 identity + worktree operations
src/version_gate.rs  apg/config.json layout version gate
src/golib/           Go scanner
src/javalib/         Java scanner (javac)
src/cpplib/          C++ scanner (tree-sitter)
src/rustlib/         Rust scanner (rust-analyzer engine; separate Cargo project)
src/tslib/           TypeScript scanner (official TypeScript compiler, Node)
src/csharplib/       C# scanner — .cs/.csx/.cshtml/.razor (Roslyn + Razor; project-aware; separate build)
src/pylib/           Python scanner (Astral ty/Ruff engine; separate Cargo project)
src/cobollib/        COBOL scanner (hand-written COBOL parser; separate Cargo project)
src/sqllib/          T-SQL scanner (ScriptDom; separate .NET project)
src/pslib/           PowerShell scanner (woodruffw-trough-tree-sitter-powershell; separate Cargo project)
src/structlib/       bundled structural scanner — Markdown + shell/YAML/JSON/TOML/XML (incl. MSBuild .csproj/.vbproj/.vcxproj/.sqlproj/.props/.targets, .config/.resx)/sln/Dockerfile/Makefile/INI + residual misc (standalone non-workspace Rust crate; absorbs the retired src/mdlib)
src/agentlib/        bundled agent-definition frontend — `.opencode/agents/*.md` → Agent nodes (standalone non-workspace Rust crate)
opencode-suite/      install template for `apg init` (plugins/, lib/, agents/; embedded in src/main.rs)
install.sh           curl | sh installer for Linux (prebuilt release tarballs)
Formula/scanner.rb     apg binary (ingestor + query CLI) + bundled structural and agent-definition frontends
Formula/apg-go.rb      Go scanner frontend
Formula/apg-java.rb    Java scanner frontend
Formula/apg-cpp.rb     C++ scanner frontend
Formula/apg-rust.rb    Rust scanner frontend
Formula/apg-ts.rb      TypeScript scanner frontend
Formula/apg-csharp.rb  C# scanner frontend
Formula/apg-py.rb      Python scanner frontend
Formula/apg-cobol.rb   COBOL scanner frontend
Formula/apg-sql.rb     T-SQL scanner frontend
Formula/apg-ps.rb      PowerShell scanner frontend
```

## License

MIT
