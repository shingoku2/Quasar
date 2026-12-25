# Changelog

Notable changes, newest first. The detailed record for September 2026 is `AUDIT.md` (findings, fix order, commits) and the git history. The long-form notes from before that are in git history under `AGENTS.md` (up to commit `c36207d`).

## 2026-12-25: Frontend dependency and audit updates in PR #128

- Applied the grouped npm minor and patch updates. The lockfile retains the patched Vite, `es-toolkit`, and `parse5` releases from the audit fixes.
- Removed the RSA advisory exception from the Cargo audit policies. The locked `rsa` 0.10.0 release addresses RUSTSEC-2023-0071.

## 2026-12-25: Audit PR follow-up

- SSH tab cancellation now covers attempts waiting for vault credentials. SFTP downloads preserve the permissions of an existing destination and abort if those permissions cannot be applied.
- Removed the Qodana workflow, Rust scanner configuration, and generated SARIF report.

## 2026-12-24: Full codebase audit fixes, dead code cleanup, and dependency updates

- **Vault & security**: `delete_credential` now requires an unlocked vault (`credential_access()`); `update_credential` validates `host` and `port` and trims whitespace-only hosts to `NULL`; `sftp_list_directory` validates `remote_path`; `start_ssh_tunnel` validates the resolved SSH username; `get_credential_conn` propagates SQLite column-type errors on key/passphrase columns (Invariant 7); `verify_host_key_by_fingerprint` checks all `COLLATE NOCASE` rows and prioritizes `Rejected` and mismatched `Trusted` rows; `native_confirm::confirm` holds `DialogGuard` inside `spawn_blocking` so the gate stays held while the OS dialog is open and releases on panic; `export_database` opens via `db::open_connection` and restricts permissions before writing; internal DB/OS errors are sanitized while preserving user-facing vault and alert-rule validation messages.
- **Database, SSH, SFTP & monitoring**: fixed SQLite `OFFSET` without `LIMIT` in `get_audit_logs`; wrapped multi-step DB writes in transactions; `probe_host` passes `host.address` (not a resolved IP) to `check_ssh_health`; `health::check_ping` resolves hostnames and tries all returned IPs; interactive SSH output preserves split multi-byte UTF-8 sequences (`drain_utf8_chunk`) and bounds cancellation tombstones; SSH tunnel channel opens are bounded and timed with token-guarded cleanup; SFTP downloads use a Drop-guarded sibling temp file, read timeout, and atomic rename; `AlertEngine::remove_rule` clears stale cooldown/triggered state under the rules lock; `SchedulerState` guards `last_executed` with per-task generations; mDNS `ServiceDaemon` shuts down cleanly.
- **Frontend**: conditionally mounts `HostDetailDialog` so `useModalDialog` attaches Escape/Tab/focus restore; memoizes `DashboardView` topology handlers; exits split view when closing a tab leaves fewer than two panes; fixes async `listen()`/unmount/StrictMode races across terminal, scanner, discovery, AI assistant, vault, and updater; catches file-picker and clipboard errors; refreshes Security/Dashboard views on `useOnViewShown` with request-generation guards; matches host-bound credentials case-insensitively; fixes `0ms` latency display; removes unused components (`PreflightDialog`, `DiscoveryWidget`, `NetworkMapWidget`, `vault/index.ts`) and dead Rust helpers.
- **Dependencies & tests**: updated vulnerable npm and Rust lockfile dependencies to pass `npm audit` and `cargo audit`, moved Rust test DBs to `std::env::temp_dir()`, and added backend and frontend regression tests.

## 2026-10-21: Consolidated dependency security updates

- Consolidated Dependabot PRs #87–#95: paired Tauri npm/Rust updates, russh 0.64.1, frontend tooling and Rust dependency updates, plus SHA-pinned setup-node 7.1.0 and upload-artifact 7.0.2. Overlapping Vite and source-map-js updates share one lockfile.
- Updated rustls to 0.23.46, rustls-webpki to 0.103.16 and webpki-root-certs to 1.0.10. The updater stays on matching Rust/npm 2.14; its Rust source is temporarily pinned to upstream's merged ZIP 9 fix (PR tauri-apps/plugins-workspace#3698), resolving ZIP to 9.0.5 instead of vulnerable 4.6.1. No new advisory ignores; see SECURITY.md for the pin's removal condition.

## 2026-10-03: Tauri 2.12

