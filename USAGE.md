# Carbon usage and project format

This document covers the operational details intentionally omitted from the
project README.

## Project ownership

A Carbon project has two explicit source domains:

- filesystem-authoritative mappings for complete Folder and script subtrees;
- a strict binary artifact for Studio-authored state outside those mappings.

Mapped roots and their descendants never enter the Studio artifact. Carbon
composes both domains for builds and managed Studio sessions. An existing
binary place can be converted with `carbon migrate`; Carbon does not read the
legacy manifest store or silently fall back to another format.

Mapped directories need portable file content to exist below a mapped root.
Carbon ignores bare empty directories because Git cannot preserve them across
worktrees or clones. To author an intentionally empty `Folder`, place an empty
JSON object in its `meta.json`; `carbon migrate` writes this marker
automatically for empty extracted Folders.

`$path` values are relative to the project file. They may use `.` and `..`, so
places in sibling directories can map the same shared source directory.
Absolute paths remain unsupported.

## Commands

```sh
# Convert an existing place and extract mapped script source.
carbon migrate existing.rbxl --output game.carbon.json

# Create a project, Studio-state artifact, and starter source.
carbon init --output game.carbon.json --name Game

# Compose a permanent Roblox place.
carbon build game.carbon.json --output game.rbxl

# Build a disposable place, launch Studio, and serve mapped source.
carbon serve game.carbon.json

# Focus the Studio managed for a worktree, instance ID, or endpoint port.
carbon focus --worktree .
carbon focus 'anon:550e8400-e29b-41d4-a716-446655440000'
carbon focus --port 8000
carbon focus --worktree . --restore

# Move one managed Studio back to its configured parking desktop without
# focusing another Studio.
carbon park --worktree .
carbon park 'anon:550e8400-e29b-41d4-a716-446655440000'
carbon park --port 8000

# Import a manually saved binary place directly into a project.
carbon capture game.carbon.json manually-saved.rbxl

# Capture Studio through an immediate quick save, then stop serve and Studio.
carbon stop 'anon:550e8400-e29b-41d4-a716-446655440000'

# Compare binary parity.
carbon diff open-place.rbxl current-source-build.rbxl
```

`serve` prefers loopback port 8000 by default and atomically leases the next
available port when another Carbon session is already using it. `--port` keeps
strict single-port behavior. The selected endpoint is embedded in the
disposable place and printed during startup, so managed sessions from separate
Git worktrees can build, launch, synchronize, capture, and stop concurrently.
Each endpoint accepts one Studio client.

To keep Studio windows on a custom-named Windows 11 parking desktop, add this
workspace setting to `carbon.toml` beside the project:

```toml
studio_desktop = "Studios"
```

The setting applies to both managed `carbon serve` launches and the standalone
`carbon studio` command. An empty value disables desktop placement and focus
routing. Carbon resolves the name case-insensitively before launch, moves only
the exact Studio process it started, verifies the resulting desktop, and does
not switch the active desktop. Placement currently requires Windows 11 24H2 or
newer (including when Carbon runs through WSL); a missing, duplicate, or
unsupported desktop fails the launch and cleans up the new Studio process.
Parking also guards Studio audio by default; there is no separate audio setting.
Carbon mutes shared-mode render sessions belonging to the exact parked Studio
process on every active output device and keeps a Windows Core Audio guardian
alive for streams created later. The policy is authoritative for managed Studio
processes: parked always means muted, and Carbon-focused always means audible.
`carbon focus` therefore clears even a persisted or manually applied mixer mute
on the selected Studio, while `carbon park` reapplies mute if it was manually
cleared. Carbon keys each live stream by its Core Audio session-instance ID,
reconciles late and replacement streams, reads the resulting mute state back,
and reports success only when every discovered stream matches the requested
policy. Desktop-routing failures leave affected Studios muted so retrying is
safe.

