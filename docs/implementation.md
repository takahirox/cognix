# MVP implementation

This guide describes the Cognix runtime tools. The
[tool architecture decision](tool-architecture.md) records the earlier design
and future work. Every session and library caller uses the same
[patch planner and executor](patch-planning.md).

The supported implementation is the Rust `cognix` Cargo package. `src/agent.rs`
owns the reusable in-memory conversation and agent loop. `provider.rs` defines
the narrow async `Provider` interface and Ollama adapter; `runtime.rs` and
`commands.rs` enforce tool and sandbox boundaries. `src/main.rs` and `terminal.rs`
provide terminal input, approval and evidence rendering. `src/lib.rs` exposes the
engine for later frontend reuse without adding a desktop framework.

Rust libraries handle HTTP (reqwest/Tokio), JSON (serde_json), hashing (sha2),
temporary scratch directories (tempfile), diffs (similar), option parsing (clap)
and Ctrl-C (ctrlc). HTTP redirects and inherited proxies are disabled. Inference
uses only loopback HTTP; there is no hosted provider or implicit model download.
Cargo.lock pins dependency versions. See the README for build/check commands.

## Shared action lifecycle

After validating the arguments and checking operation-specific preconditions,
`runtime.rs` constructs a private `ActionPlan` from `action.rs`. It holds an
immutable patch preview or exact command argv. Preparing a
preview performs no writes. When prompted, the user reviews a sanitized
preview and submits `y` to approve the action. Blank input, EOF, and other answers deny it.
Cancellation takes precedence over the response.

After approval, each backend checks its boundary again before executing. File
edits and creations share staging, cleanup, and bookkeeping. The runtime records
the modified path and content hash immediately after publication, before
cleanup or cancellation reporting. Commands share the same approval lifecycle
and retain separate executable, sandbox, and process controls. Each invocation
records its arguments and result in the session ledger.

## Tools and context

