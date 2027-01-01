# Tool architecture decision (Issue #16)

[Issue #80](https://github.com/takahirox/cognix/issues/80) makes the
[planner and executor](patch-planning.md) from Issues #20, #22 and #76 the
editing interface for every CLI session and library caller. The
[CLI example](../README.md#try-multi-file-patches) and
[validation record](validation.md#multi-file-patches-issue-80) show how to
verify the contract.

[Issue #30](https://github.com/takahirox/cognix/issues/30) added independent
approval modes, live workspace writes, and destination-scoped HTTP(S) review
at the existing tool boundary.

## Decision and boundaries

Use `apply_patch` for project-relative filesystem changes and policy-controlled
`run_command` for inspection and development commands. The patch planner binds
edits to current file contents and identity. Keep inspection bounded
and avoid adding a separate tool for each filesystem operation. A specialized tool
needs evidence of a reliability or security benefit that the shared tools cannot
provide at comparable complexity.

Capability describes what a backend can do; authorization describes what this
session and this exact approved action may do. Neither a tool name nor user
approval grants filesystem, network or process permissions beyond the backend's
enforced boundary. Running outside the sandbox requires a full-access session
or explicit approval of a single escalation request.

The general editing/command pattern is motivated by the coding-agent reference
in the Issue. This is an independent Cognix contract, not a claim that Codex has
the same approval, patch, atomicity or sandbox semantics. Comparing current
Codex source is optional and was not performed for this decision.

Desktop UI, MCP, multiple agents, Linux sandbox implementation, automatic Git
commits and cloud inference are outside this work. Normal inference remains
local Ollama, without automatic model/provider fallback or downloads.

## Runtime boundaries

The [runtime](../src/runtime.rs) opens a canonical root once and traverses
paths with directory descriptors and `O_NOFOLLOW`. The
[implementation guide](implementation.md#tools-and-context) describes the
advertised tools and their arguments. Planning and approval share a single
action lifecycle while publication uses operation-specific filesystem checks.

The file boundary does not isolate a hostile same-user process moving directories
between checks and syscalls. Cancellation does not undo committed edits or user
changes; there is no automatic Git reset or rollback. Root/parent identity checks
are useful defense, not a filesystem transaction or an OS sandbox.

The [command backend](../src/commands.rs) uses macOS Seatbelt for sandboxed
commands. A failure to launch a sandboxed command never triggers an
unsandboxed retry. See the
[command profiles](implementation.md#verification-policy-and-isolation).

[agent.rs](../src/agent.rs) executes at most eight calls per response in order.
The [step cap](implementation.md#limits-cancellation-and-reporting) is optional.
Malformed envelopes or duplicate call IDs stop a batch before any calls run.
The model receives ordinary argument and tool errors.
Closed arguments are bounded to 1 MiB. All history and schemas count
against the context budget without silent truncation. Every
tool event records arguments and result. Modified files and command checks come
from the runtime ledger; sanitized model prose is displayed separately and
cannot turn an unrun check into a pass. Tool output is untrusted data. Denial is
not permission to retry an equivalent action through a different tool.

## General patch contract

### Format choice

Use a structured operation list. The plan binds the paths, current source
hashes and exact edits to a single review. Unified diffs are for display.
The executor never guesses hunk offsets or applies a fuzzy match.

Advertise one `apply_patch` definition. The envelope has exactly `version`
(integer 2) and `changes` (a nonempty ordered array). Each record has exactly
the fields of one of these five shapes.

```json
{
  "version": 2,
  "changes": [
    {"op":"add","path":"src/widget/mod.rs","content":"pub fn value() -> u32 { 1 }\n"},
    {"op":"update","path":"src/lib.rs","edits":[{"old_text":"mod old;","new_text":"mod widget;"}]},
    {"op":"replace","path":"tests/widget.rs","content":"#[test]\nfn value() { assert_eq!(widget::value(), 1); }\n"},
    {"op":"delete","path":"tests/obsolete.rs"},
    {"op":"move","path":"src/old.rs","to":"src/widget/value.rs"}
  ]
}
```

`add` takes complete content, including empty text. `update` requires one or more
edits. `replace` supplies complete new content for an existing source in one
operation. `delete` removes one regular file. `move` takes `op`, `path` and `to`.
It transfers unchanged source bytes to an absent destination.
An `edits` field on a move is invalid, even when empty. The destination hash
equals the source hash. Move a module and update references with one move plus
updates to other files in the same patch. Editing the moved file needs
a later patch at its destination. Move-with-edit is deferred unless
a concrete need justifies extending the contract. Adds and moves cannot overwrite
destinations. No directory deletion/move, binary, chmod, ownership change or
arbitrary metadata API is included.
Empty directories are not a standalone patch operation; commands may eventually
create them.

Advertise these five closed record shapes and the closed edit shape
`{old_text: string, new_text: string}`. The nested schema uses `oneOf` with `op` as the discriminator.
Rust enforces the same closed shapes even when the provider does not.
Report unsupported or malformed calls without changing the advertised tools.
The ordinary startup check exercises general tool calling only.

### Matching, paths and bounds

- Plan against current file contents without a prior read or model-supplied
  hash. Capture bytes, hash, identity and metadata during planning. Recheck
  them before preview, after approval and immediately before each operation.
  A changed inode, even with equal contents, invalidates an approved preview.
- Each edit's `old_text` is nonempty, occurs exactly once in the original source,
  contains no NUL and differs from `new_text`. All matches use original bytes;
  matched ranges must not overlap. Apply replacements simultaneously in source
  order, without fuzzy matching, line-number offsets or newline normalization.
  Insertions use an existing unique anchor. Use `replace` to fill an empty file
  or rewrite any existing file. The new bytes must differ from the source.
- Paths are UTF-8 project-relative `/`-separated names, at most 4,096 bytes.
  Reject empty paths, absolute paths, empty/`.`/`..` components, NUL, trailing
  slashes and case-insensitive `.git` components. No glob/tilde/env expansion.
  Root identity and descriptor-relative no-follow traversal remain mandatory.
- Existing sources must be regular single-hard-link files; reject symlinks even
  to in-root data, devices, FIFOs, sockets and directory targets. Destination
  absence is checked without following symlinks and enforced exclusively at
  publication. Detect collisions using actual filesystem name/identity behavior,
  including case-insensitive volumes, not string comparison alone.
- A path may participate in only one change, as source or destination. Reject
  duplicate/aliased paths, move cycles, swaps, case-only moves, and file/directory
  prefix conflicts. No operation may depend on another's output. Rename and
  update references uses one unchanged move plus updates to other files. A moved
  source/destination cannot also be updated in that patch. Supporting chained file
  operations would complicate stale-state semantics; sharing newly created parent
  directories is allowed as below.
- Missing parent directories of adds/moves are created automatically as part of
  the approved patch. List them explicitly in the preview. Existing parents must
  be directories without symlinks; record/recheck their identities. Create new
  directories exclusively with `0777 & !umask`. A parent that appears
  during approval causes stale-state failure rather than implicit adoption.
  Deduplicate shared missing parents in the plan and create them once, in
  ancestor-first order when first needed. Later operations accept only the
  recorded identity of that plan-owned directory, not an externally substituted
  directory. Associate its effect with the first operation that created it.
- Serialized arguments must fit in 1 MiB. Contents are UTF-8 without NULs.
  The model and context budgets can further constrain how much the model can
  submit in a single call. Reject over-limit,
  unknown-version, missing/extra-field, wrong-type and malformed
  input before approval or mutation; never truncate, repair or apply a prefix.

### Read-only planning and execution metadata

Planning inspects the anchored filesystem without target mutations. Keep all
path, source content, file identity, regular-file/single-hard-link, no-symlink,
parent identity and destination-absence checks. A source extended attribute
alone, including ordinary macOS `com.apple.provenance`, must not block a preview.
Record relevant mode bits, file flags, ACL/xattr observations and execution
constraints in the immutable plan and escaped preview. Metadata presence is
distinct from an unsupported or failed inspection; record that distinction. If
metadata safety cannot yet be established, mark execution eligibility as
unestablished rather than treating missing evidence as permission. Failure to establish safe path or
file identity still fails planning.

A plan is neither consent nor proof that the executor can publish safely. Before
any target write, the executor must check the whole plan against its
operation-specific metadata support, then revalidate relevant metadata with
identity/hash checks after approval and immediately before each mutation. Changed
metadata invalidates the plan. Updates, replacements and moves must preserve
source attributes safely. Never strip attributes or silently replace the source
with a metadata-free file. Unsupported metadata at the initial whole-plan gate returns an explicit
unsupported-metadata result with no target writes. A metadata race or newly
unsupported state after earlier effects stops the batch with accurate partial
results under the rules below.
Deletion must validate its source metadata policy too, although it has no
replacement metadata to copy. Initial execution may refuse ACLs/xattrs or special
mode bits that it cannot safely handle; this does not prevent read-only planning.
Verify detection and preservation on the supported host filesystem.

### Approval, publication and partial success

Perform complete syntax/policy validation and preflight all changes first, with
no target mutations or directory creation. Produce one immutable plan containing
root/parent/source identities, hashes, absent destinations/parents, source metadata
observations, execution constraints and ordered operations. A preview can exist
even when execution is unsupported; the internal planner never prompts for
approval. The executor must establish execution eligibility before requesting
consent. In `auto` with `workspace-write`, pass the validated plan directly to
the executor without a prompt or reviewer call. In `auto` with `read-only`,
review the exact plan. Manual and full-access modes require confirmation.
Any per-call approval covers exactly this plan and its digest.
Show every source/destination, operation type, byte counts, directory creation,
metadata constraints and bounded escaped diffs, including full-file deletion. For moves show both
paths, the unchanged-content hash/byte count and metadata constraints, without
an edit diff.
Never omit a path from the summary. Use an 8,192 escaped-character content preview
budget with explicit truncation; provide a CLI option to inspect the complete
escaped plan before submitting approval. EOF, blank, No and cancellation deny
publication. Editing or refreshing the plan requires a new preview and policy check.

The batch is **preflighted together but committed sequentially**. There is no
claim of cross-file atomicity or crash-safe rollback. Revalidate the whole plan
before execution, then each operation's root, parents, source/hash, destination and
metadata immediately before its first mutation. Any mismatch before any batch
mutation returns `failed`, reason `stale_state`, `executed: false`; no automatic
rebase. A mismatch or failure after earlier changes stops remaining operations
and reports partial success.

Use descriptor-relative, owned same-directory staging files with synced content
for adds, updates, replacements and move destinations. Updates and whole-file
replacements use atomic exchange. Adds use exclusive no-clobber publication.
Deletion unlinks only
the revalidated source entry. A move is explicitly destination publication then
source unlink, not a filesystem-wide atomic rename: stage the unchanged source
bytes with safely preserved metadata, publish exclusively, record destination
evidence, recheck the source and unlink it. If unlink fails, both files remain
and the result reports the duplicate and incomplete move. This avoids overwriting
a destination racing with approval.
Readers may observe intermediate batch states; tools remain sequential but
external readers are not locked out.

Preserve ordinary permission bits on updates, replacements and moves. Use
`0666 & !umask` for adds. Keep staging private during preparation and verify
the approved final permissions before publication. Apply the metadata gate
before creating even a missing parent. Approval cannot override unsupported
metadata handling. Record each new parent as a committed substep.
If file publication fails after a parent has been created, empty
directories may remain and must be reported. Do not automatically remove them
or reverse successful files; cleanup removes only identity-checked owned staging
artifacts. Undo uses a new patch against current files under the session
policy. Never use Git reset.

After any visible mutation, update in-memory evidence ownership before the next
fallible/cancellation point. Cancellation stops new substeps, cleans owned
staging and reports committed substeps, including a move whose source remains.
Plan each subsequent patch from current files. A process or host crash may leave
partial files or directories. There is no durable session recovery guarantee.
After a lost response, inspect actual state and obtain any required approval.
Durable journaling would be a separate design if later required.

Return one result per input change, in order: operation/path/destination,
`status`, `executed`, committed substeps, before/after hashes (absent as null),
created directories, published file and directory modes and bounded error
details. Top-level statuses are `ok`,
`failed`, `denied`, `canceled`, `limit_reached` or `partial`; use a machine-readable
reason such as `stale_state`, `invalid_arguments` or `io_error`. `executed` is true
if any visible mutation committed, including directory creation. `partial` means
some but not all planned substeps committed, with a separate stop reason for
cancellation/limits. Untouched remaining changes are `not_run`. Preflight errors
have zero committed substeps; failure after effects must never say nothing ran.

## Command capability and authorization

### Shipped command and approval contract

`run_command` accepts literal argv. The host selects `read-only` or
`workspace-write` independently of
whether per-action approval is manual or automatic. Workspace-write uses the
live project tree for build output, formatters and generators. Changes are
immediately visible in the project. Command limitations and optional exact-argv
restrictions apply before human or LLM review.

By default (`sandbox_permissions` omitted or `"use_default"`), each command
uses the session policy. In either sandbox profile, `"require_escalated"`
with a nonblank `justification` requests the full-access backend for one
launch. Even routine commands need approval. Manual confirmation and the
automatic reviewer receive the literal argv, justification and unsandboxed
scope. Only an explicit `ask_user` verdict delegates the decision to the user.
Denial and review failure prevent launch. No approval is cached, and the
session policy stays unchanged. In a full-access session a valid request
has no additional effect.

| Profile | Command permissions |
| --- | --- |
| `read-only` | Filesystem reads, scratch writes and no child processes. |
| `workspace-write` | Filesystem reads, writes to the live project, private scratch and `/tmp`, and subprocess cleanup scoped to the command’s process group. |
| Full access approval mode | Commands use ordinary OS access and the inherited environment without a Cognix sandbox or approval. |

In the sandboxed profiles, the selected command starts from the project root,
receives the caller's `PATH` in a rebuilt environment, uses null stdin and
inherits no application descriptors. Ordinary commands share a private home
and temporary directory for the session, including across background waits.
Both profiles
[permit reads outside the project](implementation.md#verification-policy-and-isolation),
including Git metadata. Seatbelt blocks reads of Cognix configuration and
writes to the project root's `.git`. It also restricts other writes, network
access and service endpoints. An exact argv entry does not turn
project code or an interpreter into a safe inspection. Manual mode exempts
fixed no-argument system inspections. In auto mode,
[ordinary commands](implementation.md#routine-commands-in-auto-mode) run
under the selected sandbox without a separate review, including scripts
and builds. Selected sensitive commands and additional network capabilities
require approval. [Refusal handling](implementation.md#continuing-after-a-refusal)
combines enforceable permission limits, bounded replay checks and guidance
to avoid workarounds. Changes
outside sandbox policy fail at execution even when a reviewer approves a
sandboxed command. Command results
preserve exit/signal and bounded output. A project command can write directly
without generating a patch-ledger entry.

Workspace-write starts `sandbox-exec` directly to preserve the terminal's
macOS privacy grants. Cognix creates a new session before applying Seatbelt,
signals group members by process identity and verifies that the group
drains. Descendants that use `posix_spawn` to change sessions or groups
can outlive cleanup. They retain the sandbox but fail the
[process group ownership checks](implementation.md#outbound-command-connections).
Full-access commands can also detach. Cleanup provides no resource quotas.

### Destination-scoped network requests

Sandboxed project processes have no general direct network access.
Ordinary commands and children use a [host proxy and optional fixed TCP relay](implementation.md#outbound-command-connections).
The runtime separately approves public TCP destinations as they appear.
A host and port grant covers multiple requests and uploads for one command
tree or, when explicitly approved, for the session. No GET approval grants
this wider scope.

For a sandboxed command, a literal
`curl` or `/usr/bin/curl` plus one HTTP(S) URL asks the host for a fixed GET
transport. The hosted action uses the exact validated URL, the system HTTP
client and private scratch. The scope shows the protocol, host, port, URL and
method. A sandboxed command with `http_get: true` can submit an exact URL over a
private per-command Unix socket. Cognix includes the parent command and the
fresh network scope in review evidence, then uses the same system transport
for the approved request. The transport receives no project headers, bodies,
flags, proxy settings or redirect permissions. A new destination or a
subsequent request gets its own policy and approval check. Commands using
the private GET socket receive no proxy or TCP relay.

Manual mode asks the user to approve the exact request. Auto mode can approve
an unlisted destination when justified by user intent. `deny_network` entries
apply before review. Each fixed GET requires its own approval.
There is no escalation based solely on the failure of a sandboxed subprocess.
Cognix's existing loopback inference transport is separate from command network
permissions.

### Command-scoped loopback TCP

The host can supply one [CLI rule](../README.md#test-a-loopback-server-on-macos)
for a literal argv and one TCP endpoint. There is no new tool argument.
Without a rule or on an argv mismatch, the existing sandbox applies.
The rule requires `workspace-write` and manual or automatic approval. The
exact argv allowlist still applies. A matching command cannot request
`http_get` or run as the fixed GET transport. Origin denials and the
inference service port checks precede review. A refused HTTP request also
blocks a raw relay client grant on the same port for the session.

The prepared command owns the validated address, port and operation.
Its preview and automatic review evidence include the scope even for
`pwd` or `ls`. Each execution records the same scope in `result.loopback`
alongside the submitted argv and actual outcome. A refusal grants nothing.
Every later invocation needs a fresh decision.

The [host relay](implementation.md#loopback-relay) keeps direct IP access
blocked in the command and its descendants. A listener exposes the server
to other local clients. A client grant permits arbitrary TCP data to that
single endpoint. Approval covers the command lifetime, including multiple
requests, without HTTP filtering. The relay stops with the command and
cannot survive as a background service.

### Direct TCP for local development

[The local development rule](../README.md#run-an-unchanged-local-server-or-http-test-on-macos)
is a host grant for the session. Auto mode applies the ordinary command
review policy to eligible `workspace-write` commands. Manual mode prompts
for every command with this grant, including otherwise exempt inspections.
The prepared scope in `result.local_dev` and any approval preview or review
discloses access to existing local services and lists excluded ports.
Fixed JSON rules still require review and retain their exact command,
port and direction restrictions.
No model argument, allowlist entry, failure or retry adds permission.

Tests use ordinary `run_command` arguments. With the session grant,
`local_http` supplies an optional path and expected text for a foreground
server. Cognix discovers the first loopback or wildcard TCP listener it
can see in the command's process group. It checks that the group owns the
accepted loopback connection before sending the GET, records the actual
endpoint and stops the group.
Fixed GETs and the private GET broker stay isolated from direct access.
The public destination proxy, `network_scope` and optional `tcp_relay`
retain independent approval and reporting in `network_requests`.

[Direct local TCP](implementation.md#direct-local-tcp) lets any program
bind and listen natively with the session grant. A wildcard bind may make
the server reachable from the LAN while the command runs. Use an explicit
loopback address to keep it local. Only fixed JSON rules still need
host-created loopback sockets to enforce their narrower scope. The host
and Seatbelt enforce exclusions for model ports, origin denials and prior
HTTP refusals. The separate
`--allow-loopback` relay remains available for projects using Unix sockets.

### Future Git inspection

A future `git_read` profile may use a trusted host-generated, read-only metadata
snapshot. It would need validation for worktrees, submodules and config includes,
and must prevent live Git writes, hooks, external diff/textconv, credential
helpers and remote operations. Unsupported queries must remain unexecuted.
This proposal is independent of workspace-write and patch planning.

## Shared policy and evidence

Evolve the existing runtime rather than introducing a second agent runtime or a
general plugin framework. Extract only repeated action preparation/approval and
evidence ownership; retain safe operation-specific file and command backends.
Apply the following lifecycle to mutations and commands under their respective policies.

1. Validate the closed tool-call envelope, IDs, fields, byte/count bounds and
   session cancellation before planning. Preserve sequential calls and bounded
   recovery; do not turn malformed batches into partially executed batches.
2. Resolve capability and effective policy against the anchored root; deny
   before prompting if the backend cannot enforce the requested action.
3. Prepare an immutable action plan/preview, bind consent to its digest, and
   revalidate the relevant state after approval. Denial is a recorded result;
   another tool is not a route around it.
4. Execute bounded substeps, owning launch/publication evidence immediately.
   Cancellation prevents new work but cannot erase already committed work.
5. Append structured results and render separate model prose/execution evidence.

Extend the existing event shape with tool call/action ID, contract version,
policy revision, plan digest, approval outcome, effective permission/scope,
backend identity, timing/limits and reason codes. Each file effect records
normalized source/destination, before/after hash and existence, bytes, created
directories and committed substeps. Track deleted paths and both sides of moves
in the modified-file report, even though a deleted path has no current hash.
Commands record submitted argv, launch flag, exit/signal, bounded output and
limit/cancel evidence. The action plan identifies the working directory and
effective permissions. A command without process launch has no exit code or
verification pass.

Use distinct `denied`, `not_run`, `failed`, `canceled`, `limit_reached`, `partial`
and success outcomes, plus structured reasons and per-substep execution flags.
Preserve failed checks when later checks pass. Unknown/undiscoverable effects
must be marked unknown, never reported as an empty diff. Temporary internal staging cleanup is distinct from approved user-visible
effects.

Keep full validated patch intent in the in-memory ledger as today; bound and
escape terminal/model output, including paths, control characters and Unicode
formatting characters. Do not persist source content or secrets by default.
If an explicit diagnostic export is later added, require bounded redacted data
and user-selected destination. Existing sessions are in-memory, not a promised
durable audit log. File contents, command output, Git text and model text remain
untrusted data and cannot rewrite policy or approve actions. Model claims never
replace ledger verification, including after errors or partial results.

## Local-model reliability and evaluation

Structured edits repeat source text and require JSON escaping. Full-file adds
consume output tokens. Split independent changes when necessary and preserve
the validation limits for every call. Track malformed inputs, missing anchors,
unintended paths and partial effects separately from model prose.

Deterministic contract tests must cover each operation and mixed
batches; multi-edit original-byte matching; malformed/unknown/oversized JSON;
consecutive edits without a read; ambiguous/overlapping spans; missing parents; path/case
aliases, collisions and cycles; unchanged move bytes/hashes and rejection of
move `edits`; successful planning with ordinary OS attributes and recorded
metadata constraints; executor metadata refusals/preservation; destination/source
races; denial/EOF; cancellation and injected I/O failure at every visible substep;
partial move/parent creation; and evidence ownership. Scripted
provider tests verify closed schemas, tool result IDs/order, unsupported schema
handling, error feedback and model claims contradicted by the ledger. Command
policy tests cover class requests exceeding grants and all platform failure
paths; real-host tests, not mocks, establish isolation and descendant cleanup.

For optional local trials use a disposable empty project for a nested addition
and a second project with three existing files for a batch update. Verify
the provider receives the closed schema and edits apply without a prior
read. Record the model tag, provider version, limits, exact prompts, calls,
approvals, recovery attempts and observed files. See the
[fixture evaluator](../README.md#check-and-build) for a repeatable edit and
verification task. Report missing models as untested. A scripted provider
establishes transport and execution behavior only.

## Ordered implementation roadmap

| Milestone | Status and validation |
| --- | --- |
| 1. Shared action lifecycle | Implemented. Maintain preview, approval, cancellation and evidence across backends. |
| 2. Parser and read-only planning | Implemented. Keep closed operation shapes, alias and metadata checks, deterministic previews and zero planning mutations. |
| 3. Sequential executor | Implemented. Exercise no-clobber publication, parent creation, stale checks, metadata handling and failures at each visible substep. |
| 4. Tool registration | Complete under Issue #80. Verify ordinary interactive, single-task and library entry points with the same contract. |
| 5. Read-only command wrapper | Independent of patch work. A future `exec_command` wrapper needs exact argv, confinement, ceiling and evidence tests on macOS before changing command advertisement. |
| 9. Git inspection | A future `git_read` snapshot needs normal and linked-worktree tests proving isolation from live metadata, config execution, locks, network and Git writes. |

Issue #30 supersedes the isolated build and project-copy import milestones
6–8. Keep command policy and patch authorization independent. Each new
capability needs current user documentation and validation evidence.

## Issue #20 and PR #21 acceptance changes

[Issue #20](https://github.com/takahirox/cognix/issues/20) and
[PR #21](https://github.com/takahirox/cognix/pull/21) established the following
planner requirements under the Issue #22 revision. The contract below reflects
[Issue #113](https://github.com/takahirox/cognix/issues/113), which moved source
hashing into planning and removed the prior read requirement.

- **AC1 — Closed, typed patch contract:** Parse only `{version: 2, changes: [...]}`
  with the specified fields for `add`, `update`, `replace`, `delete` and `move`,
  and closed nested `{old_text,new_text}` edits for updates only. A move has
  exactly `op`, `path` and `to`, preserves source bytes and targets an
  absent destination; reject `edits` on a move even when empty. Reject
  missing/extra fields, wrong types, unknown ops/versions, empty batches,
  bad edit shapes and oversized JSON without mutation. Report actionable
  parser errors with structured reasons.
- **AC4 — Read-only filesystem and metadata preflight:** Use the existing
  anchored-root, descriptor-relative, no-symlink traversal and safe regular-file
  checks for planning. Validate current source identity and content,
  destination absence without following symlinks, existing parent identities,
  and creation feasibility. Reject unsupported special files
  and multiple hard links; keep path, identity and destination checks fail-closed.
  A source extended attribute alone, including ordinary OS provenance, must not
  prevent building a preview. Record relevant special mode bits, ACL/xattr
  observations, inspection support/failures and operation-specific execution
  constraints; distinguish metadata presence from inability to inspect it safely.
  Unestablished metadata safety must be an explicit execution constraint, never
  permission to mutate. Record identities, hashes, metadata state, expected
  absences and new-parent plans for milestone 3 to recheck. Planning never
  creates directories, staging files or other target/metadata mutations. A plan
  is not authorization or a promise of race-free execution: milestone 3 must
  verify metadata handling before any target write, preserve attributes safely
  or report unsupported cases, and independently revalidate after consent and
  before each mutation.
- **AC5 — Immutable, reviewable plan:** Return an ordered plan with exact
  operations, source/destination, relevant before/after bytes/hashes and existence,
  intended parent creations, byte counts, expected identities, metadata
  observations and explicit execution constraints. Generate deterministic,
  bounded and terminal-sanitized add/update/delete/move previews, including
  unchanged-content move paths/hash/byte count and every affected path/directory.
  Clearly mark truncated content and make the complete escaped plan inspectable
  in a manner consistent with this decision, without dropping any paths from the
  summary. Preparation never seeks approval or commits changes.
- **AC7 — Deterministic and real-filesystem regression coverage:** Add golden
  valid/mixed add-update-delete-unchanged-move plans and previews; reject move
  `edits`, including an empty array. Cover malformed and boundary values;
  stale/changed inode/hash; dangling symlinks and symlinked parents; hard-linked
  files; missing parents; races/identity changes between inspections; file/directory
  and case/Unicode alias conflicts; and applicable metadata observations and
  constraints, including ACL/xattr checks where supported. Native successful
  planning fixtures must work with ordinary OS attributes; do not require an
  xattr-free volume or skip mixed-source success, byte/inode races or the
  aggregate unchanged-move content boundary merely because provenance exists.
  Test metadata changes between inspections where the host supports them,
  detecting stale state rather than silently refreshing it. Successful and failed
  planning must retain AC6's before/after snapshots proving zero target mutations,
  including directories, hidden names and metadata. Executor preservation/refusal
  tests belong to milestone 3, not this internal planner. On supported macOS run
  the applicable existing runtime/agent/CLI and sandbox regressions,
  `cargo fmt --all -- --check`,
  `cargo clippy --locked --all-targets -- -D warnings`, documentation checker and
  whitespace checks. Report actual evidence and skipped checks with reasons,
  not assumed results.

AC2, AC3, AC6 and AC8 remain in force under the revised contract. In particular,
count unchanged move destinations toward the aggregate content ceiling, prohibit
updating a moved source/destination elsewhere in the same patch, preserve
the zero-mutation assertions for planning and document execution constraints.
Keep the mixed fixture that moves a file and updates references in other
files. The [planner validation record](patch-planning.md#validation-record)
covers the native source, race and aggregate size cases.

## Acceptance and validation record

### Original Issue #16 decision

| Issue criterion | Decision evidence |
| --- | --- |
| AC1 | Runtime boundaries, source links and approval and evidence analysis. |
| AC2 | Selected operation shapes, strict matching/paths/bounds, parents, immutable preview, sequential commits and partial-result/recovery rules. |
| AC3 | Command contract/classes, isolated outputs/import, Git/network/environment boundaries, cancellation and real-host platform gates. |
| AC4 | Shared pipeline and event fields, committed-substep tracking, verification identity and untrusted-output treatment. |
| AC5 | Format trade-offs, deterministic fixtures and local evaluation guidance. |
| AC6 | Ordered milestones, dependencies, measurable checks and compatibility/rollback conditions. |
| AC7 | Canonical guidance links and actual documentation check results recorded below. |

Validated on 2026-11-10 in the assigned macOS worktree:

| Check | Actual result |
| --- | --- |
| Current Issue/discussion and repository inspection | **Pass**: fetched Issue #16 and its comments (none); checked the five schemas, runtime, agent loop, command profile and canonical guidance. |
| `cargo run --locked --example check_docs` | **Pass**: 14 Markdown documents, zero relative-link, heading-anchor, fence or template-metadata errors. |
| Complete documentation review | **Pass**: reviewed the new decision and all four linked-guide diffs against AC1–AC7, including current/future distinctions, patch partial effects, command gates, compatibility and historical MVP accuracy. |
| `git diff --check` and staged equivalent | **Pass**: no whitespace errors, including the staged new architecture file. |

Future runtime/model tests above are acceptance requirements for their milestones,
not claimed results of this documentation-only change. The docs checker checks
local links/anchors; it does not validate remote link availability. The Issue URL
was accessed through the GitHub connector; no other remote references were added.

Optional current Codex source comparison and new Ollama evaluations: **Not run**;
no runtime contract was implemented. Runtime tests/build/lint: **Not run** for
this documentation-only decision, following the
[change-based validation guidance](testing-ci-principles.md#current-tooling-and-change-based-validation).
Required post-merge verification: none required.

### Issue #22 design revision

Reviewed on 2026-11-11 in the assigned macOS worktree against the current
Issues #16, #20 and #22, their discussions, PR #21's current description and
review state, and the canonical development/review/UI/testing guides.

| Issue #22 criterion | Design evidence | Result |
| --- | --- | --- |
| AC1 | Read-only planning records metadata constraints without rejecting ordinary xattrs; the executor checks metadata support before writes. Exact replacement #20 AC4/AC7 wording preserves native planning, zero mutations and stale-state coverage. | **Pass** (design). |
| AC2 | Four-field unchanged-content move, rejection of move edits, matching previews/tests/import rules and later move-with-edit scope. Other-file reference updates remain in the same patch. | **Pass** (design). |
| AC3 | Milestone 5 depends only on shared lifecycle work; build isolation, project-write import and Git inspection have explicit independent prerequisites and containment gates. Existing commands remain usable. | **Pass** (design). |
| AC4 | Separate optional model trials from deterministic planner acceptance. | **Pass** (design). |
| AC5 | Reviewed the complete four-file diff for operation/preview/metadata rules, sequential partial effects, compatibility, linked guidance and milestone dependencies; checks below. | **Pass**. |

| Check | Actual result |
| --- | --- |
| `cargo run --locked --example check_docs` | **Pass**: 14 Markdown documents, 0 errors. |
| `git diff --check` | **Pass**: no whitespace errors. |

Runtime suites, executor/command implementation and real-model trials: **Not run**
for this documentation-only revision. Optional validation:
none required. Required post-merge verification: none required.
