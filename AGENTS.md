# AGENTS.md
**DriveDock** — Linux desktop app (GTK4/libadwaita GUI, shipped as a Nix flake). Languages: Rust (edition 2021), Nix. Frameworks: GTK4 (`gtk4` crate), libadwaita, glib/gio, UDisks2 D-Bus. Package manager(s): Cargo, Nix.

## Commands

Build:
- `cargo check`
- `cargo build`

Test:
- `cargo test`

Preflight (final gate): `bash scripts/preflight.sh`
Fast verify (also run by the Stop hook): `bash scripts/preflight.sh`

## Repository

- Key directories:
  - `src/ui/` — GTK4/libadwaita window
  - `src/system/`, `src/udisks.rs` — local drives, through UDisks2
  - `src/mount_table.rs` — `/proc/mounts` reader, compiled into both binaries (the helper includes it by path), so `std` only
  - `src/share_name.rs` — share-name slug, shared with the helper the same way, so `std` only
  - `src/network/` — share discovery (GVfs) and mount requests to the helper
  - `src/dock/` — "permanently dock" persistence, NixOS guidance
  - `src/bin/drivedock-mount-helper.rs` — privileged helper, run as root through `pkexec`
  - `nix/`, `data/` — packaging, NixOS module, Polkit action, desktop entry, icon
- Architecture: one Cargo package split by domain, two binaries (the GUI and the privileged mount helper), glib `MainContext` for async.
- Constraints:
  - CI: `.github/workflows/ci.yml` runs preflight inside `nix develop` on pull requests and pushes to `main`
  - OS: Linux only; bare `cargo` commands need GTK4/libadwaita dev headers. Without them, use the preflight script (it falls back to `nix-shell`) or `nix develop`
  - Nix: `flake.lock` pins nixpkgs for CI and `nix develop`; change it only on purpose, with `nix flake update`
  - Tests: `cargo test` does not exercise the helper's privileged mount and file operations (they need root)
  - Packaging: the flake exposes `packages.default`, `nixosModules.default`, and `devShells.default`

### Project-specific rules

- Scope is narrow: list local drives and network shares, dock (mount), undock (unmount), "permanently dock", open a mounted one in the file manager. Nothing else.
- Discover network shares through GVfs/GIO (`network:///`); do not reimplement Avahi/smbclient/showmount scanning.
- Local drives go through UDisks2 D-Bus, not raw file edits: `Filesystem.Mount`/`Unmount`, and `Block.AddConfigurationItem`/`RemoveConfigurationItem` to persist.
- Network shares are real kernel `cifs`/`nfs` mounts at `/mnt/<share-name>`, done by the helper. Do not add privileged paths that bypass Polkit.
- The helper runs as root: keep it free of GTK/gio/glib, treat every request field as untrusted, and never take binaries from the caller's `$PATH`.
- Credentials go in root-only files under `/etc/drivedock/credentials/`, never in `/etc/fstab` or the Nix store.
- Never unmount critical system mounts (`/`, `/boot`, `/usr`, `/var`, `/home`, `/nix`, `/nix/store`).
- Errors: fallible GUI operations return `anyhow::Result` and build messages with `anyhow!`/`bail!`/`.context()`; no `thiserror` enum unless a caller matches on the variant. Exempt: UI status strings (`Result<String, String>`), sentinel types a caller matches (`Cancelled`), and `src/mount_table.rs`/`src/share_name.rs` (shared with the helper, `std` only). The helper (no GTK/gio/glib, no `anyhow`) returns `Result<_, String>`.
- Never take an irreversible, system-affecting action silently.
- On NixOS, `nixos-rebuild` regenerates `/etc/fstab`, so the "permanently dock" status message must differ there.

## Forbidden commands

Never run these. Settings block them where possible.

- `flatpak install ...` (and `setup-dev.sh`, which wraps it) — reason: downloads and installs the multi-GB GNOME Platform/SDK runtimes into the user's system-wide Flatpak store. Use instead: `cargo check`, `cargo build`, `cargo test`
- `flatpak-builder --install --force-clean ...` (and `build-flatpak.sh`, which wraps it) — reason: force-deletes `build-dir`, does a multi-GB build, and installs system-wide. Use instead: `cargo check`, `cargo build`, `cargo test`
- `cargo build --release` — reason: user-invoked only; slow because of LTO. Use instead: `cargo build`
- `pkexec`, or running `drivedock-mount-helper` as root — reason: mounts on the live system and edits the real `/etc/fstab`. Use instead: `cargo test`
- `nixos-rebuild switch` / `nixos-rebuild boot` — reason: applies a configuration to the live system. Use instead: none — ask the user

## How to work

State the task's tier in one line before starting. If it fits two, use the larger.

- **Tier 1 — ask or explore** (questions, reading code, anything that changes no files): just answer.
- **Tier 2 — standard change** (bug fix, small feature, config or docs change, tests; a few files, no new dependency, no change to a public interface, schema, or build/CI config).
- **Tier 3 — major change** (new dependency; many files or modules; public interface, schema, or migration; security-sensitive code; build, CI, or deploy config; hard to reverse): plan mode, and **wait for approval** before editing.

For Tier 2 and 3, and whenever a workflow skill runs, load the `land` skill before the first edit: it holds the steps, the git and GitHub rules, review, merging, and commit text. If it is not installed, say so and stop at an open pull request. The user can ask for more or less process ("just do it", "full process"); forbidden commands, verification, review, and the merge rules still apply.

The git guard hook is for accidents: add no rules or parsing to it for contrived bypasses.

Merge policy: ask before merging, then merge when the `land` skill's merge rules hold. To make a human click merge instead, change this line to "Merge policy: stop at an open pull request."