- Dependabot PR #82 moved the Tauri crates to 2.12 (`tauri` 2.12.0, `tauri-build` 2.7.1, dialog 2.8.0, fs/opener 2.6.0, process 2.4.0 and updater 2.13.0). Since Dependabot can only group within one ecosystem, it bumped only the Rust side, so `tauri build` failed its version-mismatch check on every OS. The npm packages now match: `@tauri-apps/api` and `@tauri-apps/cli` 2.12.1, `@tauri-apps/plugin-process` 2.4.0 and `@tauri-apps/plugin-updater` 2.13.1.

## 2026-09-30: Replace yanked dependency blocking CI

- Updated the locked `yoke-derive` dependency from 0.8.3 (yanked on crates.io) to 0.8.4. This resolves PR #80's `cargo deny` failure while retaining the policy that rejects yanked dependencies.

## 2026-09-30: RDP launches use the host's port

- RDP launches ignored a saved host's port: `connect_rdp` took only an address, so a host saved on 3390 opened on 3389. It now takes an optional `port` and passes `mstsc` a single `/v:host[:port]` argument (the default 3389 is left implicit). The launcher used to pass `/v` and the address as two arguments, which isn't the form `mstsc` documents.
- A quick-connect host without a stored port uses its protocol's default (3389 for RDP), not 22.
- Dashboard connect for an unsaved scanned host picks the port for the protocol it chose: RDP on 3389 when that's open, otherwise SSH on 22 if open, else the first open port. It used the first open port whatever the protocol, so a host with 22 and 3389 open became RDP on 22. Save already chose this way; both now share `guessConnection`.

## 2026-09-29: Topology shows only live and saved hosts

- The Dashboard topology drew a node for every address a scan probed (a /24 meant 254 dots), because `NetworkScanner` hands the parent every result, dead ones included. It now draws only hosts that answered, plus scanned addresses matching a saved host by IP or hostname (case-insensitive). A saved host is labelled with its saved name; one that didn't answer is drawn dimmed and its tooltip says Offline. The Dashboard loads saved hosts with `useOnViewShown`.
- Connecting to a saved host from the topology or its detail dialog uses the saved record (protocol, port, user), so an offline saved RDP or custom-port host no longer opens as SSH on port 22, and inventory-only hosts get RemoteManager's "no built-in client" message. A finished scan keeps the last known hostname (from the discovered-hosts DB or an earlier scan) of an address that went offline, so a saved host addressed by hostname stays on the map while it's down. Matching lives in `src/components/topologyHosts.ts`.
- A machine saved more than once (say as SSH and as a database) connects with its SSH record, then RDP, instead of whichever record came last. The Dashboard reloads saved hosts on `hostsUpdated`, so a host saved from its own Add Host dialog is used immediately. Topology search also matches the saved name shown on a node. A connect made while saved hosts are loading or reloading (on open, or right after a save) waits for that load rather than using a missing or stale list, and a slower older load can't overwrite a newer one. The host details dialog shows Offline for a host that didn't answer (it always said Online).
- Agent rule (`CLAUDE.md` Session Start): every app change also gets an entry on the Notion "Quasar change log" page, even when no Linear issue matches.

## 2026-09-28: Inspection triage and docs refresh

- Qodana and RustRover inspection exports are kept in `audit/` (`qodana.sarif.json`, `RustRover Checks/`). Triaged: the Rust "errors" (a `check_password` argument count, `TempAuditDb::manager`, unused `sysinfo`/`rusqlite_migration`, detached modules) are analyzer false positives; clippy and the tests are clean.
- The Qodana workflow follows the CI rules: its action is pinned to a commit SHA (v2026.1.3, the release `@v2026.1` already resolved to), its token has read-only contents (write only for checks and PR comments), and its push trigger targets `master` instead of the nonexistent `main`. The unused root `qodana.yaml` (an unedited starter template) is gone; the workflow's config is `src-tauri/qodana.yaml`.
- Removed two light-theme CSS overrides no element used (`.text-gray-900`, `.scrollbar-thumb:hover`). New tests for the Discovery view and `DiscoveryState`.
- Docs checked against the code: `SECURITY_MODEL.md` lists the audit events actually logged (the table named three that never existed), the real 90-day audit retention, and the colon-hex host-key fingerprint format; `SECURITY.md` documents the `glib` advisory `deny.toml` already ignores; `SCHEMA.md` points at `db/migrations.rs`; `CORE_WORKFLOWS.md` says a locked vault fails a scheduled run rather than skipping it; `ARCHITECTURE.md` names `background.rs` as the idle-timeout emitter.

