// Shared plumbing for the apg tool suite (installed by `apg init` into
// .opencode/lib/apg.ts). Lives outside .opencode/tools/ so opencode does not
// auto-discover it as a tool.
//
// Each suite tool shells out to `apg query` with a curated, fixed Cypher
// template. This module owns project/worktree resolution, the subprocess call,
// and Cypher string-literal escaping (so structured args can never break out
// of or inject into a query).
//
// The suite targets opencode 2.x's plugin model: a tool is registered through
// `Plugin.define({ id, setup(ctx) })`, whose `setup` context supplies the
// plugin load location (`ctx.location`) and the permission engine
// (`ctx.permission`); a registered tool's `execute(input, context)` receives
// the executor context carrying the caller identity (`agent`, `sessionID`,
// `messageID`, `id`) plus `progress`/`signal`. The plumbing reads ONLY those V2
// sources: the project root resolves from `ctx.location` (never a V1 load-path
// field), and fs scope is asserted through `ctx.permission.assert` (never by
// re-deriving an agent's edit grants here).

import { existsSync, readdirSync, realpathSync } from "node:fs"
import path from "node:path"

/**
 * The context the suite's shared plumbing reads, assembled by each tool from
 * two opencode 2.x sources before it calls into the lib:
 *
 *  - the V2 **tool-executor context** — the second argument to a registered
 *    tool's `execute(input, context)` — which carries the caller identity
 *    `agent` (the acting agent's ID), `sessionID`, `messageID`, and `id`, plus
 *    `progress` and `signal`; and
 *  - the plugin instance's **load location**, captured from the plugin context
 *    (`ctx.location`) at `setup` and merged with the executor context — the
 *    `directory` the plugin loaded in and its `project`.
 *
 * Typed structurally here so this module never imports `@opencode/plugin` at
 * runtime: the tools pass the real fields and the plugin-free unit/e2e tiers
 * supply a faked context.
 */
export interface ToolContext {
  /** The acting agent's ID (the tool-executor context's `agent`). */
  agent: string
  /** The session ID (the tool-executor context's `sessionID`). */
  sessionID: string
  /** The tool-call message ID (the tool-executor context's `messageID`). */
  messageID: string
  /** The tool call's ID (the tool-executor context's `id`). */
  id: string
  /** Reports progress for a long-running tool call (the context's `progress`). */
  progress?: (status: unknown) => void | Promise<void>
  /** Aborts cancellable work (the context's `signal`). */
  signal?: AbortSignal
  /** The plugin instance's load location, captured from `ctx.location` at
   *  `setup` — the source of the project root (`ctx.location.directory` /
   *  `ctx.location.project`). */
  location?: { directory?: string; project?: { id: string; directory?: string; canonical?: string } }
  /** The required registered project name a project-bound call names (the
   *  binary's `APG_PROJECT`), resolved through `resolveProjectWorktree`. */
  projectName?: string
  /** The resolved worktree path `resolveProjectWorktree` returned for
   *  `projectName` — the working directory every project-bound spawn runs in,
   *  and the base stored repo-relative identities rebase against. */
  worktree?: string
  /** The caller's session-id ancestor chain, outermost→innermost, exported to
   *  the binary as `APG_CALLER_ANCESTORS`. Sourced from the plugin's session
   *  graph: the tools derive it with `sessionAncestors` from the plugin
   *  context's `session.get`, walking `parentID`. The opencode 2.x
   *  tool-executor context itself still supplies none. */
  ancestors?: readonly string[]
}

/** The apg binary to spawn: APG_BINARY env override, default "apg" on PATH. */
export function apgBinary(): string {
  return process.env.APG_BINARY || "apg"
}

/**
 * Resolves a required registered project's worktree through the binary's
 * `apg project resolve <projectName>` verb, returning exactly the path it
 * prints (trimmed). The binary reads the main checkout's registry and refuses
 * an unregistered name naming the registry path and the registered project
 * names; that refusal is surfaced as a thrown `Error` naming the
 * `apg project resolve <name>` command, its exit code, the cwd the lookup ran
 * against and the binary's stderr verbatim — never a fabricated path and never
 * a fallback to the caller's cwd.
 *
 * The lookup runs from the caller's context directory chain
 * (`context.location` / `process.cwd()`), so no new directory selector is
 * added: `apg project resolve` walks up to the checkout's `apg/` from there.
 *
 * Real I/O (a subprocess), so it is covered by the opt-in suite e2e, never the
 * side-effect-free unit tier.
 */
export async function resolveProjectWorktree(context: ToolContext, projectName: string): Promise<string> {
  const cwd =
    context.location?.directory ||
    context.location?.project?.directory ||
    context.location?.project?.canonical ||
    process.cwd()
  const result = await Bun.$`${apgBinary()} project resolve ${projectName}`.cwd(cwd).quiet().nothrow()
  if (result.exitCode !== 0) {
    throw new Error(
      `apg project resolve ${projectName} failed (exit ${result.exitCode}):\ncwd: ${cwd}\n${result.stderr.toString().trim()}`,
    )
  }
  const worktree = result.stdout.toString().trim()
  if (!worktree) {
    throw new Error(`apg project resolve ${projectName}: no worktree path on stdout (cwd: ${cwd})`)
  }
  return worktree
}

