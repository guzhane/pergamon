# Deploying Pergamon on Raspberry Pi & Linux

This guide covers installing Pergamon as a hardened, low-footprint systemd service backed by an external USB drive, advertising it on the LAN via Avahi/mDNS (`pergamon.local`), co-existing cleanly with `ember native` and other Pi services, running integrity checks and sneakernet sync, and optionally adding a local `llama-server` Keeper sidecar.

---

## 1. Install the Static Binaries

Each GitHub Release tarball ships both static Linux binaries (`pergamon` and `pergamon-get`) plus `SHA256SUMS.txt`. Choose the archive matching your host architecture:

| Target | Hardware Examples | Release Archive |
| :--- | :--- | :--- |
| `armv7-unknown-linux-musleabihf` | Raspberry Pi 2 / Pi 3 / Pi Zero 2 W (32-bit OS) | `pergamon-<version>-armv7-unknown-linux-musleabihf.tar.gz` |
| `aarch64-unknown-linux-musl` | Raspberry Pi 3 / 4 / 5 / Pi Zero 2 W (64-bit OS), ARM64 SBCs | `pergamon-<version>-aarch64-unknown-linux-musl.tar.gz` |
| `x86_64-unknown-linux-musl` | Mini PCs, laptops, homelab servers | `pergamon-<version>-x86_64-unknown-linux-musl.tar.gz` |

Check your architecture with `uname -m`, verify the tarball against `SHA256SUMS.txt`, extract it, and install both `pergamon` and `pergamon-get` to `/usr/local/bin/`:

```bash
# Example for 64-bit Raspberry Pi OS (aarch64)
VERSION="v0.1.0"
TARGET="aarch64-unknown-linux-musl"
ARCHIVE="pergamon-${VERSION}-${TARGET}.tar.gz"

sha256sum -c --ignore-missing SHA256SUMS.txt
tar -xzf "${ARCHIVE}"
sudo install -m 0755 "pergamon-${VERSION}-${TARGET}/pergamon" /usr/local/bin/pergamon
sudo install -m 0755 "pergamon-${VERSION}-${TARGET}/pergamon-get" /usr/local/bin/pergamon-get

# Verify the installation
pergamon --version
pergamon-get --help
```

If building from source on the target (or cross-compiling):

```bash
cargo build --release --bin pergamon --bin pergamon-get
sudo install -m 0755 target/release/pergamon /usr/local/bin/pergamon
sudo install -m 0755 target/release/pergamon-get /usr/local/bin/pergamon-get
```

---

## 2. Create the `pergamon` User & Configuration

Run Pergamon under a dedicated, unprivileged system account:

```bash
sudo useradd \
  --system \
  --no-create-home \
  --shell /usr/sbin/nologin \
  pergamon
```

Create `/etc/pergamon/pergamon.toml` (starting from `pergamon.example.toml`). For any LAN-exposed or off-grid hotspot deployment, set `[server] admin_token` (a random 32-hex secret) to gate `/admin/*` endpoints (rescan, model verification, sneakernet sync import/export):

```bash
sudo mkdir -p /etc/pergamon
ADMIN_TOKEN="$(openssl rand -hex 16)"
sudo tee /etc/pergamon/pergamon.toml >/dev/null <<EOF
# Hardware profile presets: "pi-zero", "pi3", "pi4", "pi5", "desktop"
profile = "pi3"

[server]
bind = "0.0.0.0"
port = 8080
# Protects /admin/* via web unlock cookie, Authorization: Bearer, or X-Pergamon-Admin-Token.
# Can also be supplied via PERGAMON_ADMIN_TOKEN.
admin_token = "${ADMIN_TOKEN}"

[storage]
packs_dir = "/mnt/pergamon/packs"
data_dir = "/mnt/pergamon/data"
models_dir = "/mnt/pergamon/models"

[keeper]
enabled = false
timeout_secs = 60
EOF
sudo chown -R root:pergamon /etc/pergamon
sudo chmod 0640 /etc/pergamon/pergamon.toml
printf 'Saved Pergamon admin token: %s\n' "${ADMIN_TOKEN}"
```

Keep `/etc/pergamon/pergamon.toml` at mode `0640` (`root:pergamon`) whenever `admin_token` is configured. `pergamon config show` automatically redacts `server.admin_token` in its output.

