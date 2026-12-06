# Event Poster Engine

Generates LinkedIn speaker posters and post captions for community events. You give it an event with its talks and speakers. For each talk it produces:

| File | Content |
|---|---|
| `poster.png` / `poster.svg` | Branded poster with the speaker's photo (or initials). 1200×1200 or 1200×627, times `poster.scale`. |
| `caption.txt` | Post text with date, venue, link and hashtags. From a template, or written by Claude. |
| `alt.txt` | Accessibility text for the image. |
| `post.json` | All of the above as metadata. |

Each run also writes `manifest.json`: the run report, described below.

It runs as a CLI or an HTTP service. A Rust library (`poster-core`) is underneath.

## Quick start

```bash
cargo build --release
poster-engine demo --dir demo                                  # sample SQLite DB, photos, logo, config
poster-engine -c demo/poster-engine.toml run --event rust-baku-2026-12
poster-engine new                                              # no data source: answer prompts, posters go to ./out
POSTER_API_KEY=a-long-random-secret poster-engine -c demo/poster-engine.toml serve
```

`docker build -t event-poster-engine .` builds an image that runs `serve`. Mount the config at `/config` and data at `/data`.

## How a run works

1. **Load** the event, either pulled from the configured source by id or pushed in the request.
2. **Validate** it. Every problem is reported at once, and nothing is generated if any exist.
3. **Per talk, in parallel** (`pipeline.concurrency`, default 4):
   1. Find a photo.
   2. Render the poster.
   3. Write the caption and alt text.
   4. Store everything in every configured output.
4. **Finalize**: write the run report to every output (`manifest.json`, `run.completed` webhook).

A failure in one talk never stops the others. A run ends as:

| Status | Meaning | HTTP | CLI exit |
|---|---|---|---|
| `succeeded` | every poster generated | 200 | 0 |
| `partial` | some generated, the rest listed in `failures` | 200 | 2 |
| `failed` | none generated | 500 `generation_failed` | 1 |

**Photo order** (first hit wins):

1. The uploaded `photo_data`.
2. A photo the speaker granted through Sign in with LinkedIn.
3. The enrichment API (`[photos.resolver]`).
4. The public LinkedIn profile image.
5. The organiser's `photo_url`.
6. The speaker's initials.

If a photo source errors, the engine logs it and tries the next one. With `photos.require_linkedin_photo = true`, steps 5 and 6 are off, and a speaker without a LinkedIn or uploaded photo fails at stage `photo`.

## Input

### Getting events in

| Your platform can… | Use |
|---|---|
| give database access | `source.kind = "sql"` with your queries ([examples/postgres.toml](examples/postgres.toml)) |
| serve a REST API | `source.kind = "http"` plus a field mapping ([examples/http-platform.toml](examples/http-platform.toml)) |
| send webhooks | `POST /v1/ingest` (raw payload, mapped by `server.ingest_mapping`) or `POST /v1/posters` (canonical JSON) |
| export files | `source.kind = "json_dir"`, or `poster-engine render --input event.json [--mapping m.toml]` |
| nothing | `poster-engine new` (interactive) |

### Canonical event

```json
{
  "id": "rust-baku-2026-12",
  "title": "Rust Baku Winter Meetup",
  "community": "Rust Baku",
  "starts_at": "2026-12-18T19:00:00+04:00",
  "venue": "ADA University",
  "url": "https://community.example.com/e/42",
  "talks": [{
    "id": "async-in-prod",
    "title": "Async Rust in Production",
    "description": "…",
    "starts_at": null,
    "speaker": {
      "name": "Leyla Mammadova", "job_title": "Staff Engineer", "company": "PayFlow",
      "linkedin_url": "https://www.linkedin.com/in/…",
      "photo_url": "https://…",
      "photo_data": "data:image/jpeg;base64,/9j/…"
    }
  }]
}
```