/**
 * The MAIN checkout root for a caller that may sit inside a linked project
 * worktree, plus that worktree's project name.
 *
 * The suite runs with cwd inside `<main>/apg/.worktrees/<project>`, but the
 * write boundary the fs tools enforce is anchored to the MAIN checkout — the
 * repo root the worktree shares its `.git` with — so a tool must resolve
 * `<main>` from the caller's resolved project worktree. `root` is that main
 * checkout; `project` is the linked worktree's name `<project>`, or `null` when
 * the caller is in the main checkout itself.
 *
 * The fs-scope frame is anchored on `context.worktree` ALONE: when a project
 * was resolved (every fs tool does this before asserting), that worktree is the
 * sole start, so the frame root is the main checkout it belongs to and never a
 * directory the session merely has cwd in. With no resolved worktree the START
 * comes from the plugin instance's V2 load location (`context.location`,
 * captured from `ctx.location` at `setup`): `location.directory`, then
 * `location.project.directory`, then `location.project.canonical` when present,
 * then `process.cwd()` — the only context source read.
 *
 * Resolution is canonical-first and path-first: the caller's directory is made
 * absolute and symlink-resolved, then the documented
 * `<main>/apg/.worktrees/<project>` layout (`apg project start`'s worktree
 * home) decodes straight to `<main>` + `<project>`. When no such layout is
 * present — the main checkout, or a worktree at another path — git's own layout
 * decides: a linked worktree's git dir is `<main>/.git/worktrees/<project>`
 * (whose grandparent is the main root), the main checkout's is `<main>/.git`.
 * Returns `null` when nothing resolves (no git repository).
 *
 * Real I/O (fs + git), so it is covered by the opt-in suite e2e, never the
 * side-effect-free int tier. It is the default frame-root resolver of
 * `fsScopeDecision` and is never imported by the fs tools (`apg_rm` / `apg_mv` /
 * `apg_cp` only `path.resolve` their arguments and pass the merged context):
 * the DECISION owns frame resolution and canonicalisation, so no tool resolves
 * the main root or canonicalises a path itself.
 */
export async function mainCheckoutRoot(
  context: ToolContext,
): Promise<{ root: string; project: string | null } | null> {
  const starts = context.worktree
    ? [context.worktree]
    : [
        context.location?.directory,
        context.location?.project?.directory,
        context.location?.project?.canonical,
        process.cwd(),
      ]
  for (const s of starts) {
    if (!s) continue
    // Canonicalise so relative/trailing-slash/symlinked spellings of the same
    // directory all resolve to the same frame.
    let dir = path.resolve(s)
    try {
      dir = realpathSync(dir)
    } catch {
      // A non-existent path keeps its lexical form; git below fails closed.
    }

    // The documented layout: `<main>/apg/.worktrees/<project>` — the worktree
    // root is the segment right after `.worktrees`.
    const segs = dir.split(path.sep)
    for (let i = 0; i + 2 < segs.length; i++) {
      if (segs[i] === "apg" && segs[i + 1] === ".worktrees" && segs[i + 2]) {
        return { root: segs.slice(0, i).join(path.sep) || path.sep, project: segs[i + 2] }
      }
    }

    // Otherwise fall back to git: a linked worktree's git dir is
    // `<main>/.git/worktrees/<project>`; the main checkout's is `<main>/.git`.
    const out = await Bun.$`git rev-parse --git-dir`.cwd(dir).quiet().nothrow()
    if (out.exitCode !== 0) continue
    const gitDirRaw = out.stdout.toString().trim()
    if (!gitDirRaw) continue
    const gitDir = path.resolve(dir, gitDirRaw)
    const linked = /^(.*)[/\\]worktrees[/\\]([^/\\]+)$/.exec(gitDir)
    if (linked) return { root: path.dirname(linked[1]), project: linked[2] }
    return { root: path.dirname(gitDir), project: null }
  }
  return null
}

/**
 * Canonicalises a filesystem path into the SAME symlink-resolved frame
 * `mainCheckoutRoot` resolves its root in: the absolute path with every symlink
 * on its EXISTING prefix followed to its real target. A path that does not
 * exist yet cannot be `realpath`'d, so the deepest EXISTING ancestor is
 * resolved and the remaining (non-existent) segments are re-appended lexically
 * — a destination like `<worktree>/src/new.rs` stays comparable to the resolved
 * frame, while a symlink anywhere on the existing prefix (a `directory` spelled
 * through one, or a worktree-internal link pointing into the main checkout) is
 * followed to its real target and judged on it. This keeps the fs tools'
 * candidate and root comparisons in ONE frame, and that canonical path is the
 * input `fsScopeDecision` maps into the main-anchored resource it asserts.
 *
 * Real I/O (fs), so it is covered by the opt-in suite e2e, never the pure unit
 * tier.
 */
export function canonicalPath(p: string): string {
  let abs = path.resolve(p)
  const tail: string[] = []
  while (true) {
    try {
      const real = realpathSync(abs)
      return tail.length === 0 ? real : path.join(real, ...tail)
    } catch {
      const parent = path.dirname(abs)
      if (parent === abs) return path.join(abs, ...tail)
      tail.unshift(path.basename(abs))
      abs = parent
    }
  }
}

/**
 * Maps an already-canonical ABSOLUTE path into the MAIN-anchored resource
 * opencode's permission engine matches: the bare, `/`-separated path relative
 * to the main checkout root — the same spelling an agent's `edit` globs are
 * written against (`src/a.rs`, `apg/.worktrees/<project>/x.txt`). No leading
 * `/`.
 *
 * `root` + `p` inside the root, strictly below it (`"/repo"` + `"/repo/src/a.rs"`
 * → `"src/a.rs"`); a path equal to the root, outside it, or escaping it (`..`)
 * is returned UNCHANGED ABSOLUTE, so a genuinely external path is still asserted
 * against the agent's absolute rules.
 *
 * PURE (no fs, no subprocess, no `Bun.$`): both arguments are assumed already
 * canonical — resolving the frame root (`mainCheckoutRoot`) and symlink-resolving
 * the path (`canonicalPath`) are the caller's seams, never this mapping's.
 */
export function mainAnchoredResource(p: string, root: string): string {
  const rel = path.relative(root, p)
  if (!rel || rel === ".." || rel.startsWith(`..${path.sep}`) || path.isAbsolute(rel)) return p
  return rel.split(path.sep).join("/")
}

/**
 * The stored↔absolute identity boundary, side-effect-free (no fs, no
 * subprocess, no `Bun.$`): given the caller's project directory and a path,
 * it returns the OTHER spelling of the same file.
 *
 * - A stored repo-relative identity (the graph's File `fqn` / Struct/Function
 *   `path` — `/`-separated, no leading `/`) resolves to the absolute path
 *   under `projectDir`, so a consumer can open it.
 * - An input that is already absolute and under `projectDir` maps back to the
 *   stored repo-relative value, ready for a Cypher path column.
 *
 * The two directions round-trip. An absolute path outside `projectDir` (there
 * is no stored spelling to recover) and the empty string pass through
 * unchanged.
 */
