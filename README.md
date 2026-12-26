# AutoCatalog-Whatsapp

**Self-hostable, zero-markup Google Sheets to WhatsApp Catalog Bot in a single lean Rust binary.**

Connect a published Google Sheet or SQLite catalog to Meta's WhatsApp Cloud API (`v22.0`) with instant English, Hindi (`हिंदी`), Hinglish, Tamil (`தமிழ்`), and Tanglish replies, real **Gemini 2.5 Flash** grounded AI recommendations, persistent SQLite state, fail-closed webhook security, and a built-in **4-Tab Merchant Studio** (Chat Simulator, WhatsApp Setup, Catalog Manager, AI Assistant).

---

## Why AutoCatalog?

- **0% BSP Markup:** Connects directly to Meta's WhatsApp Cloud API instead of paying ₹1,500-₹6,500/mo plus message markups to third-party BSPs. Meta's first 1,000 customer-initiated service conversations per month are free.
- **Dual Catalog Reply Mode (No Commerce Manager Required):**
  - **Zero-Setup Card Mode (default when `CATALOG_ID` is blank):** Replies with crisp formatted product cards (name, price, SKU, stock, description, optional image & UPI link) straight from Google Sheets. Go live in 5 minutes without touching Meta Commerce Manager.
  - **Native Meta Catalog Mode (when `CATALOG_ID` is set):** Sends native WhatsApp interactive `product` and `product_list` cards linked to your Commerce Manager catalog.
- **Built-In 4-Tab Merchant Studio (`GET /`):**
  - **Chat Simulator:** Try English, Hindi, Hinglish, Tamil, and Tanglish queries (`bhai 500 ke andar gift dikhao`, `kurti under 500`, `shrt`, `SKU-105`), inspect exact Meta Cloud API `v22.0` JSON payloads, and verify AI grounding badges.
  - **WhatsApp Cloud API Setup:** Live Webhook Callback URL with 1-click copy, Meta Developer Console credential form saved masked in SQLite (`merchant_settings`), zero-restart hot-switching between **Simulator Mode** and **Live Meta Cloud API Mode**, and a live **Verify Connection & Send Test WhatsApp Message** tester calling Meta Graph API `v22.0`.
  - **Catalog Manager:** Connect and live-sync any published **Google Sheet CSV URL** (SSRF-hardened with DNS IP pinning and redirect checks), Add/Edit/Delete products directly in SQLite (`catalog_items`) with instant updates to both the bot and simulator, bulk CSV import, and 1-click **Export Meta Commerce Manager CSV**.
  - **AI Sales Assistant (Gemini 2.5 Flash):** Configure a Gemini API key (env `GEMINI_API_KEY` or masked in SQLite), model (`gemini-2.5-flash`), and store persona/tone. Customer queries are prompt-injection isolated and strictly post-check verified against live catalog SKUs and prices, with automatic fallback to fast deterministic keyword/price/typo search when disabled or unreachable.
- **Hardened Single-Binary Rust (`#![forbid(unsafe_code)]`):**
  - Lean ~5 MB binary, <50ms cold start, ~10 MB RAM on free-tier hosting (Render Free, Fly.io, `$3` VPS).
  - Constant-time HMAC-SHA256 (`X-Hub-Signature-256`) and constant-time `VERIFY_TOKEN` verification; fails closed on startup if secrets are missing in production mode.
  - Iterates every `entry[].changes[].value.messages[]` batch with SQLite `message.id` idempotency deduplication and immediate HTTP `200` webhook ACK.
  - Keyed per-sender (`message.from`) rate limiting instead of single-customer per-IP throttling that breaks Meta's shared webhook egress IPs, paired with pre-authentication failed-auth penalties and high-ceiling ingress caps that reject abusive unsigned floods before body buffering.
  - Single-flight Google Sheets CSV cache with automatic stale-cache fallback on outages and rate-limited WhatsApp admin alerts.
  - Persistent SQLite storage (`PRAGMA journal_mode = WAL`, `PRAGMA synchronous = FULL`, `PRAGMA secure_delete = ON`): every accepted webhook message is fsync-committed to `processed_messages` before returning HTTP `200` (assuming the underlying persistent disk honors fsync), clears sender/body payload fields on completion, automatically self-heals halted senders after transient write errors (surfaced on `GET /health`), and stores per-user EN/HI/TA preferences under SHA-256 hashed sender keys (`user_languages`).

---

## Quick Start (Try the Interactive Simulator Locally in 10 Seconds)