- **Validation:**
  - Required: `id` (at most 128 characters), `title`, `community`, and at least one talk.
  - Each talk needs a unique `id`, a `title` and `speaker.name`.
  - Anything else is optional.
- **Dates:** RFC 3339, `YYYY-MM-DD HH:MM[:SS]` (read as UTC), a plain date, or a Unix timestamp. A talk's own `starts_at` overrides the event's.
- **Field mapping** (REST source and `/v1/ingest`): each field is a JSON Pointer. The defaults match the shape above. `root` selects a wrapped object (e.g. `/data`), and `community_default` fills in a missing community. `talk.speakers` points at an array of co-speakers, giving one poster per speaker with ids `<talk>-1`, `<talk>-2`. A mapping error names the pointer that failed.

### Uploading a speaker photo

There are two ways to upload a photo:
- In the event: `speaker.photo_data`.
- Next to an event id, for pulled events: a `photos` map keyed by talk id (`{"photos": {"async-in-prod": "<base64>"}}`, or `--photo async-in-prod=leyla.jpg` in the CLI).

Rules for uploads:
- **Format:** bare base64 or a `data:image/…;base64,` URI. PNG, JPEG, WebP or GIF, at most 10 MiB decoded.
- **Checked up front:** a bad upload is rejected with 422 before any work starts. The engine never quietly falls back to LinkedIn.
- **Not echoed:** uploads never appear in reports, webhooks or AI prompts.
- **Body size:** base64 adds about a third to the size, so raise `server.max_body_bytes` (default 2 MiB) when sending several photos in one request.

## Output

### Run report

The HTTP response and `manifest.json` both carry the run report:

```json
{
  "run_id": "f48192fa-…",
  "event_id": "rust-baku-2026-12", "event_title": "…",
  "status": "partial",
  "generated_at": "2026-12-06T19:16:09Z",
  "posters": [{
    "talk_id": "async-in-prod", "slug": "async-in-prod-leyla-mammadova", "speaker_name": "Leyla Mammadova",
    "caption": "…", "alt_text": "…",
    "caption_generated_by": "template",
    "caption_fallback": { "code": "ai_budget_exhausted", "message": "the Anthropic account is out of credit or over its spend limit" },
    "photo_source": "upload",
    "locations": { "png": "https://cdn.example.com/posters/…/poster.png", "svg": "…", "caption": "…", "post": "…" }
  }],
  "failures": [{ "talk_id": "rust-at-scale", "stage": "photo", "message": "no photo found for speaker 'Orkhan Aliyev'" }],
  "warnings": [{ "code": "ai_budget_exhausted", "message": "1 of 1 captions used the template: …" }]
}
```

Some fields can be missing or null:
- `caption_fallback`, `warnings` and `failures[].code` are present only when they apply.
- `photo_source` is `null` when the poster uses the initials placeholder.

**Poster image in the response:** add `"include_images": true` to the body, or `?include_images=true` to the URL. `/v1/ingest` only accepts the query form. Each poster then gets `"image": {"content_type", "width", "height", "base64"}`. Images are never written to `manifest.json` or the `run.completed` webhook.

### Outputs

Enable any combination. When two outputs report the same location key, the later one wins: local disk, then bucket, then webhook.

- **Local disk** (`[output] local = true`, `dir = "out"`): writes `<dir>/<event>/<talk-slug>/…` and `<dir>/<event>/manifest.json`. Files are written to a temp file and renamed into place. The server serves them at `/artifacts/…` unless `serve_artifacts = false`, and `public_base_url` rewrites the links.
- **Bucket** (`[output.bucket]`): S3 and S3-compatible services (R2, MinIO, B2, Spaces), GCS (`gs://`) and Azure (`az://`). It uses the same layout, with correct `Content-Type`s.
  - Links in the report use `public_base_url` if set. Otherwise, with `presign_ttl_secs` set (up to 7 days), they are pre-signed URLs. Otherwise they are `s3://…` URLs.
  - Credentials come from `[output.bucket.options]` or the provider's standard environment variables.
  - Unknown option keys are rejected at startup.

  ```toml
  [output.bucket]
  url = "s3://my-bucket/posters"
  public_base_url = "https://cdn.example.com/posters"
  [output.bucket.options]
  region = "eu-central-1"                    # R2/MinIO: endpoint = "https://…", region = "auto"
  ```
