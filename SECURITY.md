# Security Policy

## Reporting a Vulnerability

Please **do not** report security vulnerabilities through public GitHub issues.

Instead, use **GitHub Private Vulnerability Reporting** (under the repository's **Security** tab -> **Advisories** -> **Report a vulnerability**) and include:

- Affected component (`pergamon-core`, `pergamon-build`, `pergamon-server`, `pergamon-cli`, `pergamon-get`, or `deploy/`).
- Steps to reproduce or a minimal proof of concept.
- Potential impact (e.g., XSS, CSRF bypass, path traversal, memory exhaustion / DoS on Pi 3, signature/hash verification bypass).

We will acknowledge receipt promptly and coordinate a fix before public disclosure.

## Security Model & Hardening Notes

Pergamon is designed for trusted local networks (LAN) and off-grid community hotspots, with defense-in-depth built in:

- **Admin endpoints**: Configure `[server] admin_token` (or `PERGAMON_ADMIN_TOKEN`) on any LAN-exposed or hotspot deployment to gate `/admin/*` actions (pack rescan, model verification, sneakernet sync import/export). Keep `pergamon.toml` at mode `0640` (`root:pergamon`); `pergamon config show` automatically redacts `admin_token`.
- **Browser defenses**: `pergamon-server` enforces global Content-Security-Policy (`CSP`), `X-Content-Type-Options: nosniff`, origin/CSRF checks on state-changing requests, HTML/SVG sanitization in pack builders and Markdown rendering, and Argon2id + backoff for optional local profile PINs.
- **Pack & download integrity**: Every `.perg` pack carries BLAKE3 block, blob, and table integrity hashes verified by `pergamon verify`. `pergamon-get` verifies every downloaded file against its BLAKE3 digest and supports Ed25519 manifest signature verification (`--public-key`).
- **Resource bounds**: Decompression allocations, SQLite caches, open pack handles, and upload/sync streams are strictly bounded to prevent OOM on 512 MB–1 GB Raspberry Pi boards.
- **Systemd isolation**: The shipped [deploy/systemd/pergamon.service](./deploy/systemd/pergamon.service) runs as an unprivileged `pergamon` user with `ProtectSystem=strict`, `NoNewPrivileges=true`, and read-only mounts for `/mnt/pergamon/packs` and `/mnt/pergamon/models`.
