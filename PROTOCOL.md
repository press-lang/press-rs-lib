# Press plugin contract (protocol version 1)

A plugin is an executable that owns one **tag** and exports a set of
**functions**. Press code calls them with the existing syntax:

```press
button("go", "Go", 20, 30)@pressUI
```

The part after `@` is the tag. Rho installs the executable under the rho root
(`$PRESS_RHO_HOME`, default `$HOME/.rho`):

```text
$PRESS_RHO_HOME/plugins/<tag>/<version>/plugin.json
$PRESS_RHO_HOME/plugins/<tag>/<version>/bin/<executable>
```

Plugins are never linked into Press programs. The compiled program starts the
executable as a child process and talks to it over the protocol below.

## Identity and manifest

Each plugin ships a `plugin.json` manifest. Rho validates it at install time
and copies it next to the installed executable.

```json
{
  "manifest_version": 1,
  "protocol": 1,
  "tag": "pressUI",
  "version": "0.1.0",
  "executable": "target/release/pressui",
  "functions": [
    { "name": "button", "timeout": "default" },
    { "name": "run", "timeout": "none" }
  ]
}
```

- `executable` is relative to the manifest directory.
- `timeout`: `"default"` applies the host idle timeout. `"none"` disables it, for
  functions that block for a long time such as an event loop.
- Tags match `[A-Za-z][A-Za-z0-9_]{0,63}`. Tags are compared
  case-insensitively, so `@pressUI` and `@pressui` are the same plugin.
- A tag must not equal an ecosystem key or alias (`python`, `node`, ...), a
  shim language name, another installed plugin's tag (case-insensitive), or a
  reserved word: `press`, `rho`, `shim`, `shims`, `plugin`, `plugins`, `steal`,
  `use`, `arr`, `len`, `get`, `set`, `true`, `false`, `null`.
- Versions match `[0-9A-Za-z][0-9A-Za-z._+-]{0,63}`. They must not contain path
  separators or start with `.`.
- Function names match `[A-Za-z_][A-Za-z0-9_]*` and are unique per plugin.

The executable's handshake must report the same tag, version and protocol as
the manifest. Install fails otherwise.

## Transport and framing

- The host creates a socket pair and gives the plugin process its ends as
  stdin (fd 0) and stdout (fd 1). Only frames may be written to stdout.
- stderr is inherited from the host. Plugin logs go there.
- Each frame is a `u32` big-endian payload length followed by the payload.
  Frames larger than 64 MiB are a protocol error.
- Every payload begins with a `u8` message type. Integers are big-endian.
  Strings are a `u32` byte length followed by UTF-8 bytes.

## Messages

Host to plugin:

| Type | Name            | Fields                                          |
|------|-----------------|-------------------------------------------------|
| 1    | HELLO           | `u16` protocol version requested (1)            |
| 2    | CALL            | `u64` call id, string function, `u32` argc, argc values |
| 3    | CALLBACK_RESULT | `u64` callback id, value                        |
| 4    | SHUTDOWN        | none                                            |

Plugin to host:

| Type | Name       | Fields                                                |
|------|------------|-------------------------------------------------------|
| 10   | HELLO_REPLY | `u16` protocol, string tag, string version           |
| 11   | RESULT      | `u64` call id, value                                 |
| 12   | CALLBACK    | `u64` callback id, string name (no arguments in v1)  |

A plugin may send CALLBACK at any point while a CALL is in progress. The host
answers with CALLBACK_RESULT, looking up `name` in the Press program's exported
callback table. In v1 the only callback a host provides is a zero-argument,
non-numeric Press function named by the program, such as `view`. Callback
calls may nest, and CALL messages may arrive while a callback is pending. The
plugin must service them.

## Values

Each value is a `u8` kind followed by a payload:

| Kind | Press value | Payload                              |
|------|-------------|--------------------------------------|
| 0    | null        | none                                 |
| 1    | false       | none                                 |
| 2    | true        | none                                 |
| 3    | number      | `f64` IEEE-754 bits, big-endian; NaN and infinities allowed |
| 4    | string      | string (UTF-8)                       |
| 5    | error       | string message                       |

Arrays, foreign handles and cells are not representable in v1. The host
returns a Press error for them before calling the plugin. Press strings end at
the first NUL byte, so they cannot carry NUL.

A RESULT or CALLBACK_RESULT value of kind 5 becomes a Press error with that
message. Plugin handlers return `Err(message)` in this way. Plugins must not
panic across the protocol. The SDK converts a panic into an error value.

## Lifecycle

1. **Start.** The host starts the executable on first use, then sends HELLO and
   waits for HELLO_REPLY within the default timeout. A mismatched tag, version
   or protocol kills the process and reports an error.
2. **Calls.** The host sends one CALL and waits for the matching RESULT. Calls
   are serialized per plugin process. The host answers CALLBACKs while it waits.
3. **Timeouts.** For a `default` function, the idle deadline is reset whenever a
   frame arrives from the plugin. If it expires, the host kills the process and
   returns a Press error. `none` functions have no deadline. The default is
   10 seconds and can be overridden with `PRESS_PLUGIN_TIMEOUT_MS`.
4. **Shutdown.** At program exit the host sends SHUTDOWN and closes the socket.
   It waits up to 2 seconds for the process to exit, then sends SIGKILL. The
   plugin exits when it receives SHUTDOWN or EOF on stdin.
5. **Crashes and restarts.** If the process exits or the protocol is violated,
   the in-flight call returns a Press error. The host does not retry, because
   calls are not assumed idempotent. The next call starts a new process.

Every host-generated error starts with `plugin <tag>: ` so the cause is clear
in Press output.

## Project pinning

A project tracks plugin dependencies in `press-plugins.json` at its root:

```json
{
  "plugins": {
    "pressUI": { "version": "0.1.0", "sha256": "<hex>", "source": "../pressUI" }
  }
}
```

- `rho plugin pin <tag> [version]` records the installed version, the sha256 of
  the installed executable, and the source path recorded at install time.
- `rho build` uses only pinned versions. It rejects a pinned plugin that is not
  installed, or whose executable hash differs from the pin.
- A plugin tag used in source without a pin is a build error.
- `rho.list` is generated from `steal()` forms and does not touch the pin file.

## Installation and trust

Installing a plugin runs third-party code with the user's permissions, so it is
an explicit action:

- `rho plugin install <dir|plugin.json> --yes` is required. Without `--yes` it
  prints the tag, version, executable path and sha256, then exits without
  installing.
- `rho build` never fetches or builds plugins, and never installs one.
- Installs are atomic. The executable is staged in a temporary directory,
  handshaked, then renamed into place. Replacing a version requires `--force`.