- **Webhook** (`[output.webhook]`): sends `{"type":"poster.generated",…}` for each poster, with a base64 PNG unless `include_image = false`. It sends `{"type":"run.completed","report":…}` once per run.
  - With `secret` set, each request carries `X-Poster-Signature: sha256=<hex HMAC-SHA256 of the body>`. Verify it against the raw body.

Set `local = false` for stateless replicas. It requires a bucket or a webhook.

## HTTP API

Send `Authorization: Bearer <server.api_key>` (or `X-Api-Key`) on every `/v1/*` call. `POSTER_API_KEY` overrides the key in the config.

| Method & path | Body | Result |
|---|---|---|
| `POST /v1/events/{id}/posters` | optional `{"talk_ids", "photos", "include_images", "ai"}` | run report |
| `POST /v1/posters` | an event, or `{"event", "talk_ids", "photos", "include_images", "ai"}` | run report |
| `POST /v1/ingest` | raw platform JSON. AI settings go in the `X-Poster-Ai` header. | run report |
| `GET /v1/runs/{run_id}[?wait=N]` | | run status |
| `GET /v1/ai` | | the server's AI defaults |
| `GET /v1/events/{id}/linkedin-links` | | photo-consent link per speaker |
| `GET /healthz` | | `ok` |

`talk_ids` limits the run to those talks. Every response carries `x-request-id`. Run responses also carry `x-run-id`.

### Sync and async runs

A plain request waits for the run, up to `server.request_timeout_secs` (default 180). With `?async=true`, the server instead replies **202** right away, with `Location: /v1/runs/{run_id}`:

```json
{ "run_id": "f48192fa-…", "status": "queued", "event_id": "…", "request_id": "…",
  "created_at": "…", "started_at": null, "finished_at": null,
  "progress": { "total": null, "done": 0, "failed": 0 }, "links": { "self": "/v1/runs/f48192fa-…" } }
```

`GET /v1/runs/{run_id}` returns the same object as it progresses: `queued`, then `running`, then `succeeded`, `partial` or `failed`.
- A finished run has `report` (succeeded or partial) or `error` (failed). `error` holds the same object as an error response.
- `?wait=30` long-polls: the server answers when the run finishes, or after 30 s with the current state.

Things to know:
- **What fails immediately:** request errors (bad JSON, an invalid pushed event, unknown `talk_ids`, bad `ai`) get a 400 or 422 right away, and no run is created. In pull mode the event loads in the background, so an unknown event becomes a `failed` run.
- **Concurrency:** at most `max_concurrent_runs` runs (default 8) execute at once, and at most `max_queued_runs` (default 100) wait.
- **Retention:** finished runs stay readable for `run_retention_secs` (1 h, and at most 1000 runs).
- **Timeouts don't stop runs:** a sync request that times out gets a 504 carrying its `run_id`. The run keeps going and can be followed.
- **Run state is in memory** on the server that accepted the run. It is lost on restart. With several replicas, route `/v1/runs/*` to the same replica (sticky routing), or rely on the `run.completed` webhook, which carries the `run_id`.

## Errors and how to handle them

Problems surface at three levels:

| Level | Where | Example |
|---|---|---|
| **Request error**: nothing was generated | non-2xx response with an `error` body | invalid event, bad key, every talk failed |
| **Talk failure**: one poster is missing | `failures[]` in a 200 report | speaker has no photo in LinkedIn-only mode |
| **Warning**: posters made, with a caveat | `warnings[]` and `posters[].caption_fallback` | AI captions fell back to the template |

