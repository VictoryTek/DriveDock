# DriveDock: Declarative NixOS Mount Persistence (Retire the Copy-Paste Snippet) — Phase 1 Specification

Status: DRAFT (Phase 1 — Research & Specification only, no code changes)
Author: Prepared by Claude (in vexos-nix) as a hand-off brief for the orchestrating agent in this repo
Date: 2026-08-17
Builds on: `.github/docs/subagent_docs/network-mount-privileged_spec.md` (privileged `drivedock-mount-helper`
architecture, `/etc/fstab` persistence, credentials-file convention) — unchanged and reused. This spec adds
a NixOS-only capability on top of it; it does not replace the existing `/etc/fstab` write, which still
covers "survives a plain reboot" on every distro including NixOS.

---

## 1. Current State Analysis

### 1.1 What DriveDock does today on NixOS

- `src/dock/mod.rs::detect_os()` detects NixOS via the `/etc/NIXOS` marker file.
- For **local drives**, `set_permanent_dock()` writes a UDisks2 fstab entry (survives a plain reboot),
  then on NixOS additionally calls `nixos::config_snippet_message()` (`src/dock/nixos.rs`), which returns
  a **plain-text `fileSystems.".."  = { ... };` snippet the user must copy into their own
  `configuration.nix` by hand** before their next `nixos-rebuild`.
- For **network shares**, `drivedock-mount-helper`'s `cmd_persist` writes a tagged `/etc/fstab` line
  (`# drivedock:<slug>`) directly, the same way as local drives. `nixos::network_config_snippet_message()`
  then returns the analogous manual-copy `fileSystems` snippet, referencing the credentials file the
  helper already wrote to `/etc/drivedock/credentials/<slug>.cred` (root:root, 0600, outside the Nix
  store — this part is correct and reused unchanged).
- **The gap**: on NixOS, `/etc/fstab` is regenerated wholesale by every `nixos-rebuild`, so the fstab
  write above is silently wiped on the next rebuild unless the user manually transcribes the snippet into
  their own config. DriveDock is honest about this (see the doc comment in `src/dock/nixos.rs`) but does
  nothing to close the gap itself — it is pure copy-paste guidance today.

### 1.2 The sibling project's answer to the same problem

`vexos-nix` (a separate NixOS flake repo, not a DriveDock dependency) ships
`scripts/attach-remote-storage.sh` (invoked via `just attach-remote-storage`) to solve the identical
problem for NFS/CIFS remotes: instead of asking the human to hand-edit a config file, the script itself
writes a small, **standalone, idempotent Nix module** to `/etc/nixos/storage-remote.nix`:

```nix
# /etc/nixos/storage-remote.nix
# GENERATED/updated by scripts/attach-remote-storage.sh on 2026-08-17 10:00:00.
# Entries between the markers are managed by the script; re-runs append here.
{ ... }:
{
  vexos.server.storage.remote = [
    # >>> vexos-remote-entries >>>
      { type = "cifs"; server = "192.168.1.10"; export = "media"; mountPoint = "/mnt/nas-media"; credentialsFile = "/etc/nixos/secrets/remote-nas-media-credentials"; }
    # <<< vexos-remote-entries <<<
  ];
}
```

Mechanically, the script:

1. Reads any existing file, extracts the lines between `# >>> vexos-remote-entries >>>` and
   `# <<< vexos-remote-entries <<<` with `awk`, and keeps them (multi-entry, idempotent re-runs).
2. Backs up the previous file to `<file>.bak` before overwriting.
3. Writes credentials (CIFS only) to a root-owned 0600 file **outside** `/etc/nixos/storage-remote.nix`
   itself (`/etc/nixos/secrets/...`), referenced only by path — never inlined, never in the Nix store.
4. Never runs `nixos-rebuild switch`/`boot` itself. It prints `Apply with: just rebuild` and stops — the
   human stays in control of when the running system actually changes.
