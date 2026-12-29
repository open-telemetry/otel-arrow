# Admin Interface

This crate is currently pre-1.0. Its public API may evolve between minor
releases.

`otel-arrow-dfe-admin` provides:

- admin, health, status, and telemetry HTTP endpoints;
- live pipeline mutation endpoints for create, replace, resize, rollout
  tracking, and shutdown tracking;
- an embedded single-page UI served from the same process and origin.

For architecture and runtime behavior details, see
[`docs/admin/architecture.md`](../../docs/admin/architecture.md).
For the admin docs landing page, see
[`docs/admin/README.md`](../../docs/admin/README.md).
For the operator guide to live pipeline mutation, see
[`docs/admin/live-reconfiguration.md`](../../docs/admin/live-reconfiguration.md).

## Main routes

### Embedded UI

- `GET /`: UI entry point.
- `GET /dashboard`: alias to `/`.
- `GET /static/*`: embedded UI assets (HTML/CSS/JS/vendor files).

### Telemetry

- `GET /api/v1/telemetry/live-schema`
- `GET /api/v1/telemetry/metrics`: in `json` and `json_compact`, each metric set
  has the `entity_type` and `entity_uid` of its entity in `/api/v1/entities`.
- `GET /api/v1/telemetry/metrics/aggregate`: groups only have an `entity_type`,
  because they can combine several entities.
- `GET /api/v1/metrics` (alias for `/api/v1/telemetry/metrics`)

### Health and status

- `GET /api/v1/status`
- `GET /api/v1/entities`: every entity of the engine as newline-delimited JSON
  (`application/x-ndjson`), one object per line with its `type`, `uid`,
  `attributes` and `relationships`. Lines are approximately in creation order,
  and the target of every relationship is listed too. An entity stays listed
  while its last metrics wait to be exported. User-configured (`custom`) node
  attributes are not included, because they belong to the node's metric scope
  and not to the entity.
- `GET /api/v1/livez`
- `GET /api/v1/readyz`
- `GET /api/v1/groups/status`
- `GET /api/v1/groups/{pipeline_group_id}/pipelines/{pipeline_id}`
- `GET /api/v1/groups/{pipeline_group_id}/pipelines/{pipeline_id}/status`
- `GET /api/v1/groups/{pipeline_group_id}/pipelines/{pipeline_id}/rollouts/{rollout_id}`
- `GET /api/v1/groups/{pipeline_group_id}/pipelines/{pipeline_id}/shutdowns/{shutdown_id}`
- `GET /api/v1/groups/{pipeline_group_id}/pipelines/{pipeline_id}/livez`
- `GET /api/v1/groups/{pipeline_group_id}/pipelines/{pipeline_id}/readyz`

### Pipeline lifecycle

- `PUT /api/v1/groups/{pipeline_group_id}/pipelines/{pipeline_id}`
- `POST /api/v1/groups/{pipeline_group_id}/pipelines/{pipeline_id}/shutdown`
- `POST /api/v1/groups/shutdown`

### Debug

- `GET /api/v1/debug/pprof/heap`: dump jemalloc heap allocations in pprof
  format. Requires jemalloc as the active allocator with profiling enabled
  (e.g. `_RJEM_MALLOC_CONF="prof:true,prof_active:true,lg_prof_sample:19"`
  on macOS, or `MALLOC_CONF` on Linux). Returns `application/x-protobuf`.
  Returns HTTP 500 if profiling is unavailable or not activated.
- `GET /api/v1/debug/pprof/profile`: collect a CPU profile in pprof format.
  Optional query parameters: `seconds` (sampling duration, default 30) and
  `frequency` (sampling frequency in Hz, default 100). Returns
  `application/x-protobuf`. Not available on Windows.

## Embedded UI layout (crate-relative)

- `ui/index.html`: UI shell and page structure.
- `ui/css/ui.css`, `ui/styles.css`: styles.
- `ui/js/main.js`: orchestration, polling, rendering, interactions.
- `ui/js/metrics-api.js`: endpoint candidate strategy and fetch fallback.
- `ui/js/entity-model.js`: entity parsing, selector entries, counts and selection.
- `ui/js/entity-graph.js`: graph from entities, with metric values joined by uid.
- `ui/js/pipeline-utils.js`: attribute normalization and pipeline/core selectors.
- `ui/js/engine-metrics.js`: engine card aggregation logic.
- `ui/js/pipeline-metrics.js`: pipeline card aggregation logic.
- `ui/js/selection-model.js`: selected pipeline, generation and core, checked against
  entities.