No Meta developer account or Google Sheet required to test locally:

```bash
# Run from source with the bundled 12-item Indian SMB sample catalog
SIMULATOR_ONLY=true cargo run --release
```

Open `http://localhost:3000` to test EN/HI/TA replies, price filters (`kurti under 500`), typo matching (`shrt`), exact SKU search (`SKU-105`), and custom pasted CSVs.

Or run via Docker:

```bash
docker build -t autocatalog-whatsapp .
docker run --rm -p 3000:3000 -e SIMULATOR_ONLY=true autocatalog-whatsapp
```

---

## Google Sheets Schema

Create a Google Sheet and publish it via **File > Share > Publish to web > Comma-separated values (.csv)**.

### Required Columns (Original Parity)

| Column | Description |
|---|---|
| `sku` | Unique product SKU (matches Meta `product_retailer_id` if using Commerce Manager) |
| `name` | Product title |
| `category` | Category label (e.g. `Apparel`, `Groceries`, `Footwear`) |
| `description` | Short product details |
| `keywords` | Extra search terms (English, Hinglish, Tanglish, synonyms) |

### Optional Columns (Zero-Setup Card Mode)

| Column | Description |
|---|---|
| `price` | Numeric price (e.g. `449` or `₹449`), enables queries like `kurti under 500` |
| `currency` | Currency code (defaults to `INR` -> `₹`) |
| `stock` | Quantity available (`0` displays localized Out of Stock) |
| `image_url` | Optional `https://` product image URL for single-product WhatsApp image cards |
| `upi_link` | Optional `upi://` or `https://` payment link displayed on single-product cards |

See [`assets/sample_catalog.csv`](assets/sample_catalog.csv) for a complete ready-to-import example.

---

## Meta WhatsApp Cloud API Production Setup