5. Relies on a project-specific NixOS module (`modules/server/storage-remote.nix`) that turns the plain
   list into real `fileSystems` entries with `_netdev`, `nofail`, `x-systemd.automount`, and a mount
   timeout, so an offline/slow NAS never blocks boot.

This spec ports that mechanism into DriveDock **without** taking a dependency on vexos-nix or its custom
`vexos.server.storage.remote` option — DriveDock must keep working on any NixOS system, not just vexos-nix
hosts. DriveDock will emit plain, self-contained `fileSystems."<mount>" = { ... };` blocks (the same shape
`nixos::config_snippet_message()` already generates today) instead of a custom option.

### 1.3 Files this touches

- `src/bin/drivedock-mount-helper.rs` — already the only component allowed to write root-owned files
  (`/etc/fstab`, `/etc/drivedock/credentials/*`). The new `/etc/nixos/*.nix` write belongs here, not in
  the GTK process, for the same trust-boundary reasons `network-mount-privileged_spec.md` established.
- `src/dock/nixos.rs` — currently pure string formatting for the copy-paste snippet; becomes the source of
  the *generated file's* `fileSystems` block text (same formatting logic, new destination) plus new
  parsing/merge helpers that are unit-testable without root (pure string transforms, following the
  existing pattern of `build_fstab_line`/`strip_tagged_line` in the helper).
- `src/dock/mod.rs` / `src/network/mount.rs` — call sites that currently display the snippet message need
  to instead report the generated file's path and rebuild instruction.
- `nix/module.nix` / `nix/package.nix` — no new runtime deps; `cifs-utils`/`nfs-utils`/Polkit are already
  wired for the existing helper.

---

## 2. Problem Definition

"Permanently dock" on NixOS currently produces a mount that survives a plain reboot but is **silently
lost on the next `nixos-rebuild`** unless the user manually retypes a snippet into their own
`configuration.nix`. That manual step is exactly the kind of hand-editing of persistence config the user
is trying to get away from (today it's `/etc/fstab` by convention elsewhere on Linux; on NixOS the
equivalent friction is "go hand-edit your flake/config"). The fix is to make DriveDock generate and
maintain a durable, declarative NixOS module itself — mirroring `attach-remote-storage.sh` — so a rebuild
picks the mount up automatically, with no transcription step, while still never running the rebuild itself.

**Goals:**
- Persisting a mount (local or network) on NixOS writes/updates a real `.nix` file on disk, not just a
  message in the UI.
- Un-persisting removes just that mount's block, leaving any other entries (including ones the user added
  by hand) untouched — idempotent, re-runnable, matches `attach-remote-storage.sh`'s marker-based merge.
- DriveDock **never** invokes `nixos-rebuild switch`/`boot`. It writes the file and tells the user to
  rebuild, exactly like `attach-remote-storage.sh` prints `Apply with: just rebuild` and stops. This is a
  hard line, not a style preference — apply it the same way vexos-nix's own CLAUDE.md forbids any agent
  from ever running a live-system rebuild.
- DriveDock never silently edits the user's own `configuration.nix`. It only ever writes to its own
  generated file; wiring that file into `imports` is a one-time step the human takes, same spirit as
  never auto-committing/pushing on their behalf.

**Non-goals:** replacing or depending on vexos-nix's `vexos.server.storage.remote` option; changing
non-NixOS behavior (still a straight `/etc/fstab` write, unchanged); changing the immediate
(survives-a-plain-reboot) `/etc/fstab` write on NixOS itself — that stays, since a NixOS box still uses
`/etc/fstab` between rebuilds.

---

## 3. Proposed Solution Architecture

### 3.1 New generated file: `/etc/nixos/drivedock-mounts.nix`

One file, covering both local and network mounts, written/maintained only by
`drivedock-mount-helper` (root). Shape (self-contained, no custom options — plain `fileSystems`):