- `ui/js/control-utils.js`, `ui/js/inter-pipeline-topology.js`: shared UI helpers.
- `ui/js/dom-safety.js`: escaping helpers for HTML, attributes, and selector values.
- `ui/vendor/*`: vendored browser runtime dependencies.

Assets are embedded in the binary via `include_dir` and served by
`src/dashboard.rs`.

## Runtime notes

- UI polling cadence is 2 seconds.
- UI metrics polling uses same-origin `/api/v1/telemetry/metrics` then `/api/v1/metrics`.
- Each metrics poll also reads `/api/v1/entities`, the only source of which pipelines,
  cores, nodes and channels exist. If that request fails, the UI shows an error.
- Supported optional query param: `keep_all_zeroes=true|false`.

For operational semantics, metric-name contracts, graph rules, and testing
guidance, see [`docs/admin/architecture.md`](../../docs/admin/architecture.md).

## Security

### Security controls currently in place

- Embedded UI assets are compiled into the binary via `include_dir` and served
  from in-memory embedded files (no runtime static file directory exposure).
- Default admin bind address is loopback (`127.0.0.1:8080`) unless explicitly
  overridden in config.
- Both UI/static responses and `/api/v1/*` API responses include hardened
  browser security headers. The table below lists each header with its
  normative source and purpose:

  | Header | Source | Purpose |
  | --- | --- | --- |
  | `Cache-Control: no-store, no-cache, must-revalidate` | [RFC 9111 section 5.2.2](https://www.rfc-editor.org/rfc/rfc9111#section-5.2.2) | Prevent caching of sensitive responses; `no-store` is the strongest directive, `no-cache`/`must-revalidate` add coverage for older proxies |
  | `X-Frame-Options: DENY` | [RFC 7034](https://www.rfc-editor.org/rfc/rfc7034) (Informational, deprecated) | Legacy anti-clickjacking fallback for browsers that do not implement CSP `frame-ancestors` |
  | `Content-Security-Policy` | [W3C CSP Level 3](https://www.w3.org/TR/CSP3/) | Modern anti-clickjacking and injection defense; `frame-ancestors 'none'` supersedes `X-Frame-Options` in compliant browsers. Applied to UI/static routes only (not meaningful for JSON API responses) |
  | `X-Content-Type-Options: nosniff` | [WHATWG Fetch Standard](https://fetch.spec.whatwg.org/#x-content-type-options-header) | Instructs browser to honor the declared `Content-Type` and not MIME-sniff, preventing responses from being misinterpreted as executable script or HTML |
  | `Referrer-Policy: no-referrer` | [W3C Referrer Policy](https://www.w3.org/TR/referrer-policy/) | Strips the `Referer` header so admin endpoint URLs do not leak to third parties through outbound links |

- UI dependencies are vendored and served locally from `/static/vendor/*`
  (no CDN dependency at runtime).
- UI code uses explicit escaping helpers (`ui/js/dom-safety.js`) for dynamic
  HTML, attributes, and selector values.

### Security improvement TODO

- [ ] Add authentication and authorization for admin endpoints (or require it
  through an enforced integration layer).
- [ ] Add TLS support in-process or enforce TLS at a mandatory front proxy
  boundary.
- [ ] Protect mutating endpoints such as
  `PUT /api/v1/groups/{pipeline_group_id}/pipelines/{pipeline_id}`,
  `POST /api/v1/groups/{pipeline_group_id}/pipelines/{pipeline_id}/shutdown`,
  and `POST /api/v1/groups/shutdown` with stricter access controls than
  read-only endpoints.
- [x] Apply the same hardened response headers to API endpoints
  (`/api/v1/status`, `/api/v1/entities`, `/api/v1/livez`, `/api/v1/readyz`,
  `/api/v1/telemetry/*`, `/api/v1/metrics`), not only UI/static.
- [ ] Harden CSP further by removing `style-src 'unsafe-inline'` (move toward
  nonce/hash-based style policies).
- [ ] Add rate limiting / throttling to protect admin and telemetry endpoints.
- [ ] Add CSRF protection strategy for mutating endpoints when deployed behind
  cookie-based auth proxies.

### Deployment recommendations

- Keep admin bound to loopback whenever possible.
- If remote access is needed, place admin behind a reverse proxy with:
  - TLS termination
  - strong authentication/authorization
  - network ACLs / source allow-listing
  - route-level restrictions for mutating endpoints such as
    `/api/v1/groups/{pipeline_group_id}/pipelines/{pipeline_id}`,
    `/api/v1/groups/{pipeline_group_id}/pipelines/{pipeline_id}/shutdown`,
    and `/api/v1/groups/shutdown`