### Request errors

Every non-2xx response has this body, including unknown routes, timeouts and panics:

```json
{
  "error": {
    "code": "invalid_event",
    "message": "invalid event: 2 problems, see details",
    "status": 422,
    "retryable": false,
    "request_id": "b7b5865d-…",
    "details": [
      { "field": "title", "message": "must not be empty" },
      { "field": "talks[0].speaker.photo_data", "message": "photo must be a PNG, JPEG, WebP or GIF image" }
    ]
  }
}
```

- **`code`** is stable. Branch on it, not on `message`, whose wording can change.
- **`retryable: true`** means the same request may succeed later. Retry with exponential backoff.
- **`details`** is always an array. Entries carry `field` (a path into the request, such as `talks[0].title`, `photos.async-in-prod`, `ai.model`, or a JSON Pointer for ingest mappings), or else `talk_id`, `stage` and an optional `code`.
- **`request_id`** matches the `x-request-id` header and the server log.
- **`run_id`** is present on a 504 for a run that is still going.

| `code` | HTTP | Cause | What to do |
|---|---|---|---|
| `invalid_json` | 400 | body or `X-Poster-Ai` is not JSON | fix the client |
| `invalid_query` | 400 | bad query value, e.g. `?include_images=yes` | fix the client |
| `bad_request` | 400 | other malformed request | fix the client |
| `unauthorized` | 401 | missing or wrong API key | check the key |
| `not_found` | 404 | unknown route or artifact | check the URL |
| `event_not_found` | 404 | the source doesn't know this event id | check the id |
| `run_not_found` | 404 | unknown run, or retention expired | files and manifest still exist; start a new run if needed |
| `method_not_allowed` | 405 | wrong HTTP method | see the `Allow` header |
| `payload_too_large` | 413 | body over `server.max_body_bytes` | shrink photos, or raise the limit |
| `invalid_request` | 422 | wrong shape: unknown field, wrong type | fix the field in `details` |
| `invalid_event` | 422 | event fails validation, unknown `talk_ids` or `photos` keys, or a bad photo | show `details[].field` to the user |
| `invalid_mapping` | 422 | ingest payload doesn't match `server.ingest_mapping` | fix the payload or the mapping (`details[].field` is the pointer) |
| `invalid_ai_parameters` | 422 | bad `ai` object, or AI parameters sent while AI is off | fix the `ai` field in `details` |
| `generation_failed` | 500 | every talk failed | read `details[]` per talk (see stages below) |
| `internal_error` | 500 | bug | report it with `request_id` |
| `not_configured` | 501 | feature off, e.g. LinkedIn consent | configure it |
| `source_unavailable` | 502 | event database or API failed | **retry**. The cause is in the server log. |
| `server_busy` | 503 | no free slot in time, or the queue is full | **retry** with backoff, or use `?async=true` |
| `request_timeout` | 504 | no answer in `request_timeout_secs` | **don't resend**: poll `GET /v1/runs/{run_id}` |

### Talk failures

Each entry in `failures[]` (or `details[]` of `generation_failed`) has `talk_id`, `stage`, `message` and sometimes `code`.

| `stage` | Typical cause | Fix |
|---|---|---|
| `photo` | no photo found while photos are required (`require_linkedin_photo`) | correct the LinkedIn URL, upload a photo, or send the speaker a consent link |
| `render` | the template failed, or the photo couldn't be decoded | run `poster-engine check`, or try another photo |
| `copy` | only in strict AI mode; `code` says why (see below) | act on the `ai_*` code, or turn strict mode off |
| `store` | an output (disk, bucket, webhook) rejected the poster | check the server log by `request_id`, then retry |

To redo only the failed talks, send them again with `talk_ids` (`--talk <id>` in the CLI). Their files are overwritten in place. Note that the event's `manifest.json` is overwritten too, and then describes only that smaller run.

