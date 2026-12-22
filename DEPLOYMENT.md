# Deployment Rules

> Playbook hasil distilasi dari setup deployment repo `ig` (Rust backend + Next.js frontend
> → VPS via GitHub Actions + Docker Compose + Caddy). Pola ini portabel: tinggal ganti nama
> modul, image, dan path — aturannya tetap sama.

## 0. Prinsip utama

1. **Push ke `main` = deploy.** Tidak ada langkah manual; PR merge atau direct push sama-sama ship.
2. **Deploy hanya kode hijau.** Deploy workflow menjalankan ulang CI (reusable workflow) sebagai gate — check gagal = deploy diblokir.
3. **Build hanya yang berubah.** Change detection per-modul (`dorny/paths-filter`) menentukan CI job, image build, dan rollout. Modul yang tidak berubah tidak di-build ulang; containernya tidak disentuh (`:latest` tetap, `compose up -d` tidak recreate).
4. **Infra change tetap rollout.** Perubahan di `deploy/**` atau workflow-nya memicu rollout tanpa rebuild image (job `images` di-skip, job `deploy` tetap jalan via kondisi eksplisit — bukan `success()` default).
5. **Serialisasi.** `concurrency: group: deploy-production` — merge back-to-back mengantre, tidak balapan di VPS.
6. **Secrets tidak pernah masuk git.** Semua secret CI ada di repo secrets; semua secret app ada di `/opt/<app>/.env` di host.
7. **Satu pintu masuk.** Hanya edge (Caddy) yang publish port publik (80/443). Container app tidak punya published port sama sekali.
8. **Unreachable ≠ merah.** Kalau VPS tidak bisa di-SSH (misal sandbox pause/cooldown), rollout di-skip dengan notice — merge tetap hijau.

## 1. Struktur repo

```
repo/
├── backend/            # modul A (Dockerfile di dalamnya)
├── frontend/           # modul B (Dockerfile di dalamnya)
├── deploy/
│   ├── compose.yaml        # stack produksi (satu-satunya sumber kebenaran)
│   ├── compose.<mode>.yaml # override per mode deployment (mis. sandbox)
│   ├── Caddyfile           # edge TLS: Caddy terminate TLS (mode standar)
│   ├── Caddyfile.http      # mode sandbox: TLS di edge platform, Caddy HTTP saja
│   ├── .env.example        # template env produksi (committed)
│   └── setup.sh            # one-shot setup VPS dari mesin lokal
└── .github/workflows/
    ├── ci.yml              # reusable: jalan di PR DAN dipanggil deploy.yml
    └── deploy.yml          # build + push GHCR + rollout SSH
```

Aturan:

- Semua artefak deployment hidup di `deploy/`, bukan tersebar. `strip_components: 1` saat SCP sehingga isi `deploy/` langsung jadi isi `/opt/<app>/`.
- Setiap modul punya Dockerfile sendiri di foldernya (build context = folder modul).
- `.env.example` committed; `.env` gitignored — di local dan di VPS.

## 2. CI (`ci.yml`) — reusable gate

- Double-trigger: `on: pull_request` (deteksi sendiri perubahan) + `on: workflow_call` dengan input `backend_changed` / `frontend_changed` (default `'true'`) — push ke main mendapat hasil deteksi dari caller, jadi modul yang tidak berubah skip CI juga.
- Change detection memasukkan workflow file-nya sendiri ke filter (`'backend/**'` + `'.github/workflows/ci.yml'`) — edit CI = CI jalan, tidak ada perubahan yang lolos tanpa dicek.
- Job per modul, `if: needs.changes.outputs.<modul> == 'true'`.
- Isi gate minimal per modul:
  - backend: `fmt --check`, `clippy -D warnings`, `test`
  - frontend: `npm ci`, typecheck (`tsc --noEmit`), `npm run build` (build = gate paling jujur untuk Next.js)
- Semua dependency di-cache (rust-cache, setup-node cache, apt package cache).
- Gotcha network: GitHub runner apt mirror (`azure.archive.ubuntu.com`) bisa throttling ~50 kB/s — swap ke mirror cepat (`mirrors.edge.kernel.org`) + cache paket apt kalau build butuh cmake/libclang dsb.