Validate the resolved configuration before starting the service:

```bash
sudo -u pergamon /usr/local/bin/pergamon config show --config /etc/pergamon/pergamon.toml
```

---

## 3. Format & Auto-Mount the External USB Drive

Store immutable `.perg` packs, mutable SQLite library data, and optional GGUF models on a dedicated USB SSD/HDD labeled `PERGAMON`.

### Format (new drive only — destructive!)

Identify the partition with `lsblk -f`, then format as `ext4` with the `PERGAMON` label:

```bash
# Replace /dev/sda1 with your actual USB partition
sudo mkfs.ext4 -L PERGAMON /dev/sda1
```

### Mount point & `/etc/fstab`

```bash
sudo mkdir -p /mnt/pergamon
```

Add the following line to `/etc/fstab` so the Pi auto-mounts the drive by label on boot and never hangs startup if the drive is disconnected:

```fstab
LABEL=PERGAMON  /mnt/pergamon  ext4  defaults,noatime,nofail,x-systemd.device-timeout=30  0  2
```

Mount it and create the directory layout with least-privilege permissions:

```bash
sudo mount -a
sudo mkdir -p /mnt/pergamon/{packs,data,models}
sudo chown root:pergamon /mnt/pergamon /mnt/pergamon/packs /mnt/pergamon/models
sudo chmod 0755 /mnt/pergamon /mnt/pergamon/packs /mnt/pergamon/models
sudo chown pergamon:pergamon /mnt/pergamon/data
sudo chmod 0750 /mnt/pergamon/data
```

Because `deploy/systemd/pergamon.service` declares `RequiresMountsFor=/mnt/pergamon`, systemd automatically waits for `/mnt/pergamon` to finish mounting before starting Pergamon.

---

## 4. Install the Systemd & Avahi/mDNS Units

### Systemd service

```bash
sudo install -m 0644 deploy/systemd/pergamon.service /etc/systemd/system/pergamon.service
sudo systemctl daemon-reload
sudo systemctl enable --now pergamon
sudo systemctl status pergamon
```

### Avahi / mDNS (`pergamon.local`)

Install Avahi and the Pergamon service advertisement:

```bash
sudo apt-get update && sudo apt-get install -y avahi-daemon avahi-utils
sudo install -m 0644 deploy/avahi/pergamon.service /etc/avahi/services/pergamon.service
sudo systemctl enable --now avahi-daemon
sudo systemctl reload avahi-daemon
```

- **Dedicated host**: set the Pi's hostname to `pergamon` so `http://pergamon.local:8080` resolves automatically across the LAN:
  ```bash
  sudo hostnamectl set-hostname pergamon
  ```
