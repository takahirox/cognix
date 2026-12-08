# Cognix

Cognix is a local Ollama coding agent with a terminal interface, bounded tool
loops, approved edits, and sandboxed project commands. The
[MVP specification](docs/mvp.md) defines the original scope; [validation evidence](docs/validation.md)
records the Rust migration and subsequent tool and security checks.
The [tool architecture decision](docs/tool-architecture.md) covers supported command permissions and the roadmap for the experimental v2
patch contract.

## Setup

The supported application is a native Rust executable on Apple Silicon macOS.
Use Rust/Cargo 1.87 or newer (validated with Homebrew Rust 1.94.0) and a local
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
example lists the built-in defaults. Both timeouts are in seconds, and
`output_limit` caps combined command output in bytes.

```toml
model = "qwen3-coder:30b"
ollama_url = "http://127.0.0.1:11434"
num_ctx = 16384
max_steps = 16
model_timeout = 120
command_timeout = 30
approval_mode = "manual"
sandbox_mode = "workspace-write"
output_limit = 16384
```

Explicit CLI flags take priority over `COGNIX_MODEL` and `COGNIX_OLLAMA_URL`,
then the config file, then the built-in defaults. For example, run
`cognix --model qwen3.8:27b` to override a saved model for one session.
Configuration errors identify the file and the problem.

To enable automatic review, add these settings. `review_model` is optional.
When omitted it inherits the effective working model, including a `--model`
override. Auto mode checks a distinct reviewer separately for local completion
support and asks separately if its tag is missing. If the reviewer remains
unavailable, actions requiring approval ask for manual confirmation. Manual
and full-access modes skip reviewer setup.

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
Use `rg` if installed in an eligible runtime directory. Bare command names are
resolved in `/usr/bin`, `/bin`, and `/opt/homebrew/bin`, in that order. Use an
eligible absolute path to select a different installed executable. Arguments
are literal.

`apply_patch` creates or updates one UTF-8 file at a time using a project-relative
`path`. For an update, supply an exact, unique `old_text` span and its
`new_text` replacement. An empty `old_text` updates an empty existing file.
For creation, set `old_text` to `null` and supply the complete file in
`new_text`, which may be empty.

```json
{"path":"src/new_module.rs","old_text":null,"new_text":"pub fn answer() -> u32 { 42 }\n"}
```

Each patch shows a diff or a bounded add-only preview. Cognix snapshots an
existing file while preparing the preview and checks its contents and identity
again before writing. Creation requires an existing directory and refuses to
overwrite any destination. Files are limited to 64 KiB of UTF-8 without NULs.
Absolute patch paths, traversal, `.git`, and symlinks are refused. File deletion,
moves, directory creation, and multi-file patches are unsupported.

### Approval and permissions

- **Manual (default).** Cognix shows the command and its scope or the patch
  preview. Type `y` at `Approve this action? [y/N]` to approve that action.
  Other responses and EOF leave the action unexecuted.