export function resolveProjectPath(projectDir: string, value: string): string {
  if (!value) return value
  if (path.isAbsolute(value)) {
    const rel = path.relative(projectDir, value)
    if (rel === "" || rel.startsWith("..") || path.isAbsolute(rel)) return value
    return rel.split(path.sep).join("/")
  }
  return path.join(projectDir, value)
}

// ── Filesystem scope enforcement (apg_rm / apg_mv / apg_cp) ────────────────
//
// The three fs tools (`opencode-suite/tools/apg_rm.ts` / `apg_mv.ts` /
// `apg_cp.ts`) SELF-ENFORCE per-path scope so a code-writer implementer can
// implement plan `deletes`/`renames`/`moves` tasks only inside the surface it
// owns. The opencode tool-level grant is just the callability gate; the real
// per-path boundary is asserted through opencode 2.x's OWN permission engine —
// `ctx.permission.assert(...)` with the `edit` action and the resolved target
// path(s) as `resources` — rather than by re-deriving the agent's edit grants
// here.
// `fsScopeDecision` is the thin, fail-closed wrapper over that assert: it
// passes ALL of an operation's paths in ONE call, so opencode's
// any-deny/else-any-ask/else-allow resolution across the resource set decides
// the operation, and it turns an assert rejection into a decision so the
// contract stays testable against a stubbed `permission.assert`. This module
// stays PLUGIN-FREE — `permission` is a structurally-typed `{ assert }` seam
// and the acting agent name arrives as a plain string on the tool context, so
// nothing here imports `@opencode/plugin` at runtime.
//
// MAIN-ANCHORED FRAME: the acting agent's `edit` grants are written against the
// session workspace root (a code-writer's grants are
// `apg/.worktrees/*/<glob>`), and opencode evaluates that agent's whole
// effective `edit` rule set for the asserted path. A bare ABSOLUTE path matches
// the opening `{ resource: "*", effect: "deny" }` rule, so the resource must be
// asserted in the frame the grants are written in. `fsScopeDecision` — never the
// fs tools — owns that frame: it resolves the main checkout root
// (`mainCheckoutRoot`) and canonicalises every operative path (`canonicalPath`)
// through ONE injectable seam, then maps each canonical path through
// `mainAnchoredResource` to the bare, `/`-separated main-relative resource
// opencode matches (`src/a.rs`, `apg/.worktrees/<project>/x.txt`). A path
// genuinely outside the main checkout has no such spelling and stays absolute.
// An unresolvable frame root refuses the operation rather than let absolute
// paths through. The `save` always-allow patterns ride the SAME frame — what an
// "always allow" stores is what the NEXT decision matches — so each is split at
// its first wildcard and only the literal path prefix is canonicalised through
// the SAME injected canonicaliser while the glob tail is preserved verbatim
// (`/repo/src/**` → `src/**`); a wildcard-free pattern is canonicalised
// wholesale; an empty or relative literal prefix is not canonicalised at all
// and the whole pattern maps lexically; then the result is mapped into the
// main-anchored frame with `mainAnchoredResource`.

/** The outcome of asserting one operation's resources against opencode 2.x's
 *  permission engine. `allowed` is true when `permission.assert` resolved for
 *  every resource (opencode applies its any-deny/else-any-ask/else-allow
 *  precedence across the whole resource set within ONE call); `reason` carries
 *  the refusal when the assert threw/rejected, when the permission surface was
 *  absent, or when the main checkout frame root could not be resolved
 *  (fail-closed), and is `null` when allowed. */
export interface FsScopeDecision {
  allowed: boolean
  reason: string | null
}

/**
 * The fail-closed, testable fs-scope decision: assert an fs operation's target
 * path(s) against opencode 2.x's permission engine and reduce the outcome to
 * `{ allowed, reason }`.
 *
 * - `permission` — the plugin's `ctx.permission`, a structurally-typed
 *   `{ assert }` seam (never an `@opencode/plugin` import). Passed in so the
 *   decision never depends on a runtime plugin type and the int tier can drive
 *   it against a stub.
 * - `context` — the V2 tool-executor context; `sessionID`/`agent`/`messageID`/
 *   `id` build the assert's caller identity, and the frame root is resolved from
 *   it.
 * - `resources` — the operation's resolved ABSOLUTE path(s) as the tools resolve
 *   them. `fsScopeDecision` — never the tools — canonicalises each one and maps
 *   it to its main-anchored resource before the assert (see the MAIN-ANCHORED
 *   FRAME note above). ALL of an operation's paths are asserted in ONE call, so
 *   opencode's any-deny/else-any-ask/else-allow precedence across the whole set
 *   decides it: an `apg_mv`/`apg_cp` whose source is allowed but whose
 *   destination is denied is refused.
 * - `save` — the patterns opencode stores when the user chooses "always allow".
 *   They ride the SAME frame as `resources` — what an "always allow" stores is
 *   what the next decision matches — so each is mapped to its main-anchored form
 *   inside this decision: a pattern is split at its first wildcard and only the
 *   literal path prefix is canonicalised through the SAME injected canonicaliser
 *   while the glob tail is preserved verbatim (`/repo/src/**` → `src/**`); a
 *   wildcard-free pattern is canonicalised wholesale; an empty or relative
 *   prefix is not canonicalised at all and the whole pattern maps lexically;
 *   then the result is mapped through `mainAnchoredResource`. Omitted from the
 *   call when absent or empty.
 * - `frame` — the injectable frame seam, defaulting to the real helpers: a
 *   frame-root resolver (`mainCheckoutRoot(context)` → its `.root`) and a
 *   canonicaliser (`canonicalPath`). Overridable per call so the int tier drives
 *   this decision with pure stand-ins and no fs/git/process I/O.
 *
 * The assert args are built from `context`: `sessionID`, `source`
 * (`{ type: "tool", messageID, id }`), `action: "edit"`, and the main-anchored
 * `resources` (plus `save` when non-empty). Exactly ONE form per resource and
 * per save pattern reaches `assert` — never both the absolute and the anchored
 * spelling, which would re-trigger the opening `*` deny. `agent` is included
 * only when `context.agent` is non-empty, so an absent agent lets opencode
 * default to the session's agent.
 *
 * FAIL-CLOSED: a missing `permission` (or `assert`) refuses with a clear reason
 * BEFORE any frame work, an unresolvable frame root (the injected resolver
 * returning `null`) refuses rather than falling through to absolute paths, and
 * an `assert` that throws/rejects (a `deny` rule, or a rejected prompt — a
 * `Tool.Error` carrying the reason) refuses with the thrown error's reason. An
 * allowed assert resolves to `{ allowed: true, reason: null }`.
 *
 * TIER ROUTING: in production the seam does real I/O (`mainCheckoutRoot` shells
 * out to `git rev-parse`, `canonicalPath` follows symlinks) and
 * `permission.assert` evaluates real rules (and, on `ask`, prompts the user), so
 * the REAL frame is covered only by the opt-in suite e2e
 * (`opencode-suite/tests/boundary.e2e.test.ts`). The int tier drives this same
 * decision with pure frame stand-ins (a fixed root resolver plus an identity
 * canonicaliser) and a stubbed `assert` — two units wired, no real I/O — while
 * `mainAnchoredResource` alone is the pure unit tier.
 */