## 2026-09-26: Test gap fill

- New frontend tests for the weakest-covered views: Dashboard host handlers (connect, save, delete), RemoteManager connect flows (credential selector, manual entry, saving a credential, RDP, split view, quick connect), TerminalComponent sessions (connect payload, event channels, resize, cleanup, in-place theme changes), ScheduledTasksView (add, edit, SFTP pickers, credential filtering, delete, run now), SshTunnelsView (start payload, port clamping, errors) and SessionContainer tab interactions. Frontend coverage rose from 73.6/68.2/68.6/75.9 to 83.5/78.2/80.0/85.3 (statements/branches/functions/lines), and the CI floor is raised to 82/76/78/84.
- New Rust tests: the audit log's `record` and `get_audit_logs` (every filter, search, paging, newest-first order, the default 100-row cap, parameter binding), tunnel state (stop signal, listing, shared clones) and `copy_bidirectional`, and the SFTP password requirement (which had only an empty placeholder test).

## 2026-09-26: Refactors (P7-9)

- The Qodana workflow (#74) runs: its checkout is pinned (actionlint rejected `@v3`), it scans `src-tauri/` where the Cargo project is, and the Rust configuration stage gets 45 minutes instead of 10.
- A credential whose stored password is only partly present (a corrupt row) now fails to load instead of loading with an empty password, the same rule the key fields already followed. An empty password with no key would have made SSH fall back to `none` auth.
- Dialogs close with Escape, keep keyboard focus inside while open, return it to where it was on close, and are announced by their title (FE-020). The SSH host-key prompt is the exception to Escape: it needs an explicit Trust or Reject.
- Form labels are tied to their inputs in the task, credential, vault-settings, audit-log and monitoring forms, so screen readers name each field and clicking a label focuses it (FE-021).
- Session tabs are a keyboard tablist (arrow keys, Home, End), SFTP entries are buttons (Enter opens a folder), and scanner host cards open with Enter or Space (FE-022). A double-clicked SFTP folder is listed once, not once per click.
- A revealed credential password hides itself after 30 seconds and as soon as the vault locks (it stayed on screen after auto-lock). A copied password is wiped from the clipboard after 30 seconds or on lock, but only if the clipboard still holds it, so something you copied since survives (FE-009).
- The credential list can no longer be overwritten by an older, slower load after a newer search (FE-014).
- CredentialManager is split into `vault/credentials/` (card, form dialog, view dialog, `buildCredentialPayload`, `useRevealedPassword`, `useCredentials`) (FE-027).
- SettingsView is split into `settings/` (one file per panel, plus `appearanceStore` for the saved theme). The theme is applied once at startup from `main.tsx`; the duplicate apply at module import is gone (FE-027).
- ScheduledTasksView is split into `scheduled/` (form, list, run-result banner, and a pure `taskForm.ts` for validation, payload, host and credential filtering, now unit-tested) (FE-027).
- MonitoringView is split into `monitoring/` (system info bar, disk card, process cards, remote hosts list, `useRemoteHostsHealth`, format helpers) (FE-027).
- The Dashboard widgets and the Monitoring view share one `system-metrics` listener and one initial fetch (`useSystemMetrics`), instead of one each (FE-024).
- An RDP session opened from the Inventory while split view is on now joins the split; it opened hidden, because the Inventory's handlers were frozen into tab state when the tab was built (FE-018). RemoteManager now keeps open sessions as data (`remote/SessionContent`), and is split into `remote/` (`InventoryPanel`, `useConnectFlow`) (FE-027).

## 2026-09-26: Repo cleanup

- Deleted 61 superseded files: GEMINI.md, the `conductor/` planning scaffolding, `_archived/` (the removed automation engine), `.codex/`, `.windsurf/`, the MONITORING_PHASE reports, the old workflow test fixtures, three unused template SVGs and a never-compiled scratch file. Their useful content was already in `docs/archive/` and `docs/style/`; the rest is in git history (last present at `5cc7b55`).

## 2026-09-25: PR #68 review fixes

- Legacy `password`-type SSH credentials show up again in the terminal, SFTP and tunnel credential pickers. They had been filtered out, though the backend accepts them.
- The alert-rule editor reloads its rules each time the Monitoring view is shown, so after an import, editing a rule can't overwrite the imported rules with stale ones.
- Scheduled tasks can only target SSH hosts. Database, API, RDP and "other" hosts are no longer offered, and are refused when a task is saved and when it runs.
- A host key marked Rejected can no longer be quietly moved back to "unknown" or "changed" (which turned the refusal into an ordinary prompt): any change out of Rejected asks through a native dialog.
- A saved SFTP task can no longer be pointed at another host or remote path without picking its local file again, and moving a host that scheduled transfers use asks through a native dialog.
- After importing another vault, the old vault's unlock lockout no longer blocks the imported vault's password.
- A monitoring tick that evaluated the old rules just before an import can no longer save their alerts into the imported database.
- An SFTP transfer that fails no longer hands its local-file pick back: every pick is good for one transfer, so a compromised webview can't replay it against another host.
- If migrating an imported backup fails and putting the previous database back fails too, the import now says so, and names the `.bak` file to recover from.
- Monitoring pauses its alert rules while an import swaps the database, so it can't record an old rule's alert into the imported file, and reloads them afterwards (the old ones again if the import failed). If an imported database's alert rules can't be read, the import reports it and monitoring runs with no rules, not the old database's. Reloading also forgets which rules were triggered, so no recovery is announced for an alert of the old database.
- A single SSH-key credential (no stored password) no longer blocks every master-password change, or stops a legacy vault from migrating off the v1 key-equivalent format. The rekey step now checks each row by whichever encrypted field it has.
- The release gate runs `cargo deny` and the coverage floor, like CI.
- The v1 vault migration no longer makes `quasar.db.bak` (the vault an import replaced) impossible to unlock: it migrates that copy too when the same password unlocks it, and leaves it alone otherwise.
- A pooled SSH command that fails on a shared session no longer disconnects commands still running on it, and no longer evicts a fresh session another task just created.
- After an import, monitoring uses the imported database's alert rules; it kept the old ones until restart.
- Importing a backup from an older version migrates it to the current schema; before, the app ran on the old schema until restarted (e.g. no alert rules table).
- A host with different keys trusted on different ports: a new port presenting one of them now gets the changed-key warning and native confirmation, not a first-use prompt.
- Only SSH-type credentials authenticate SSH connections, and SFTP takes SSH passwords only. Before, an API, database, RDP or other credential could be picked for an SFTP or SSH task (or a monitoring binding) and its secret sent to the SSH server. Checked at save and at use; pickers filter to matching types.
- Queued host-key prompts no longer inherit the previous prompt's "I verified" and permanent-trust choices.

## 2026-09-24 – 2026-09-25: Full audit and fixes (EDW-17 to EDW-26)

- **Vault key separation (Critical, RSEC-001).** The vault stored an Argon2 hash of the master password that was byte-for-byte the encryption key. KDF v2 derives the key and a stored verifier separately (Argon2id → HKDF-SHA256). v1 vaults migrate on their next unlock, and the old hash is scrubbed from the file. `secure_delete` is on and the database files are owner-only.
- **Vault state.** Importing a database locks the vault and rejects newer schemas. The auto-lock timeout is validated, persisted and loaded at unlock. Background polls no longer count as activity. The unenforced "require master password" toggle is removed. More vault events are audited.
- **IPC hardening.** Local file paths come only from Rust-side dialogs (single-use, intent-bound grants). Host keys are trusted by pending request id, and changed keys need a native confirmation. Credentials with a stored host only work against it. SFTP takes a credential id instead of a revealed password. The production CSP is least-privilege, and there's no dialog or event-emit capability. Scheduled tasks are validated and audited. Eight dead commands are removed.
- **SSH and scheduler reliability.**
  - The host-key prompt no longer times out the handshake.
  - Failed remote commands are recorded as failures (exit status after EOF).
  - The pool never closes a leased session, and tunnels end when their session dies.
  - Scheduled runs never overlap and never block the tick.
- **Broken features fixed.** Alert rules are persisted and editable in the Monitoring view (they were in memory only, with no UI). Cron and known-hosts dates are fixed. Lists refresh when their view is shown. Per-view error boundaries mean a render error no longer blanks the app. There's one app-wide host-key prompt.
- **CI and supply chain.**
  - Actions are SHA-pinned, the token is read-only, and there's a coverage floor.
  - An MSRV job was added, with the toolchain pinned.
  - `cargo deny`, a weekly audit workflow and Dependabot were added.
  - The release gate is semver-only and runs audits. The release workflow had been invalid since 2026-08-26, so no release was built in that window.
- **Dependencies.**
  - Yanked crates removed. mdns-sd 0.21 fixes a LAN-triggerable panic, and discovery now exits when its daemon dies.
  - Tauri 2.11 (JS and Rust in lockstep).
  - argon2 0.6 (KDF outputs unchanged, pinned by known-answer tests).
  - russh 0.63 / russh-sftp 3, dns-lookup 4 and vitest 5.
- **Docs and repo.**
  - CLAUDE.md rewritten against the code. `docs/ARCHITECTURE.md` and `docs/SCHEMA.md` are checked by tests.
  - AGENTS.md is now a pointer, and this changelog was added.
  - Historical reports moved to `docs/archive/`, and the security-reviewer agent's config was corrected.

## 2026-09-24

- Credential writes are serialized with master-password rekeying via `credential_gate` (EDW-15). This closed the last deferred finding from the September 2 audit.
- Dependabot alert #1 was identified as `rsa` / RUSTSEC-2023-0071, an accepted risk with no upstream fix. It's documented in `SECURITY.md` (EDW-16).
- PR triage (#54–#62). The "plaintext password exposure" fix didn't fix it: `get_credential` now returns only `has_password`, and passwords are revealed on demand. The timezone-format cache missed same-offset zone switches and was removed.

## 2026-09-19

- Tailscale integration: tailnet peers in Remote → Inventory (via the local `tailscale status --json` only), add a peer as a host, a Tailscale badge on saved hosts, and `none` auth for Tailscale SSH peers.

## 2026-09-17

- 26 bot-authored PRs triaged and merged, 9 of them fixed first.
- The network-scan stop race is really fixed: the scan is claimed synchronously before `tokio::spawn`. The bot's own "fix" was a no-op, and a bot commit later reverted the real fix mid-review; it was re-applied.

## 2026-09-02 – 2026-09-16

- Deferred bug-audit fixes reconciled; the SSH connect/disconnect race was fixed with pending-connection cancellation.

## 2026-08-26

- Code signing (Windows, macOS notarization) and the signed auto-updater.
- The unlock lockout is persisted across restarts.
- RUSTSEC-2023-0071 accepted and documented. CI targets `master` (it had never run before).

## 2026-08-22

- Full bug audit:
  - Adding a host no longer drops every open session tab.
  - Scan events are no longer lost mid-scan.
  - The alert-rule toggle is an atomic upsert.
  - All DB access goes through `db::open_connection()`, so contended writes wait instead of being dropped.
  - Password change no longer holds the vault lock for the whole re-encryption, and an explicit lock during it is respected.
  - Scheduled tasks run concurrently.
  - `getErrorMessage` is used everywhere.

## 2026-08-21

- Phase-aware SSH connect errors (DNS/TCP/handshake, `ssh_connect.rs`).
- Credential edits now save: `invoke` keys must be camelCase, and a PEM-pasted key no longer blocks edits.
- Host protocols include database, API and other.

## 2026-03-06

- Test coverage expansion: 12 new test files, 208 tests.

## 2026-02-20

- Light-theme app UI; the terminal theme is independent (Solarized Light fixed).

## 2026-02-18

- Code audit AUD-01..07 fixed (see `docs/archive/codebase-audit-2026-02-18.md`).
- Scheduled tasks (cron, SSH command, SFTP upload/download, last-run results, Run now).
- SSH terminal hang fixed with `Channel::wait()`, plus output batching.
- Dashboard health fixes.

## 2026-02-16

- Credential edit and type-switch fixes; migration 009 makes the password columns nullable.

## 2026-02-12

- UI refactor to the dark navy/cyan design, Quasar logo, and the new dashboard layout.

## 2026-02-03

- Migration system fixed for fresh installs (initial schema 001, migration 005 re-enabled).

## 2026-02-02

- Network scanner: 13-port scan, device detection, topology view, persistent host tracking.
- The automation canvas was removed (see `docs/archive/automation-removal-2026-02.md`).

## January 2026

- MVP: SSH terminal, SFTP, credential vault (phases 1-3), monitoring and alerts, local AI assistant (Ollama), remote manager. The project was renamed from Project Titan to Quasar.
