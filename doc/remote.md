# Remote filesystem (SSH/SFTP)

Every file tool works on remote files over SSH. The support is always compiled in; there is
no feature flag. Implementation: `src/mcp/fs/remote.rs`.

## Model

`parse_path_source` turns every path into `PathSource::Local` or
`PathSource::Remote` (`ssh://`, `sftp://`). `resolve_path_source(path,
workdir)` resolves local paths against the workdir. With a remote workdir
(`--path ssh://…`), *relative* paths become remote paths too. They are
joined with `/` by hand, never with `PathBuf::join` (it inserts
`\` on Windows and corrupts URLs). IPv6 hosts (`ssh://user@[::1]:2222/path`)
work.

## URL grammar

- `ssh://user@host:port/path` · `sftp://…` — same handling.
- Defaults: port 22, user `$USER` (or `root`); both overridden by
  `~/.ssh/config` when not explicit in the URL.
- No path, or `/~` / `/~/x`, means the login home (matches `ssh host` /
  `scp host:`); `sftp_path()` maps `/~` → `.` and `/~/x` → `x` because SFTP
  resolves relatives against the login home. Other absolute paths pass through.

## OpenSSH config

Octofs asks the local `ssh` client for the settings of a host (`ssh -G`), so aliases,
`Include` and `Match` in `~/.ssh/config` work. If `ssh -G` fails or takes more than
5 seconds, or there is no `ssh` client, Octofs reads `~/.ssh/config` itself and ignores
`Include` and `Match`. It uses `HostName`, `User`,
`Port`, `IdentityFile` (entries accumulate), `IdentityAgent`, and a single `ProxyJump`.
Multi-hop ProxyJump and `ProxyCommand` are rejected with a clear error. Explicit URL
values win over config.

## Authentication

Octofs tries the same things as the `ssh` CLI, agent first: the host's `IdentityAgent` (e.g.
1Password), else `$SSH_AUTH_SOCK`. Then it tries key files: `--ssh-key` if given, the
host's `IdentityFile` entries, then the `~/.ssh` defaults (`id_ed25519`, `id_ecdsa`,
`id_rsa`, in that order). When the config names no `IdentityFile`, `ssh -G` returns
OpenSSH's own default list, and that order comes first. Passphrase-protected key files are
unsupported; use an agent. On failure the error lists why each method failed.

**RSA keys are not supported at all**: the Rust `rsa` crate has no release
with the Marvin-attack fix (RUSTSEC-2023-0071), so russh is built with
`default-features = false` and the `ring` backend (also because Alpine/musl
release builds have no cmake — `aws-lc-rs` needs it). ed25519/ecdsa keys and
host keys work. Do not "fix" either choice.

## Host keys & connection pool

Host keys are verified against `~/.ssh/known_hosts` with OpenSSH
`accept-new` policy: an unknown host is recorded (trust-on-first-use), while a key
that differs from the recorded one of the same type, or any check error, stops the
connection. A key of a type not yet recorded for the host counts as unknown. Octofs keeps
one session per host, port and user and shares it between tools; a dead
connection is dropped and replaced. The pool lock is deliberately held while a
connection is set up, to avoid duplicate connections and repeated agent prompts.

## Limits

`shell` always runs locally and fails on a remote workdir; there is no
remote command execution. Everything that works on files (`view`, `text_edit`,
`batch_edit`, directory listings, content search) works
remotely, with remote listing quirks handled in `fs/directory.rs`. Remote writes go
straight to the file, not through a temp file and rename as local edits do, so a
connection lost mid-write can leave it incomplete. The
structural read modes work remotely too — outline (`flags: "s"`), AST search
(`ast: true`) and the `symbol` tool's `definition`/`references` each walk the remote tree
(`fs/structure.rs`, `fs/ast.rs`, `fs/symbols.rs`); like every search, they
walk the whole tree unless `max_depth` bounds them. The `symbol` graph relations
(`callers`, `callees`, `supertypes`, `subtypes`, `imports`, `imported_by`, `path`)
are local only and fail with guidance on an `ssh://` path or remote workdir. See
[code-exploration.md](code-exploration.md#limits).