## 3. Deploy workflow (`deploy.yml`)

Urutan job: `changes → checks (CI) → images → deploy`.

### 3.1 Change detection
- Satu job `changes` dengan `dorny/paths-filter@v3`, output: `backend`, `frontend`, `infra`.
- Filter `infra`: `deploy/**` + `deploy.yml` sendiri.
- Hasilnya dipakai bersama oleh semua job (CI gate, image build, kondisi rollout).

### 3.2 Images
- Registry: GHCR. Nama repo **harus lowercase**: `echo "name=${GITHUB_REPOSITORY,,}"`.
- Tag ganda: `:latest` + `:${{ github.sha }}` — latest untuk rollout, SHA untuk rollback.
- Login GHCR pakai `secrets.GITHUB_TOKEN` (permission `packages: write`).
- Cache build: `cache-from/cache-to: type=gha,scope=<modul>,mode=max` — scope per modul supaya cache tidak saling overwrite.
- `docker/setup-buildx-action` dulu, `docker/build-push-action@v6` per modul dengan `if:` perubahan.

### 3.3 Rollout (job `deploy`)
- **Kondisi eksplisit, bukan default:**
  ```yaml
  if: >-
    ${{
      !cancelled() &&
      needs.checks.result == 'success' &&
      (needs.images.result == 'success' || needs.images.result == 'skipped') &&
      (needs.changes.outputs.backend == 'true' ||
       needs.changes.outputs.frontend == 'true' ||
       needs.changes.outputs.infra == 'true')
    }}
  ```
  Alasan: `images` yang skip (infra-only change) tidak boleh memblokir rollout, tapi CI gagal/skip harus memblokir. Default GitHub (`success()`) memperlakukan skip sebagai gagal — jangan pakai.
- **Reachability check dulu**: `ssh ... true` dengan `BatchMode=yes`, `ConnectTimeout=20`. Gagal → output `deploy=false` + `::notice::` → job selesai hijau, bukan merah. SSH berhasil juga otomatis membangunkan mesin yang pause (wake-on-SSH).
- **Copy bundle** (`appleboy/scp-action`): hanya file compose + Caddyfile, `strip_components: 1`, target `$VPS_TARGET_PATH`.
- **Rollout** (`appleboy/ssh-action`, `script_stop: true`):
  ```bash
  cd "$DEPLOY_DIR"
  COMPOSE="docker compose"
  [ "$VPS_MODE" = "instabox" ] && cp Caddyfile.http Caddyfile && \
    COMPOSE="docker compose -f compose.yaml -f compose.instabox.yaml"
  $COMPOSE pull || true          # image GHCR private bisa gagal pull; build lokal tetap melayani
  $COMPOSE up -d --remove-orphans
  docker image prune -f
  ```
  `pull || true` penting: kalau repo/image private dan VPS tidak login GHCR, pull gagal tapi image lokal (dari setup awal) tetap jalan.

### 3.4 Repo secrets

| Secret           | Isi                                                        | Default        |
| ---------------- | ---------------------------------------------------------- | -------------- |
| `VPS_HOST`       | SSH host (domain gateway sandbox atau IP VPS)              | —              |
| `VPS_USER`       | SSH user (token gateway, atau user deploy)                 | —              |
| `VPS_SSH_KEY`    | Private key deploy (keypair khusus deploy-only)            | —              |
| `VPS_PORT`       | Port SSH                                                   | `22`           |
| `VPS_TARGET_PATH`| Direktori deploy di VPS                                    | `/opt/<app>`   |
| `VPS_MODE`       | `standard` atau `instabox` (sandbox: edge TLS, port ≥1024) | `standard`     |

Pola: semua punya fallback di workflow (`${{ secrets.VPS_PORT || 22 }}`) supaya setup VPS biasa tidak perlu set semua secret.

## 4. Dockerfile rules

Pola: **multi-stage, runtime seminimal mungkin, non-root, healthcheck-capable.**