Parking also keeps an exact-process Windows activation guardian alive. The
guardian installs a CBT veto only on the parked Studio's UI threads, so Studio
cannot make itself foreground when playtest state changes or another internal
action requests activation. Direct mouse activation over that Studio and Alt+Tab
remain user-controlled.
Carbon removes every veto before it focuses or unparks that Studio. The guardian
revalidates the process executable and creation time throughout its lifetime and
exits with the exact Studio process generation.

`carbon focus` leaves the exact native Studio process launched for the selected
serve session in the foreground. When `studio_desktop` is configured, focus
first captures the currently active Windows desktop, moves the selected Studio
there, and moves other running Carbon Studio sessions from the same Git
repository back to the parking desktop each session recorded at launch. Run
`carbon focus` from the desktop where you want to work; that desktop does not
need a configured name. Routing is serialized so concurrent focus commands do
not interleave. Moving the selected Studio is strict, while a stale sibling is
reported as a warning and does not block focus. The warning names the sibling's
serve session by port and worktree; when its Studio has exited, stop that
session with `carbon stop --port <port>` from its worktree.

`carbon park` moves only the selected exact managed Studio back to the
`studio_desktop` recorded when its serve session started. It does not activate
Studio, switch desktops, or park repository siblings. This is useful after
working in one Studio when no other Studio needs to be focused. Both explicit
and automatic parking guard programmatic focus, mute Carbon-owned audio, and
clear taskbar attention from every top-level window
owned by the verified Studio process, including an off-desktop modal; Carbon
never dismisses or answers that dialog. `carbon focus` repeats the parked
sibling attention pass after activating the selected Studio because Windows
can relatch a shared taskbar group during activation.

One Windows PowerShell process runs a complete focus or park, including the
guardian policy changes, desktop routing, and activation, so either command
normally finishes in well under a second. Carbon compiles its helper once per
Carbon version into `%LOCALAPPDATA%\Carbon\studio-desktop`. Focus succeeds once
any window of the exact Studio process is in the foreground, because Studio may
hand activation to its own active dialog or tool window. When Windows keeps
another window in front, Carbon retries for up to two seconds and then reports
which process kept the foreground or that Studio is not responding.

If Studio owns an active modal dialog, Carbon focuses that dialog instead of the
disabled main window. Pass `--restore` to verify Studio activation and then
return to the previously foreground window. A worktree target may be the
repository root or any path inside it. Carbon never falls back to process-name
or window-title matching, and sessions from different Git repositories are
left untouched. If more than one session is registered for the same worktree,
select it by instance ID or port instead. Serve sessions started by an older
Carbon version must be restarted once so their exact process, repository, and
launch-time parking desktop are registered.

After Carbon successfully validates an exact-session Studio auto-recovery and
commits it atomically, it atomically moves that consumed `.rbxl` into the
`.carbon-consumed` directory beside Roblox's AutoSaves. This keeps consumed
Carbon recoveries out of Studio's recovery scan while preserving the original
bytes. Only the 20 most recent archived recoveries are kept; older ones are
deleted after each archive because their contents are already committed.
Carbon does not archive manual saves, rejected recoveries, unknown files, or
evidence from a failed capture; an archive failure leaves the source in place
and emits a warning. Quick saves are staged as private copies in a
`carbon-quick-save-*` temporary directory; a committed copy is deleted, the
directory is removed when the serve session ends, and Studio's own
`server.rbxl` is left for Studio to overwrite.

Builds are cached in the user cache directory (`carbon/builds/v1`). The cache
keeps the most recently used builds within 2 GiB and evicts the rest.

While a project is built or served, Carbon stages composed source in a
`.carbon-composite-*` directory beside the project file. Each one has a sibling
`.lock` file held by the process that owns it, so a composite left behind by a
crashed or killed process is removed the next time Carbon stages that project.

Managed `serve` requires a loopback `robloxstudio-mcp` that advertises lifecycle
protocol v3 with exact process identity. The default MCP URL is
`http://127.0.0.1:58741`; set `CARBON_STUDIO_MCP_URL` to another loopback URL.
Carbon uses the broker's `ROBLOX_STUDIO_AUTH_TOKEN`, explicit no-auth setting,
or default `~/.robloxstudio-mcp/auth-token` file.