```nix
# /etc/nixos/drivedock-mounts.nix
# GENERATED/updated by drivedock-mount-helper. Entries between the markers are
# managed by DriveDock; re-runs preserve other entries. Safe to import from your
# configuration.nix:
#
#   imports = [ ./drivedock-mounts.nix ];
#
# Not committed to any repo you track configuration.nix in unless you choose to —
# credentials referenced here live outside this file (see /etc/drivedock/credentials).
{ ... }:
{
  fileSystems = {
    # >>> drivedock-entries >>>
    "/mnt/nas-media" = { device = "//192.168.1.10/media"; fsType = "cifs"; options = [ "credentials=/etc/drivedock/credentials/nas-media.cred" "iocharset=utf8" "_netdev" "nofail" "x-systemd.automount" "x-systemd.mount-timeout=30" ]; }; # drivedock:nas-media
    "/mnt/data" = { device = "/dev/disk/by-uuid/1234-ABCD"; fsType = "ext4"; options = [ "defaults" ]; }; # drivedock:data
    # <<< drivedock-entries <<<
  };
}
```

Design choices, each deliberate:

- **Per-entry end-of-line tag** (`# drivedock:<slug>`), not just the outer markers — matches the existing
  `/etc/fstab` tagging convention in `drivedock-mount-helper.rs` (`build_fstab_line`/`strip_tagged_line`),
  so un-persisting one mount is a single-line regex/string match-and-remove, not a full re-parse of Nix
  syntax. This sidesteps writing a real Nix parser: entries are always emitted by DriveDock itself in a
  fixed one-line-per-entry form, so removal only ever needs to find "the line ending in this tag."
- **Outer BEGIN/END markers**, ported directly from `attach-remote-storage.sh`, so a human can still add
  their *own* unrelated `fileSystems` entries above/below the block (or in a different file) without
  DriveDock ever touching them.
- **Network mounts reuse the resilience options `vexos-nix` already validated**
  (`_netdev`, `nofail`, `x-systemd.automount`, `x-systemd.mount-timeout=30`) — a slow/offline NAS must not
  block boot. Local drives keep whatever options the user configured via "permanently dock" today
  (currently just whatever `options` string was passed in, defaulting to `"defaults"`).
- **Backup before overwrite**: `<file>.bak`, same as the shell script, before every rewrite.
- **Atomic write**: write to a temp file in `/etc/nixos/` then `rename()` over the target, avoiding a
  half-written file if the helper is killed mid-write (the existing `with_locked_fstab` in
  `drivedock-mount-helper.rs` already does flock + atomic rename for `/etc/fstab`; reuse the same pattern
  for this file, swapping flock for a simple exclusive create-or-open since only DriveDock itself ever
  writes this file).

### 3.2 Where the write happens

New `drivedock-mount-helper` subcommands (extending the existing `Request`/JSON-over-stdin protocol
described in `network-mount-privileged_spec.md`), run under the same Polkit action already declared
(`org.example.DriveDock.mount-network-share` — reuse it; this is the same trust boundary, a root file
write gated by the same authentication, not a new privilege class):

- `persist-declarative` — args: `mount_point`, `device` (UUID path or `//server/export` /
  `server:/export`), `fs_type`, `options` (list), `slug`. Called for **both** local and network mounts
  once "permanently dock" is enabled and the OS is NixOS.
- `unpersist-declarative` — args: `slug`. Removes that one tagged entry.

`src/dock/mod.rs::set_permanent_dock()` (local drives, currently UDisks2-only) and
`src/network/mount.rs`'s persist path (network shares, already routes through the helper) both call this
new subcommand in addition to their existing fstab write, when `detect_os() == Os::NixOs`. Local drives
gain a new `pkexec drivedock-mount-helper` invocation they don't currently make (today local persistence
is UDisks2 D-Bus only) — this is the one new privileged call site; scope it narrowly to just this
subcommand.

### 3.3 Pure logic lives in `src/dock/nixos.rs`, testable without root

