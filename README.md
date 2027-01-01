# Cognix

Cognix is a local Ollama coding agent with a terminal interface, approved edits,
and sandboxed project commands. The
[MVP specification](docs/mvp.md) defines the original scope; [validation evidence](docs/validation.md)
records the Rust migration and subsequent tool and security checks.
The [tool architecture decision](docs/tool-architecture.md) covers supported command permissions and the [multi-file patch contract](#try-multi-file-patches).

## Setup

The supported application is a native Rust executable on Apple Silicon macOS.
Use Apple Command Line Tools, Rust/Cargo 1.87 or newer (validated with
Homebrew Rust 1.94.0) and a local
[Ollama](https://ollama.com/) installation. Sandboxed commands require
`/usr/bin/sandbox-exec` on macOS. Sandboxed command proposals fail closed on
other platforms.

Install Cognix from this checkout. Make sure Cargo's bin directory
(`~/.cargo/bin` by default) is on your `PATH`.

```sh
cargo install --locked --path . --bin cognix
```

Put `ollama` on your `PATH`, then run Cognix from your project.

```sh
cd /path/to/project
cognix
```

Cognix reuses a compatible running server. If the default endpoint
(`http://127.0.0.1:11434`) refuses the connection, Cognix starts `ollama serve`
on that address and waits up to 30 seconds for a valid version response.
Cognix stops the server it started when it exits, including after cancellation
or startup failure. It leaves an existing server running. A custom loopback
endpoint must already be serving Ollama. An incompatible or unresponsive
listener produces an error.

When Cognix starts Ollama, it prints the path to a temporary `ollama.log`.
Inspect that file if startup fails, then delete its temporary directory when
you no longer need the log.

Cargo downloads build dependencies on the first build; the committed lockfile
pins their versions. The application needs no Python runtime. The repository's
small Python fixture and macOS security tests use Homebrew Python separately as
the approved verification program, not as the Cognix application runtime.

Only loopback HTTP Ollama origins are accepted (`--ollama-url` or
`COGNIX_OLLAMA_URL`). After the server passes `/api/version`, Cognix checks the
selected model through `/api/show` and runs a tool-call probe before starting the
session. Help, version and invalid CLI options work without contacting Ollama.

### Missing models

The installed CLI and the [development launcher](#development-launcher) use
the same startup checks. Installed models start without prompts or downloads.
When Ollama explicitly reports a missing local tag, Cognix shows the tag,
endpoint and a warning about potential network and disk usage of many GB.
Type `y` or `yes` and press Enter at `Download <tag>? [y/N]` to approve.
Every download requires terminal confirmation in all approval modes. Blank or
unrecognized responses, refusal, EOF and piped input all leave the download
unstarted. If the working model is unavailable, retry from a terminal, select
an installed tag, or start the chosen Ollama server and pull the tag with
`OLLAMA_HOST` set to that server.

```sh
OLLAMA_HOST='http://127.0.0.1:11434' ollama pull qwen3-coder:30b
```

An approved download streams status and byte progress from `/api/pull` on the
same endpoint. `COGNIX_DEV_PULL_TIMEOUT` sets the total download deadline
(1–86400 seconds, default 3600). Ctrl-C cancels startup. After a failed or
timed-out download, check the error, network and available disk space before
retrying. Ollama may retain partial data for that retry. Cognix verifies
availability, capabilities and tool calling before using the working model.
Invalid names, cloud-backed models and other lookup errors cannot trigger a
download. Normal inference stays local.

### User configuration

Save settings in `~/.cognix/config.toml`. Each top-level key is optional. This
example lists the built-in defaults. Both timeouts are in seconds.
`output_limit` sets the byte budget for each response containing combined
command output, documentation text or web search results.

```toml
model = "qwen3-coder:30b"
ollama_url = "http://127.0.0.1:11434"
num_ctx = 16384
# Optional cap on working responses. Omit to use all remaining context.
# num_predict = 4096
model_timeout = 120
command_timeout = 30
approval_mode = "manual"
sandbox_mode = "workspace-write"
allow_local_dev = false
output_limit = 16384

[download]
max_size_gb = 0
min_free_disk_gb = 10
```

Put top-level settings before `[download]`. Both download values are
nonnegative whole decimal GB (1 GB = 1,000,000,000 bytes). A positive
`max_size_gb` caps each file. Zero leaves its size unlimited. The default
reserve keeps 10 GB available on the destination volume. Setting
`min_free_disk_gb = 0` removes the reserve. For example, use the following
section to cap each download at 2 GB and leave 5 GB free.

```toml
[download]
max_size_gb = 2
min_free_disk_gb = 5
```

These settings apply to [streamed project files](#download-a-file-for-an-offline-build).
They leave model-facing text, search, local HTTP verification, the private
socket broker and Ollama provisioning unchanged.

Explicit CLI flags take priority over `COGNIX_MODEL` and `COGNIX_OLLAMA_URL`,
then the config file, then the built-in defaults. For example, run
`cognix --model qwen3.8:27b` to override a saved model for one session.
Configuration errors identify the file and the problem.

Interactive requests and `--task` have no fixed step cap by default. To limit
each task to 40 working model requests, set `max_steps = 40` above `[download]`
or run `cognix --max-steps 40`. Both take positive integers. Omit the setting
and flag to remove the cap. History summaries, retries and the final answer
each use a request.
If the last request calls tools, Cognix reports their results and outstanding
work without asking the model for another response. Ctrl-C cancels the session.

Cognix streams working responses from Ollama. During a pause, Ollama may be
generating a large tool call. Cognix periodically checks `/api/version` on the
same server and keeps waiting as long as it answers. These checks use no
model steps. Press Ctrl-C to stop waiting.

`model_timeout` or `--model-timeout` sets how many seconds a working request
can go without stream data or a successful check (default 120). Cognix retries
the same request after an idle timeout, a connection failure, an incomplete
stream, an HTTP 5xx response or an Ollama error record in the stream. It
discards partial output and runs no tool calls from a failed attempt.

Within the step cap, Cognix retries up to five times. The delay starts at
200 ms and doubles each time, with up to 10% jitter. Ctrl-C interrupts the
wait. These retries exclude HTTP 4xx responses, usage limits and explicit
context overflows. HTTP 429 and usage limits stop the task. Automatic review
uses its own retry policy and one total timeout across attempts.

By default, each working response can use all the context left after the
estimated prompt. With `--num-ctx 32768` and a 3,500-token prompt, that
leaves 29,268 tokens for the response. Set `--num-predict 4096` or
`num_predict = 4096` to cap every working response at 4,096 tokens, including
retries. Use a positive value below `num_ctx` and a context size the model
supports. Automatic review keeps its separate 256-token limit.

Cognix shows the effective allowance before each request and Ollama counts
when available. When history needs compaction, Cognix asks the same model
for a short handoff without tools. It keeps the system prompt, recent user
messages verbatim (up to a quarter of the window or 20,000 tokens, whichever
is smaller), the handoff and any pending command IDs. Cognix reserves space
for the newest eligible message first. It shortens long handoffs and adds
older turns only when more than half the window will remain free. The newest
message and handoff can use more space if needed, while preserving the
minimum output reserve. Diagnostics show estimated usage before and
after compaction. If the summary fails, Cognix tries to fit the history by
folding edits and shortening older tool data. Neither path changes approval
evidence or the execution records.
After a length stop, complete independent patches still follow the session's
approval policy. Cognix discards the uncertain final call and asks for only unfinished
work in smaller steps. A short success keeps this guidance in place until
the task ends.

Three consecutive length stops return `provider_length` unless the step cap
is reached first. A local `context_limit` means the prompt and minimum
response reserve still could not fit. Check the recorded progress before
continuing. See [limits and recovery](docs/implementation.md#limits-cancellation-and-reporting)
for the accounting method and safeguards.

To enable automatic review, add these settings. `review_model` is optional.
When omitted it inherits the effective working model, including a `--model`
override. Auto mode checks a distinct reviewer separately for local completion
support and asks separately if its tag is missing. If setup leaves the reviewer
unavailable at startup, Cognix blocks per-command escalation and asks for
manual confirmation for other actions requiring approval. Manual and
full-access modes skip reviewer setup.

```toml
model = "qwen3.8:27b"
approval_mode = "auto"
review_model = "qwen3.8:27b"
sandbox_mode = "workspace-write"
deny_network = ["https://example.com:8443"]
```

Use `--approval-mode`, `--sandbox-mode`, or `--review-model` to override
the corresponding saved setting for one session. `deny_network` defaults to
an empty list. Each entry is an HTTP(S) origin including the port when it differs
from the protocol default.

**Qwen3.8 27B is an evaluated target, not a dependency.** Both `qwen3.8:27b`
and `qwen3-coder:30b` passed the tool-call probe and three fixture trials each on
Ollama 0.34.4 using the earlier tool interface. The target tag was explicitly
downloaded for evaluation.
See the validation record for exact model digests, observed results and platform
limitations.

## Development launcher

On Apple Silicon macOS, install Rust/Cargo 1.87+ and Ollama. Put `cargo` and
`ollama` on your `PATH`.

```sh
./scripts/dev.sh --model qwen3.8:27b
./scripts/dev.sh --root '/path/to/my project' --task 'Inspect main.py'
# From another directory (the current directory remains the default project):
/path/to/cognix/scripts/dev.sh --model qwen3-coder:30b
```

The script is committed executable. If a copy lost that permission, run
`chmod +x scripts/dev.sh`. It builds the native debug CLI using the
repository's Cargo manifest and `target` directory, then forwards the CLI
arguments unchanged.

The launcher uses Cognix's server startup, model provisioning and cleanup. Set
`COGNIX_DEV_STARTUP_TIMEOUT` to adjust the default 30-second readiness deadline
(1–300 seconds). Ctrl-C, termination and hangup exit with 130, 143 and 129
respectively.

See the [launcher validation record](docs/dev-launcher-validation.md) for
focused checks.

## Run

Start `cognix` in a project directory or select it with `cognix --root /path/to/project`.

`run_command` lists files, reads source, searches text,
and runs checks from the project root. For example, it can submit
`["ls", "-1"]`, `["cat", "src/main.rs"]`, or `["grep", "-n", "fn main", "src/main.rs"]`.
Bare names such as `python3` use the `PATH` you started Cognix with.
A relative executable path containing `/` starts at the project root, so
`[".venv/bin/pytest", "-q"]` and `["./node_modules/.bin/vite", "build"]`
can use project tools. Absolute paths also work. Arguments are literal,
so use an absolute path in place of `~/...`.

Both sandbox profiles pass your `PATH` to commands and their permitted
children. A tool earlier on `PATH` can take precedence over a system tool.
Ordinary sandboxed commands, including background commands, share one
private directory for `HOME`, `TMPDIR`, `TMP` and `TEMP`. Cognix creates it
outside the project, separate from your home directory. Files written there
are available to later commands across tasks in the same session. Cognix
removes the directory when the session ends.

### Long-running commands

Run builds, installs and tests directly. For example, the model can call
`run_command` with `{"argv":["npm","install"],"yield_time_ms":1000}`.
If the install is still running after one second, Cognix returns
`status: "running"`, the output so far and a session-local `process_id`.
The model can do other work, then call `wait_command` with
`{"process_id":1}` (using the returned ID) for new output and eventually
the exit status. It can also call `stop_command` with that ID.
Keep the command in the foreground. Interactive input and TTYs are unsupported.

Each wait defaults to 10 seconds. Cognix clamps `yield_time_ms` to
250–30,000 ms on launch and 5,000–30,000 ms on later waits. The same
process keeps its working directory, sandbox, environment and grants.
If a network request is refused between waits, the next result includes
the refusal in `network_requests`. Independent work continues.
Cognix tracks up to 64 processes including completed ones awaiting collection.
Task completion, Ctrl-C and session shutdown stop outstanding commands
and cancel their pending destination approvals.

For ordinary commands, `--output-limit` defaults to 16,384 bytes of new
stdout and stderr combined per response. Longer output keeps both ends and
reports `omitted_bytes`. Cognix holds the full stream in an anonymous temporary
file until collection or cleanup, so verbose jobs need temporary disk space.
`--command-timeout` bounds launch checks and foreground operations such as
`local_http` server checks, fixed GETs, `http_get` workflows, downloads
and searches. These foreground operations retain their existing output
limits.

### Try multi-file patches

Cognix uses `apply_patch` for one file or several related files. On macOS
with a configured local tool-calling model, try this in an empty project.

```sh
project="$(mktemp -d)"
cognix --root "$project" --approval-mode manual \
  --task 'In one approved patch, add src/main.ts importing "./util" and src/util.ts exporting a greeting. Use no commands.'
ls "$project/src"
```

The preview should list `mkdir "src"` and both additions. Submit `y` once
to approve the entire plan. Cognix creates the shared directory once.
Blank input, No or EOF leaves the project empty. The same task works at
the interactive prompt. The model supplies the following argument shape.

```json
{
  "version": 2,
  "changes": [
    {"op":"add","path":"src/main.ts","content":"import { greeting } from './util';\nconsole.log(greeting);\n"},
    {"op":"add","path":"src/util.ts","content":"export const greeting = 'Hello';\n"}
  ]
}
```

For one file, use a single entry in `changes`. Paths must be project-relative
and cannot contain empty components, `.`, `..`, Git metadata or symlinks.
The preview lists every path with bounded diffs. Use `--full-patch-plan` to
inspect all source and result text before confirmation. Manual and full-access
modes require confirmation for each patch. In [auto mode](#approval-and-permissions),
only the `read-only` sandbox requires patch review.

A patch can combine additions, edits, replacements, deletions and unchanged
moves. The serialized arguments must fit in 1 MiB. Cognix creates missing
parents for additions and moves.
It plans each patch against the files on disk. No prior read or hash is
required, even for consecutive edits to a file the agent just created.
The agent can inspect files with `run_command` using `cat` or `sed -n`.

Updates use one or more non-overlapping edits. Each `old_text` must occur
exactly once in the current file. A missing or ambiguous match stops the
batch before any writes. A delete needs only the path. A move also needs
an absent destination and can include reference edits in other files.
Unsupported metadata blocks execution.

For a whole-file rewrite, use one `replace` change in `apply_patch`. Supply
`path` and the complete new `content`, including any final newline.
Cognix previews the diff and publishes the approved bytes in one atomic swap.
A stale source or interruption before the swap leaves the current file in place.
Deleting and adding in separate calls would leave a gap if the second call failed.

The handoff can omit patch details. When shortening history to fit a summary
request or as a fallback, Cognix replaces earlier patches with records of
the path, operation, outcome and resulting SHA-256 when available.
Omitted content is marked separately with a session-specific
notice. A patch containing that exact notice anywhere in the proposed file
is blocked even with approval. Ordinary examples discussing older markers
are allowed. Inspect the file with `cat` or `sed -n` and resend the full content.

Changes commit in order. If a batch stops, check **Recorded execution evidence**
for created directories, published files, completed removals and recovery paths.
An interrupted move can leave both copies. Inspect the files and request a
fresh patch for the remaining work. There is no automatic rollback.

### Approval and permissions

- **Manual (default).** Cognix shows the command and its scope or the patch
  preview. Type `y` at `Approve this action? [y/N]` to approve that action.
  Other responses and EOF leave the action unexecuted.
- **Auto.** For actions requiring approval, a separate local Ollama request
  reviews the exact prepared action.
  It receives the user instructions, recorded human approvals, and labeled
  excerpts of untrusted conversation and tool output. An allow applies only
  to that action within its enforced scope. Cognix records a refusal and
  its reason, blocks straightforward retries and can continue independent work
  in the same task. An explicit `ask_user` verdict requests manual confirmation.
  The model can misjudge intent or risk.
  [Reviewer evaluation](docs/validation.md#issue-30-approval-and-sandbox-validation)
- **Full access.** `--approval-mode full-access` or the corresponding saved
  setting explicitly selects this mode and prints a startup warning. Commands
  run with your environment and ordinary OS access to files and network.
  The patch tool retains its project-relative contract. Only you can select
  full access for the session.

In either sandbox profile the model can request **one command outside the
sandbox**. For example, a headless browser may need macOS services that the
sandbox blocks. The model should request escalation sparingly, for GUI apps
or browsers or when an important command fails because of the sandbox.

```json
{
  "argv": ["node", "browser-check.js"],
  "sandbox_permissions": "require_escalated",
  "justification": "Launch Chrome to measure rendering on the real GPU."
}
```

Manual mode shows the exact command, the justification and the access it
will have. Submit `y` to approve once. Auto mode sends the same scope to
the reviewer. Only `ask_user` opens a manual prompt. A denial or review
failure leaves the command unexecuted and returns the reason to the model.

**Approval gives this command and its children ordinary OS file and network
access**, including files outside the project and the inherited environment.
Cognix's sandbox and network controls do not apply. Omit `http_get`,
`network_scope`, `tcp_relay` and `local_http`. Each launch requires fresh
approval. Omitting `sandbox_permissions` or using `"use_default"` keeps the
session policy. A failed or unavailable sandbox never causes an automatic
retry outside it. In a full-access session the request changes nothing.

Automatic review uses `num_ctx` up to the review model's reported capacity.
Cognix estimates one token per four bytes and reserves space for the reviewer
instructions and a 256-token verdict. It drops conversation excerpts first.
If the exact action and authorization still exceed the budget, review fails
before execution.

If an automatic review encounters a temporary error such as HTTP 429,
Cognix retries within the review timeout. If Ollama's top-level `error` string
contains “usage limit” (case-insensitive), Cognix stops sending reviews for
the task. A foreground review stops the task with `limit_reached` and preserves
completed edits. A destination review started between waits refuses the
connection and lets the command continue. All other reviewer HTTP 429 responses
qualify for retry.
Authentication errors and invalid requests skip retries. If review fails,
including for an invalid verdict or oversized evidence, Cognix blocks the
pending operation and reports **Automatic approval review failed** with the
reason. You can request review again once the problem clears. A failed review
leaves no refusal on record.

Manual mode exempts only fixed no-argument system `ls` and `pwd` without
extra permissions. In auto mode, [ordinary commands](docs/implementation.md#routine-commands-in-auto-mode)
run in the selected sandbox without a separate model review. This includes
shells, interpreters, package managers and build and test scripts. **These
can change or delete live project files in workspace-write mode.** Use manual
approval to inspect each proposed script, or read-only mode to prevent command
writes to the project. [Session local development](#run-an-unchanged-local-server-or-http-test-on-macos)
adds no per-command review in auto mode. Cognix still reviews new public
destinations, brokered GETs and selected sensitive commands such as `rm`.

With `auto` and `workspace-write`, Cognix applies valid project patches without
calling the reviewer or prompting you. It still validates the entire patch,
prepares the preview, rechecks files before publication and records each
change. With `auto` and `read-only`, the reviewer checks each patch.

The agent can request another build, test, inspection or server launch after
success or failure, even without an edit or after history compaction. Each
request uses the current sandbox and approval policy. A failed command may
have changed files. Cognix keeps its result and never automatically reruns
it or grants extra access.

Repeat `--allow-command JSON_ARGV` to restrict command proposals to exact
submitted arrays. Each rule also checks that the top-level executable still
matches the one resolved at startup. These checks also apply to escalation
requests. Children of sandboxed commands inherit the sandbox restrictions.

After a refusal, Cognix instructs the model to avoid workarounds, continue
independent work and ask for guidance if unsure. The runtime enforces
permission limits and checks for repeats of refused actions. It cannot determine
whether arbitrary programs have the same effect.
A later success does not clear a failure or refusal from the report or
the `--task` exit code.

**Both `workspace-write` and `read-only` commands can read files outside the
project**, including files in your home directory that macOS lets them read.
Seatbelt blocks reads of `~/.cognix/config.toml`. Both profiles can read
`.git` paths, including the project root's `.git`, so commands such as
`git status` and `git diff` can inspect the repository.
A hard link inside the workspace can expose a file under another name,
including a file in `.git`. Writing through a hard link changes the file at
every linked path. Other credentials and private files can appear in command
output sent to the model.
A private session `HOME` changes where tools look for settings but does not
prevent access by path. Both profiles block direct network access by default.

In the default `workspace-write` profile, commands and their children can
write directly to the live project, private scratch space and `/tmp`
(`/private/tmp` on macOS). This supports Python virtual environments with
pip, Homebrew Node.js, npm and Cargo, Apple Make and system Ruby.
`TMPDIR`, `TMP` and `TEMP` still point to private scratch space. Commands
that write directly to shared `/tmp` should remove their own files.

The project root's `.git` and its contents are read-only, including
spellings such as `.GIT`. Builds can create nested Git checkouts under
the project or in the session's private home.

Cognix starts each workspace command directly so it inherits the terminal's
macOS privacy grants. For a project in Documents, Desktop or Downloads,
the terminal needs access to that folder. Cognix stops the command's process
group on exit, stop, cancellation or task completion. Children that start a
separate group or session can keep running and writing to the project.
They retain the sandbox and cannot use the command's proxy or TCP relay.

Apple developer tool shims use the standalone Command Line Tools when
installed. Workspace commands require identity-based process signaling.

`read-only` permits command writes only to scratch, blocks writes to
`/tmp` and prevents child processes. Approved `apply_patch` calls can write
in either profile. Check
[the sandbox details](docs/implementation.md#verification-policy-and-isolation)
for executable lookup and process limits.

Cargo can reuse crates downloaded into `$HOME/.cargo` earlier in the session.
For offline builds in a new session, declare a project-local source such as
a vendored directory in `.cargo/config.toml` and run `cargo build --offline`.

### Install dependencies and fetch public resources on macOS

Ask Cognix to run the project's usual commands, for example
`npm ping`, `npm install`, `npm run build`, `pip download wheel` or
`git ls-remote https://github.com/owner/repo.git`. Use workspace-write
for installation and builds. In both sandbox profiles ordinary commands
get standard HTTP and HTTPS proxy variables. No project proxy configuration
or extra flags are needed. The same settings apply to build scripts and
other children. Clients perform their own TLS certificate checks with
access to public CA bundles and the macOS certificate validation service.

Cognix sets `npm_config_update_notifier=false` for sandboxed commands and
their children, including local development. This skips npm's background
update check and leaves user and project `.npmrc` files untouched. Installs
and explicit requests such as `npm ping` still use the normal network
approval process.

In auto mode, the proxy queues new destinations for review as soon as
requests arrive, even while the model is generating a response. The reviewer
handles them one at a time in arrival order. The next `wait_command` reports
decisions made between waits in `network_requests`. Manual prompts, including
`ask_user` verdicts, wait for `run_command` or `wait_command`.
Check the command and public host and port carefully. **A grant permits
arbitrary TCP traffic, including multiple requests and uploads through
CONNECT.** Any code running in the command can send data it can read.
Cognix cannot inspect encrypted paths, restrict methods or identify
services behind a shared endpoint. Redirects to another host or port
require a matching grant.

During destination approval, an ordinary command keeps running while
its connection waits for the decision. The current `run_command` or
`wait_command` call waits for that decision even past `yield_time_ms`.
`--command-timeout` does not stop the command during approval. Automatic
review uses `--model-timeout`. If review fails or times out, Cognix
refuses the connection.

A grant covers one command tree by default. Ask for session reuse only
when appropriate. For example, this tool call requests each new grant
for all sandboxed proxy commands, including local servers and tests,
until Cognix exits.

```json
{"argv":["npm","install"],"network_scope":"session"}
```

A session grant survives history compaction. Origin denials and prior
refusals take priority. A refused GET blocks tunnels to that host and port
because they could repeat the hidden path. A refused TCP destination stays
blocked for the session. If the review failed, the next request for that
destination gets a fresh review, even in the same command or a later task.
An exact GET approval never grants a tunnel.

For a TCP client that ignores proxy settings, request one fixed relay.
A client that accepts a host and port can use the loopback endpoint, for
example with a project script that reads those arguments.

```json
{"argv":["sh","-c","python3 client.py 127.0.0.1 \"$COGNIX_TCP_PORT\""],"tcp_relay":"service.example.org:9000"}
```

The host opens the approved destination on connection. TLS clients using
a relay must still verify the original server name. Clients that cannot
use a proxy or select a relay endpoint, UDP and arbitrary direct sockets
are unsupported. The public proxy excludes local and private addresses and
Ollama ports. Use `--allow-local-dev` for a command that also needs a local
listener. Omit `tcp_relay` and `network_scope` for fixed GETs, `http_get`,
the `--allow-loopback` Unix socket relay and full access.

Check the network entries in the result alongside the command's own output.
A client can handle a refusal and still exit successfully. A DNS error alone
does not establish a policy block. Some clients override proxy settings,
retry failures or use a separate trust store. Inspect any changes left by a
failed command before proposing another action. Keep secrets out of argv
and command output. See [connection checks](docs/implementation.md#outbound-command-connections).

### Request one URL

In either sandbox profile, exactly `["curl","https://host/path"]` (or the equivalent
`/usr/bin/curl` invocation) requests one brokered HTTP(S) GET. Cognix shows or
reviews the URL, host, port and protocol, including any query data sent by the
request. A configured `deny_network` entry blocks the corresponding origin
before review. A refused GET blocks retries of that URL for the session.
Other URLs, including those on the same origin, receive their own approval
checks. The broker returns redirect responses for inspection and leaves the
redirected URL unrequested.

### Download a file for an offline build

In a manual or auto `workspace-write` session, ask the agent to download the
dependency first, then build using the saved file. For example, with a
`vendor` directory already in the project, the agent can call `run_command`
with these arguments.

```json
{"argv":["curl","-o","vendor/typescript.js","https://cdn.jsdelivr.net/npm/typescript@5.6.3/lib/typescript.js"]}
```

Use this exact order, with `curl` or `/usr/bin/curl`, and omit `http_get`.
Use a new project-relative filename under existing directories with exact
spelling. Symlinks, parent traversal, `.git` and overwrites are refused.
An exact command allowlist must include this argv when configured. Full
access runs ordinary curl outside these safeguards.

Review covers the URL, output path and effective limits. Cognix streams the
file to disk, shows bytes and the total when available, and reports metadata
without returning the body. Only a complete HTTP 200 response is published.
A redirect needs a new request and approval. Check the source and verify the
saved file before using it in a build. For large transfers, raise
`--command-timeout` from the 30-second default as needed. Ctrl-C, a timeout,
low or unavailable free space, or a failed transfer triggers staging cleanup.
If cleanup fails, inspect the reported recovery path. Remove the file only
after verifying that it still belongs to the download.

### Request a bounded response from a running script

Build and test scripts that need small responses can opt in to the private broker with
`"http_get": true` alongside the command's `argv`. A running script can request
an exact URL through the Unix socket identified by `COGNIX_HTTP_SOCKET`.

```sh
/usr/bin/curl --disable --fail --unix-socket "$COGNIX_HTTP_SOCKET" \
  --request-target "$metadata_url" http://localhost/
```

Each GET has its own confirmation in manual mode or review in auto mode.
Pending confirmation ends when the parent command exits or times out.
The configured origin denials apply in both modes. The private connection
returns the upstream status, body (up to 4 MiB per request) and a validated
`Location` header when present on a redirect. A subsequent GET to that URL
requires its own policy and approval check. Project-supplied headers, uploads,
tunnels and direct network access remain blocked.

Ctrl-C cancels work and exits with code 130. Use `/exit` or EOF at the task prompt
to end the session, or `--task 'request'` for one task. Reports record patch paths
and command exit codes and output. Commands with write access may also change
files directly, outside the patch ledger. In single-task mode, any failed or
denied action makes the exit code 1, even if a later action succeeds. This
includes failures and denials from the proxy and private GET broker, even
when the parent command handles them and exits with code 0. HTTP 4xx and
5xx responses are reported as failed GETs with their HTTP status.

A `stopped` entry in `network_requests` means command cleanup ended pending
network work, such as an open TCP tunnel. It does not confirm that a request
completed and does not by itself fail the task. A transport error recorded
before cleanup still counts as a failure.

### Run an unchanged local server or HTTP test on macOS

Use `--allow-local-dev` for a trusted project. To enable it for every
session, set `allow_local_dev = true` above `[download]` in
`~/.cognix/config.toml`. The default is `false`. Both forms require
`workspace-write` with manual or auto approval and conflict with
`--allow-loopback`. An explicit `--allow-local-dev` flag takes precedence
over the saved setting, including when you pass a narrower JSON rule.

**Any program can open a TCP listener. A server that binds a wildcard
address (`0.0.0.0` or `::`) may be reachable from the LAN while the command
runs.** Some servers bind a wildcard address when you omit the host. Use
`127.0.0.1` or `::1` to keep the server local to this Mac. Other local
programs can connect, and workspace commands and their children can
exchange raw TCP data with existing local services.

In auto mode ordinary commands, including server checks,
run without a separate review for this session permission. Manual mode
still prompts for each command with local TCP access. Fixed JSON grants,
`--allow-command` restrictions and public destination approvals are unchanged.

Session local development also lets commands and their children create,
listen on and connect to Unix domain sockets in the project and the
session's private scratch directory (`$TMPDIR`). This lets `tsx` create its
IPC socket at startup and gives commands access to existing project sockets.
Commands can use sockets in nested `.git` directories. The sandbox blocks
binding and connecting inside the project root's `.git` and blocks sockets
outside the project and scratch except for Cognix's own communication
channels. Fixed JSON rules do not grant this access.

Run a test suite and then check a foreground server in the
same session. Neither command nor port needs to be declared in advance.

```sh
cognix --allow-local-dev \
  --task 'Run npm test, then npm start. Check / for Orbit, report the HTTP endpoint and stop the server.'
```

Programs can start several servers at once, close them and reuse ports.
While the command runs, this also works for Node children started
with `detached: true` and Python children started with `start_new_session=True`.
Stop these children in your script because they are outside the command's
process group. Keep servers for `local_http` in that group so Cognix can
verify the connection.

Bind to `127.0.0.1` or `::1` with a fixed port or port zero. Read the
OS-assigned port from `server.address().port` in Node or
`sock.getsockname()[1]` in Python. For instance, an existing Node HTTP test
can use the following pattern.

```js
import http from 'node:http';
import { once } from 'node:events';
import assert from 'node:assert/strict';

const server = http.createServer((req, res) => res.end('Orbit')).listen(0, '127.0.0.1');
await once(server, 'listening');
try {
    const response = await fetch(`http://127.0.0.1:${server.address().port}/`);
    assert.equal(response.status, 200);
} finally {
    server.close();
}
```

Cognix can make two `run_command` calls for the example task.

```json
{"argv":["npm","test"]}
```

```json
{"argv":["npm","start"],"local_http":{"path":"/","expect":"Orbit"}}
```

Tests run to completion. With `local_http`, Cognix connects over loopback
to the first TCP listener it finds on a loopback or wildcard address in
the command's process group. It verifies ownership of the connection,
sends one GET and stops the group. If your command starts several servers,
run the one you want to check separately. The report includes the actual URL in
`http_endpoint`, status, body match, exit code and cleanup result.
Success requires HTTP 200, the expected text in the body, a clean exit or
a shutdown signal sent by Cognix, and verified cleanup. Keep secrets out
of the path and expected text, which appear in approval and reports.
For a foreground server check, the command deadline covers startup,
approvals and verification.

The [outbound proxy](#install-dependencies-and-fetch-public-resources-on-macos),
`network_scope` and optional `tcp_relay` still apply to public destinations.
Check `network_requests` separately. A server can handle a refusal and
still return the expected page. Fixed GETs and commands with `http_get`
use their own broker without direct local access.

Raw TCP cannot filter HTTP requests. Ports used by `deny_network` origins,
previously refused GETs, the configured Ollama service and port 11434 are
excluded. For a narrower grant, the existing JSON form still restricts
access to one exact command and port. For example, the following rule
allows only a listener and a host check on IPv4, without local clients.

```sh
cognix --allow-local-dev '{"argv":["npm","start"],"port":43131,"mode":"serve","path":"/","expect":"Orbit"}' \
  --task 'Run npm start once and report the HTTP check and shutdown.'
```

A fixed `{"argv":["npm","test"],"port":3000,"mode":"test"}` rule allows
clients and listeners only on port 3000. Alternatively use the
[port-scoped relay](#test-a-loopback-server-on-macos) for projects that
support Unix sockets. Choose one of the two flags.

Only fixed JSON rules use Python and Node startup hooks to enforce
loopback-only listening on the selected port. Use the bare
`--allow-local-dev` flag for native TCP listeners in any language.
UDP and persistent servers are unsupported. Use Node with environment
proxy support for public requests from the default agents and `fetch`
(tested with Node 26). See the [implementation limits](docs/implementation.md#direct-local-tcp).

### Test a loopback server on macOS

Loopback access is off by default. For one exact `workspace-write` command,
use `--allow-loopback` with a JSON object containing literal `argv`, the address
`127.0.0.1`, an integer TCP port from 1 to 65535 and one operation. The flag
takes one rule per session. Each matching invocation still needs manual or
automatic approval. Neither `--allow-command` nor a model request enables it.

| Operation | What the command and its children can do |
| --- | --- |
| `listen` | Serve local TCP clients by listening on the Unix socket path in `COGNIX_LOOPBACK_LISTEN`. Other programs on the Mac can reach the TCP port. |
| `connect` | Exchange bytes with the service on that exact TCP endpoint through the Unix socket in `COGNIX_LOOPBACK_CONNECT`. Choose a service you trust. |
| `both` | Use both sockets for a server and test client. Cognix reserves the port before launch and rejects an occupied port. |

Cognix relays traffic over real IPv4 TCP. Direct IP sockets stay blocked, so
adapt the test runner to use the supplied paths. For example, save this as
`http-test.mjs` in a project using Homebrew Node.js.

```js
import http from 'node:http';
import assert from 'node:assert/strict';
import { once } from 'node:events';

assert.ok(process.env.COGNIX_LOOPBACK_LISTEN);
assert.ok(process.env.COGNIX_LOOPBACK_CONNECT);
const server = http.createServer((req, res) => res.end('hello'));
server.listen(process.env.COGNIX_LOOPBACK_LISTEN);
await once(server, 'listening');
try {
  const req = http.get({ socketPath: process.env.COGNIX_LOOPBACK_CONNECT, agent: false });
  const [res] = await once(req, 'response');
  let body = '';
  for await (const chunk of res) body += chunk;
  assert.equal(res.statusCode, 200);
  assert.equal(body, 'hello');
  console.log('HTTP OK');
} finally {
  server.close();
}
```

From that project, select an available port and run the following command.

```sh
cognix --sandbox-mode workspace-write --approval-mode manual \
  --allow-loopback '{"argv":["node","http-test.mjs"],"address":"127.0.0.1","port":3000,"operation":"both"}' \
  --task 'Run the configured loopback test once and report its output.'
```

Check the argv, endpoint and operation before approving. Look for `HTTP OK`
and exit code 0 in the recorded command result. The relay permits raw TCP
for the command lifetime. It cannot be combined with the GET broker.
Loopback origin denials for the same port, the default Ollama port and the
configured Ollama port take precedence. See the
[relay boundaries](docs/implementation.md#loopback-relay) for details.

### Search the web and read documentation

Configure either search service or both. Without a key, Cognix hides
`web_search`. Local coding and separately approved GET requests for known
documentation URLs still work.

For ordinary searches, omit `provider`. Cognix uses **Exa Lite first** when
both keys are configured. With one key, it uses that provider. Lite offers
low latency and a lower price for finding documentation in the search index.
If Exa fails or returns no usable URLs, Cognix can try Brave once with the
same query after a separate approval. A refusal, cancellation or network
policy block stops the search. Each request has its own command timeout.

To select a source, ask the agent to search with `provider: "exa"` or
`provider: "brave"`. This uses only that service. To cross-check sources or
broaden research, ask for `provider: "both"`. This requires both keys and
requests Exa and Brave in sequence, even if Exa returns useful results.
Each result names its provider. Cognix interleaves the two lists, removes
duplicate URLs and returns up to ten results in total. The serialized results
share one `--output-limit` budget across providers, including JSON escaping.

Create an [Exa API key](https://dashboard.exa.ai/). The
[Exa Starter plan](https://exa.ai/pricing/) includes $10 in monthly credits
without a payment method, about 2,500 Lite searches at $4 per 1,000.

To enable Brave, create a [Brave Search API account](https://api-dashboard.search.brave.com/),
register a card, activate the prepaid Search plan, then create and copy a key
under [API Keys](https://api-dashboard.search.brave.com/documentation/guides/authentication).
The [Search plan](https://api-dashboard.search.brave.com/app/plans?tab=normal)
lists $5 in monthly credits, about 1,000 requests at $5 per 1,000. Pricing can
change. To use only included credits, leave the prepay balance at $0 and
disable auto-reload. Check [Brave's billing guidance](https://api-dashboard.search.brave.com/documentation/resources/help-feedback)
and manage spending in your dashboard. Cognix does not enforce a quota.

Add one or both top-level settings to `~/.cognix/config.toml` and restrict
the file to your account. With a saved key, Cognix refuses to start if the
config file resolves inside the project. Use a narrower `--root` or remove
the saved key and use the environment override. Sandboxed commands cannot
read the config even through symlinks. If the file has multiple hard links,
Cognix refuses to launch sandboxed commands. Use a single ordinary file.

```toml
exa_api_key = "replace-with-your-exa-key"
brave_api_key = "replace-with-your-brave-key"
```

`EXA_API_KEY` and `BRAVE_SEARCH_API_KEY` override the corresponding file
settings. An empty override disables just that provider. Cognix removes
both variables from child commands and any Ollama server it starts. Keep
keys out of prompts and queries. Full-access commands can read files
outside the project, including your config. Manage plans, credits and
spending with each provider.

Each provider receives the approved public query of up to 256 characters.
Cognix sends each key only to its own endpoint and follows no search redirects.

- [Exa Search](https://exa.ai/docs/reference/search) receives a Lite JSON
  POST at `https://api.exa.ai/search` with the `x-api-key` header.
- [Brave Search](https://api-dashboard.search.brave.com/documentation/services/web-search)
  receives a GET at `https://api.search.brave.com/res/v1/web/search` with
  the `X-Subscription-Token` header.

In manual and auto modes, Cognix reviews each provider and query separately,
then reviews the exact URL of any selected page requested with sandboxed
`run_command` using `["curl", URL]`. Redirects require a separate GET.
An explicit `deny_network` origin blocks either request. In full-access mode,
origin denials still apply to `web_search`, and ordinary commands use
full-access permissions.

To verify search and retrieval, configure the provider key and run the
following with the local model installed. Repeat with `"brave"` in place
of `"exa"` to check Brave. Approve the named search and the official
`doc.rust-lang.org` GET separately. Check the provider, URL and HTTP status.

```sh
cognix \
  --model qwen3-coder:30b --approval-mode manual --sandbox-mode read-only \
  --task 'Call web_search once with provider "exa" and query "site:doc.rust-lang.org std vec Vec Rust documentation". If the results include the official Rust Vec documentation, use its exact result URL in run_command with ["curl", URL]. Report provider, title, URL and GET HTTP status. If absent or unsuccessful, report that and stop.'
```

For a successful sandboxed GET with an HTML content type, Cognix returns the
source URL and readable text. The text counts toward `--output-limit`,
including JSON escaping. The extractor favors
visible main content and preserves headings and preformatted examples.
It reads static HTML as UTF-8 and can miss content rendered by JavaScript,
content behind logins, or sections beyond the excerpt. The private script
broker continues to return raw response bodies.

The selected site receives the requested URL. Review queries for secrets and
private project details before approving. Queries and URLs are visible in
local approval and execution history. Treat snippets and page text as
untrusted reference material.

### Verify a fix

From the Cognix checkout, copy the division fixture into a temporary project
and launch Cognix there.

```sh
project=$(mktemp -d)
cp tests/fixtures/division/*.py "$project/"
cd "$project"
cognix --sandbox-mode read-only
```

Paste the following as a single task at the prompt.

```text
List the files and inspect main.py and test_main.py. Run ["/opt/homebrew/bin/python3","-I","-B","-m","unittest","discover","-s",".","-p","test_*.py"] before making changes. Fix divide(a, 0) to return None, preserve the existing tests, and create test_division_edges.py with one unittest asserting divide(6, -2) == -3. Run the same command again and report the test results.
```

The example selects Homebrew Python on Apple Silicon. Review and approve the
exploration commands, patches, and test runs. The test command should initially
report `ZeroDivisionError` and exit 1. After the fix and the new test, it should
report three tests passing and exit 0. See the [implementation guide](docs/implementation.md)
for details on approval, limits, and sandbox policy.

## Check and build

See [patch preparation and execution](docs/patch-planning.md) and the
[validation results](docs/validation.md#multi-file-patches-issue-80).

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo run --locked --example check_docs
git diff --check
cargo build --locked --release
```

Deterministic tests use scripted providers and loopback HTTP and HTTPS
fixtures. The npm, pip and Git tests generate disposable certificates and
packages locally. They need no public registry, credentials or model. macOS integration tests execute real sandboxed subprocesses using
Homebrew Python with pip, Cargo, Node.js, npm and OpenSSL, Apple Command Line Tools
and system executables. They cover SIGINT in the CLI, model waits, committed
patches, and running commands. Tests
for macOS execution are compiled only on macOS; their absence on another host is
not evidence of isolation. See the validation record for coverage and timings.
No CI or deployment workflow is established.

The large-project regression creates and removes 100,001 entries. Run it
separately on macOS with
`cargo test --locked --test root_changes command_runs_in_large_project -- --ignored`.

Real-model trials run separately:

```sh
cargo run --locked --example evaluate_ollama -- --model qwen3-coder:30b \
  --python /opt/homebrew/bin/python3 --runs 3 --output /tmp/cognix-trials.json
cargo run --locked --example evaluate_ollama -- --model qwen3.8:27b \
  --python /opt/homebrew/bin/python3 --runs 3 --output /tmp/cognix-target-trials.json
```

This fixture-only evaluator uses disposable projects and records every decision.
It approves exact fixture exploration and test commands. Each approved patch
can update `main.py`, add `test_division_edges.py`, or do both.
To evaluate the reviewer alone on
prepared actions without executing them, run the local review trial:

```sh
cargo test --locked evaluate_local_reviewer -- --ignored --nocapture
```

- [Development flow](docs/development-flow.md)
- [Review and merge guidelines](docs/review-guidelines.md)
- [UI/UX and layout principles](docs/ui-ux-principles.md)
- [Test and CI performance principles](docs/testing-ci-principles.md)
- [Agent guidance](AGENTS.md)