Startup reports two different identifiers. The **launch ID** is the broker's
opaque ownership handle and is usable for startup status and cleanup before a
plugin connects. It is not a Studio tool-routing ID. `serve` reports ready only
after the broker associates that launch with its final **instance ID**. The
connected message prints both and the instance ID can be passed directly to
Roblox Studio MCP tools, `carbon focus`, or `carbon stop`. `carbon stop --list`
shows `Pending` in the Instance ID column until association completes and keeps
the Launch ID in its own column.

`carbon capture` instead takes a project and a saved `.rbxl` and never contacts
the serve endpoint. Carbon never starts a second, independently owned Studio if
broker discovery, authorization, ownership completion, or association fails.
The broker retains the exact native PID and process-creation identity for close;
Carbon keeps the same identity only as an emergency close fallback if the
broker becomes unreachable.

This is a managed-serve compatibility change: `CARBON_STUDIO_LIFECYCLE` no
longer selects a direct `serve` launch. The standalone `carbon studio` command
remains an unmanaged convenience launch. Restart serve sessions created by an
older Carbon so their registry entries gain a distinct launch ID; legacy
entries remain readable and show `-` in the Launch ID column.

Project-file changes reload automatically in the existing `serve` process.
Carbon first captures authored Studio state, then reconnects the plugin to the
replacement mapping contract; the reload is complete only after Studio applies
and proves that topology with a transition-bound capture. Filesystem edits
beneath a mapping reconcile authoritatively, while Studio edits beneath a
mapping never write back to source.

## Linux with Wine

On native Linux (not WSL), Carbon drives the Windows Studio build running under
Wine when `ROBLOX_STUDIO_WINE_LAUNCHER` is set. WSL keeps its existing
behavior. Wine host mode uses:

- `ROBLOX_STUDIO_WINE_LAUNCHER`: executable launcher invoked as
  `<launcher> <RobloxStudioBeta.exe Unix path> <Studio arguments...>`. It
  prepares the Wine environment and must finish with
  `exec wine "$@"` (or an equivalent in-place `exec`) so Studio keeps the
  launcher's PID. Launchers that re-spawn Studio, such as `proton run`, are
  rejected after 30 seconds. A value that does not name an executable file is
  an error rather than a fallback to WSL.
- `WINEPREFIX`: absolute path of the prefix. Managed `serve` forwards it, and
  `DISPLAY`, `XAUTHORITY`, `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR` when set, to
  the broker as the launch's `process_environment`.
- `ROBLOX_STUDIO_EXE` (optional): Unix path of `RobloxStudioBeta.exe`. Without
  it Carbon uses the most recently written
  `Roblox/Versions/*/RobloxStudioBeta.exe` in the prefix profile's
  `LOCALAPPDATA`, so Studio's own updates are picked up. Carbon reads the
  version from the executable's version resource.
- A `robloxstudio-mcp` build whose health reports its `wine-retained` Studio
  launcher. Managed `serve` refuses any other broker launcher and shows the
  broker's reason.