### Warnings

| `code` | Meaning | What to do |
|---|---|---|
| `finalize_failed` | posters are stored, but the run summary (`manifest.json` or `run.completed`) didn't reach every output | check the server log; the posters themselves are fine |
| `ai_*` | some captions used the template; the message says how many and why | see the AI failures table below |

### AI failures

AI captions are on when `[copy.ai]` is configured. Each failure gets one of these codes:

| Code | Cause | Engine behaviour | What to do |
|---|---|---|---|
| `ai_auth_failed` | key invalid, revoked or lacks permission | pauses AI for `auth_cooldown_secs` (300 s), logs **error** | replace the key |
| `ai_budget_exhausted` | out of credit or over the spend limit | pauses 300 s, logs **error** | top up, or raise the limit |
| `ai_request_rejected` | other 4xx, e.g. an unknown model | pauses 300 s, logs **error** | fix `model` and settings |
| `ai_rate_limited` | 429 | retries 2× (honours `retry-after`), then pauses `outage_cooldown_secs` (30 s), logs warn | nothing; lower the load if it persists |
| `ai_unavailable` | 5xx or overloaded, network error, or `deadline_secs` (60 s) passed | same as rate limited | nothing; it resolves itself |
| `ai_refused` | Claude declined this caption | affects this caption only | review the talk text |
| `ai_invalid_output` | the caption was truncated, didn't name the speaker, or contained a link not in the event | affects this caption only | nothing; the template caption is used |

- **Default behaviour:** the poster is made with the template caption. `posters[].caption_fallback` carries the code and message, and `warnings[]` carries one summary per code.
  - `caption_fallback` also appears in `post.json` and in `poster.generated` webhooks.
  - Messages never include the key or provider text. Those stay in the log.
- **Strict mode** (`"ai": {"required": true}`): an AI failure fails that talk at stage `copy`, with the code in `failures[].code`.
- **Pausing (circuit breaker):** during a pause, captions are not attempted. They fall back immediately with the same code. So a dead key costs one API call per pause, not one per talk.
  - When a pause ends (and at startup), one caption is sent first as a test. The others wait for it, then run in parallel again.
  - The server key's pause is shared by all requests. A caller's own `api_key` gets its own pause, so it can't block anyone else.
- **Alerting:** alert on the `error`-level log line `AI captions paused: action needed`. It means a person has to fix a key, budget or setting.

### Redaction

These messages are replaced with generic text in API responses, because they could expose infrastructure:
- `stage: store` failures
- `finalize_failed`
- `source_unavailable`
- `internal_error`

The full error is in the server log; search it by `request_id`. The CLI prints full messages.

### Client sketch

```js
const res = await fetch(url, opts);
const body = await res.json();
if (res.ok) {
  body.failures.forEach(showTalkFailure);   // {talk_id, stage, code?, message}
  body.warnings?.forEach(showWarning);      // {code, message}
  return body;
}
const err = body.error;
if (err.code === "request_timeout" && err.run_id) return pollRun(err.run_id);
if (err.retryable) return retryWithBackoff();
if (err.code === "invalid_event") return showFieldErrors(err.details);   // {field, message}
if (err.code === "generation_failed") return showTalkFailures(err.details);
throw new Error(`${err.code}: ${err.message} (request ${err.request_id})`);
```

## CLI

| Command | Purpose |
|---|---|
| `run --event <id> [--talk <id>]… [--photo TALK=FILE]… [--ai JSON] [--json]` | pull an event from the source and generate |
| `render --input event.json [--mapping m.toml] [--photo …] [--ai JSON] [--json]` | generate from a file |
| `new [--ai JSON] [--json]` | interactive event builder. Can save the event as JSON and prints a matching `render` command. |
| `serve [--bind ADDR]` | HTTP API |
| `linkedin-links --event <id>` | print photo-consent links |
| `check` | validate the config, including a test render |
| `demo [--dir demo]` / `schema` | scaffold a demo / print the reference SQL schema |