export async function fsScopeDecision(
  permission: { assert: (args: FsAssertArgs) => Promise<void> } | undefined,
  context: ToolContext,
  resources: readonly string[],
  save?: readonly string[],
  frame: {
    resolveRoot: (context: ToolContext) => Promise<string | null>
    canonicalise: (p: string) => string
  } = {
    resolveRoot: async (context) => (await mainCheckoutRoot(context))?.root ?? null,
    canonicalise: canonicalPath,
  },
): Promise<FsScopeDecision> {
  if (!permission || typeof permission.assert !== "function") {
    return {
      allowed: false,
      reason: "opencode permission surface unavailable (fail-closed): refusing every path",
    }
  }
  const root = await frame.resolveRoot(context)
  if (!root) {
    return {
      allowed: false,
      reason: "main checkout root unavailable (fail-closed): refusing every path",
    }
  }
  const args: FsAssertArgs = {
    sessionID: context.sessionID,
    source: { type: "tool", messageID: context.messageID, id: context.id },
    action: "edit",
    resources: resources.map((p) => mainAnchoredResource(frame.canonicalise(p), root)),
  }
  const saveResource = (p: string): string => {
    const at = p.search(/[*?]/)
    if (at < 0) return mainAnchoredResource(frame.canonicalise(p), root)
    const prefix = p.slice(0, at)
    // An empty or relative prefix is cwd-coupled (canonicalPath("") would
    // resolve process.cwd()); map the whole pattern lexically, as before.
    if (!path.isAbsolute(prefix)) return mainAnchoredResource(p, root)
    const canon = frame.canonicalise(prefix)
    // Keep the separator a prefix ending in "/" carried, so `/repo/src/**`
    // canonicalises to `src/**` rather than `src**`.
    const sep = prefix.endsWith("/") && !canon.endsWith("/") ? "/" : ""
    return mainAnchoredResource(canon + sep + p.slice(at), root)
  }
  if (context.agent) args.agent = context.agent
  if (save && save.length > 0) args.save = save.map(saveResource)
  try {
    await permission.assert(args)
    return { allowed: true, reason: null }
  } catch (err) {
    return { allowed: false, reason: assertFailureReason(err) }
  }
}

type FsAssertArgs = {
  sessionID: string
  agent?: string
  source: { type: "tool"; messageID: string; id: string }
  action: "edit"
  resources: readonly string[]
  save?: readonly string[]
}

/** The refusal reason from a `permission.assert` rejection: the thrown error's
 *  `message`, else a `Tool.Error`'s `reason` field, else its string form. */
function assertFailureReason(err: unknown): string {
  if (err && typeof err === "object") {
    const e = err as { message?: unknown; reason?: unknown }
    if (typeof e.message === "string" && e.message.length > 0) return e.message
    if (typeof e.reason === "string" && e.reason.length > 0) return e.reason
  }
  return err === undefined ? "permission denied" : String(err)
}

/**
 * The rebase-column set for one row of `apg_find_symbol`'s result, whose
 * columns are `kind, n.fqn, n.path, n.start_line, n.end_line`.
 *
 * `apg_find_symbol` matches every node kind through one query, but the stored
 * repo-relative identity lands in a DIFFERENT cell depending on the kind: a
 * File row's `n.fqn` (column 1) IS its stored source path and File nodes carry
 * no `path` (column 2 is empty), while a Struct/Function row's `n.fqn` is a
 * symbol name and its `n.path` (column 2) is the stored source path. So a File
 * row rebases its fqn cell and every other kind rebases its path cell — never
 * both blindly, because a symbol fqn is not a path (`resolveProjectPath` would
 * join it under the project directory into a bogus path).
 *
 * Pure: no fs, no subprocess, no `Bun.$` — safe for the `bun test` unit tier.
 */
export function findSymbolRebaseColumns(row: string[]): number[] {
  return row[0] === "File" ? [1, 2] : [2]
}


/** Prefix of the error string runCypher returns when `apg query` exits non-zero;
 *  the exit code and the CLI's stderr follow it. Shared with `isQueryError` so
 *  the producer and the discriminant cannot silently drift apart. */
export const QUERY_FAILED_PREFIX = "apg query failed"

/** The refusal the project-bound helpers surface when the caller has no
 *  resolved project worktree (`context.worktree`): they never walk up from a
 *  load location or cwd to find a database, so an unresolved project is a hard
 *  refusal rather than a silent query against another checkout. Distinct from
 *  `NO_DB_ERROR` and shared with `isQueryError`, so `runCypher`'s returned
 *  refusal can never be misparsed as CSV. */
export const MISSING_WORKTREE_ERROR =
  "Error: no resolved project worktree. Resolve a registered project before running this tool."

/** The no-database failure signal — no `apg/.trans/db.lbug` was found. Kept
 *  distinct from `MISSING_WORKTREE_ERROR` and shared with `isQueryError` so the
 *  discriminant and any producer cannot silently drift apart. */
export const NO_DB_ERROR =
  "Error: no apg/.trans/db.lbug found. Run `apg scan` in the project root first."