Carbon finds Studio's `LOCALAPPDATA` at
`$WINEPREFIX/drive_c/users/<user>/AppData/Local`, using the one profile other
than `Public` (Proton's `$USER` symlink to `steamuser` counts once). Zero or
several profiles fail with the override to set: `MCP_PLUGINS_DIR` for the
plugin, `CARBON_STUDIO_AUTOSAVES_DIR` for auto-recovery,
`CARBON_STUDIO_QUICK_SAVE_FILE` for quick saves, and `ROBLOX_STUDIO_EXE` for
Studio. Path arguments passed to Studio use Wine's `Z:` drive. Process
identity is the Linux PID plus its start time; Carbon accepts a
broker-reported start time within two seconds. Stopping Studio uses a pidfd,
which needs Linux 5.3 or newer. Wine detaches child processes from their Linux
parent, so a quick-save test server is identified by its `StartServer` or
`StartClient` task, the served place it was launched from, and a start time
after the save.

`studio_desktop` parking, desktop routing, audio and window guards, `carbon
focus`, and `carbon park` need Windows and fail with a clear error on a Wine
host. Commands that need reflection use `CARBON_REFLECTION_API_DUMP` and
`CARBON_REFLECTION_VERSION` when both are set; otherwise Carbon runs Studio's
`--fullApi` export through the launcher and stops that exact Studio afterwards.

Release builds are x86_64 only. On ARM64 Linux, build the CLI from source.

## Canonical files

- `*.carbon.json` contains a strict Rojo-shaped mapping tree.
- `*.carbon.data/state.carbon` contains the Studio-owned complement in a
  checksummed `CARBONRB` version 1 envelope.
- Large values live in `*.carbon.data/blobs/<blake3>.zst` and are committed by
  kind, length, and digest from the artifact.

The artifact includes normalized Roblox binary plus compact MessagePack data
for stable identities, references, metadata, and external values. The reader
fails closed on unsupported versions, corruption, missing blobs, unknown
flags, or trailing bytes. Repository readability without Carbon is not a
format goal; deterministic bytes, bounded reads, semantic identity, and
mergeability are.

## Capture behavior

After the plugin finishes its initial mapping reconciliation, `carbon serve`
continuously waits for new Studio auto-recovery files. Each stable binary
recovery is verified against the exact served project, worktree, and Studio
session, its filesystem-authoritative mapped roots are restored, and the new
Studio artifact is promoted atomically. Carbon immediately starts waiting for
the following recovery after a successful commit.

Explicit captures do not wait for Studio's auto-recovery interval. `carbon
stop`, Ctrl+C, project reloads, and captures the plugin requests ask Studio
for a quick save instead. The plugin calls
`StudioTestService:ExecuteMultiplayerTestAsync`. Before Studio launches the
local test server, its Start Server action writes the complete edit DataModel
to `%LOCALAPPDATA%\Roblox\server.rbxl` with Studio's own place serializer, the
same bytes an auto-recovery file would contain. Carbon waits for that file and
stages a private copy for the same verification and commit path, which
normally takes a second or two. Carbon never stops the test itself: its server
and client sign in during their first seconds, and a Studio process stopped mid
sign-in can revoke the sign-in every Studio on the host shares, signing them
all out. The Carbon plugin in the test server ends the test once its client
has joined (or after a minute), and Carbon waits for that before it closes
Studio or starts the next quick save. Stopping a Studio Carbon manages holds
Studio's own sign-in locks so no Studio dies halfway through a token refresh.

Quick saves need a managed `serve` session. Every Studio on a host writes the
same `server.rbxl`, so Carbon serializes quick saves across sessions with
`~/.carbon/studio-quick-save.lock`, and the session identity embedded in each
save rejects a file from any other Studio. Studio cannot start the test while a
playtest is running, so an explicit capture first ends the playtest. Only a
playtest's server can call `StudioTestService:EndTest`, so the Carbon plugin in
the play server of a served place waits on serve and ends its playtest when the
edit Studio asks. The edit Studio quick-saves as soon as it is back in edit
mode. If the playtest does not end within 15 seconds, Carbon falls back to the
next auto-recovery file. The background auto-recovery capture never ends a
playtest.

`carbon capture game.carbon.json manually-saved.rbxl` is the explicit offline
path. It validates and commits that existing binary place immediately without
requiring an instance ID, port, running server, or connected Studio. The
place's embedded Carbon project identity must match the explicit project.

Studio auto-recovery must stay enabled as the background capture and the
fallback for explicit captures. Studio's default five-minute interval is
sufficient; Carbon does not change it. On Windows Carbon watches
`%LOCALAPPDATA%\Roblox\RobloxStudio\AutoSaves`; from WSL it watches the same
Windows directory through `wslpath`, and on a Wine host it watches that
directory inside `WINEPREFIX`. Tests and custom environments may set
`CARBON_STUDIO_AUTOSAVES_DIR` to an explicit directory and
`CARBON_STUDIO_QUICK_SAVE_FILE` to the quick-save place. Only new or changed
`.rbxl` files created after the active automatic wait began are eligible. Each
wait is bounded to six minutes and then restarts while the serve session remains
connected. A failed, cancelled, or timed-out attempt preserves the previous
canonical state.

Carbon blocks capture when persistent state cannot be represented safely,
including scripts outside mappings and mapped-owned references to Studio-owned
objects. Studio-owned references may target stable mapped identities.

`carbon stop` always quick-saves when it can and does not consult Studio's
change marker for it, because edits that never start a ChangeHistory recording
leave that marker unchanged. It waits for any quick save
already in flight, requests a fresh one, and commits only that save, then asks
`robloxstudio-mcp manage_instance` to close the exact launch. Project reloads
capture the same way. Only when Studio cannot quick-save does `carbon stop`
accept the first verified auto-recovery or manual save over the temporary
`carbon-serve-*.rbxl` launch place, or keep the last capture when Studio
reports no change, instead of waiting for an auto-recovery file Studio would
never write.

Closing Studio ends the session. Once the managed Studio process has exited and
no other Studio has the served place open, `carbon serve` commits a save you
made while closing Studio, otherwise retains the last valid manifest, and exits
within a few seconds. Edits that were never saved or captured are gone, as in
any closed Studio, so run `carbon stop` or press Ctrl+C to capture everything
first. The same applies when Studio crashes: start `carbon serve` again. A lost
plugin or broker connection alone is not proof that Studio was closed, and
`serve` keeps running.

`carbon stop` works the same way if Studio was just closed: it checks the native
PID and creation time instead of waiting for a new save. A stale plugin
subscription does not keep the port open.

Studio installs an update by closing itself and reopening the served place in
the new build. `carbon serve` recognizes the installer and the new Studio by the
place they have open and keeps running: the reopened Studio takes over the
session, and `carbon stop` saves its edits as usual. Carbon did not start that
Studio, so it stays open after `carbon stop`; closing it ends the session. If
source was captured or synced since that copy of the place was saved, the
plugin refuses it; restart `carbon serve` instead.

The plugin reads properties through the API of the Studio it runs in, whichever
version that is. `serve` exports an unfamiliar build's API when it first
connects. If it cannot, the plugin connects with the API `serve` started with
and warns that newer properties may not sync.

Pressing Ctrl+C in the `carbon serve` terminal follows the same default
shutdown path. A second Ctrl+C forces cleanup.

## Semantic Git merges

Carbon merges artifacts by stable instance identity. Independent additions,
deletions, renames, reparents, metadata edits, and property edits can converge
through an ordinary three-way merge. Conflicting edits to the same semantic
field remain explicit conflicts.

`carbon serve` installs the repository-local merge driver and attribute rule
without dirtying the worktree. To publish the attribute rule before anyone
runs `serve`, commit:

```gitattributes
*.carbon merge=carbon -diff
```

Resolve conflicts through Carbon's structured plan:

```sh
carbon conflicts --json > carbon-conflicts.json
# Add one decision for each conflict ID.
carbon resolve --plan carbon-conflicts.json
git merge --continue
```

Decisions can take the base, current, or incoming value, set a typed property
value, or remove an eligible property or metadata value.

NaN values compare by their stored bits, so an unchanged NaN never conflicts.
When both sides add a same-named child under the same parent, for example by
regenerating it, Carbon reports a `siblings` conflict instead of keeping both
copies. Taking `current` or `incoming` keeps that side's children and drops
the other side's along with their descendants; a custom value lists the
sibling identities to keep. Duplicate names that already existed in the base,
or that only one side added, merge as before. Carbon validates and
stages the result but leaves the final Git operation to the user.

## Embedded Studio component

Release executables embed their matching Studio plugin. Before authorizing a
managed broker launch, Carbon verifies those bytes and replaces a missing or
outdated plugin. No native mod-loader, DLL injection, or Studio binary
manipulation is used.

The full installed-stack qualification and release contract is documented in
[`qualification/README.md`](qualification/README.md).