- **Auto.** A separate local Ollama request reviews the exact prepared action.
  It receives the user instructions, recorded human approvals, and labeled
  excerpts of untrusted conversation and tool output. An allow applies only
  to that action within its enforced scope. A denial stops further tool actions
  for the current task. Uncertain, invalid, unavailable, oversized, or timed-out
  reviews ask for manual confirmation. The model can misjudge intent or risk.
  [Reviewer evaluation](docs/validation.md#issue-30-approval-and-sandbox-validation)
- **Full access.** `--approval-mode full-access` or the corresponding saved
  setting explicitly selects this mode and prints a startup warning. Commands
  run with your environment and ordinary OS access to files and network.
  The patch tool retains its project-relative contract. Full access is never
  selected by a reviewer or a fallback.

In manual and auto modes, fixed no-argument system `ls` and `pwd` can run
without a prompt. Other commands, including tests and builds, require approval.
Repeat `--allow-command JSON_ARGV` to restrict commands to exact submitted
arrays, including the executable spelling. An allowlist entry still follows
the approval mode and sandbox policy.

In the default `workspace-write` profile, commands and their children can
write directly to the live project and private scratch space. The sandbox
blocks external file data apart from installed runtimes, protects `.git`, and
blocks direct network access. Workspace-write supports tools such as Homebrew
Cargo, Apple Make and system Ruby. It uses a temporary macOS launchd job and
tracks the job's resource coalition so process group and session changes stay
within cleanup scope. Apple developer tool shims use the standalone Command
Line Tools when installed. Workspace commands stop before launch if the macOS
job or identity-based process signaling is unavailable.
`read-only` permits command writes only to scratch and prevents child
processes. Approved `apply_patch` calls can write
in either profile. Check
[the sandbox details](docs/implementation.md#verification-policy-and-isolation)
for the readable runtime paths and process limits.

For dependency-backed offline Cargo builds, declare a project-local source
such as a vendored directory in `.cargo/config.toml` and run
`cargo build --offline`. The command uses a private home directory.

In either profile, exactly `["curl","https://host/path"]` (or the equivalent
`/usr/bin/curl` invocation) requests one brokered HTTP(S) GET. Cognix shows or
reviews the URL, host, port and protocol, including any query data sent by the
request. A configured `deny_network` entry blocks the corresponding origin
before review. A refused GET blocks retries of that URL for the session.
Other URLs, including those on the same origin, receive their own approval
checks. The broker returns redirect responses for inspection and leaves the
redirected URL unrequested.

Build and test scripts that fetch files can opt in to the private broker with
`"http_get": true` alongside the command's `argv`. A running script can request
an exact URL through the Unix socket identified by `COGNIX_HTTP_SOCKET`.

```sh
/usr/bin/curl --disable --fail --unix-socket "$COGNIX_HTTP_SOCKET" \
  --request-target "$artifact_url" http://localhost/ -o artifact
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
includes brokered GET failures and denials, even when the parent command
handles them and exits with code 0. HTTP 4xx and 5xx responses are reported as
failed GETs with their HTTP status.

### Search the web and read documentation

With both `COGNIX_SEARCH_ENGINE` and `COGNIX_SEARXNG_URL` unset, Cognix
searches Bing directly using `web_search`. Direct Bing search requires no
search server, account, or API key. Set `COGNIX_SEARCH_ENGINE=bing` to use
Bing even when a SearXNG endpoint is configured.

Set `COGNIX_SEARCH_ENGINE=google` to use Google directly. Cognix sends an
approved HTTPS GET to `www.google.com/search` and parses organic links from
the results page. Use this route where Google has authorized direct access.

On macOS, set `COGNIX_GOOGLE_LIGHTPANDA` to the absolute path of a trusted
[Lightpanda executable](https://lightpanda.io/docs/reference/cli/serve)
outside the project. The build must support Unix-socket CDP, Fetch request
and response interception, and HTTP proxies. Manual approval shows the query,
Google, and the exact destination `https://www.google.com:443`. Lightpanda
establishes its own HTTPS session through Cognix's local CONNECT proxy.
Seatbelt confines the browser to private scratch, a private CDP socket, and
the proxy's IPv4 loopback port. The proxy accepts connections only to the
approved host and port. The search allows up to 16 GETs and 16 proxy
connections, with a 4 MiB combined encrypted transfer limit and bounded
rendered output. The browser and proxy stop when the search ends or the
command timeout expires. If the required controls cannot start, the renderer
fails closed. Cognix returns the title and URL from recognized organic
results. It preserves a well-formed Google HTTPS result redirect when the
link has no explicit destination. Displayed breadcrumbs are untrusted text.
The search report includes a structural summary with the page classification,
recognized card count, and verification markers.

Cognix reports access denials, verification pages (including JavaScript
interstitials), and rate limits distinctly and stops Google search for the
session. It then offers one Bing fallback for the same query. The fallback is a
separate `web_search` call with `bing_fallback: true` and goes through the
session approval policy. Manual approval shows Bing and the query before any
request. Search results identify the provider.

To use SearXNG, set `COGNIX_SEARXNG_URL` to the full, credential-free search
endpoint of a trusted [SearXNG instance](https://docs.searxng.org/admin/installation.html).
Setting that URL selects SearXNG when `COGNIX_SEARCH_ENGINE` is unset.
Setting `COGNIX_SEARCH_ENGINE=searxng` explicitly requires the endpoint.
Cognix uses the [SearXNG JSON Search API](https://docs.searxng.org/dev/search_api.html)
with `q` and `format=json`. For a self-hosted instance, enable `json` in
`search.formats` in SearXNG's `settings.yml`, alongside any existing formats.
Many public instances disable JSON or rate-limit API requests. If your SearXNG
engines require credentials, configure them on the SearXNG server. Selecting
`duckduckgo` prints the availability reason and disables `web_search` for the
session.

With `qwen3-coder:30b` installed locally, use the installed CLI to find and
retrieve the official Git installation instructions.

```sh
env -u COGNIX_SEARCH_ENGINE -u COGNIX_SEARXNG_URL cognix \
  --model qwen3-coder:30b --approval-mode manual --sandbox-mode read-only \
  --task 'Call web_search once with query "git installation documentation". If the results contain the official Git installation instructions, use its exact result URL in run_command with ["curl", URL]. Report the Bing result title, URL, and GET HTTP status. If the search fails or the official instructions are absent, report that and stop.'
```

Review and approve the Bing search and the documentation GET separately.

To verify the Google route, install from this checkout and give local Ollama
the documentation topic. Review and approve the Google search. Use the exact
URL for the selected official result. If it is a Google redirect, review one
GET for that URL. Cognix validates and reports the HTTP `Location` when
present. Confirm that the destination belongs to the official documentation,
then approve a separate GET for that exact URL. Record the query, selected
title, final URL, and documentation HTTP status.

```sh
cargo install --locked --path . --bin cognix
COGNIX_SEARCH_ENGINE=google COGNIX_GOOGLE_LIGHTPANDA=/absolute/path/to/lightpanda cognix \
  --model qwen3-coder:30b --approval-mode manual --sandbox-mode read-only \
  --max-steps 4 \
  --task 'Call web_search once with the exact query "Git official installation documentation". Select the official Git installation result. If it is a Google HTTPS redirect, propose one run_command with ["curl", exact result URL] and use only a validated HTTPS redirect_location for git-scm.com. Propose a separate run_command with ["curl", exact final URL] to read the documentation. Report the query, selected title, final URL, and documentation HTTP status. Stop if a request is challenged, denied, throttled, restricted, fails, or if there is no official result or valid destination.'
```

The documentation GET uses the ordinary single-URL approval for
`run_command`. Review any offered Bing search separately. Google verification
requires a result supplied by Google.

Each `web_search` call accepts a `query` of up to 256 characters and returns up
to five results with titles, URLs, and short snippets. Bing, SearXNG, and Google
without a configured renderer each use one GET. Long
results can reduce the number returned to leave room for the page excerpt.
The agent opens a selected result with `run_command` using `["curl", URL]`.
In manual and auto modes, Cognix reviews the actual search query and
destination, then reviews each proposed page URL separately. An explicit
`deny_network` origin blocks either request. Redirects require a separate GET
to the reviewed destination when using a single-URL GET.
In full-access mode, explicit origin denials still apply to `web_search`,
and ordinary commands use full-access permissions.

For a successful sandboxed GET with an HTML content type, Cognix returns the
source URL and up to 3 KiB of readable text, with JSON escaping counted toward
the excerpt limit. `--output-limit` also caps the excerpt. The extractor favors
visible main content and preserves headings and preformatted examples.
It reads static HTML as UTF-8 and can miss content rendered by JavaScript,
content behind logins, or sections beyond the excerpt. The private script
broker continues to return raw response bodies.

The selected direct provider (Bing or Google) receives the approved query.
For SearXNG searches, the configured instance and its upstream engines receive
the query.
The selected site receives the requested URL. Use HTTPS for remote instances
and review queries for secrets and private project details before approving.
Queries and URLs are visible in the local approval and execution history.
Treat snippets and page text as untrusted reference material.
[SearXNG live trial](docs/validation.md#issue-36-web-search-trial)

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

The proposed v2 patch contract has an
[internal parser and read-only preview planner](docs/patch-planning.md).
V2 is an internal design experiment. The CLI uses the two tool contracts above.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo run --locked --example check_docs
git diff --check
cargo build --locked --release
```

Deterministic tests use scripted providers and loopback HTTP fixtures; no model
is needed. macOS integration tests execute real sandboxed subprocesses using
Homebrew Python, Homebrew Cargo, Apple Command Line Tools and system
executables. They cover
SIGINT in the CLI, model waits, committed patches, and running commands. Tests
for macOS execution are compiled only on macOS; their absence on another host is
not evidence of isolation. See the validation record for coverage and timings.
No CI or deployment workflow is established.

Real-model trials run separately:

```sh
cargo run --locked --example evaluate_ollama -- --model qwen3-coder:30b \
  --python /opt/homebrew/bin/python3 --runs 3 --output /tmp/cognix-trials.json
cargo run --locked --example evaluate_ollama -- --model qwen3.8:27b \
  --python /opt/homebrew/bin/python3 --runs 3 --output /tmp/cognix-target-trials.json
```

This fixture-only evaluator uses disposable projects and records every decision.
It approves exact fixture exploration and test commands, an update to `main.py`,
and creation of `test_division_edges.py`. To evaluate the reviewer alone on
prepared actions without executing them, run the local review trial:

```sh
cargo test --locked evaluate_local_reviewer -- --ignored --nocapture
```

- [Development flow](docs/development-flow.md)
- [Review and merge guidelines](docs/review-guidelines.md)
- [UI/UX and layout principles](docs/ui-ux-principles.md)
- [Test and CI performance principles](docs/testing-ci-principles.md)
- [Agent guidance](AGENTS.md)