/** The narrow slice of opencode 2.x's session API the ancestor walk reads: one
 *  `get({ sessionID })` lookup returning that session's optional `parentID`.
 *  Typed structurally so this module never imports `@opencode/plugin` at
 *  runtime, and the unit tier can inject a fake. */
export interface SessionLookup {
  get(input: { sessionID: string }): Promise<{ parentID?: string } | undefined | null>
}

/** The most session ids `sessionAncestors` will walk — the current session
 *  plus its ancestors. Bounds the walk against a malformed or adversarial
 *  session graph. */
export const SESSION_ANCESTOR_MAX_DEPTH = 16

/**
 * The caller's session-id chain, outermost→innermost (the current session
 * last), derived from the plugin's session graph: starting at `sessionID`,
 * follow each session's `parentID` through `session.get`, then reverse — the
 * order the binary's `APG_CALLER_ANCESTORS` expects.
 *
 * Bounded to `SESSION_ANCESTOR_MAX_DEPTH` ids and cycle-safe: an id already in
 * the chain ends the walk, so a `parentID` cycle can never loop. Tolerant of a
 * failed or absent lookup — a throwing accessor, an omitted one, or a session
 * with no `parentID` keeps what was safely derived instead of throwing, and a
 * blank `sessionID` yields `[]`.
 */
export async function sessionAncestors(
  session: SessionLookup | undefined,
  sessionID: string,
): Promise<string[]> {
  const chain: string[] = []
  const seen = new Set<string>()
  let current = sessionID.trim()
  while (current.length > 0 && chain.length < SESSION_ANCESTOR_MAX_DEPTH && !seen.has(current)) {
    seen.add(current)
    chain.push(current)
    if (!session) break
    try {
      current = ((await session.get({ sessionID: current }))?.parentID ?? "").trim()
    } catch {
      break
    }
  }
  return chain.reverse()
}

/** The caller's project environment for one child process: `APG_PROJECT` (the
 *  required `context.projectName`), `APG_CALLER_SESSION` (`context.sessionID`)
 *  and — only when the context carries a session-id chain — `APG_CALLER_ANCESTORS`
 *  (outermost→innermost, trimmed, empties dropped). `process.env` is copied, never
 *  mutated, and the caller's own cwd is never changed. Shared by `runCypher`
 *  and `runInProject`. */
function callerEnv(context: ToolContext): Record<string, string | undefined> {
  const env: Record<string, string | undefined> = {
    ...process.env,
    APG_PROJECT: context.projectName,
    APG_CALLER_SESSION: context.sessionID,
  }
  const ancestors = (context.ancestors ?? []).map((id) => id.trim()).filter((id) => id.length > 0)
  if (ancestors.length > 0) env.APG_CALLER_ANCESTORS = ancestors.join(",")
  return env
}

/**
 * Runs a Cypher query against the resolved project's db and returns CSV text
 * with a header row on success. On failure it returns an error STRING — never a
 * throw, never data — that `isQueryError` recognizes: `MISSING_WORKTREE_ERROR`
 * (the caller has no resolved project worktree) or a string beginning with
 * `QUERY_FAILED_PREFIX`, carrying `apg query`'s exit code, stderr verbatim and
 * the resolved worktree it ran against.
 * Both failure signals are built from the constants above, which `isQueryError`
 * also tests against, so the failure contract stays structural rather than
 * duplicated string literals.
 *
 * PROJECT BOUND: the query runs in the resolved `context.worktree` (through
 * `resolveProjectWorktree`) with the caller's project environment set
 * (`callerEnv`) — never the caller's cwd, and never a walk-up that could reach
 * another checkout's database. A missing worktree is `MISSING_WORKTREE_ERROR`;
 * a missing database inside it is the binary's own named refusal, surfaced
 * through the same `QUERY_FAILED_PREFIX` string.
 *
 * DEFAULT-RAW seam (`requirements.requirement.absolute-paths-at-tool-boundary`):
 * with no `opts`, the stored form is returned verbatim, so raw `apg query` is
 * untouched. A curated tool opts in by naming the CSV columns that carry a
 * stored repo-relative identity; those cells are resolved to absolute paths
 * under the RESOLVED WORKTREE (`context.worktree`) before the CSV is
 * re-serialized. A tool whose identity cell depends on the row's kind (e.g.
 * `apg_find_symbol`, where a File's identity is its fqn cell and a symbol's is
 * its path cell) passes a predicate `(row) => number[]` instead of a fixed
 * column list. The header row is never rebased.
 */