- **Shared host (co-existing with another hostname)**: keep your existing hostname (e.g., `ember-pi.local`) and access Pergamon via `http://<hostname>.local:8080`, or publish an extra `pergamon.local` alias via `/etc/avahi/hosts` (mapping the Pi's static LAN IP to `pergamon.local`).

Verify mDNS discovery from any machine on the LAN:

```bash
avahi-browse -rt _http._tcp
```

You should see `Pergamon Offline Library` advertised on port `8080` with TXT records `path=/` and `version=1`.

---

## 5. Co-existing Cleanly with `ember native` (and Other Pi Services)

Pergamon is designed to share a Raspberry Pi with `ember native` or other always-on LAN services without starving them of CPU, I/O, or RAM:

- **Memory ceiling**: `MemoryHigh=96M` throttles gently and `MemoryMax=128M` enforces a hard cgroup cap on Pi Zero / Pi 3 (scale `MemoryMax` to `256M` on Pi 4 or `512M` on Pi 5/desktop).
- **CPU & I/O courtesy**: `Nice=10`, `IOSchedulingClass=best-effort`, and `IOSchedulingPriority=6` yield to higher-priority interactive workloads.
- **Read-only packs & models**: `ProtectSystem=strict` + `ReadOnlyPaths=-/mnt/pergamon/packs -/mnt/pergamon/models` prevents accidental writes to your archive while tolerating optional directories that do not exist yet.

### Port Assignment

By default Pergamon listens on `0.0.0.0:8080`. If `ember native` or another service already binds `8080`, pick a free port in `/etc/pergamon/pergamon.toml`:

```toml
[server]
bind = "0.0.0.0"   # Use "127.0.0.1" if only accessed through a local reverse proxy
port = 8090
```

Update `<port>8090</port>` in `/etc/avahi/services/pergamon.service` to match, then restart both units:

```bash
sudo systemctl restart pergamon avahi-daemon
```

### Reverse Proxy: Caddy

To serve Pergamon on port 80/443 alongside `ember native` on the same Pi, set `bind = "127.0.0.1"` in `pergamon.toml` and add a block to `/etc/caddy/Caddyfile`:

```caddyfile
http://pergamon.local {
    reverse_proxy 127.0.0.1:8080 {
        # Flush immediately so Keeper SSE token streaming works smoothly
        flush_interval -1
    }
}
```

### Reverse Proxy: Nginx

Add a virtual host in `/etc/nginx/sites-available/pergamon.conf` and symlink it into `sites-enabled/`:

```nginx
server {
    listen 80;
    server_name pergamon.local;

    # Allow community uploads up to 256 MB
    client_max_body_size 256M;

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;

        # Required for Keeper SSE streaming and efficient byte-range media streaming
        proxy_buffering off;
        proxy_read_timeout 300s;
    }
}
```

### Verifying the Memory Budget

Confirm Pergamon stays well inside its 128 MiB cap (`< 64 MiB` idle on `pi3`):

```bash
systemctl status pergamon
# Look for the "Memory:" line (e.g., Memory: 24.6M (high: 96.0M max: 128.0M))

ps -o pid,rss,vsz,ni,comm -C pergamon
```

---

## 6. Bit-Rot Integrity Verification & Sneakernet Sync

### Verifying Pack Integrity (`pergamon verify`)

Every `.perg` pack stores BLAKE3 chunk hashes, a pack `root_hash`, and digests for companion `.media/` files. Run a full verification across your USB drive after copying new packs and periodically to detect storage bit-rot:

```bash
pergamon verify /mnt/pergamon/packs
```

You can also verify a single pack:

```bash
pergamon verify /mnt/pergamon/packs/medical-reference.perg
```

A non-zero exit code indicates corrupted blocks or missing/altered media files. Consider scheduling a monthly scrub via `cron` or a systemd timer:

```bash
# Example root crontab entry (first Sunday of every month at 03:00)
0 3 1-7 * 0 [ "$(date +\%u)" = "7" ] && /usr/local/bin/pergamon verify /mnt/pergamon/packs >> /var/log/pergamon-verify.log 2>&1
```

### Sneakernet Sync (`pergamon sync export` / `import`)

Two disconnected Pergamon nodes can exchange local wiki articles, revisions, public annotations, and public uploads using a BLAKE3-verified `.perg-delta` bundle on a USB thumb drive. Private notes, private uploads, and profile PIN hashes are never exported.

**On Node A (export to USB):**

```bash
sudo -u pergamon /usr/local/bin/pergamon sync export \
  --data /mnt/pergamon/data \
  --output /mnt/usb/node-a-$(date -u +%Y%m%d).perg-delta
```

Optional flags:
- `--since 2026-01-01T00:00:00Z` — incremental export of records updated since an ISO-8601 UTC timestamp.
- `--no-uploads` — omit public uploaded files to keep the bundle small.

**On Node B (verify & merge from USB):**

```bash
sudo -u pergamon /usr/local/bin/pergamon sync import \
  --data /mnt/pergamon/data \
  --input /mnt/usb/node-a-20261213.perg-delta
```

Concurrent edits to the same wiki article on both nodes are preserved non-destructively with conflict markers and full revision history. Bundles can also be exported and imported through the web Admin UI.

---

## 7. Optional Local `llama-server` Keeper Sidecar (Tiers 0–4)

Pergamon's core server has zero AI dependencies. When `[keeper] enabled = false` or the sidecar is offline, all Keeper UI controls hide automatically. To enable grounded, citation-enforced Q&A, run `llama-server` (from `llama.cpp`) as a separate systemd sidecar sized to your hardware tier.

### Hardware Tiers & Recommended Models

| Tier | Target Hardware | Sidecar RAM | Recommended GGUF (`Q4_K_M` / `IQ4_NL`) | `pergamon.toml` | Recommended `llama-server` Flags |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Tier 0** (Pure Index) | Pi Zero 2 W (512 MB), ultra-minimal | 0 MB | *None* (FTS5 + BM25 only) | `profile = "pi-zero"`, `enabled = false` | *Do not run sidecar* |
| **Tier 1** (Micro Keeper) | Pi 3 (1 GB) | ~150–450 MB | `SmolLM2-360M`, `Qwen2.5-0.5B`, `Qwen3-0.6B` | `profile = "pi3"`, `tier = "tier1"` | `-c 1024 -t 3 --mlock` |
| **Tier 2** (Compact Keeper) | Pi 4 / Pi 5 (4 GB) | ~1.0–2.2 GB | `Llama-3.2-1B/3B`, `Gemma-3-1B`, `Qwen2.5-1.5B/3B` | `profile = "pi4"`, `tier = "tier2"` | `-c 4096 -t 4` |
| **Tier 3** (Scholar Keeper) | Pi 5 (8–16 GB), Mini PC, Laptop | ~5.0–10 GB | `Qwen2.5-7B/14B`, `Llama-3.1-8B`, `Gemma-3-12B` (+ `.perg-vec` embeddings) | `profile = "pi5"`, `tier = "tier3"` | `-c 8192 -t 4` |
| **Tier 4** (Archivist Suite) | Homelab / Desktop / GPU (16 GB+) | 16 GB+ | 32B+ LLM + optional Whisper, Opus-MT/NLLB, Vision-Language specialists | `profile = "desktop"`, `tier = "tier4"` | `-c 16384 -ngl 99` |

Place GGUF files in `/mnt/pergamon/models/` so Pergamon's Admin UI model registry can inspect and BLAKE3-verify them.

### Example `pergamon-keeper.service` Unit

Create `/etc/systemd/system/pergamon-keeper.service` (adjust `-m`, `-c`, `-t`, and `MemoryMax` for your tier — example below is **Tier 2** on a 4 GB Pi 4/5):

```ini
[Unit]
Description=Pergamon Library Keeper (llama-server sidecar)
After=network-online.target local-fs.target
RequiresMountsFor=/mnt/pergamon

[Service]
Type=simple
User=pergamon
Group=pergamon
ExecStart=/usr/local/bin/llama-server \
  -m /mnt/pergamon/models/qwen2.5-1.5b-instruct-q4_k_m.gguf \
  --host 127.0.0.1 \
  --port 11434 \
  -c 4096 \
  -t 4
Restart=on-failure
RestartSec=10

# Lower priority than interactive services; scale MemoryMax to your hardware tier
Nice=15
MemoryMax=2G

NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ReadOnlyPaths=/mnt/pergamon/models

[Install]
WantedBy=multi-user.target
```

Enable the sidecar and point Pergamon at it in `/etc/pergamon/pergamon.toml`:

```toml
[keeper]
enabled = true
tier = "tier2"
endpoint = "http://127.0.0.1:11434"
model = "qwen2.5-1.5b-instruct-q4_k_m"
timeout_secs = 60

# Optional (Tier 3/4 hybrid semantic search with .perg-vec sidecars):
# Point to a dedicated local HTTP embedding server (e.g., llama-server --embeddings
# on port 11435) if your chat endpoint does not serve an embedding model.
# Environment overrides: PERGAMON_KEEPER_EMBEDDING_ENDPOINT, PERGAMON_KEEPER_EMBEDDING_MODEL
# embedding_endpoint = "http://127.0.0.1:11435"
# embedding_model = "nomic-embed-text-v1.5"
```

Note that `endpoint` and `embedding_endpoint` must use `http://` (local loopback or trusted LAN) and when `embedding_model` is configured, its model name should match the model used to generate your `.perg-vec` sidecars.

Then reload and start:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now pergamon-keeper
sudo systemctl restart pergamon
```

> **Tip (LAN Offload):** If your Pergamon Pi is a Tier 0/1 board (e.g., Pi Zero 2 W or Pi 3) on a LAN with a stronger Tier 3/4 workstation, you can run `llama-server` on the workstation and set `[keeper] endpoint = "http://<workstation-ip>:11434"` in `/etc/pergamon/pergamon.toml`. When the workstation is powered off, Pergamon gracefully falls back to pure FTS5 search.
