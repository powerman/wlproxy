# General rules for the project

## Project Context (Reference)

Wayland socket proxy that can do minor changes to messages for any programs
that use its downstream socket.

### Source structure

The root `Cargo.toml` is a virtual workspace which holds the release version;
the `wlproxy` crate lives in `vibecode/`.

- **`vibecode/src/main.rs`** — entry point, argument parsing, creating and listening on
  the downstream socket, accepting connections.
- **`vibecode/src/lib.rs`** — public types (enum `ObjType` for tracking Wayland objects).
- **`vibecode/src/proto.rs`** — reading/writing Wayland messages (8-byte header + body).
- **`vibecode/src/security_context.rs`** — registration state and wrapped sandbox listeners.
- **`vibecode/tests/integration.rs`** — integration tests with a compositor emulator.
- **`vibecode/scripts/update_known_protocols.py`** — regenerates
  `vibecode/known_protocols.txt` from upstream protocol repositories.

### Key components

- **`Args`** — CLI arguments (parsed via `clap`): `--upstream` (optional,
  defaults to `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY` or
  `$XDG_RUNTIME_DIR/wayland-0`), `downstream` (positional),
  `--app-id` / `--title` (replace or prefix — via `--prefix-app-id` / `--prefix-title`),
  `--debug`.
- **`Packet`** — Wayland message: `id` (object), `opcode`, `body`.
- **`AncillaryReader` / `AncillaryWriter`** — wrappers for reading/writing
  Unix socket ancillary data (FD forwarding), required by the Wayland protocol.
- File lock (`lock_path`) — prevents running a second instance with the same
  downstream socket.

### Data flow

Each connection spawns two threads:

1. **Client→Server** (downstream → upstream) — reads messages from the client,
   tracks object creation
   (Display → Registry → XdgWmBase → XdgSurface → XdgToplevel),
   modifies `set_app_id` (opcode 3) and `set_title` (opcode 2)
   if the corresponding arguments are set,
   forwards to upstream.
2. **Server→Client** (upstream → downstream) — reads responses from the compositor,
   records advertised globals by registry and confirms security-context registrations,
   forwards to the client.

### Lifecycle

1. Creates the downstream socket (with a file lock).
2. Notifies systemd about readiness (via `sd_notify`).
3. Accepts connections from Wayland clients in a loop.
4. For each connection, establishes an upstream connection to the compositor.
5. Spawns two threads (client→server, server→client).
6. On either connection breaking, shutdowns both sockets via defer.

### Object tracking diagram

```text
Display (id=1) → get_registry (opcode=1) → Registry → bind (opcode=0) →
  XdgWmBase → get_xdg_surface → XdgSurface → create_toplevel → XdgToplevel
```

### Nuances

- `sd_notify::booted()` — checks whether the system is booted with systemd,
  for readiness notification.
- Registry entries retain removed globals so in-flight bind requests can still
  be validated before the compositor decides whether to accept them.
- Supports xdg_wm_base protocol versions 0–7.
- FD forwarding via Unix sockets (required by the Wayland protocol)
  uses `rustix` socket message APIs, with truncation checks when receiving and
  vectored writes when forwarding.

### Tasks

Use these commands for corresponding tasks:

- `mise run fmt` — fixes formatting.
- `mise run lint` — runs all linters.
- `mise run test` — runs all tests.
- `mise run build` — builds release binary.
- `mise run ci` — runs full CI pipeline (fmt + lint + test + git dirty check).
- `mise run cover:rust` — runs tests with LLVM coverage instrumentation.
- `mise run cover:rust:total` — prints total coverage percentage.

## Mandatory Rules

### Contribution Requirements

- Write code comments and documentation in English.
- Documentation describes the current state of the project,
  not the history of its changes or code which no longer exists.
- When a check fails, fix the cause, whether it is in the code or in the test itself.
  Suppress a linter warning only when it is a false positive,
  ignores the specifics of the current implementation,
  or its fix would make the code worse;
  suppress it narrowly (a specific rule at a specific place) and state the reason next to it.
  When the cause cannot be fixed within the task,
  report it instead of skipping the test or silencing the linter.
