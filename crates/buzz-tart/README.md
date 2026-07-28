# `buzz-tart` archived research spike

> **Status (2026-07-28):** shelved research, not a supported Buzz execution
> mode. The API-key path passed a live end-to-end test. The guarded host Codex
> path did not complete its live acceptance test, and the guarded Claude path
> was not attempted end to end. `PlanReadiness::ResearchOnly` deliberately
> prevents a host-CLI launch plan from being mistaken for validated support.

The code is retained because the architecture remains promising and the spike
resolved most of the unknowns at the protocol boundary. It is not wired into
Buzz Desktop, does not provision or own VMs, and should not be presented to
users without completing the acceptance work below.

This spike makes Goose the writable agent loop inside a macOS Tart VM while
keeping `buzz-acp` on the host. The host harness launches `buzz-tart run` as its
ACP agent command; `buzz-tart` enters the guest with `tart exec -i` and replaces
itself with `goose acp --with-builtin developer`.

```text
Buzz relay ── buzz-acp (host identity/lifecycle)
                    │ ACP over tart exec stdio
                    ▼
             Goose outer loop (Tart)
             workspace + write tools
                    │ inference only
                    ▼
          provider API OR guarded host CLI
```

There is no host project bind mount. The checkout lives in the guest. A
host-built macOS arm64 Goose binary can either be present in the image or be
copied just in time over `tart exec -i`.

## Outside configuration

API-key mode names a host environment variable, not its value:

```yaml
inference:
  type: api_key
  provider: open_ai       # or anthropic
  model: gpt-5.4
  credential_from_env: OPENAI_API_KEY
```

The launcher sends the key as a single stdin prelude before proxying normal ACP
stdin. Inside the guest it becomes the provider's fixed variable
(`OPENAI_API_KEY` or `ANTHROPIC_API_KEY`). It never appears in YAML, the process
argument list, or a generated plan.

Host-CLI mode names an already-authenticated adapter on macOS:

```yaml
inference:
  type: host_cli
  runtime: codex          # or claude
  adapter_command: codex-acp
  host_gateway: 192.168.64.1
```

For Claude, the corresponding block is:

```yaml
inference:
  type: host_cli
  runtime: claude
  adapter_command: claude-agent-acp
  host_gateway: 192.168.64.1
```

No provider key or CLI login state enters Tart. A guest proxy named `codex-acp`
or `claude-agent-acp` connects back to a per-session authenticated host broker.
The real adapter runs in a newly-created empty host scratch directory.

## Current state

API-key mode is implemented:

```bash
cargo run -p buzz-tart -- plan \
  --config crates/buzz-tart/examples/api-key.yaml

OPENAI_API_KEY=... cargo run -p buzz-tart -- run \
  --config crates/buzz-tart/examples/api-key.yaml
```

The VM must already be running and contain the guest workspace. Replace the
example's Goose source with the output of `command -v goose` before running it.

The complete path was exercised on 2026-07-28 with Tart 2.32.1 and the Tahoe
base at
`sha256:a8e1c8305758643f513fdccdd829c2243687c60791083dea42f73f0b7aeb435c`:

- the host `buzz-acp models` client crossed `buzz-tart` and `tart exec`, and
  negotiated Goose 1.44.0 plus its Anthropic model inventory;
- an actual ACP prompt completed with `stopReason: end_turn` and Goose's guest
  write tool created a proof file in the guest workspace; and
- the host checkout had no corresponding file and was never mounted.

The test also exposed a lifecycle issue: ending the host wrapper can leave its
Goose process alive in the running guest. The product path must therefore give
Buzz ownership of one VM lease per managed agent, stop that VM when the agent
ends, and reap stale leases after a Desktop crash. A guest-side lease watchdog
can later allow safe process-only reuse. Attaching to a user-managed long-lived
VM remains developer-only until one of those mechanisms exists.

Host-CLI mode has an experimental implementation. It is deliberately reported
as `research_only`; `buzz-tart run` exists for a future investigator, not as a
supported launch path. The implementation does more than blindly forward TCP:

1. Authenticate a single guest proxy with an ephemeral token.
2. Rewrite `session/new.cwd` to the empty host scratch directory. Guest paths
   are neither meaningful nor allowed to expose a host checkout.
3. Clamp every mode change: Codex stays in its read-only sandbox and Claude
   stays in plan mode.