Rename/extend responsibilities (keep the file, change what it's for):

- `render_entry(mount_point, device, fs_type, options, slug) -> String` — builds one `"<mount>" = { ... };
  # drivedock:<slug>` line. Replaces today's `config_snippet_message`/`network_config_snippet_message`
  formatting logic (same field set, different output shape: a real Nix attrset line instead of a
  human-facing paragraph).
- `merge_entry(existing_file_contents: &str, slug: &str, new_line: &str) -> String` — extract-between-markers
  (or create the markers if the file is new/didn't have them), drop any prior line tagged `:<slug>`,
  append `new_line`, reassemble. Mirrors the shell script's `awk` extraction + `strip_tagged_line`'s
  existing regex approach in the helper.
- `remove_entry(existing_file_contents: &str, slug: &str) -> String` — same extraction, drop the tagged
  line, reassemble. Reuses `strip_tagged_line`'s matching logic (already unit-tested against `/etc/fstab`
  syntax; needs a Nix-line variant since the comment marker differs, `# drivedock:<slug>` at end-of-line
  works identically in both).
- `import_missing(configuration_nix_contents: &str) -> bool` — cheap substring/line check for
  `drivedock-mounts.nix` anywhere in the file (good enough; false negatives just mean DriveDock reminds
  the user once more than strictly necessary, which is safe — it never edits the file either way).

All four are pure string → string/bool functions, unit-testable exactly like the existing
`build_fstab_line`/`strip_tagged_line`/`slugify` tests in `drivedock-mount-helper.rs` — no root, no I/O,
`cargo test` covers them fully per this repo's Phase 3 validation steps.

### 3.4 UI message change

Replace the current copy-paste snippet text (`nixos::config_snippet_message` /
`network_config_snippet_message` call sites in `src/dock/mod.rs` / wherever the network-share equivalent
lives in `src/network/mount.rs`) with, on success:

> `"/mnt/nas-media" is mounted and will survive a plain reboot. Declarative config written to
> /etc/nixos/drivedock-mounts.nix — run sudo nixos-rebuild switch to make it survive future rebuilds too.`

...and, only the first time `import_missing()` returns true for a given session (don't nag every toggle):

> `Note: this is a new file. Add "./drivedock-mounts.nix" to the imports list in your configuration.nix
> once, so nixos-rebuild picks it up.`

No auto-editing of `configuration.nix` in this spec's scope — flag it as a possible follow-up (§6) but do
not implement it now; the risk/benefit tradeoff (parsing and rewriting a Nix list the user owns) is not
worth it for a first pass, and it directly conflicts with this project's own CLAUDE.md stance that config
edits affecting how the system builds are the human's call.

---

## 4. Implementation Steps (Module/Option-B-equivalent for a Rust project: one concern per file, no scope creep)

1. `src/dock/nixos.rs`: replace the two `*_message` functions with `render_entry`, `merge_entry`,
   `remove_entry`, `import_missing` as specified in §3.3. Port the existing tests to the new shapes; add
   coverage for merge/remove idempotency (re-persisting the same slug replaces, not duplicates; removing
   a slug that shares a prefix with another does not remove the wrong one — same edge case already
   covered for `/etc/fstab` by `test_strip_tagged_line_does_not_match_prefix_slug`).
2. `src/bin/drivedock-mount-helper.rs`: add `persist-declarative`/`unpersist-declarative` request
   variants; add `DRIVEDOCK_MOUNTS_NIX: &str = "/etc/nixos/drivedock-mounts.nix"` alongside the existing
   `FSTAB_PATH` const; implement the atomic read-merge-write (or read-remove-write) using
   `nixos::merge_entry`/`remove_entry`; write the `.bak` copy first, same as `attach-remote-storage.sh`.
3. `src/network/mount.rs`: on persist (NixOS only), call the new helper subcommand after the existing
   fstab persist succeeds; on unpersist, call `unpersist-declarative` before removing the fstab line (order
   doesn't matter functionally, but removing the more "durable" one first avoids a window where the
   declarative file still claims a mount whose credentials file was just deleted). Update the returned UI
   message per §3.4.
4. `src/dock/mod.rs::set_permanent_dock()`: on NixOS, add the same new helper call for local drives
   (device = `/dev/disk/by-uuid/<uuid>` exactly as `config_snippet_message` computes today). Update the
   returned `DockResult.message` per §3.4.
5. No changes needed to `nix/module.nix` or `nix/package.nix` — no new packages, no new Polkit action.

---

## 5. Dependencies

None new. No external crate additions — this is string formatting plus filesystem writes using primitives
already in the helper (`std::fs`, existing flock/atomic-rename helpers). Context7 lookup is not required
per this repo's CLAUDE.md ("internal code changes with no new dependencies" is explicitly exempted).

---

## 6. Configuration Changes

None to `nix/module.nix`. The generated `/etc/nixos/drivedock-mounts.nix` is host-local state (like
`/etc/nixos/hardware-configuration.nix` in a NixOS install, or vexos-nix's own `/etc/nixos/storage-remote.nix`) —
never something DriveDock's own flake ships or tracks.

Documentation to update: `README.md` and `docs/BUILDING.md` "Permanently dock" description (currently says
DriveDock only *shows* a config snippet on NixOS — becomes "writes and maintains a declarative
`/etc/nixos/drivedock-mounts.nix`, apply with `sudo nixos-rebuild switch`").

**Possible follow-up, explicitly out of scope for this pass:** an opt-in "add the import for me" action,
gated behind an explicit confirmation dialog, that appends a single line to the user's `configuration.nix`
imports list if `import_missing()` is true. Only worth it if users report the one-time manual step is
still friction after this spec ships.

---

## 7. Risks and Mitigations

| Risk | Mitigation |
|---|---|
| Helper crashes mid-write, corrupting `/etc/nixos/drivedock-mounts.nix` | Write to temp file + atomic `rename()`; `.bak` taken before every rewrite, same as `attach-remote-storage.sh`. |
| User already has an unrelated `fileSystems` entry for the same mount point in their own `configuration.nix` | Nix will fail to evaluate (duplicate `fileSystems.".."` attrs) on their next rebuild — this is a real conflict DriveDock cannot silently resolve. Surface it as a known limitation in the UI message, not a bug to "fix" by DriveDock guessing which one wins. |
| `/etc/nixos/drivedock-mounts.nix` never gets imported, so persistence appears to work (file exists) but does nothing on rebuild | The one-time `import_missing()` reminder in §3.4; do not silently assume success. |
| Un-persist removes the file's only entries, leaving an empty `fileSystems = { };` block | Fine — an empty attrset is valid Nix and a no-op; no special-casing needed. |
| Credentials file path baked into the generated `.nix` file changes if the user renames things by hand | Same risk that already exists for the plain-text snippet today; unchanged, not introduced by this spec. |
| Scope creep into auto-editing `configuration.nix` | Explicitly out of scope (§3.4, §6) — flag, do not implement. |

---

## 8. Phase 3 Validation (reuse this repo's existing safe commands, no new ones needed)

- `cargo test` — covers `render_entry`/`merge_entry`/`remove_entry`/`import_missing` unit tests (pure,
  no root) plus the existing helper unit tests unaffected by this change.
- `cargo check` / `cargo clippy` — per this repo's Phase 3 DriveDock-specific validation steps.
- No new NixOS build target is introduced; `nix build .#default` (if already part of this repo's
  preflight) remains the build-success gate.

---

## Summary for the orchestrating agent

Treat this file as Phase 1 output. Phase 2 should implement §4 directly. The one judgment call left open
is §6's follow-up (auto-editing `configuration.nix`) — do not implement it; if the user asks for it later,
it needs its own spec and its own explicit confirmation-dialog design, not a silent addition here.