- **Global flags:** `-c/--config` (env `POSTER_CONFIG`, default `poster-engine.toml`) and `--log-format pretty|json` (env `LOG_FORMAT`).
- **No config file needed:** `new` and `render` use built-in defaults when the default config file is missing.
- **Output:** a summary is printed by default, or the full report with `--json`. Prompts and logs go to stderr.
- **Exit codes:** `0` succeeded, `2` partial, `1` failed or error.

## AI captions

```toml
[copy.ai]
api_key = "${ANTHROPIC_API_KEY}"
model = "claude-opus-5-5"
effort = "medium"                 # low | medium | high | xhigh | max
tone = "warm, professional and community-first"
language = "English"
instructions = "Mention that pizza is served."
server_side_fallback = true       # API retries a refused request on a fallback model
required = false                  # strict mode
```

These are defaults. A request can override any of them, plus `enabled`, with an `ai` object: in the body, in `X-Poster-Ai` for `/v1/ingest`, or with `--ai` in the CLI. `GET /v1/ai` shows the defaults.
- **Your own key:** a caller can send its own `api_key`. It is used for that call only, and never logged or stored.
- **Validation:** unknown fields, non-Claude models and oversized text get a 422 before any work starts.
- **Server-only settings:** these can't be set per call: `base_url`, `timeout_secs` (90), `deadline_secs` (60), `max_tokens` (16000), `auth_cooldown_secs` (300) and `outage_cooldown_secs` (30).

**Safety:**
- Claude receives only the event facts, as JSON data, and is told to ignore instructions inside them.
- The caption must name the speaker, contain only links present in the event, and fit `max_caption_chars`.
- Anything else counts as `ai_invalid_output`.
- Hashtags are appended verbatim. Alt text is always template-based.

**Cost:** one API call per talk, about 1–2K input and a few hundred output tokens.

## LinkedIn photos

- **Public profiles:** the engine reads the profile's `og:image`.
  - Requests are spaced by `photos.linkedin_min_interval_ms` (1500) and cached for `cache_ttl_hours` (168).
  - LinkedIn answers 999 both for hidden profiles and for rate limiting. The engine retries it twice, then gives up on LinkedIn for that speaker.
  - Members who hide their photo publicly need the consent flow.
- **Consent flow** (the sanctioned route):
  1. Create a LinkedIn app with "Sign In with LinkedIn using OpenID Connect", and redirect URL `https://<host>/linkedin/callback`.
  2. Configure `[linkedin_consent]` (`client_id`, `client_secret`, `public_url`, `state_secret` of at least 32 characters) and `photos.consent_store_dir`.
  3. Send each speaker their link, from `linkedin-links` or `GET /v1/events/{id}/linkedin-links`.

  Links are HMAC-signed, bound to one profile, and valid for `link_ttl_days` (30). Only the `openid profile` scopes are requested. Granted photos are stored and used for every later poster.

## Branding and templates

```toml
[poster]
layout = "square"                   # square | landscape
scale = 2.0
logo = "brand/logo.svg"
font_dirs = ["brand/fonts"]
template = "brand/poster.svg.j2"    # optional custom design
[poster.theme]                      # background, background_alt, primary, accent, text, muted, footer, font_family
[poster.labels]                     # speaker, talk, cta
[formatting]
date_format = "%A, %B %-d, %Y"
time_format = "%H:%M"
hashtags = ["RustBaku"]
[copy]
caption_template = "brand/caption.txt.j2"
alt_template = "brand/alt.txt.j2"
max_caption_chars = 3000
```

Templates are Jinja ([examples/templates](examples/templates)). Templates are test-rendered at startup, so a broken one stops the server at boot instead of failing requests.