4. Inject Goose's system/tool instructions into the planner prompt. Goose's ACP
   provider currently ignores its `system` and `tools` arguments, even though
   toolshim can already turn textual JSON calls back into outer Goose tool calls.
5. JIT-copy the small guest proxy and expose it on `PATH` under the adapter name
   Goose expects.

That final item is the important separation: native ACP tool calls from Codex
or Claude are externally dispatched and must never touch the host project. Only
textual tool intents interpreted by Goose may reach the guest's outer tools.

Both host adapters were probed independently from an empty host scratch
directory on 2026-07-28: `codex-acp` 1.1.7 and `claude-agent-acp` 0.63.0
initialized successfully and returned their model inventories using the
existing host logins. This established that adapter installation and host
authentication are not the main unknowns.

The combined guarded Codex run did **not** pass. After fixing two prototype
lifecycle bugs (an inherited nonblocking socket and a guest-proxy stdin join),
guest Goose exited before launching its provider proxy. The runner then
cancelled the still-unconnected bridge and reported:

```text
host bridge cancelled before the guest proxy connected
```

No guest proof write was produced by this path. Claude was not run through the
combined bridge. The code therefore demonstrates the intended boundary and
unit-level frame policy, but not a functioning host-CLI turn.

### Exact restart point

1. Add structured, redacted diagnostics around guest Goose startup, provider
   discovery, wrapper execution, bridge accept/authentication, and child exit
   status. Preserve the guest Goose error when it exits before connecting.
2. Reproduce the Codex failure with a fresh Goose state root and verify that
   `SearchPaths` resolves the JIT-installed `codex-acp` wrapper from the
   restricted guest `PATH`.
3. Add an integration test using a stub ACP adapter and the real guest proxy.
   Cover initialize, `session/new` rewrite, prompt injection, mode escalation,
   permission cancellation, clean EOF, and adapter failure before connect.
4. Pass a real Codex turn: Codex emits one textual JSON write intent, Goose
   executes it in Tart, the guest file has exact contents, and no host file is
   created. Repeat for Claude in plan mode.
5. Add an OS-level host process sandbox/read allowlist. Read-only/plan modes and
   an empty cwd prevent writes in the intended flow, but do not yet prove that
   a compromised planner cannot read an absolute host path.
6. Give Buzz a per-agent VM lease with stop-on-wrapper-exit and crash reaping;
   then test cancellation and forced termination without orphan processes.
7. Only after those checks, wire the typed execution environment into Desktop
   and build the one-install runtime/image manager described below.

## Buzz integration after the bridge

The first integration can remain environment-driven, leaving `buzz-acp`, its
Nostr identity, and relay lifecycle unchanged:

```bash
export BUZZ_ACP_AGENT_COMMAND=/absolute/path/to/buzz-tart
export BUZZ_ACP_AGENT_ARGS=run,--config,/absolute/path/to/tart-agent.yaml
```

`BUZZ_ACP_AGENT_ARGS` is comma-separated. Once validated, add a typed execution
field to the desktop managed-agent record (`host` versus `tart`) instead of
encoding this as ad-hoc environment variables.

## Productization plan: one Buzz install

The desired consumer experience is:

1. Install Buzz Desktop only.
2. Choose **Isolated local agent**.
3. Buzz checks Apple Silicon, macOS version, and available disk space.
4. Buzz downloads and prepares the optional runtime with visible progress.
5. The user chooses API-key inference or an already-authenticated host Codex or
   Claude CLI. They never configure Tart, Goose, ACP, or VM networking.

Do not put the VM image in the DMG. The current Tahoe base is roughly 27 GB
compressed. Treat it like an optional model/runtime download and share one
immutable local base between agents. Per-agent or per-workspace VMs can be
copy-on-write clones, so only their changes consume additional space.

### Payload layers

- **Buzz app bundle:** add the Apple Silicon `buzz-tart` sidecar and a compact
  versioned guest payload containing Goose, the host-ACP proxy, and the Buzz
  CLI. The existing Tauri sidecar release path can build and sign these.
