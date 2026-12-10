# ocserve v2 plugin support (Phase 3)

ocserve speaks the OpenCode v2 plugin API at `@opencode/plugin`. Both
registration dialects are accepted and normalized onto one dispatch path
(D7). This file is the capability matrix: what is bridged, and what is a
**named divergence** (`D-V2-*`) rather than a silent gap.

Authoritative upstream sources (read to build this, not bundled):
`~/src/opencode-v2/packages/plugin/src/{promise,effect}/*.ts` and
`.../schema/*`.

## Dialects (both work)

| Dialect | Shape | How ocserve runs it |
|---|---|---|
| promise | `Plugin.define({id, setup(ctx)})` | `await setup(ctx)` directly; returned cleanup runs on dispose/respawn |
| effect | `Plugin.define({id, effect(ctx)})` | `def.effect(ctx)` is an Effect; run via the plugin's **own** `effect` runtime (`createRequire(plugin entry).resolve("effect")`), scoped. No Effect is bundled or reimplemented. |

Detection: a module whose default (or a named export) is an object with a
string `id` and a `setup`/`effect` function is v2. `Plugin.define` is
identity, so this is exact.

## Hook domains

| v2 hook | Status | Maps to |
|---|---|---|
| `session.hook("context")` | **bridged** | mutates the system prefix immediately before provider dispatch (same site as v1 `experimental.chat.system.transform`, runs first) |
| `session.hook("compaction")` | **bridged** | `result.summary` overrides the built summary prompt (same channel as v1 `experimental.session.compacting` `prompt`); `context[]` appends |
| `tool.hook("execute.before")` | **bridged** | mutates tool `input`; runs before the widened-args guard so v2 mutations get the same re-evaluation as v1 |
| `tool.hook("execute.after")` | **bridged** | mutates `result` when completed or `Tool.Error.message` when failed; the status union maps back to the persisted v1 output/error string |
| `event.subscribe` | **bridged** for callback functions | same bus → sidecar delivery as v1 `hooks["event"]`; a non-function (incl. upstream's `{ signal }` options form) throws `D-V2-EVENT-SUBSCRIBE` at registration (K-V2-EVENT-SUBSCRIBE) |
| `session.hook("prompt")` | **bridged** | runs after decode and before admission; the returned `event.prompt` is what the inbox row carries (`v2.rs` prompt route). Never fires for v1 requests. |
| `session.hook("model.request"/"http.request"/"http.response"/"retry"/"title"/"generate")` | **diverged** `D-V2-SESSION-LIFECYCLE` | the transport-level hooks bind to upstream's Effect HTTP/WebSocket driver, which ocserve does not have (a different, non-Effect client); retry/title/generate policy is internal. `generate` has its own row (`D-V2-SESSION-GENERATE`). |
| `session.hook("experimental.ws.handshake")` / `"experimental.ws.send"` / `"experimental.ws.receive"` | **diverged** `D-V2-WS` | ocserve drives no websocket provider transport. Registration is ACCEPTED (a throw at setup would discard the hooks we do bridge); the callbacks are recorded and never invoked. |
| `permission.hook("evaluate")` | **diverged** `D-V2-PERM-EVAL` | ocserve's gate is `ocserve_core::permission` (rule-based, upstream-equivalent, unit-tested); a v2 evaluate hook is not on the dispatch path |
| `shell.hook("create.before")` | **diverged** `D-V2-SHELL` | the v1 `tool.execute.before` path covers shell spawn; the v2 shell domain binds upstream's shell service, absent here |
| `aisdk.hook` | **diverged** `D-V2-AISDK` | upstream's AI-SDK adapter is Effect-specific; ocserve has its own provider client |

## Domains

**Registration is not dispatch.** Every domain that exposes `transform` accepts
the callback and records it, even when ocserve cannot apply the edit. A throw at
registration time fails the plugin's entire `setup`, which loses the hooks that
*are* bridged — a divergence must cost one capability, not the plugin. Genuine
*use* of an unbridged domain (calling a verb, not registering) still throws the
named `D-V2-DOMAIN` error, because the capability really is absent. The accepted
domains are reported in the plugin inventory as `unbridged_transforms`.

| v2 domain | Status |
|---|---|
| `storage` (get/set/remove/scan) | **bridged** — in-memory per-plugin KV. Named divergence `D-V2-STORAGE-MEM`: upstream is disk-backed; ocserve's store is process-lifetime (cleared on restart). |
| `rpc` (register/call/events) | **partially bridged** — `register` + handler dispatch + `/api/rpc/{id}/{method}` are real. `Registration.events.emit` → `D-V2-RPC-EVENTS` (upstream emits over the RPC socket; not bridged). |
| `tool.transform/list/reload` | **bridged** — `transform` runs the callback against a live editor (`add`/`update`/`remove`), the installed tools are advertised to the model with their JSON Schema and dispatched from `execute(input, {sessionID, signal})`, and disposing the registration removes the names it added. `list` reflects the registry; `reload` is a no-op. (Before 2026-11-09 the callback was recorded but never invoked; that kept plugins loading but silently dropped every tool, including Paseo's bridge.) |
| `client` (REST proxy) | **bridged** — method-path proxy over the local HTTP API (same as v1's `client`) |
| `event.subscribe` | **bridged** for callback functions; upstream's `{ signal }` async-iterator options form is NOT bridged and throws `D-V2-EVENT-SUBSCRIBE` at `setup` (K-V2-EVENT-SUBSCRIBE) |
| `plugin.list` | **bridged** — real inventory (`GET /api/plugin`) |
| `command.transform` + `skill.transform` | **bridged** — Rust PULLS every registered transform on config reload (`v2_transform_commands` RPC) and stores the result in `Payloads.command`. Both consumers see it: `GET /command` **and** the `<available_skills>` block in the system prompt. Pushed-transforms would race a reload and serve a stale list; the pull makes the edit land in the same swap window as the payload. Upstream `editor.add` REPLACES a same-named entry (`core/command.ts:61`), so a reload is idempotent. A throwing transform is reported and skipped, never fatal, and an empty result is rejected (a plugin cannot silently erase the command surface). Applied at boot too, not only on reload. |
| `command.list` / `skill.list` / `skill.get` | **bridged** — read the last pulled list |
| `command.reload` / `skill.reload` | **bridged** — marks a reload; the next reconcile (or the boot-time pass) re-runs the pull |
| `session`/`permission` (REST half) | **bridged** — each verb bound to the route that exists (`/api/session/{id}`, `/message`, `/context`, `/history`, `/inbox`, `/diff`; `/api/permission/saved`, `/request`). Unbound verbs throw `D-V2-DOMAIN`. |
| `model` / `provider` / `agent` / `integration` / `reference` | **read half bridged** | `list`/`get` proxy the bound `/api/*` route through the verified table. The EDIT half (`transform`) is recorded and reported (`unbridged_transforms`): these payloads feed registries and system-prompt assembly, so editing only the served list would be shape-without-mutation (A1 rule). |
| `vcs` / `worktree` / `websearch` / `generate` | **bound** for every verb ocserve serves (`/api/vcs*`, `/api/worktree*`, `/api/websearch/provider`, `/api/experimental/generate/text`). `transform`/`reload` on vcs/worktree/websearch stay recorded-but-unbridged (`D-V2-DOMAIN-TRANSFORM`): upstream lets a plugin REPLACE the git/worktree/search provider, which is not a route. |
| `mcp` / `aisdk` / `experimental` | **diverged** `D-V2-DOMAIN` — honest throwing proxies: a plugin that calls one gets a named error at the call site, never a crash at setup and never a fabricated success. `transform`/`reload` are still accepted and recorded so one gap cannot fail the whole plugin. |

## RPC dispatch

`POST /api/rpc/{rpcID}/{method}` routes to the v2 plugin that registered
`{id: rpcID}` (last registration wins). Errors are the v2 RPC union:
`rpc.unavailable` (unknown id, 400), `rpc.method_not_found` (known id, unknown
method), `rpc.handler_error` (thrown handler, 500). When **no** plugin
registers the id, the response is the byte-exact `rpc.unavailable` error
(parity preserved — verified live against 2.0.28).

## Verification

`crates/ocserve-plugin` test `v2_battery_promise_and_effect_dialects` loads a
promise plugin (session hook + tool hook + RPC + storage) and an effect plugin
(tool hook with a vendored `effect` runtime) through the real sidecar and
asserts detection, dispatch, RPC round-trip, inventory, and error parity.
Negative control (proven): removing the effect runtime makes the effect
plugin fail loudly — it is never silently skipped.
