# Security Policy

Quasar stores and uses sensitive material — SSH credentials, private keys, and passwords
for the remote infrastructure it manages — so vulnerabilities here can have outsized impact.
We take reports seriously and will work with you to understand and fix confirmed issues.

## Reporting a Vulnerability

**Please do not open a public GitHub issue for security vulnerabilities.** Publicly
disclosing a vulnerability before a fix is available puts every user's credential vault
and connected infrastructure at risk.

Instead, report privately through GitHub's Security Advisories:

1. Go to the [Security tab](https://github.com/shingoku2/Quasar/security) of this
   repository.
2. Click **"Report a vulnerability"** to open a private draft advisory.
3. Include as much detail as you can — see "What to include" below.

If you're unable to use GitHub's private reporting (e.g. you don't have a GitHub account),
open a regular issue asking a maintainer to provide an alternate contact, without including
any vulnerability details in that issue itself.

### What to include

- A description of the vulnerability and its potential impact.
- Steps to reproduce, or a proof-of-concept (a failing test against this codebase is ideal).
- The affected version/commit.
- Anything you've already ruled out or workarounds you're aware of.

### What to expect

- **Acknowledgment** within 5 business days.
- We'll confirm the issue, assess severity, and keep you updated as a fix is developed.
- Once a fix is released, we'll credit you in the advisory (unless you'd prefer to stay
  anonymous) and coordinate a disclosure timeline with you.
- We don't currently run a paid bug bounty program.

## Scope

In scope:
- The Rust backend (`src-tauri/`) — vault/credential encryption, SSH/SFTP handling, input
  validation, the scheduler, network scanning/discovery.
- The React frontend (`src/`) — especially anywhere it handles credentials, IPC payloads, or
  renders untrusted data (host names, scan results, SSH output).
- The release pipeline (`.github/workflows/`) and update mechanism (`tauri-plugin-updater`
  config) — e.g. anything that could let an unsigned or tampered build reach a user.

Out of scope:
- Vulnerabilities that require an attacker to already have unlocked-vault access or
  arbitrary code execution on the user's machine (game over at that point regardless of
  this app).
- Denial of service against your own local instance (e.g. crashing your own client).
- Findings from purely automated scanners without a demonstrated, working exploit against
  this codebase.

## Supported Versions

Quasar is pre-1.0 and does not yet maintain parallel release branches. Security fixes are
made against the latest release; please upgrade to the newest version before reporting to
confirm the issue is still present. Once 1.0 ships, this section will define which major
versions receive backported fixes.

## Known Dependency Advisories

Tracked, accepted risks in third-party dependencies — checked by `cargo audit` and
`cargo deny` in CI (`.github/workflows/ci.yml`) and suppressed with a documented rationale
in `src-tauri/.cargo/audit.toml` and `src-tauri/deny.toml` rather than silently ignored:

- **[RUSTSEC-2023-0071](https://rustsec.org/advisories/RUSTSEC-2023-0071)** ("Marvin
  Attack" timing side-channel in the `rsa` crate). Pulled in transitively by `russh`/
  `ssh-key` for RSA SSH key support; no fixed version exists upstream yet. The attack
  targets an RSA *decryption* oracle — Quasar only uses `rsa` via russh for SSH client
  auth, which *signs* a challenge rather than decrypting attacker-supplied ciphertext, so
  the specific timing oracle this advisory describes isn't reachable through that path.
  Re-evaluate when russh/ssh-key bump past a fixed `rsa` release. GitHub aliases:
  GHSA-c38w-74pg-36hr / GHSA-4grx-2x9w-596c (CVE-2023-49092, medium). This is what
  GitHub's Dependabot flags for `src-tauri/Cargo.lock`. Re-checked September 24, 2026:
  `rsa 0.10.0-rc.18` (the version in the lockfile) is still unpatched upstream.
- **[RUSTSEC-2024-0429](https://rustsec.org/advisories/RUSTSEC-2024-0429)** (unsoundness
  in `glib`'s `VariantStrIter`). Pulled in by Tauri's gtk-rs 0.18 stack on Linux
  (`glib 0.18.5`); it can't be upgraded from here. No crate in the tree (wry, tao,
  webkit2gtk, gtk, gio, muda, tauri) calls the affected iterator, and Quasar doesn't use
  glib directly. It goes away with Tauri's GTK4 migration. `cargo audit` reports unsound
  advisories as warnings only, so only `deny.toml` needs to ignore it.
- **[RUSTSEC-2026-0543](https://rustsec.org/advisories/RUSTSEC-2026-0543)** (`chrono`
  marked unmaintained). No vulnerability is reported; migrating Quasar's timestamp and
  cron handling to `jiff` or `time` is tracked separately. `cargo audit` reports
  unmaintained advisories as warnings only, so only `deny.toml` needs to ignore it.

## Temporary upstream updater pin

As of 2026-10-21, published `tauri-plugin-updater` 2.14.0 still requires `zip` 4
on Windows. ZIP's RUSTSEC-2026-0367, RUSTSEC-2026-0368 and RUSTSEC-2026-0369
advisories are fixed in ZIP 9. Quasar pins the updater to the immutable upstream
merge commit `ba98bfadc4c868c9a7e1a226c83af528e1f11b89`
([upstream PR #3698](https://github.com/tauri-apps/plugins-workspace/pull/3698)),
which updates that dependency to ZIP 9 without changing the updater API.
The npm updater remains on the matching 2.14 minor. The lockfile resolves ZIP
9.0.5; no ZIP advisory is ignored.

`src-tauri/deny.toml` permits only this upstream Git repository in addition to
crates.io; `Cargo.toml` pins the exact revision. Remove the patch and Git source
allowance together when a published updater includes ZIP 9, then rerun both
audits and the Windows/macOS/Linux bundle builds.

## Known Design Notes

A few things that look like vulnerabilities at first glance but are intentional — documented
here so reports about them can skip straight to "is the intentional handling actually safe":

- **`connect_ssh` (the interactive terminal path) returns raw connection errors to the
  frontend**, including resolved IPs and which phase (DNS/TCP/handshake) failed, instead of
  a sanitized message. This is deliberate — see `CLAUDE.md`'s IPC section — so users can
  self-diagnose connection issues. SFTP and scheduled-task SSH paths are sanitized.
- **`list_credentials` works without unlocking the vault.** It only returns metadata (name,
  type, username) — never secret material — so a locked vault still lets the UI show what
  credentials exist. `get_credential` and anything touching secret material requires the
  vault to be unlocked.