- **Tart runtime:** prefer a Buzz-managed, version-pinned copy of the upstream
  signed [`tart.app`](https://github.com/openai/tart), downloaded on first use
  into Buzz application support and verified by checksum plus code-signing
  identity. Bundling or redistributing Tart must first pass license and
  notarization review. Tart is currently
  [FSL-1.1-ALv2](https://github.com/openai/tart/blob/main/LICENSE), permits
  redistribution for non-competing uses subject to its terms, and requires
  retaining the license notice. Its Swift
  [package](https://github.com/openai/tart/blob/main/Package.swift) exposes an
  executable rather than a supported library API, so a process boundary is
  less brittle than embedding or forking Tart internals.
- **Base VM:** initially clone the upstream macOS base pinned by OCI digest,
  rather than publishing a Block-derived macOS image. This reduces image
  maintenance and avoids taking on macOS-image redistribution until legal has
  reviewed it.
- **Workspace:** clone from git inside the guest. For local-only or dirty work,
  stream a tar snapshot into the VM; never mount the host checkout.
- **Credentials:** keep API keys in the host keychain and inject them into one
  guest process over stdin. Host CLI login state stays on the host behind the
  guarded ACP broker.

### Desktop runtime manager

Add a macOS/Apple-Silicon-only runtime manager responsible for:

- capability, disk-space, runtime-version, image, and guest-agent checks;
- resumable install progress, cancellation, retry, and actionable errors;
- unprivileged shared-NAT lifecycle using
  `tart run --no-graphics --no-audio --no-clipboard` by default;
- an optional Softnet mode whose one-time privileged helper setup is explicit,
  rather than surprising the user with a password prompt during first boot;
- JIT guest payload installation and version negotiation;
- copy-on-write VM creation, per-agent leases, idle shutdown, crash reaping,
  update, repair, and removal;
- displaying actual and reclaimable disk use before deleting anything; and
- preserving `buzz-acp` on the host as the identity and relay boundary.

Model execution location separately from the agent/provider configuration that
already exists in Desktop. For example, `ExecutionEnvironment::Host` and
`ExecutionEnvironment::Tart { image, workspace }` should sit alongside (not be
folded into) the existing local/provider backend. Authentication then remains
an independent choice: a host API key, host Codex/Claude session, or eventually
a Buzz-managed inference service can all target the same isolated runtime.

### One vertical feature

Host CLI inference is part of the initial architecture and acceptance criteria,
not a later dependent phase. Most Buzz users are likely to arrive with an
authenticated Codex or Claude installation, so a design that only works for API
keys is incomplete.

Use one typed inference boundary from the outset with two implementations:

- **Direct API:** the existing one-shot credential injection into guest Goose.
- **Host CLI:** a guest proxy, authenticated host broker, Codex read-only or
  Claude plan-mode clamp, empty-scratch cwd rewrite, and textual guest-tool
  contract. The bridge rejects mode escalation, additional directories, MCP
  attachment, and write permission grants.

The feature should land as one coherent vertical change rather than dependent
PRs. It is complete when a Buzz-only installation can:

1. download and verify the Tart runtime and pinned base image;
2. create and manage a copy-on-write per-agent VM lease;
3. run a real API-key turn and real host Codex and Claude turns end to end;
4. prove that writes occur only through Goose tools in the guest workspace;
5. recover from cancellation, Desktop crashes, and orphaned VM leases; and
6. expose progress, errors, storage controls, and removal in Desktop.

The implementation may remain behind one feature flag while it is being built,
but the merged feature should not rely on a chain of confusing dependent
changes. Signed update manifests, pinned OCI digests, rollback, and destructive
cleanup confirmation belong in that same production boundary.

A Homebrew formula or cask that depends on Tart is a useful developer shortcut,
but it is not sufficient as the primary consumer experience: it assumes
Homebrew, exposes third-party tap trust, and cannot hide the large first-use VM
download. A direct Tart library/API integration is also not the first choice;
upstream currently publishes only an executable product, and the CLI already
provides the lifecycle and OCI behavior Buzz needs.

There is also a complementary hosted/API package: Buzz provisions a remote
sandbox through a small execution API and points the same ACP boundary at it.
That avoids the local macOS and 27 GB prerequisites and covers Intel Macs,
Windows, and mobile clients, at the cost of workspace upload, recurring compute,
and a different privacy boundary. Keep this as another
`ExecutionEnvironment`, not a different agent protocol. The local Tart path is
the privacy/offline product; the remote API path is the zero-download product.