All argument objects are closed: missing/extra fields and incorrect types return
structured errors. Tool calls execute sequentially in response order. Assistant
messages (including thinking and tool calls), user messages and tool results
remain in memory across interactive turns. Supplied call IDs are preserved;
missing native Ollama IDs receive session-unique IDs. Duplicate IDs or malformed
envelopes stop the batch before side effects. Tool results include both native
`tool_name` and `tool_call_id`, in original order. Invalid arguments and ordinary
tool errors return to the model for recovery. Working requests include the
current tool schemas and as much of the transcript as the
[context window](#limits-cancellation-and-reporting) permits. Cognix announces
when it compacts the transcript for the working model.

The adapter follows Ollama's official [chat API](https://docs.ollama.com/api/chat)
and [tool-calling protocol](https://docs.ollama.com/capabilities/tool-calling).
The startup probe executes no project tool. Advertising tools alone is not enough:
the selected model must actually call the probe with the expected argument.
Model failures are actionable errors, with no automatic fallback to another tag.
The adapter rejects known cloud-backed tags/metadata. Use a trusted local server;
a server lying about its configuration is outside the client trust boundary.

Every session advertises the following tools, subject to search availability.

| Tool | Required arguments | Behavior |
| --- | --- | --- |
| `run_command` | `argv` | Run literal arguments under the session policy or request [one escalation](#per-command-escalation) with `sandbox_permissions` and `justification`. Optional `yield_time_ms` controls the initial wait. A running result includes a `process_id`. |
| `wait_command` | `process_id` | Return new output and, on completion, the normal command result and exit code. Accepts optional `yield_time_ms`. |
| `stop_command` | `process_id` | Stop the command through process-group cleanup and return remaining output and exit evidence. |
| `apply_patch` | `version` (integer 2), `changes` | Submit one or more ordered adds, updates, replacements, deletes or unchanged-content moves in one patch. |
| `web_search` | `query`, optional `provider` | Search [Exa Lite or Brave](../README.md#search-the-web-and-read-documentation) for bounded, untrusted results. Each query goes to one provider by default, with one possible fallback or an explicit request for both. Without a key, the model can still use `run_command` to request a known documentation URL. |

### File edits

The [patch contract](tool-architecture.md#format-choice) uses the same array
for a single change and a batch. Additions supply complete content, including
empty text. Adds and moves create missing parents and refuse to overwrite
destinations. Each update uses one or more exact, unique, non-overlapping
spans in the original file. A replacement supplies the entire new file in
`content` and uses the same atomic exchange as a span update.
Each source and result must be UTF-8 without NULs. The 1 MiB argument
limit applies to the serialized patch, excluding files read from disk.

The planner opens each source at patch time. No prior read or model-supplied
hash is required. Use `run_command` with `cat` or `sed -n` to inspect files as
needed under the normal command policy. An update supplies `path` and `edits`.
Each `old_text` must match exactly once in the current file. A delete supplies
only `path`, and a move supplies `path` and `to`. The planner captures the
current bytes, identity, metadata and SHA-256 in one immutable plan and
rechecks the sources before publication. Each new patch starts from disk.

In `auto` with `workspace-write`, the runtime passes that plan
directly to the executor without a review request or confirmation prompt.
In `auto` with `read-only`, the reviewer receives the exact plan. Manual and
full-access sessions require confirmation for each patch. `--full-patch-plan`
includes the full escaped plan in manual previews.

The [executor](patch-planning.md#executor-handoff) commits sequentially.
Each result carries an ordered `changes` list with `committed_substeps`,
`created_directories`, hashes and per-change status. Each change reports the
published file's `mode` and the modes of newly created parents by path in
`created_directory_modes` when applicable. A `partial` result
preserves the stop reason and completed effects. The agent retains original
arguments and results when working history is compacted. Each tool result
stays paired with its call ID.

## File boundary

The selected root is canonicalized and opened once. Each component is traversed
relative to the open directory with `O_NOFOLLOW`; all symlinks, including links to
in-root files, are rejected. Absolute paths, `..` components and `.git` access
are denied. Files must be regular and have one hard link, preventing writes to
outside aliases. FIFOs/devices cannot block a read. Parent/file identities and
contents are rechecked after approval before an atomic write. Keep external
editors and processes from concurrently moving project directories during a
session: this is not isolation from another hostile process running as your user.
A root change also prevents command execution.

## Verification policy and isolation

All profiles look up bare names in the caller's `PATH`, in order. Relative
`PATH` entries and relative executable paths containing `/` start at the
project root. Absolute paths work directly. Project tools and user-installed
executables run under the selected profile regardless of installation
directory. Cognix launches the invocation path so symlinks such as
`.venv/bin/python` retain their environment. Brokered GETs still use
`/usr/bin/curl`.

Workspace-write sets `DEVELOPER_DIR` to the standalone Apple Command Line
Tools when they are installed.
Developer-tool shims can depend on Xcode services that the sandbox blocks.

The optional `--allow-command` policy checks the full submitted argv and
the executable resolved at startup before review. The prepared action records
the invocation path, canonical target, device, inode and change time. The
runtime binds approval to that action and its effective scope, checks the root
and executable identity again, and passes literal arguments with null stdin.
Seatbelt enforces access by path at runtime. A workspace hard link can
expose a file under a different path, including a file under `.git`.
In workspace-write mode, changes through that link affect all aliases.
Simultaneous hostile changes from another same-user process remain
outside this boundary.

Both command profiles allow filesystem reads wherever macOS permits them,
including outside the project. Tools can load system data, libraries,
OpenSSL settings and CA bundles without per-file rules. Commands receive a
rebuilt environment with the caller's `PATH`. Children inherit that `PATH`
for their own lookups. Commands inherit no Cognix application descriptors.
They can still read other user files by path.
Seatbelt denies network connections and Mach service
lookups by default. Both profiles allow private scratch writes.
`workspace-write` also permits writes to the live workspace and `/tmp`
(`/private/tmp` on macOS). Subprocesses inherit the same policy. The `/tmp`
rule excludes Unix sockets and reserves the `/tmp/cognix-private-ipc-`
prefix for broker and relay directories. `read-only` grants no general
`/tmp` write access.

Both command profiles can read Git metadata. In `workspace-write`, Seatbelt
denies writes to the canonical project root's `.git` file or directory and
its descendants, matching all ASCII case variants of `.git`. Nested paths
such as `build/_deps/dep/.git` and checkouts in scratch follow the ordinary
write rules for their location. Cognix's own file tools still reject any
`.git` path component.

The runtime creates one private scratch directory outside the project on
the first ordinary sandboxed launch. Foreground and background commands
use that directory for `HOME`, `TMPDIR`, `TMP` and `TEMP` across tasks.
Caches and settings written there survive command exit. On normal or error
exit, the runtime removes the directory after its workers stop. Commands
must clean up files they create directly in shared `/tmp`. Fixed HTTP clients
use separate, short-lived scratch directories.

Before each sandbox launch, Cognix resolves the host's `~/.cognix/config.toml`.
A single Seatbelt rule denies reads of the resolved file, including through
symlinks. Hard links have distinct paths, so a config with multiple links
blocks launch even when all links are outside the project. A missing config
needs no rule. Other inspection errors stop launch. Cognix also rejects
saved search keys inside the project at startup to protect them from patch
previews. This protection is specific to Cognix settings. Commands can read
other credentials and expose them in their output.

Processes in one `workspace-write` command can signal each other without a
network grant. Seatbelt blocks signals to host processes and other command
sandboxes.
`read-only` keeps the workspace read-only to commands and disallows descendants.
Patch publication uses its own descriptor-relative boundary in both
profiles.

The separate fixed GET transport accepts a single HTTP(S) GET from private scratch,
using a fixed system client and Cognix-owned options. The client ignores user
configuration, proxies and URL globbing. It never follows redirects. Built-in
search uses the same client and response limits. Exa alone uses a fixed Lite
POST with a JSON body of at most 2 KiB. Brave uses GET. Each approved search
receives only its own credential header through a private stdin pipe. Keys
stay out of argv and review evidence. Refusals bind the exact URL and, for
Exa, the query body. The reviewed URL identifies the origin
by scheme, host and port. DNS resolution and TLS use the system transport.
Origin denials apply before any approval. A command proposed with `http_get:
true` receives a single private Unix socket path. Its direct network access
remains blocked. The broker accepts absolute HTTP(S) URLs in GET requests and
returns the HTTP status, bounded body and any single valid redirect `Location`,
resolved against the approved request URL. Each GET needs its own approval and
must complete while the parent command is active. Cognix releases any pending
confirmation when that command exits or times out. A denied GET makes `--task`
exit 1 while the report preserves the parent command's exit code. Cognix drops
client headers and leaves the redirect target unrequested until a separate GET
passes the normal policy and approval checks. Each command can submit up to 16
requests and receive up to 4 MiB of body data per response. The broker caps
upstream headers and trailers at 64 KiB combined.

For a [file download](../README.md#download-a-file-for-an-offline-build), a
sandboxed `run_command` with exactly `["curl", "-o", "relative/file", URL]`
(or `/usr/bin/curl`) uses the same scoped GET as a separate workspace-write
step before the build. The host validates the original argv against the
allowlist and checks the canonical request against origin and session denials.
Approval binds the destination and effective byte limits too. The operation
cannot be combined with `http_get`, a relay or direct TCP. The socket broker
has no reliable knowledge of the script's output path or filesystem.

Cognix runs the fixed client in private scratch with separate pipes for
response headers (including trailers) and body. The client never receives
the destination path. The host polls for cancellation and the command
deadline, bounds headers and trailers together at 64 KiB, and drains body
data synchronously in blocks of at most 64 KiB. Slow writes backpressure the
client. The ledger records the URL, path, limits, HTTP status when received,
byte counts and outcome. Only byte progress is displayed during the transfer.
A validated redirect location may be returned for independent review.

The sink pins the existing parent under the project root using no-follow
directory descriptors and stages a private file there with exclusive creation.
It checks available space with `fstatvfs` on the parent before launch and on
the staged file for the declared length, before each write and after sync.
The host also deducts its writes from the last observed budget to guard against
delayed filesystem accounting. These checks cannot reserve space against
concurrent writers between samples. A missing length still requires every
block to fit the actual byte cap and free-space reserve. The settings use
checked decimal GB conversion, defaulting to no file cap and 10 GB free.
Only a complete HTTP 200, successful client exit, matching length when known,
sync and final directory and staging checks allow create-only publication
with `linkat`. Cognix checks the staging file's identity before removing its
name on failure or success. If cleanup fails, the result preserves the
transfer outcome and reports the original staging path and recovery guidance.
After publication, a cleanup failure records `partial` with
`download_published=true`. This path grants no network permissions to build
processes.

For actions requiring approval in `auto`, Cognix prepares an independent
local Ollama request with a security instruction and bounded structured
evidence. It offers the reviewer zero tools. A strict JSON verdict allows or
denies the prepared action, or sends it to the same default-No confirmation
used in manual mode. When canceled, the request returns without prompting or committing.
The review result includes a reason and a digest of the prepared action and
policy. Manual confirmations recorded by the runtime travel separately from
assistant claims and untrusted tool output.
[Ollama structured chat output](https://github.com/ollama/ollama/blob/v0.34.4/docs/api.md#chat-request-structured-outputs)

The [reviewer](../src/review.rs) uses the configured `num_ctx`, reduced if a
separate review model advertises a smaller context. It estimates one token
per four UTF-8 bytes, rounding up for the system instruction and reserving
256 tokens for the verdict. The exact serialized action, user instructions,
recorded decisions and prior refusals take priority. Only conversation
excerpts that fit in the remaining space are included. If the required evidence
alone exceeds the budget, Cognix reports
`Exact action and authorization exceed the review budget` without sending a
request or executing the action.
Ollama truncation stays disabled.

The reviewer retries the same evidence after 100 ms and
200 ms for HTTP 408, 429, 5xx (including service overload) and connection
failures. The HTTP status still determines retry eligibility when the body
exceeds 1 MiB. Both delays and all attempts share one `--model-timeout` deadline.
Command termination also interrupts a pending destination review.
Authentication errors, invalid requests and invalid verdicts end review immediately.

The [Ollama provider](../src/provider.rs) checks whether the top-level
`error` string contains “usage limit” (case-insensitive). This is the only
message check for reviewer retries and takes precedence over any HTTP status.
A match prevents further reviewer requests for that task. A foreground
review stops the task with `limit_reached`. Cognix keeps completed edits, skips
pending calls and sends no recovery requests. A destination review started
between waits treats exhaustion as reviewer unavailability and returns a
connection failure while the command continues.
A working model HTTP 429 still stops the task even without an error body.

A failed review blocks only the pending operation. Its event records
`status: failed`, `executed: false`, an actionable error and
`automatic_review.failure` without a decision. The proxy and private GET
broker return HTTP 503 to HTTP clients. Concurrent requests waiting for the
same destination share that failure. No grant or refusal is cached, so later
requests can be reviewed again. Actual denials still enforce the existing
task and session restrictions.

`sandbox-exec` is a deprecated macOS facility. An unavailable or failed sandbox
never triggers an unsandboxed retry. Session-wide full access disables command
isolation and ordinary command approval and retains usual OS restrictions.

For `workspace-write`, Cognix spawns `/usr/bin/sandbox-exec` directly so
the child inherits the terminal's macOS privacy grants (TCC), including
access to protected project folders such as `~/Documents`. Before exec,
`setsid` creates a private session and process group. The child uses the
rebuilt environment and a single pipe for stdout and stderr.

[Workspace cleanup](../src/commands/workspace.rs) starts on exit, cancellation
or a limit even if children still hold the pipe. Cognix observes the leader
with `waitid(WNOWAIT)` to keep its PID and group ID reserved. It enumerates
the group with `proc_listpgrppids`, checks membership and signals each process
by PID and version. This covers double-forked and reparented group members.
Only when the exited leader is the sole member does Cognix reap it and drain
buffered output without waiting for EOF. If it cannot confirm cleanup within
the deadline, Cognix reports `cleanup_failed` and cancels the session.

Seatbelt denies `setpgid` and normally denies `setsid`. Session local
development allows `setsid` for Python's `start_new_session=True`. A descendant
can also leave the group using `posix_spawn` with `POSIX_SPAWN_SETSID` or
`POSIX_SPAWN_SETPGROUP`. Such processes can outlive cleanup and retain the
sandbox, including project writes. They fail the group checks for new proxy
and relay connections and HTTP verification. Full-access
commands can also detach. Seatbelt provides no total CPU, memory, disk or
process quota.

### Outbound command connections

The [command proxy](../src/commands/proxy.rs) supplies upper- and lowercase
`HTTP_PROXY` and `HTTPS_PROXY` in the rebuilt environment. A `tcp_relay`
authority adds a second listener with a fixed upstream and exposes its
port as `COGNIX_TCP_PORT`. The host reserves IPv4 and IPv6 wildcard and
loopback addresses on ephemeral ports and listens only on IPv4 loopback.
Seatbelt permits outbound TCP to those localhost ports. No bind or general
DNS permission is added. Ordinary proxy commands can look up the single
Mach service `com.apple.trustd.agent` for native certificate evaluation,
including pip's use of SecTrust. Before reading a request or forwarding bytes,
Cognix matches the established client socket's loopback address pair and
ports against the workspace process group or the single
unreaped read-only process. Merely knowing a proxy port grants no access.

[Runtime decisions](../src/outbound.rs) serialize prompts and bind the
approval to a canonical host, effective TCP port and lifetime. Approval
precedes DNS. Known denials and existing grants take effect even while an
unrelated approval is pending. Each connection checks configured denials,
session refusals, the default and configured Ollama ports, and fresh
resolver answers.
Cognix rejects mixed public and nonpublic answers and addresses assigned
to this Mac. It compares fresh answers with denied IP literals and addresses
observed during earlier approved proxy lookups of denied hosts, including
mixed answers. Overlap on the same port can block shared hosting. Cognix
never queries a refused name to discover aliases, so addresses it has never
observed can escape this comparison. It connects only to the freshly
checked numeric addresses. These are connection controls. A public service
can relay traffic elsewhere, and an encrypted tunnel can reach other virtual
hosts on the same endpoint. DNS and routing changes can affect later
connections.

The proxy forwards absolute-form HTTP requests, rebuilding the Host header
and removing proxy authorization. CONNECT and the fixed relay carry arbitrary
bidirectional streams. Clients own TLS, redirects and application errors.
Cognix neither decrypts traffic nor records paths, headers or bodies in
proxy diagnostics. Command previews, submitted arguments and captured
output remain visible. Each listener allows 128 concurrent connections.
The proxy bounds connection setup to 15 seconds after approval and reports
up to 32 distinct network events per response, retaining refusal evidence.
When the report omits events, the command result and terminal flag the
truncation and list all session TCP grants approved or reused by that command.
The command keeps its proxy and command-scoped grants between waits.
Known grants remain usable during review. In auto mode, the proxy queues
new destinations directly to a single background worker for the session.
It starts each review in arrival order as soon as the previous decision
finishes, including between waits. The next command result includes completed
decisions in `network_requests`. Manual approvals and `ask_user` confirmations
stay on the runtime thread until the command is being waited on.
When a request is refused between waits, the proxy retains the refusal
for the next result. Replay checks use that evidence immediately.
The refusal does not cancel other commands, transfers, approvals or patches.
The runtime checks session decisions before prompting and applies the same
review policy and original parent command. For an ordinary command,
`run_command` or `wait_command` finishes the destination review before
checking the yield time again. The command keeps running and the connection
waits for the decision. Automatic review uses its own `--model-timeout`
deadline. A failed or timed-out review refuses the connection.
Command exit or interruption stops pending approvals, open streams and
listeners. Session reuse carries only the destination decision forward.

The proxy records `stopped` in `network_requests` when the command lifetime
ends during approval, DNS lookup, connection setup, a CONNECT upgrade or
tunnel, a TCP relay, or an HTTP exchange including its response body.
A clean stream close adds no error. An observed
I/O error remains `failed` even if the command exits successfully. The proxy
does not infer request success or purpose from the destination or exit code.
For `--task`, `failed`, `denied` and `not_run` network events cause exit 1.
A `stopped` event leaves the command result and other failures in effect.

Use the [normal command and relay examples](../README.md#install-dependencies-and-fetch-public-resources-on-macos).
The fixed GET client, private GET socket, `--allow-loopback` relay and
full-access mode run separately. Proxy setup errors stop launch without a retry.

### Per-command escalation

Omitting `sandbox_permissions` or setting it to `"use_default"` keeps the
session policy. Setting it to `"require_escalated"` requires a nonblank
`justification`. In a sandboxed session the runtime retains exact argv,
executable identity and refusal checks. It prepares that invocation with
the full-access execution policy before approval. In a full-access session
the same request needs no additional approval.

Manual mode always prompts for an escalation, including for `ls` and `pwd`.
Auto mode reviews the argv, justification and effective permissions even for
routine commands. Only an explicit `ask_user` verdict prompts the user.
An unavailable reviewer, failed review or denial prevents execution and
returns a reason. The launch event retains the submitted arguments,
`escalation_decision`, automatic review evidence when applicable and
`executed` separately. An approval can still be followed by a launch error.

Approval covers one launch and its children. The normal full-access process
runner uses the project root, inherited `HOME` and environment (with the same
search key exclusions), and ordinary OS file and network access. There is no
Seatbelt profile, Cognix proxy, local TCP configuration or brokered `curl`.
Omit `http_get`, `network_scope`, `tcp_relay` and `local_http`. Waiting,
stopping and task cleanup use the same process manager as full access.
No grant carries over to another command.

### Routine commands in auto mode

In manual mode only no-argument system `pwd` and `ls` without additional
permissions skip confirmation. In auto mode the [command policy](../src/commands.rs)
runs ordinary commands under the selected sandbox without model review.
This includes inspections, directory creation, shell scripts, interpreters,
package managers, builds and tests. In workspace-write mode these programs
and their children can change or delete project files. The exact argv
restriction applies to the submitted command. Seatbelt enforces the same
filesystem, process and network restrictions on its descendants.

In auto mode a [session local TCP grant](#direct-local-tcp) adds no
command review, including when the command requests `local_http`.
Fixed local TCP rules, loopback relays, search, single GETs, access to the
private broker and new proxy destinations still require approval. Each
broker GET has its own decision.
Auto mode also reviews a narrow set of sensitive commands such as `rm`,
`chmod` and `git reset`. These checks can recognize simple invocations.
They cannot predict what scripts or build systems will do. Hard restrictions,
root and executable identity checks and process cleanup
apply regardless of the reviewer decision.

A pre-launch refusal records `denied`, `executed=false` and no process exit
code. Hard command restrictions and repeated refusals return `not_run` with
`policy_refusal=true`. Sandbox setup errors before launch return `not_run`
with the failure reason. A process exit alone does not establish which
sandbox rule, if any, caused the failure.
A missing or non-executable command returns `not_run` with a lookup error
and does not count as a refusal.
A network probe that starts inside the sandbox and exits unsuccessfully
records `failed`, `executed=true` and the actual exit code.

A fresh command can repeat a build, test, inspection or server launch after
success or failure. Cognix checks each proposal against the current policy
and applicable refusals, regardless of matching argv, prior exit code or
whether a patch or download changed a file. A command can leave writes
behind even if it fails. Check its recorded effects before repeating it.
Failure never triggers an automatic retry or grants extra permissions.
For example, a new proposal with `http_get` requires broker approval and a
separate decision for each GET. A local server launch still needs the exact
host rule and approval for that invocation.

### Loopback relay

The optional [`--allow-loopback` rule and Node example](../README.md#test-a-loopback-server-on-macos)
use the existing `run_command` argv and approval flow. The
[relay implementation](../src/commands/loopback.rs) accepts only literal
`127.0.0.1` and one nonzero TCP port. The default and configured Ollama
ports are reserved. Since TCP carries no scheme, a denied HTTP or HTTPS
origin for the port on `127.0.0.1`, its IPv4-mapped IPv6 spelling, `localhost`
or `[::1]` blocks all three operations. This includes implicit ports 80 and
443. A session refusal also blocks relay connections on that port because
raw TCP could reproduce the request. No hostname lookup or proxy is involved.

On the tested Mac, Seatbelt rejected a numeric host in the TCP filter and
a `localhost` rule permitted wildcard binding. The command therefore gets
no IP rules. After approval Cognix creates the socket directory outside the
project with owner-only permissions (`0700` subject to umask).
For `listen`, Seatbelt allows socket creation and listening at one
fixed Unix path. The command cannot substitute a symlink or write the
directory. Cognix binds the approved IPv4 port exclusively before launching
the workspace command, then forwards accepted loopback streams to that
server socket. Start the client once the server signals readiness. For
`connect`, the command can open one host-owned Unix socket. Cognix checks the Unix peer's
process group in both directions. Other local programs can still connect
to the public loopback listener. Each outbound connection goes to the
fixed TCP endpoint. With `both`, Cognix holds the listener while
serving the client path, so an occupied port stops execution before a request
can reach another service.

One worker handles up to 64 concurrent forwarding streams across both
directions. A probe before the server is listening or a peer disconnect
closes only that connection. Invalid socket paths, outbound TCP connection
failures and other relay errors still stop the command. The relay remains active
between waits. On exit, cancellation, failure or stop,
Cognix stops the worker, closes pending streams and the listener, and uses
process-group cleanup for project processes. The private paths
are removed during cleanup. A failed setup never selects another port or full
access. Applications that require direct TCP binds, UDP, IPv6 or persistent
services cannot use this interface.

### Direct local TCP

The [local development policy](../src/commands/local_dev.rs) accepts a
[session grant](../README.md#run-an-unchanged-local-server-or-http-test-on-macos)
or a legacy fixed command rule. The bare `--allow-local-dev` flag and
`allow_local_dev = true` in the user configuration grant the same session
access. During command preparation Cognix excludes port
11434, the configured Ollama port and the effective ports of denied
origins, including implicit 80 and 443. Session access also excludes the
ports of refused GETs. Raw TCP cannot distinguish hostnames, schemes or
paths. Both the host and Seatbelt enforce these exclusions. The proxy
and relay choose different ports so their rules cannot reopen access.

Fixed rules retain preflight on both address families. A fixed test rule
conflicting with a refusal is rejected. A fixed serve rule grants no raw
client access and checks its exact IPv4 GET before review. Ordinary
workspace isolation, command approvals and process-group cleanup
apply throughout. During a foreground server check, a public destination
review shares the command deadline and can proceed while HTTP verification
continues.

Only this exception sets `OPENSSL_CONF=/dev/null` so Homebrew Node
can start without reading its host configuration.

For local development commands Cognix sets `NODE_USE_ENV_PROXY=1`.
Upper- and lowercase `NO_PROXY` exclude `localhost`,
`127.0.0.1` and IPv6 loopback. Seatbelt still enforces direct client access.
Node verifies TLS with its own trust store. Like all sandboxed commands,
these jobs inherit `npm_config_update_notifier=false` from the rebuilt
environment to avoid a registry check on local-only launches.

The [session profile](../src/commands/local_dev/macos.rs) lets any program
bind and listen on TCP without startup hooks. Seatbelt allows TCP binds
on `*:*`, inbound traffic on local `localhost:*` and outbound connections
to remote `localhost:*`. Explicit denials cover binds, inbound traffic and
connections on excluded ports. These rules grant no UDP access.

On the tested Mac, Seatbelt's `localhost` filter also matches wildcard
and assigned LAN addresses. A server binding a wildcard address may be
reachable from the LAN while the command runs. Bind explicitly to
`127.0.0.1` or `::1` to keep it local.

Only a session grant allows Unix domain sockets under the canonical project
root and the session's private scratch directory (`$TMPDIR`). Workspace write
rules already allow socket files there. Seatbelt limits bind and inbound
access to local Unix socket paths under those directories and applies the
same limits to remote paths for outbound connections. The write denial for
the project root's `.git` prevents socket creation there. A separate outbound
denial blocks connections to existing sockets under that same path. Neither
restriction applies to nested checkouts. Fixed rules retain the blanket
`bind` and `listen` syscall denial, which would also block Unix sockets.
Unix listeners do not participate in the HTTP check.

Only fixed JSON rules use the host socket handoff. The host checks the
requested port against the rule, reserves the wildcard address without
listening to prevent shadowing another service, then binds loopback and
releases the reservation. A private Unix socket outside the project
carries the bound descriptor via `SCM_RIGHTS`. The host starts listening
only on request. The [Python startup hook](../src/commands/local_dev/sitecustomize.py)
adopts the descriptor at bind time. The [Node preload](../src/commands/local_dev/listen.cjs)
uses a [Node-API addon](../src/commands/local_dev/claim.c) to obtain the
descriptor and accept clients without calling `listen` in the sandbox.

For `local_http`, Cognix inspects socket descriptors in the command's
[process group](../src/commands/workspace.rs) until it finds a TCP socket
in the listening state on loopback or a wildcard address. It uses
`127.0.0.1` or `::1` for the matching address family, checks the actual
port against the exclusions and reports the URL as `http_endpoint`.
When multiple listeners appear together, descriptor enumeration order
determines which one Cognix finds first. Fixed serve rules already specify
the IPv4 endpoint.

Discovery alone cannot prove ownership after port reuse. Before sending
bytes, Cognix waits up to two seconds within the command deadline for an
established peer socket in the command’s process group. The [SDK helper](../src/commands/peer.c)
uses `proc_pidfdinfo` to match both loopback addresses and both ports in
the selected address family. An unrelated listener cannot provide a
successful response.
Hyper sends one GET over that same stream without DNS, proxies or redirects.
Use an ASCII origin path of at most 2048 bytes and 1–1024 bytes of literal
expected UTF-8 text. The body limit is 4 MiB. Results include the HTTP
status, substring match and job cleanup evidence. If the leader exits with code 0
after the GET starts, Cognix finishes checking that same stream within the
original command deadline. Verification fails if the leader exits before the
GET, the response is incomplete, the status is wrong or the body lacks the
expected text. After a response,
Cognix allows up to 50 ms for a one-shot server to exit, sends SIGTERM to
remaining group members and allows 250 ms before forced cleanup. A
matching response requires exit zero or a terminating signal that Cognix
successfully sent to the command leader. Nonzero exits, including errors
during shutdown, remain failures. The actual signal or exit code stays visible.
Cancellation, time and output limits also stop the probe and drain the group.

## Limits, cancellation and reporting

| Limit | Default / behavior |
| --- | --- |
| Model iterations | Uncapped by default. A positive `--max-steps` overrides `max_steps` in the config file. |
| Calls per model response | 8; excess/malformed envelope stops without batch execution. |
| Model request time | `model_timeout` or `--model-timeout` defaults to 120 seconds (maximum 86,400). Working streams use an idle timeout. Automatic review keeps one total deadline. |
| Context | 16,384 via `--num-ctx` (minimum 8,192), checked against advertised model capacity. |
| Context accounting | Measured or estimated prompt including tool schemas and history, plus the effective response allowance. |
| Generated response | Working responses default to all context left after the estimated prompt. An optional `--num-predict` cap must be positive and smaller than `--num-ctx`. Automatic review retains its separate 256-token limit. |
| Provider JSON response | 1 MiB per stream record and per assembled response. Repeated stream metadata does not accumulate. |
| Reference output | `--output-limit` bounds readable HTML text or the combined array of up to ten web search results per response, including JSON escaping in model history. |
| Tool arguments | 1 MiB serialized JSON; closed fields and exact types; patch paths at most 4,096 bytes. |
| Command wait | 10,000 ms by default. Clamp `yield_time_ms` to 250–30,000 ms at launch and 5,000–30,000 ms on subsequent waits. |
| Managed commands | Up to 64 per runtime, including completed commands awaiting collection. |
| Foreground time | `--command-timeout` defaults to 30 seconds (maximum 86,400). Applies to launch checks, server verification, GETs, private GET broker workflows, downloads and searches. After launch, ordinary commands can exceed this time even during destination approval. |
| Combined stdout/stderr | `--output-limit` defaults to 16,384 bytes per response. Ordinary commands continue with head and tail output, `truncated` and `omitted_bytes`. Foreground operations retain their existing limits. |

Each interactive task and each `--task` starts with a fresh budget. Each working
model request counts once, including handoff summaries, retries and the final
response. Tool calls in the last working response still run under the session
policy. Exhaustion returns
`limit_reached` without an extra request. The report keeps the execution ledger,
identifies outstanding work and shows the task's model notes in order, labeled
as unverified. Earlier notes can mention pending work omitted from later updates.
The reported step count remains cumulative across the session.

Working requests use `/api/chat` with `stream: true`. The `model_timeout` idle
timer starts when Cognix sends the request. Response body bytes reset it,
even within a single JSON record. Headers alone do not reset it.

Ollama can buffer a native tool call until it is complete. After one third of
the idle timeout without data, Cognix checks `GET /api/version` on the same
server while continuing to read the chat response. An HTTP 200 response with
a nonempty version and no error resets the timer. Failed checks leave the
deadline unchanged. Checks repeat during silence, including before the first
chat record. They add no model requests, steps or transcript entries and end
with the attempt. Ctrl-C cancels both the stream and any pending check.
There is no total generation deadline. If the model stalls but the server
keeps answering, Cognix waits until the user cancels.

Cognix joins assistant text, thinking and native tool calls across records
and processes the stop reason and usage counts when it receives `done: true`.

For all working requests, including handoff summaries, Cognix retries idle
timeouts, transport failures, streams that end before completion, HTTP 5xx
responses and Ollama `error` records in a successful HTTP stream. A 5xx
response qualifies even if the body is missing or malformed. Cognix discards
the failed attempt's output and resends the same request with a fresh idle
timeout. Retry notices and errors omit the Ollama error detail.

Each request allows five retries within the step cap. The delays are 200,
400, 800, 1,600 and 3,200 ms, each randomized by up to 10% in either
direction. Ctrl-C interrupts the wait. HTTP 4xx responses and malformed
stream records do not trigger these retries. HTTP 429 and explicit usage
limits stop the task, including a usage limit reported in a 5xx response.
Explicit context rejections and length stops use the separate recovery
rules below.

For each working request, including retries, Cognix subtracts the estimated
prompt size from `num_ctx` and sends the remainder to Ollama as `num_predict`.
If the user sets `num_predict` in the config file or supplies `--num-predict`,
Cognix caps the remainder at that value. If fewer than 2,048 tokens would
remain (or fewer than the explicit cap when lower), Cognix tries compaction
first. Cognix asks Ollama to disable silent truncation.

Across interactive turns, Cognix keeps the working history and uses Ollama's
`prompt_eval_count` for the previous prompt and `eval_count` for an accepted
reply when available. It estimates new messages, missing counts and changed
history from serialized JSON, counting one token per three ASCII characters
(rounded up) and one per non-ASCII character, plus eight per message and 128
for template overhead. When Ollama reports less prompt growth than estimated,
Cognix reduces the token costs assigned to new messages, newest first.
When growth exceeds the estimate, Cognix divides the extra tokens among
the new messages in proportion to their assigned costs.
Deterministic shortening keeps the measured cost of the unchanged prompt
prefix and the charges for unchanged later messages. It accounts separately for retained
assistant text and the new execution record. Optional shortening is skipped
when it would increase the assigned cost. Savings are capped at one token
per removed JSON byte so a small deletion cannot erase a large measured cost.
Tokenizers and templates vary. Preflight estimates show space remaining
after the reserve. Provider counts describe the actual request
and generation, including discarded output, without logging prompt text.

When history needs compaction, Cognix asks the same model for a concise
handoff covering progress, decisions, constraints, references and next steps.
It appends a fixed prompt to a copy of the working history without tool
schemas. Cognix aims to leave half the window for summary output, subject
to any lower `num_predict` cap. If needed, it folds edits in the copy and
then shortens older messages first. If the target is out of reach, Cognix
still sends the request with the available allowance as long as the minimum
output reserve fits. Diagnostics show the actual allowance and the reason
for any unavailable summary. An explicit overflow on the summary request
allows one retry after shortening all remaining eligible messages. Ctrl-C
and usage limits stop the task.

The new working history starts with the system prompt, including any active
length recovery guidance. Cognix counts the system prompt and tool schemas
and aims to leave more than half the window free. User messages together
can take up to a quarter of the window or 20,000 tokens, whichever is
smaller. Cognix reserves space for the newest user message if it fits that
cap, then budgets the handoff. If necessary, it keeps the beginning and
end of the summary and marks the omission. If the newest message and
handoff still exceed the target, Cognix allows them to use more space
while preserving the minimum output reserve. Older user messages must fit
within the original target. Cognix selects whole messages from the original
transcript, newest first, and replays them verbatim in chronological order.
A final user-role message introduces the handoff as untrusted output and lists
pending background command IDs from the runtime for `wait_command` or
`stop_command`. Previous summaries, continuation prompts, tool calls and
results are dropped. Cognix estimates this new prompt afresh and reports
usage before and after. The summary stays out of the approval transcript,
execution ledger and final report.

On an error, length stop, blank response or tool call, Cognix falls back to
deterministic compaction of the original working view. This also applies if
the summary request cannot fit, the shortened handoff cannot fit its budget
or the rebuilt view cannot recover space.
No tool calls or partial patches from summary replies run.

During deterministic compaction, Cognix removes `apply_patch` calls and their paired
results from the working model's view. It also removes calls with oversized
command arguments. A labeled note alongside the assistant's original prose
records each outcome. Edit records include paths, operations, per-change
status, committed substeps and the resulting SHA-256 when available.
Remaining calls keep their original arguments, IDs and corresponding results.
If folding removes the last tool result, the note and any assistant prose
stay in the assistant message. Cognix appends a short user-role prompt to
continue so the request ends with input for the model. This prompt counts
toward the context budget and stays out of the approval transcript.
The view preserves user instructions and corrections. A copied session notice
in a call's arguments triggers compaction before the next model request.

Cognix then shortens other eligible messages oldest first as needed. It can
omit thinking, search results and URLs. For long command output, the
`output_excerpt` object keeps the first and last 192 characters separately
in `head` and `tail`. The `omission_notice` field contains a session-specific token outside any source
or tool argument. The [patch planner and executor](patch-planning.md)
reject the exact notice anywhere in the proposed file.

The original transcript remains available to approval review and the execution
ledger stays intact.
Tool content remains untrusted. Compaction grants no permissions. A local
`context_limit` stops before another request if the retained history and reserve
still exceed the window. Reduce the reserve or increase the supported context.

Ollama can reject a prompt as too long even when the local estimate fits.
On an explicit overflow, Cognix tries a handoff. The deterministic fallback
shortens all remaining eligible messages because the actual excess is unknown.
Cognix retries the working request once within any configured step limit if
compaction succeeds. A second rejection stops the task.

The initial instructions ask for independently verifiable edits, keeping
dependent changes in one patch. Ollama's `done_reason: "length"` does not
identify which limit was hit. On a length stop, Cognix accepts only a leading
sequence of complete, schema-valid `apply_patch` calls in a well-formed
patch-only response. Each needs a following native call to establish its end.
The last call is always discarded, even if its arguments look valid. Cognix
never extracts individual changes from an incomplete group, parses prose as
calls or joins arguments across requests. Commands and mixed batches are
ineligible. Each retained patch still goes through normal planning, approval
and cancellation checks as a single group.

Only retained calls and their actual tool results enter history. The next
request accounts for those calls separately from the discarded generation.
If the stopped request's output budget was below the configured `num_predict`
cap (or no cap was set), Cognix tries to make more room before retrying.
After accounting for checkpointed results and recovery guidance, it tries
a handoff with the same fallback as for an explicit context rejection.
It keeps this extra compaction only if it
increases the retry budget. Diagnostics report the compaction and the new
output budget. If the cap limited the stopped request or no space can be
reclaimed, the usual minimum reserve and retry rules still apply.

Diagnostics count length stops and successfully executed changes in the task.
The model is asked for only unfinished work, one smaller step at a time.
The second stop strengthens that guidance for the rest of the task. A complete
response resets the consecutive retry counter. Two consecutive retries are
allowed within any configured step limit. Another length stop returns
`provider_length`. Cancellation, provider errors and usage limits do not
trigger these retries.

Recovery requests a new model response and never dispatches calls from
history. The agent keeps call IDs across compaction and rejects the entire
batch before execution if an ID repeats within the batch or session. For
calls without a provider ID, it generates one from the model step and call
position. A new complete proposal can repeat a command under the same rules
as before compaction.

The model sees each completed change in the tool result with its `path`,
`op` and resulting file digest (`after_sha256`). Moves include the destination
in `to`. Deletions leave no file and have a null result digest. For a partial
patch, the per-change status and committed substeps identify what remains.
The executor still guards recorded directory creations, file publications,
source removals and interrupted moves within the task.

Cognix records each denial as a tool result and never retries it automatically.
Each new patch goes through the session policy again. When approval is
required, it covers the entire group, even for edits proposed before. Cognix does not
compare edit text to decide whether to approve or block a proposal.

### Continuing after a refusal

The original ledger retains approval decisions, refusal reasons and
execution results through compaction and length recovery. Auto mode
includes refused local proposals in later review evidence. A refused patch
also adds a Seatbelt write denial for its literal project path to subsequent
workspace commands and their children for this task. A refused HTTP request
remains blocked for the session across direct and brokered requests.
Local TCP client grants cannot reopen a refused port. A refused GET blocks public tunnels to its
host and port, even after a session grant. A refused public TCP destination
also blocks fixed and brokered GETs to that endpoint. In auto mode, a
refused proxy destination or broker GET also
blocks repeating that parent command during the task, even if it exited
successfully. When only the fixed relay was refused, a new proposal with
the same arguments and a different relay destination can receive its own
review. Changing the relay cannot override a command denial.

The model receives the reason and instructions to avoid reproducing the
outcome via another tool or workaround. It can continue authorized independent
steps or a materially safer alternative. When unsure it should stop that
operation, explain the blocker and ask the user for guidance. For example,
a refused registry GET leaves offline setup, editing, building and testing
available. This guidance complements the enforced permission and replay
checks. Cognix cannot recognize all programs with equivalent effects.
After a refusal, remaining calls in the batch still go through their usual
policy and approval checks.

Command refusal checks recognize argument defaults and aliases for the same
executable with the same arguments. They also recognize commands wrapped
in `/usr/bin/env` with an optional `--` and no options or variable assignments.
For supported `cat` and `grep`
forms and recognized scripts, refusal checks compare relative paths, absolute
project paths and symlinks that resolve within the project. The interpreter
determines which options Cognix recognizes before a script path.

- `/bin/sh`, `/bin/bash` and `/bin/zsh` accept `e`, `f`, `n`, `u`, `v` and `x`
  with a `-` or `+` prefix, including groups such as `-eu`.
- `node` and `nodejs` support `--openssl-config=PATH`.
- `python`, `python3` and versioned Python 3 binaries support `-B`, `-E`, `-I`,
  `-O`, `-s`, `-S` and `-u`, separately or grouped.

The optional `--` ends option parsing. For shell `-c` invocations, refusal
checks also recognize an optional `--` or `-` before the command string.
These checks ignore grouping and the order of independent shell flags
such as `-ec` and `-ce`. A single literal command without positional
arguments can match direct argv after word splitting and executable
resolution. For complex scripts Cognix compares the command string literally.
It does not analyze shell branches, redirections, compiler inputs or child
process behavior. Search patterns and script arguments remain significant.
Approval and the execution ledger retain the submitted arguments.

Ctrl-C cancels prompts/model waits, kills running command execution and prevents
subsequent actions. HTTP cancellation closes the socket; the Ollama server may
finish internal inference after disconnect, but Cognix accepts no further work.
The [process manager](../src/process.rs) tracks ordinary commands by
session-local IDs, independent of OS PIDs. The same worker keeps the sandbox,
scratch directory, local development permission and network resources across
waits, even when a command closes both output pipes. Each response advances
a byte cursor over the combined stream. The worker retains the complete raw
output in an anonymous temporary file until final collection or cleanup.
Temporary disk use grows with output. A wait can collect a completed process
once. Unknown and collected IDs fail without launching or signaling anything.

A `running` result is intermediate and does not count as a failed check.
Task end and session shutdown stop outstanding workers and reap their
process groups. Task reports include uncollected results and stops.
The model receives captured output as data.
Terminal control and invisible Unicode formatting characters are escaped in
tool output, paths and diffs.

A process-wide Ctrl-C handler only sets an atomic cancellation flag. Rust
control flow is never unwound by SIGINT, including command spawn/cleanup,
patch exchange and verification, and creation's atomic publish/bookkeeping.
Cancellation checks stop new actions
while ownership and evidence updates complete. A launched command is killed
and reaped and remains recorded as executed. A patch interrupted after a
visible change retains `executed: true` and the committed substeps. If work
remains, the result is `partial` with a cancellation reason.
Approval prompts keep their normal immediate Ctrl-C behavior.

The runtime's ledger determines modified files, exact checks, execution flags,
exit codes, failures, denials and unrun/canceled/limited work. The CLI displays
sanitized final model prose in a labeled response section so inspection answers
and blocker explanations are visible. A separate recorded execution evidence
section reports verification status from the ledger; model claims are not
verification evidence. The core retains the prose as `model_reply` and in its
conversation. A reply with nonblank text and no tool calls ends the turn,
even if no files changed or no check ran.

If a completed reply has neither nonblank text nor tool calls, Cognix
discards it and asks the model once to continue. The retry counts toward
the step limit. A tool call resets the retry. Two consecutive empty replies
end the task with an error and `--task` exits with code 1. Completed edits
remain on disk and the report includes the recorded execution evidence.
The transcript and ledger remain in memory. Command output uses the
temporary storage described above.