- Build stage pakai image toolchain penuh (`rust:1-bookworm`, `node:20-slim`) + semua build dep. Toolchain **tidak pernah** ikut ke runtime.
- Runtime stage pakai image slim + hanya yang dipakai saat runtime:
  - backend: `ca-certificates` (wajib kalau app call API eksternal TLS) + `curl` (untuk healthcheck).
- **Selalu `USER` non-root**: backend `USER 65534:65534` (nobody), frontend `USER node`.
- `EXPOSE` port yang didengarkan; `ENTRYPOINT`/`CMD` exec-form (array), bukan shell-form.
- Layer caching: copy manifest dependency dulu (`package.json package-lock.json` → `npm ci`), baru copy source.
- Env saat build: `NEXT_TELEMETRY_DISABLED=1`; runtime `NODE_ENV=production`.

Gotcha yang sudah diketahui:

1. **Next.js `public/` harus di-COPY ke image runtime.** `next start` menyajikan `public/` dari disk — kalau tidak di-copy, favicon/manifest 404 di produksi walau build sukses.
2. **`BACKEND_URL` adalah build arg untuk Next.js** — rewrites/proxy dikompilasi ke `routes-manifest` saat build time, bukan dibaca saat runtime. Kalau proxy pindah ke runtime env, pastikan kodenya membaca env saat runtime (atau terima build arg).
3. Runtime Next.js perlu `package.json`, `next.config.ts`, `tsconfig.json`, `node_modules`, `.next`, `public/` — copy eksplisit satu-satu, jangan `COPY . .` di runtime stage.

## 5. Compose rules (`deploy/compose.yaml`)

- **Tidak ada published port untuk app.** Hanya edge yang expose `80:80`, `443:443`, `443:443/udp` (HTTP/3). App saling bicara via network compose internal (`BACKEND_URL: http://backend:8080`).
- **Healthcheck semua service.** Backend: `curl -fsS http://127.0.0.1:8080/health`. Frontend: `node -e "fetch(...)..."` (Node 20 punya fetch, tidak perlu curl). Setting: `interval 30s, timeout 5s, retries 3, start_period 15s`.
- **`depends_on` dengan `condition: service_healthy`** — frontend & edge nunggu backend sehat, bukan cuma start.
- **`restart: unless-stopped`** di semua service.
- **Rotasi log wajib** (tanpa ini json-file membesar tanpa batas):
  ```yaml
  logging: { driver: json-file, options: { max-size: "10m", max-file: "3" } }
  ```
- **Volume bernama untuk state edge** (`caddy_data`, `caddy_config`) — sertifikat TLS tidak re-issue tiap redeploy.
- **Validasi env di compose**: `DOMAIN: ${DOMAIN:?DOMAIN missing — set it in /opt/<app>/.env}` — stack gagal jelas, bukan silent misconfig.
- **Host `.env` = single source of truth secret app**: mount `./.env:/app/.env`. Kalau app perlu menulis ulang env-nya (mis. renew token/cookie), file harus writable oleh uid container: `chown 65534:65534 /opt/<app>/.env`. Renewal bertahan antar restart dan redeploy.
- Override per mode pakai field `!override` (compose spec) untuk replace list, bukan merge:
  ```yaml
  services:
    caddy:
      ports: !override
        - "8080:80"
  ```

## 6. Caddy (edge)

- `{$DOMAIN}` diinject dari env compose (yang baca dari `.env`). Caddy otomatis dapet + renew Let's Encrypt, dan serve HTTP/3.
- Routing: path backend eksplisit duluan (`handle /api/*`, `handle /download { reverse_proxy backend:8080 }`), sisanya catch-all `handle { reverse_proxy frontend:3000 }`.
- `encode zstd gzip` selalu.
- Dua varian:
  - `Caddyfile` (standar): `{$DOMAIN} { ... }` — Caddy terminate TLS.
  - `Caddyfile.http` (sandbox/platform edge-TLS): `:80 { ... }` — platform terminate TLS di edge, forward HTTP; deploy script meng-copy yang sesuai jadi `Caddyfile`.