1. Create an app in the [Meta App Dashboard](https://developers.facebook.com/) and enable the **WhatsApp** product.
2. Collect your credentials:
   - `APP_SECRET` (App Settings > Basic > App Secret)
   - `WA_TOKEN` (Permanent System User token)
   - `PHONE_ID` (WhatsApp Phone Number ID)
   - `CATALOG_ID` (Optional; leave blank to use Zero-Setup Card Mode)
3. Copy `.env.example` to `.env`, set `SIMULATOR_ONLY=false`, and fill in your values.
4. Point Meta Webhooks to `https://<your-domain>/webhook` with your `VERIFY_TOKEN` and subscribe to `messages`.

> Note: A phone number attached to WhatsApp Cloud API should be a dedicated business number unless Meta Coexistence is enabled for your account.

---

## Environment Variables

| Variable | Required | Default | Purpose |
|---|---|---|---|
| `SIMULATOR_ONLY` | No | `false` | Set `true` to run the interactive demo without Meta credentials (webhook endpoints still fail closed unless secrets are set) |
| `APP_SECRET` | Prod | - | Meta App Secret for constant-time `X-Hub-Signature-256` verification |
| `VERIFY_TOKEN` | Prod | - | Webhook handshake token for `GET /webhook` |
| `WA_TOKEN` | Prod | - | Meta Graph API bearer token |
| `PHONE_ID` | Prod | - | WhatsApp Business Phone Number ID |
| `CATALOG_ID` | No | - | Optional Commerce Manager catalog ID; omit for Zero-Setup Card Mode |
| `META_API_VERSION` | No | `v22.0` | Meta Graph API version |
| `SHEET_CSV_URL` | No | Bundled sample | Published Google Sheet CSV URL |
| `CATALOG_CACHE_TTL_SECS` | No | `300` | Catalog cache TTL in seconds |
| `SHOP_NAME` | No | `AutoCatalog Store` | Store title shown in the simulator |
| `SUPPORT_CONTACT` | No | - | Optional support phone/email shown in localized fallback error messages |
| `ADMIN_PHONE` | No | - | WhatsApp number for rate-limited (1/min/type) system error alerts |
| `ADMIN_DASHBOARD_TOKEN` | Studio Writes | - | Bearer / `X-Admin-Token` secret required for all Studio control-plane writes, live hot-switches, Sheet sync, and test actions (unauthenticated `SIMULATOR_ONLY=true` deployments stay strictly read-only) |
| `GEMINI_API_KEY` | No | - | Optional Google Gemini API key for multilingual grounded AI sales recommendations (can also be configured in the AI Assistant tab) |
| `GEMINI_MODEL` | No | `gemini-2.5-flash` | Allowlisted Gemini model (`gemini-2.5-flash`, `gemini-2.5-flash-lite`, `gemini-2.0-flash`) |
| `DB_PATH` | No | `autocatalog.db` | SQLite path for hashed language preferences, merchant settings, SQLite catalog items, and `message.id` deduplication |
| `SENDER_RATE_LIMIT_PER_MIN` | No | `20` | Per-sender WhatsApp message cap per minute |
| `WEBHOOK_INGRESS_RATE_LIMIT_PER_MIN` | No | `600` | High-ceiling per-IP webhook ingress cap per minute |
| `WEBHOOK_AUTH_FAIL_LIMIT_PER_MIN` | No | `30` | Per-IP failed webhook auth attempts/min before pre-body `429` block |
| `TRUST_PROXY_HEADERS` | No | `false` | Set `true` behind a trusted edge/reverse proxy to read `CLIENT_IP_HEADER` (or rightmost `X-Forwarded-For` when unset) |
| `CLIENT_IP_HEADER` | No | - | Optional edge client IP header when `TRUST_PROXY_HEADERS=true` (e.g. `cf-connecting-ip` on Cloudflare, `true-client-ip` on Render or Cloudflare Enterprise with Managed Transform, `fly-client-ip` on Fly.io; omit for rightmost `X-Forwarded-For` behind a single proxy) |
| `MAX_PENDING_INBOX_MESSAGES` | No | `1000` | Maximum total pending SQLite webhook rows before `POST /webhook` returns `503` backpressure |
| `MAX_PENDING_PER_SENDER` | No | `32` | Maximum pending SQLite rows and bounded worker queue depth per sender |
| `SIMULATOR_ENABLED` | No | `false` in prod / `true` in `SIMULATOR_ONLY` | Controls whether `/`, `/api/catalog`, and `/api/simulate` are mounted |
| `HOST` / `PORT` | No | `0.0.0.0` / `3000` | HTTP listen address |

---

## Endpoints

- `GET /` - Embedded 4-Tab Merchant Studio (Chat Simulator, WhatsApp Setup, Catalog Manager, AI Assistant)
- `POST /api/simulate` - Runs simulated customer messages through the production `BotEngine` (including Gemini AI when active)
- `GET /api/catalog` - Preview of currently loaded catalog items for the simulator
- `GET/PUT /api/settings/whatsapp` - Read masked / save Meta WhatsApp Cloud API settings and hot-switch Simulator vs Live mode
- `GET /api/whatsapp/status` - Live WhatsApp transport readiness and webhook inbox status
- `POST /api/whatsapp/test-send` - Verify Meta Graph API credentials and send a live test WhatsApp message
- `GET/POST /api/catalog/items` & `PUT/DELETE /api/catalog/items/{sku}` - Full SQLite product catalog CRUD
- `POST /api/catalog/sync-sheet` - SSRF-hardened live Google Sheets CSV fetch, validation, and SQLite sync
- `POST /api/catalog/import-csv` - Bulk CSV import (`replace` or `upsert`) into SQLite
- `GET /api/catalog/export-meta-csv` & `GET /api/catalog/export-sheet-csv` - Export Meta Commerce Manager CSV or AutoCatalog Sheets CSV
- `GET/PUT /api/settings/ai` & `POST /api/ai/test` - Configure and test Gemini 2.5 Flash grounded sales assistant
- `GET /health` - Readiness check exposing uptime, run mode, effective transport, AI status, inbox health, and catalog cache age (zero secrets)
- `GET /webhook` - Fail-closed Meta webhook verification handshake (`text/plain`)
- `POST /webhook` - Fail-closed HMAC-SHA256 verified Meta webhook receiver with immediate `200 OK` ACK

---

## Deployment

### Render (Blueprint)

This repository includes [`render.yaml`](render.yaml) configured on Render's Free plan as a **demo-only interactive simulator** (`SIMULATOR_ONLY=true`, `DB_PATH=/tmp/autocatalog.db`).

> Important: Render Free instances use an ephemeral filesystem that resets on restart, redeploy, or idle spin-down, and cannot attach persistent disks. Keep the free Blueprint strictly for demo/simulator traffic.

For **live production WhatsApp traffic** on Render:
1. Upgrade the service to a disk-capable Render plan (for example `starter` or higher).
2. Attach a **Render Persistent Disk** (for example mounted at `/var/data`) and set `DB_PATH=/var/data/autocatalog.db` so SQLite retains customer language preferences and `message.id` deduplication history across restarts.
3. Set `SIMULATOR_ONLY=false` and configure `APP_SECRET`, `VERIFY_TOKEN`, `WA_TOKEN`, `PHONE_ID`, and `SHEET_CSV_URL` (plus optional `CATALOG_ID` and `ADMIN_PHONE`).
4. Verify `GET /health` reports `"status": "ok"` and `"transport": "meta_cloud"` before pointing Meta Webhooks to `/webhook`.

#### Upgrading & Roll-Forward from Pre-Studio Releases

Existing deployments configured with `SHEET_CSV_URL` continue serving their published Sheet on upgrade (the inherited `SHEET_CSV_URL` reader supports CSV responses up to 16 MiB without requiring Studio SQLite initialization). Before adopting Studio SQLite catalog management (`POST /api/catalog/sync-sheet`, `POST /api/catalog/import-csv`, or Studio CRUD), verify your Sheet CSV fits within Studio's 2 MiB exported CSV and 2,000-item managed capacity (so any exported snapshot can be restored in one request); for larger Sheets, trim verbose descriptions or archive inactive SKUs before migrating into Studio SQLite management.

If you previously rolled back to a pre-Studio release and are now **rolling forward** onto a persistent SQLite database (`DB_PATH`), reconcile retained SQLite Studio state BEFORE production startup resumes: pre-Studio releases read only startup environment variables and never update SQLite `merchant_settings` or `catalog_items`, whereas Studio prioritizes persisted SQLite `merchant_settings` overrides and initialized `catalog_items` over startup env vars, and production startup automatically starts inbox recovery for any persisted active owner against retained pending rows. Keeping inbound Meta webhooks isolated is necessary as an additional safeguard, NOT sufficient on its own to keep production startup idle. Before starting the Studio release in production, ALWAYS either **(a) reconcile retained SQLite state offline BEFORE production startup** OR **(b) start temporarily with `SIMULATOR_ONLY=true` strictly on a private/loopback listener (for example `HOST=127.0.0.1`, completely isolated from public reverse proxies) with `ADMIN_DASHBOARD_TOKEN` configured** while reconciling (under `SIMULATOR_ONLY=true`, `/api/catalog` and `/api/simulate` intentionally remain open for public demos even when `ADMIN_DASHBOARD_TOKEN` is set, so private network isolation is mandatory to prevent exposing retained merchant inventory during maintenance), while also keeping inbound Meta webhook delivery isolated. During reconciliation, inspect and reconcile or clear any stale SQLite `merchant_settings` overrides (`wa_live_mode`, `wa_phone_id`, `wa_token`, `wa_app_secret`, `wa_verify_token`, `wa_catalog_id`, `admin_phone`) so superseded credentials or paused/live flags cannot reactivate, verify or drain any pending `processed_messages` rows for the intended active owner, and reconcile or re-sync `catalog_items` (or if returning to env `SHEET_CSV_URL`, clear `catalog_initialized`, `catalog_items`, AND `merchant_settings` keys `sheet_csv_url`, `sheet_last_sync_at`, and `sheet_last_sync_count`, or explicitly supply the intended `sheet_csv_url` on `POST /api/catalog/sync-sheet`) before switching to production mode and reopening live webhook traffic.

#### Rollback Checklist (Before Downgrading to an Earlier Release)

Older pre-Studio releases read WhatsApp credentials and catalog sources exclusively from startup environment variables and ignore SQLite `merchant_settings` and `catalog_items`. Even when the webhook inbox is empty, rolling back without reconciling the process environment can silently reactivate a paused or cleared WhatsApp number or revert the storefront to an older Google Sheet or bundled sample catalog.

Before rolling back to an earlier release:
1. **Isolate live webhook traffic AND quiesce and drain all Studio catalog writers (while the Studio server is still running):** Stop inbound Meta webhook delivery to this service, block new Studio admin writes (for example, restrict Studio admin access or withhold `ADMIN_DASHBOARD_TOKEN` from operators and automation), AND wait for every already-authorized in-flight `/api/catalog/*` request and detached SQLite commit (including any running Google Sheet sync fetch) to finish before exporting so no late write can land after snapshot capture.
2. **Capture the final managed SQLite catalog snapshot and verify complete pre-Studio parity BEFORE reopening traffic:** If the older binary must serve updated SQLite inventory via `SHEET_CSV_URL`, capture the final export via `GET /api/catalog/export-sheet-csv` AFTER all catalog writers and in-flight syncs have drained, and publish it to your Google Sheet while the Studio server is still online. Note that `export-sheet-csv` applies CWE-1236 formula protection (`'` prefix + `autocatalog_escaped_v1` header) to every text field starting with `=`, `+`, `-`, or `@` (`sku`, `name`, `category`, `description`, `keywords`, `currency`), which pre-Studio parsers do not decode (for example, a name `-Tee` would be read literally as `'-Tee`). Inspect all affected columns across the entire catalog, normalize or decode formula-prefixed values as needed for the older parser (keeping spreadsheet formula protection for interactive viewers), and verify complete row-for-row, field-by-field parity between your final Studio SQLite `catalog_items` snapshot and the older parser's output on the exact published `SHEET_CSV_URL` CSV. Do NOT rely on the older binary's `/api/catalog` endpoint for full-catalog parity (in production `SIMULATOR_ENABLED` defaults to `false`, `/api/catalog` truncates to 50 items, and its JSON omits `retailer_id`). Before reopening live webhook traffic, verify the older binary in an isolated staging or loopback check (`SIMULATOR_ONLY=true` pointed at the target `SHEET_CSV_URL` and `CATALOG_ID`, never exposed publicly): call `POST /api/simulate` with `"reply_mode": "native_meta"` to confirm the outgoing Meta interactive wire JSON selects the expected `product_retailer_id` values (native `product`/`product_list` payloads carry identifiers and generic message text, not per-item titles, prices, or stock), use `"reply_mode": "text_card"` alongside the full-catalog CSV comparison to verify parsed titles, prices, descriptions, and stock, and verify rendered native product details directly in Meta Commerce Manager.
3. **Drain pending work for EVERY active or outgoing WhatsApp number BEFORE retiring credentials or stopping the Studio server:** Always drain an active number's pending rows to `0` while its Meta credentials are still active before pausing, replacing `PHONE_ID`, or revoking its token, because dry-run mode or a replacement number cannot deliver another owner's pending rows. Verify `GET /health` reports `inbox.pending_messages == 0` and `inbox.halted_senders == 0`, wait for graceful shutdown to finish, and confirm shutdown logs report `0 pending SQLite webhook messages remaining` (or `SELECT COUNT(*) FROM processed_messages WHERE status = 'pending'` returns `0`). If a retired number's credentials were already revoked and cannot be restored, mark its abandoned pending rows terminally failed (`UPDATE processed_messages SET status = 'failed', sender = '', body = '', completed_at = unixepoch() WHERE status = 'pending' AND phone_id = '<OLD_PHONE_ID>'`) rather than deleting them so their `message_id` records remain deduplicated within the 24-hour deduplication window. Note the retention limit: inbox pruning deletes completed and failed rows once their original `received_at` is older than the 24-hour deduplication TTL, and this `UPDATE` leaves `received_at` unchanged. Because the older binary checks only `processed_messages`, neither this SQL update nor an offline archive of abandoned `message_id`s prevents replay after the 24-hour TTL expires if the retired number is later restored and Meta redelivers an older webhook; if permanent deduplication beyond 24 hours is required, enforce those tombstones in an upstream webhook proxy/filter before delivery to AutoCatalog (or keep webhook delivery permanently unsubscribed for the retired number). Do not assume a non-timed-out shutdown means an empty inbox if recovery waits were cancelled on shutdown.
4. **Audit and reconcile rollback environment variables BEFORE starting the older binary:** Inspect `WA_TOKEN`, `PHONE_ID`, `APP_SECRET`, `VERIFY_TOKEN`, `CATALOG_ID`, `ADMIN_PHONE`, and `SHEET_CSV_URL` on the target deployment. If Studio paused live mode, cleared credentials, or switched to a replacement `PHONE_ID`, set `SIMULATOR_ONLY=true` (which overrides populated credentials) OR explicitly remove stale `WA_TOKEN` and `PHONE_ID` before using `ALLOW_DRY_RUN_TRANSPORT=true` (or update the env vars to the replacement number) so the older binary cannot resume a paused or superseded number on startup.

### GitHub Container Registry (GHCR)

Pushes to `main` and version tags (`v*`) automatically publish container images to `ghcr.io/srivarsank/autocatalog-whatsapp` via [`.github/workflows/docker-publish.yml`](.github/workflows/docker-publish.yml).

---

## Verification & Quality Gates

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked --bin autocatalog
```

## License

MIT