export async function runCypher(
  context: ToolContext,
  cypher: string,
  opts?: { rebaseColumns?: number[] | ((row: string[]) => number[]) },
): Promise<string> {
  const root = context.worktree
  if (!root) {
    return MISSING_WORKTREE_ERROR
  }
  const result = await Bun.$`${apgBinary()} query ${cypher}`.cwd(root).env(callerEnv(context)).quiet().nothrow()
  if (result.exitCode !== 0) {
    return `${QUERY_FAILED_PREFIX} (exit ${result.exitCode}):\n${result.stderr.toString().trim()}\nworktree: ${root}`
  }
  const out = result.stdout.toString().trim()
  const colsOpt = opts?.rebaseColumns
  if (!colsOpt) return out
  if (Array.isArray(colsOpt) && colsOpt.length === 0) return out
  const rebased = csvToRows(out).map((row, i) => {
    if (i === 0) return row
    const cols = typeof colsOpt === "function" ? colsOpt(row) : colsOpt
    return row.map((cell, j) => (cols.includes(j) ? resolveProjectPath(root, cell) : cell))
  })
  return rebased
    .map((row) =>
      row
        .map((cell) => (/[",\n\r]/.test(cell) ? `"${cell.replace(/"/g, '""')}"` : cell))
        .join(","),
    )
    .join("\n")
}

/** Single-quotes a value for a Cypher string literal, escaping \ ' " and newlines. */
export function lit(value: string): string {
  return (
    "'" +
    value
      .replace(/\\/g, "\\\\")
      .replace(/'/g, "\\'")
      .replace(/"/g, '\\"')
      .replace(/\n/g, "\\n")
      .replace(/\r/g, "\\r") +
    "'"
  )
}

/**
 * Returns the `alias.code_type = '...'` condition for a codeType arg, or ""
 * for "all"/empty (include everything, like the raw graph). Callers assemble
 * conditions into a WHERE clause.
 */
export function codeTypeCondition(alias: string, codeType?: string): string {
  const ct = codeType || "all"
  if (ct === "all") return ""
  return `${alias}.code_type = ${lit(ct)}`
}

/** Appends `note` when the query returned no data rows (just the header). */
export function noteIfEmpty(out: string, note: string): string {
  const lines = out.split("\n").filter((l) => l.length > 0)
  if (lines.length <= 1) return `${out}\n${note}`
  return out
}

/**
 * Runs an `apg` CLI subcommand (`apg node …` / `apg edge …` / `apg plan …` /
 * `apg review …` / `apg project …`), returning its stdout (or an error string
 * prefixed with the subcommand). Authoring tools are thin wrappers over this.
 *
 * `mainRoot` is the one main-checkout root override: `apg_project`'s `start`
 * and `merge` are main-checkout operations with no project worktree to resolve,
 * so they pass `mainCheckoutRoot`'s root. It is never a tool input or a project
 * selector — every project-bound command runs through `runInProject` in the
 * resolved worktree. With it omitted, the root is the resolved
 * `context.worktree`; a caller with neither is refused with
 * `MISSING_WORKTREE_ERROR`.
 *
 * The child environment copies `process.env` and names the caller session
 * (`APG_CALLER_SESSION` from `context.sessionID`) so `apg project start`
 * records the registry row's owner. `APG_PROJECT` is deliberately never set:
 * `start` runs before the row exists, so a project binding would refuse it. */
export async function runCli(context: ToolContext, args: string[], mainRoot?: string): Promise<string> {
  const root = mainRoot ?? context.worktree
  if (!root) {
    return MISSING_WORKTREE_ERROR
  }
  const result = await Bun.$`${apgBinary()} ${args}`
    .cwd(root)
    .env({ ...process.env, APG_CALLER_SESSION: context.sessionID })
    .quiet()
    .nothrow()
  if (result.exitCode !== 0) {
    const cmd = [apgBinary(), ...args].join(" ")
    return `${cmd} failed (exit ${result.exitCode}):\n${result.stderr.toString().trim()}\nroot: ${root}`
  }
  return result.stdout.toString().trim()
}

/**
 * Runs an `apg` command in a resolved project worktree, with the caller's
 * project environment set for that one child process: `APG_PROJECT` (the
 * required `context.projectName`), `APG_CALLER_SESSION` (`context.sessionID`)
 * and — only when the context carries a session-id chain —
 * `APG_CALLER_ANCESTORS` (outermost→innermost, trimmed, empties dropped). The
 * child's cwd is `context.worktree`; the caller's own cwd is never changed
 * (`process.chdir` is never called).
 *
 * A resolved project is required: without `context.worktree` /
 * `context.projectName` (from `resolveProjectWorktree`) this throws rather
 * than falling back to the caller's cwd — an unresolved project never
 * silently runs somewhere else.
 *
 * Returns stdout on success and, like `runCli`, the command's error string on
 * a non-zero exit. When `opts.rebaseColumns` names the CSV columns carrying a
 * stored repo-relative identity (the same option `runCypher` takes), those
 * cells are resolved against the RESOLVED WORKTREE through
 * `resolveProjectPath`, never against the caller's cwd.
 *
 * Real I/O (a subprocess), so it is covered by the opt-in suite e2e, never the
 * side-effect-free unit tier.
 */
export async function runInProject(
  context: ToolContext,
  args: string[],
  opts?: { rebaseColumns?: number[] | ((row: string[]) => number[]) },
): Promise<string> {
  const { worktree, projectName } = context
  if (!worktree || !projectName) {
    throw new Error("runInProject requires a resolved project (call resolveProjectWorktree first)")
  }
  const result = await Bun.$`${apgBinary()} ${args}`.cwd(worktree).env(callerEnv(context)).quiet().nothrow()
  if (result.exitCode !== 0) {
    const cmd = [apgBinary(), ...args].join(" ")
    return `${cmd} failed (exit ${result.exitCode}):\n${result.stderr.toString().trim()}\nworktree: ${worktree}`
  }
  const out = result.stdout.toString().trim()
  const colsOpt = opts?.rebaseColumns
  if (!colsOpt || (Array.isArray(colsOpt) && colsOpt.length === 0)) return out
  const rebased = csvToRows(out).map((row, i) => {
    if (i === 0) return row
    const cols = typeof colsOpt === "function" ? colsOpt(row) : colsOpt
    return row.map((cell, j) => (cols.includes(j) ? resolveProjectPath(worktree, cell) : cell))
  })
  return rebased
    .map((row) =>
      row
        .map((cell) => (/[",\n\r]/.test(cell) ? `"${cell.replace(/"/g, '""')}"` : cell))
        .join(","),
    )
    .join("\n")
}

/** Extracts the project name from a project-scoped plan/review FQN
 * (`<project>/plan.phase-01`, `<project>/feedback-1`). Callers must already
 * know the FQN is plan-family (plan/phase/task/feedback nodes, never code or
 * durable layer nodes) — durable layer FQNs (`<layer>.<type>.<name>`) carry
 * no project prefix. */
export function projectOf(fqn: string): string | null {
  const m = /^([^/]+)\//.exec(fqn)
  return m ? m[1] : null
}

/** Parses `apg query`'s CSV output (header + rows, quoted fields) into rows.
 *  Guards the result first: a `runCypher` error string (query failure, missing
 *  DB, or missing project worktree) throws verbatim from `expectQueryOk` rather
 *  than being misparsed as data. Calling the parse boundary is therefore
 *  sufficient — callers cannot forget the guard. */
export function csvToRows(out: string): string[][] {
  const rows: string[][] = []
  for (const line of expectQueryOk(out).split("\n")) {
    if (line.length === 0) continue
    rows.push(parseCsvLine(line))
  }
  return rows
}

/**
 * True when a runCypher result is an error string (query failure, missing DB,
 * or missing project worktree), not CSV data — checked before it is ever fed
 * to csvToRows. Tests the exact signals the helpers build
 * (`QUERY_FAILED_PREFIX` / `NO_DB_ERROR` / `MISSING_WORKTREE_ERROR`), so the
 * discriminant and the producers cannot drift apart.
 */
export function isQueryError(out: string): boolean {
  return (
    out.startsWith(QUERY_FAILED_PREFIX) ||
    out.startsWith(NO_DB_ERROR) ||
    out.startsWith(MISSING_WORKTREE_ERROR)
  )
}

/**
 * Guards a runCypher result: throws with the raw message when the query
 * failed, so the real `apg query failed` error surfaces instead of being
 * misparsed as CSV (which previously crashed with "undefined is not an object
 * (evaluating 'body.replace')"). Call before csvToRows(...).
 */
export function expectQueryOk(out: string): string {
  if (isQueryError(out)) throw new Error(out)
  return out
}

function parseCsvLine(line: string): string[] {
  const fields: string[] = []
  let cur = ""
  let inQuotes = false
  for (let i = 0; i < line.length; i++) {
    const c = line[i]
    if (inQuotes) {
      if (c === '"') {
        if (line[i + 1] === '"') {
          cur += '"'
          i++
        } else {
          inQuotes = false
        }
      } else {
        cur += c
      }
    } else if (c === '"') {
      inQuotes = true
    } else if (c === ",") {
      fields.push(cur)
      cur = ""
    } else {
      cur += c
    }
  }
  fields.push(cur)
  return fields
}

/**
 * True when `fqn` exists as a code node (Function/Struct/File) in the graph.
 * Label-alternation/OR in WHERE is unsupported, so each label is checked
 * separately. Used by the lint tools for planned-node realization and drift checks.
 */
export async function resolvesInCode(context: ToolContext, fqn: string): Promise<boolean> {
  for (const label of ["Function", "Struct", "File"]) {
    const out = await runCypher(context, `MATCH (n:${label} {fqn: ${lit(fqn)}}) RETURN n.fqn`)
    if (out.split("\n").filter((l) => l.length > 0).length > 1) return true
  }
  return false
}

/**
 * True when `fqn` is a `planned` Implementation node (a plan-writer-authored
 * placeholder awaiting realization) or a proposed Solution node — the pending
 * anchors of the model. Planned nodes are detected by `status: planned`;
 * pending solution anchors by a tier-3 Solution label.
 */
export async function isPendingAnchor(context: ToolContext, fqn: string): Promise<boolean> {
  for (const label of ["Struct", "Function", "File", "Module"]) {
    const out = await runCypher(
      context,
      `MATCH (n:${label} {fqn: ${lit(fqn)}}) WHERE n.status = 'planned' RETURN n.fqn`,
    )
    if (out.split("\n").filter((l) => l.length > 0).length > 1) return true
  }
  for (const label of ["System", "Container", "Component", "Person", "Role"]) {
    const out = await runCypher(context, `MATCH (n:${label} {fqn: ${lit(fqn)}}) RETURN n.fqn`)
    if (out.split("\n").filter((l) => l.length > 0).length > 1) return true
  }
  return false
}

// ── Project requirement scoping (apg_plan_phases) ──────────────────────────
//
// `apg_plan_phases` must report only the requirements the CURRENT
// project/branch is responsible for. A project's plan is transient and dies
// with its branch, so requirements delivered by earlier projects keep no
// surviving `Satisfies` edge and used to read "unsatisfied" forever. The
// scoping DECISION is a PURE function here (no fs, no subprocess, no db, no
// git) so the side-effect-free `bun test` unit tier can cover it; the git
// branch delta that feeds it is a thin subprocess WRAPPER (real I/O, hence
// e2e — see `opencode-suite/tests/boundary.e2e.test.ts`).

/** The layer directory holding one `<name>.json` node file per requirement —
 *  the file basename IS the requirement name. */
export const REQUIREMENT_LAYER_DIR = "apg/layers/requirements/requirement"

/** The fixed FQN stem every requirement node carries
 *  (`requirements.requirement.<name>`). */
export const REQUIREMENT_FQN_PREFIX = "requirements.requirement."

/** The project-scoped view of the requirement layer. */
export interface RequirementScope {
  /** In-scope requirement FQNs — branch-added ∪ this project's Satisfied — in
   *  the graph's requirement order (see `scopeProjectRequirements`). */
  inScope: string[]
  /** In-scope requirement FQNs no phase of THIS project Satisfies. */
  unsatisfied: string[]
  /** In-scope requirements Satisfied by more than one phase of THIS project,
   *  with those (this project's) phase FQNs. */
  overSatisfied: Array<{ requirement: string; phases: string[] }>
}

/**
 * The PURE project-requirement scoping decision. No fs, no subprocess, no
 * `Bun.$`, no db, no git — safe for the `bun test` unit tier.
 *
 * - `allRequirements` — the full requirement FQN set (the graph's
 *   `Requirement` nodes). It orders `inScope` (the emitted findings follow the
 *   graph's requirement order), and any in-scope requirement it does not list
 *   is appended, so the union is never truncated.
 * - `branchAdded` — the branch-added requirement NAMES (the
 *   `apg/layers/requirements/requirement/<name>.json` basenames); each maps to
 *   `requirements.requirement.<name>`.
 * - `satisfies` — THIS project's `Satisfies` relation: requirement FQN -> the
 *   this-project phase FQNs that Satisfy it. The caller filters to this
 *   project's phases (another project's `Satisfies` edge never enters the map),
 *   so more than one value means more than one phase OF THIS PROJECT.
 *
 * In scope = branch-added requirements ∪ requirements this project's phases
 * Satisfy. A requirement is `unsatisfied` when it is in scope but no phase of
 * this project Satisfies it (equivalently, a branch-added requirement the
 * project's plan does not satisfy). Requirements delivered by earlier projects
 * — whose transient `Satisfies` edges did not survive their branch — are
 * outside the scope and are not reported.
 */
export function scopeProjectRequirements(
  allRequirements: Iterable<string>,
  branchAdded: Iterable<string>,
  satisfies: ReadonlyMap<string, readonly string[]>,
): RequirementScope {
  const added = new Set<string>()
  for (const name of branchAdded) added.add(`${REQUIREMENT_FQN_PREFIX}${name}`)
  const satisfied = new Set(satisfies.keys())
  const scope = new Set<string>([...added, ...satisfied])

  const inScope: string[] = []
  const seen = new Set<string>()
  for (const fqn of allRequirements) {
    if (scope.has(fqn) && !seen.has(fqn)) {
      seen.add(fqn)
      inScope.push(fqn)
    }
  }
  for (const fqn of scope) {
    if (!seen.has(fqn)) {
      seen.add(fqn)
      inScope.push(fqn)
    }
  }

  return {
    inScope,
    unsatisfied: inScope.filter((fqn) => !satisfied.has(fqn)),
    overSatisfied: inScope
      .map((fqn) => ({ requirement: fqn, phases: [...(satisfies.get(fqn) ?? [])] }))
      .filter((entry) => entry.phases.length > 1),
  }
}

/**
 * The repo's default branch ref at `projectRoot`, or `null` when it cannot be
 * resolved. The NAME mirrors the binary's
 * `rust.apg.git.identity.repo_identity` default-branch resolution, origin-first:
 *
 * 1. `origin/HEAD`'s symbolic target when the remote-tracking symref exists
 *    (`origin/main` -> `main`) — the binary's `origin_default_branch`;
 * 2. else the MAIN checkout's symbolic HEAD — the primary `git worktree list`
 *    entry (the repo's original working tree), whose checked-out branch is the
 *    default — the binary's `main_checkout_head`;
 * 3. else `null` (the empty-delta fallback).
 *
 * The NAME is then peeled local-branch first (`refs/heads/<name>`), then
 * remote-tracking (`refs/remotes/origin/<name>`) — the same preference the
 * binary's `solution_nodes_added_on_branch` uses when it peels the default
 * branch.
 */
async function defaultBranchRef(projectRoot: string): Promise<string | null> {
  let name: string | null = null
  const head = await Bun.$`git symbolic-ref --short refs/remotes/origin/HEAD`
    .cwd(projectRoot)
    .quiet()
    .nothrow()
  const headRef = head.stdout.toString().trim()
  if (head.exitCode === 0 && headRef) name = headRef.replace(/^origin\//, "")

  // No `origin/HEAD`: the default is the MAIN checkout's checked-out branch.
  // `git worktree list --porcelain` lists the main worktree first; its symbolic
  // HEAD is the default. A detached/unborn main checkout yields nothing, so the
  // name stays unresolved and the caller sees an empty delta.
  if (!name) {
    const worktrees = await Bun.$`git worktree list --porcelain`
      .cwd(projectRoot)
      .quiet()
      .nothrow()
    if (worktrees.exitCode === 0) {
      const main = worktrees.stdout
        .toString()
        .split("\n")
        .find((line) => line.startsWith("worktree "))
        ?.slice("worktree ".length)
        .trim()
      if (main) {
        const mainHead = await Bun.$`git -C ${main} symbolic-ref --short HEAD`
          .cwd(projectRoot)
          .quiet()
          .nothrow()
        const mainRef = mainHead.stdout.toString().trim()
        if (mainHead.exitCode === 0 && mainRef) name = mainRef
      }
    }
  }

  if (!name) return null

  const local = await Bun.$`git rev-parse --verify --quiet refs/heads/${name}`
    .cwd(projectRoot)
    .quiet()
    .nothrow()
  if (local.exitCode === 0) return name
  const remote = await Bun.$`git rev-parse --verify --quiet refs/remotes/origin/${name}`
    .cwd(projectRoot)
    .quiet()
    .nothrow()
  if (remote.exitCode === 0) return `origin/${name}`
  return null
}

/**
 * The git branch delta for the REQUIREMENT layer: the requirement names whose
 * `apg/layers/requirements/requirement/<name>.json` node file is present on
 * this branch but absent from the repo's default branch's tree. Mirrors the
 * binary's `solution_nodes_added_on_branch` (a layer node file present on the
 * branch but absent from the default tree), adapted to the requirement layer.
 *
 * Real I/O — `Bun.$` git subprocesses with cwd at the project root — so it is
 * covered by the opt-in suite e2e, never the side-effect-free unit tier. The
 * project root is the resolved worktree (`context.worktree`), so the delta is
 * measured on the branch the worktree has checked out; a caller with no
 * resolved project worktree is refused with `MISSING_WORKTREE_ERROR` (thrown —
 * this helper returns a Set, so there is no string form to return). The pure
 * `scopeProjectRequirements` consumes its result (the returned names feed its
 * `branchAdded` argument). Returns an empty set when no default branch resolves
 * (a detached/unborn main checkout with no `origin/HEAD`), or when the resolved
 * name has neither a local nor a remote tracking ref, so the caller falls back
 * to the Satisfies-only scope. The no-default-branch case mirrors the binary's
 * `default_branch`-None empty-delta fallback; the unresolvable-ref case is an
 * error there, and the suite stays deliberately conservative (empty, not a
 * throw).
 */
export async function branchAddedRequirementNames(
  context: ToolContext,
): Promise<Set<string>> {
  const root = context.worktree
  if (!root) throw new Error(MISSING_WORKTREE_ERROR)
  const branch = await defaultBranchRef(root)
  if (!branch) return new Set()

  // The names present on this branch's working tree ...
  const dir = path.join(root, REQUIREMENT_LAYER_DIR)
  const names = existsSync(dir)
    ? readdirSync(dir)
        .filter((f) => f.endsWith(".json"))
        .map((f) => f.slice(0, -".json".length))
    : []

  // ... minus the names already carried by the default branch's tree.
  const listed = await Bun.$`git ls-tree -r --name-only ${branch} -- ${REQUIREMENT_LAYER_DIR}`
    .cwd(root)
    .quiet()
    .nothrow()
  const present = new Set<string>()
  if (listed.exitCode === 0) {
    for (const line of listed.stdout.toString().split("\n")) {
      const rel = line.trim()
      if (rel.endsWith(".json")) present.add(path.basename(rel, ".json"))
    }
  }

  const added = new Set<string>()
  for (const name of names) if (!present.has(name)) added.add(name)
  return added
}
