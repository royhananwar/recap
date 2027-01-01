# Security Policy

Recap is a local-first tool: by default it makes no network calls, and your activity history stays in a SQLite database on your machine. The opt-in paths that can talk to the network are the GitHub collector (`gh api`), the GitLab collector (`glab api`) and the LLM recap provider (your configured OpenAI-compatible endpoint).

## Reporting a vulnerability

Please **do not** open a public issue for security problems. Use GitHub's private vulnerability reporting:

1. Go to the repository's **Security** tab → **Report a vulnerability**, or open <https://github.com/royhananwar/recap/security/advisories/new>.
2. Describe the issue, affected version/commit, and steps to reproduce or a proof of concept.
3. Do not include real API keys, tokens or personal transcripts in the report — use redacted examples.

You can expect an initial acknowledgement within a few days. Please give the maintainer a reasonable window to release a fix before publicly disclosing the issue.

## Scope and known limitations

- **API keys** are resolved per endpoint from `RECAP_LLM_API_KEY`, an optional `api_key_env`, the macOS Keychain (macOS only), or a `0600` key file in a `0700` directory (Linux and macOS fallback); they are never written to `config.toml` or logs. `security add-generic-password -w <key>` still passes the key in process arguments for the short lifetime of that call — a known limitation tracked for a future PTY/FFI-based fix.
- **Trace and error output** is scrubbed of the literal API key and common secret patterns, and endpoint URLs with embedded credentials are rejected/hidden. If you find a way to make a key appear in stdout, stderr, traces or the config file, that is a security bug — report it privately.
- **Blood 0.0.30 is pre-alpha**: `std.crypto` and the crypto/TLS packages are explicitly unaudited by the Blood project. Recap uses `tls.awslc`/`crypto.awslc` (AWS-LC) for HTTPS; the ownership checker has known gaps upstream. Treat this as a young toolchain and review what you run.
- **Collector data**: collectors read local stores read-only (or via a temporary snapshot copy for locked SQLite files) and never write to them. A collector that modifies or leaks source-tool data is a security bug.
- **Supported versions**: only the latest `main` is supported for security fixes while the project is pre-1.0.