## 7. Dua mode deployment

| Aspek          | `standard` (VPS sendiri)          | `instabox` / sandbox              |
| -------------- | --------------------------------- | --------------------------------- |
| TLS            | Caddy (Let's Encrypt otomatis)    | Edge platform; Caddy HTTP saja    |
| Port publik    | 80/443 (publish di compose)       | ≥1024 (mis. 8080), dipublish via panel |
| Compose        | `compose.yaml`                    | `+ compose.instabox.yaml` (override port) |
| Caddyfile      | `Caddyfile` ({$DOMAIN})           | `Caddyfile.http` di-copy jadi `Caddyfile` |
| Deploy dir     | `/opt/<app>`                      | `/opt/<app>/deploy` (kalau platform punya layout sendiri) |

Mode dipilih lewat satu secret (`VPS_MODE`) — satu workflow, dua target.

## 8. Setup VPS one-shot (`deploy/setup.sh`)

Dijalankan dari mesin lokal, idempotent, urutannya:

1. Install docker (`curl -fsSL https://get.docker.com | sudo sh`) + `usermod -aG docker`.
2. `rsync` source ke VPS — **exclude `.git`, `node_modules`, artefak build, dan semua `.env*`** (secrets lewat jalur terpisah).
3. Build image di VPS (fallback/seed pertama — CI selanjutnya yang push image).
4. Tulis `.env` via temp file, upload, `chown` ke uid container, `docker compose up -d`.
5. Print status + reminder snapshot (sandbox bisa di-reset).

Aturan tambahan VPS:

- UFW: buka hanya `OpenSSH`, `80,443/tcp`, `443/udp`; enable.
- Kalau repo/image private: login GHCR di VPS dengan PAT `read:packages` (`docker login ghcr.io --password-stdin`), atau andalkan `compose pull || true` + build lokal.
- DNS A record `DOMAIN` → VPS sebelum deploy pertama.

## 9. Operasional

- **Rollback:** cari image SHA sebelumnya (`docker images | grep <app>`), `docker tag <old-sha> ghcr.io/.../<modul>:latest`, `docker compose up -d <modul>`. Karena setiap build di-tag SHA, rollback tidak perlu re-build.
- **Status:** `docker compose ps` (healthcheck terlihat di sini).
- **Log:** `docker compose logs <service>` — sudah dirotasi, aman diakses kapan pun.
- **Deploy ditahan?** Kalau host unreachable (sandbox cooldown), merge tetap masuk `main` hijau; rollout berikutnya (push apa pun) akan mengejar. Tidak ada mekanisme "deploy ulang manual" terpisah — push ke main adalah trigger.

## 10. Checklist adaptasi ke project baru

- [ ] Ganti nama modul & path di filter `paths-filter` (kedua workflow) + tambah/hapus modul sesuai struktur.
- [ ] Ganti image GHCR ke `<owner>/<repo>` (lowercase) di workflow & compose.
- [ ] Ganti `VPS_TARGET_PATH` default `/opt/<app>` di semua tempat.
- [ ] Port internal disesuaikan (backend 8080, frontend 3000 di sini) di: Dockerfile, compose healthcheck, Caddyfile, env `BACKEND_URL`.
- [ ] Healthcheck per service disesuaikan tooling runtime-nya (curl / node fetch).
- [ ] Routing Caddyfile: daftar path backend eksplisit (API + endpoint khusus seperti `/download`), sisanya ke frontend.
- [ ] Set 6 repo secrets; set `VPS_MODE` kalau target sandbox.
- [ ] `.env.example` di `deploy/` di-update; pastikan `.env` gitignored.
- [ ] Kalau ada env yang dikonsumsi saat build (Next rewrites): jadikan build arg + set default runtime env di image.
- [ ] Kalau app menulis ulang `.env`-nya sendiri (token renewal): pastikan mount + `chown` uid sesuai user container.
- [ ] Update badge CI di README ke workflow `deploy.yml` repo baru.
- [ ] Setup awal VPS: jalankan `deploy/setup.sh`, lalu snapshot.