| Variable | Notes |
|---|---|
| `event.{id,title,community,date,time,venue,url}` | `date` and `time` are formatted, and use the talk's own time when set |
| `talk.{id,title,description}` | whitespace normalised |
| `speaker.{name,first_name,job_title,company,headline,initials,linkedin_url}` | `headline` is "Title @ Company", with the company dropped if the title already names it |
| `hashtags` | `#`-prefixed, space separated |
| `photo` | poster: PNG data URI or none; caption: bool |
| `theme.*`, `labels.*`, `logo` | poster only |
| `wrap(text, width, max_lines=3)`, `text \| truncate_chars(n)` | helpers |

## Configuration reference

- **Environment variables in values:** strings support `${VAR}` and `${VAR:-default}`. An unset variable without a default is an error.
- **Relative paths** resolve against the config file's directory.
- **Unknown keys** are rejected.

| Section | Keys (defaults) |
|---|---|
| `[source]` | `kind = sql \| http \| json_dir \| none`. sql: `url event_query talks_query max_connections(5)`. http: `url` (with `{event_id}`), `headers`, `mapping`. json_dir: `dir mapping` |
| `[photos]` | `linkedin(true) require_linkedin_photo(false) linkedin_min_interval_ms(1500) direct(true) allow_local_files(false) cache_dir cache_ttl_hours(168) consent_store_dir resolver{url,headers,image_pointer} http{…}` |
| `[poster]`, `[formatting]`, `[copy]` | see Branding. `[copy.ai]`: see AI captions |
| `[output]` | `local(true) dir("out") public_base_url bucket{url public_base_url presign_ttl_secs options} webhook{url secret headers include_image(true)}` |
| `[pipeline]` | `concurrency(4)`, between 1 and 64 |
| `[server]` | `bind("0.0.0.0:8080") api_key` (at least 16 characters) `request_timeout_secs(180) max_concurrent_runs(8) max_queued_runs(100) run_retention_secs(3600) max_body_bytes(2 MiB) serve_artifacts(true) ingest_mapping` |
| `[linkedin_consent]` | `client_id client_secret public_url state_secret link_ttl_days(30)` |
| `[http]` | for trusted endpoints (source, webhook): `timeout_secs(20) connect_timeout_secs(5) retries(2) block_private_networks(false)` |

Environment: `POSTER_CONFIG`, `POSTER_BIND`, `POSTER_API_KEY`, `LOG_FORMAT`, `RUST_LOG`.

## Operations

- **Security:**
  - The API key is compared in constant time.
  - Photo URLs can't reach private, loopback or metadata addresses. This is checked at DNS resolution and on redirects.
  - Downloads are capped at 10 MiB, and decoded images at 8000 px.
  - Pushed events can never read local files.
- **Resilience:**
  - Outbound HTTP retries 429, 5xx, timeouts and connection errors with backoff.
  - The photo cache serves stale entries while the upstream is down.
- **Scaling:** use a bucket with `output.local = false`, and put `cache_dir` and `consent_store_dir` on shared storage. Remember that async run state is per replica.
- **Logging:** use `LOG_FORMAT=json` in production. Every line carries the request id.
- **Lifecycle:** SIGTERM shuts down gracefully. The Docker image runs as non-root and has a `HEALTHCHECK`.

## Architecture

```
poster-engine   CLI, HTTP API, config, wiring
  ├─ poster-adapters   sources (sql, http, json_dir) · photos · SVG/PNG renderer · copy (template, Claude) · sinks (fs, bucket, webhook)
  └─ poster-core       domain, ports (traits), Pipeline. No IO.
```

To plug in your own system, implement a port from `poster-core/src/ports.rs`:

| Port | Job |
|---|---|
| `EventSource` | load an event |
| `PhotoProvider` | find a photo |
| `PosterRenderer` | render a poster |
| `CopyWriter` | write the caption and alt text |
| `ArtifactSink` | store a poster, and finalize the run |

Then pass it to `Pipeline::builder()`.

## Development

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --all
```
