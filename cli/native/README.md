# Studio window activation hook

`carbon_studio_window_guard_hook.dll` is the deterministic x86_64 Windows build
of `studio_window_guard_hook.rs`. The PowerShell window guardian loads this tiny
CBT hook into only the verified Studio UI threads while that Studio is parked.

Rebuild it from the repository root with the pinned Rust toolchain:

```bash
rustup target add x86_64-pc-windows-msvc
rust_lld="$(rustc --print sysroot)/lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld"
rustc cli/native/studio_window_guard_hook.rs \
  --edition 2021 \
  --crate-name carbon_studio_window_guard_hook \
  --crate-type cdylib \
  --target x86_64-pc-windows-msvc \
  -C panic=abort \
  -C opt-level=z \
  -C strip=symbols \
  -C linker="$rust_lld" \
  -C link-arg=/nodefaultlib \
  -C link-arg=/entry:DllMain \
  -C link-arg=/DEBUG:NONE \
  -C link-arg=/timestamp:0 \
  -o cli/native/carbon_studio_window_guard_hook.dll
```

The expected SHA-256 digest is
`77b94e0bffeee66572e8cf64533723787369cce5699283717f5cb0bff9ff5017`.

# Studio credential lock helper

`studio-credential-lock.exe` is the deterministic x86_64 Windows build of
`studio-credential-lock.c`. On a Linux Wine host Carbon runs it through the
Wine launcher, in the stopped Studio's prefix, to hold Studio's sign-in locks
while it stops that Studio (see `cli/src/wine_credentials.rs`). The same helper
ships in robloxstudio-mcp, whose `npm run check:credential-lock` rebuilds it
with Zig 0.17.1 and verifies it byte for byte:

```bash
zig cc -target x86_64-windows-gnu -municode -Os -s -fno-ident \
  -Wall -Wextra -Werror -o studio-credential-lock.exe studio-credential-lock.c
```

Run it from a directory holding only the source, so the output does not depend
on the checkout path. The expected SHA-256 digest is
`9cb96726c29e707fac928dd4caf82b14213b3a94a4b9a3122bce861917f5b801`.
