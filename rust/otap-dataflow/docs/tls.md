# TLS Configuration and Behavior

This page describes the TLS settings that components of the OTAP Dataflow Engine
share. Component docs cover only their own examples and differences.

Terms used on this page:

- **Server:** a component that accepts connections, such as a receiver.
- **Client:** a component that opens connections, such as an exporter.
- **CA (certificate authority):** issues certificates. Trusting a CA means
  accepting the certificates it issued.
- **mTLS (mutual TLS):** the client also presents a certificate, and the server
  verifies it.
- **Handshake:** the start of a TLS connection, when certificates are verified.
- **PEM:** the text format used for certificates and keys.

To choose the TLS crypto library, see [Cryptography](crypto.md).

## Components

<!-- markdownlint-disable MD013 -->

| Component | Field | Type | Reloads changed files |
| --- | --- | --- | --- |
| [OTLP receiver](otlp-receiver.md#tls-support), gRPC | `protocols.grpc.tls` | Server | Yes |
| [OTLP receiver](otlp-receiver.md#tls-support), HTTP | `protocols.http.tls` | Server | Yes |
| [OTAP receiver](../crates/core-nodes/src/receivers/otap_receiver/README.md) | `tls` | Server | Yes |
| [Syslog/CEF receiver](../crates/core-nodes/src/receivers/syslog_cef_receiver/README.md) | `protocol.tcp.tls` | Server | Yes |
| [OTLP/gRPC exporter](../crates/core-nodes/src/exporters/otlp_grpc_exporter/README.md#tls-certificate-reload) | `tls` | Client | Only with `tls.reload.mode: poll` |
| [OTLP/HTTP exporter](../crates/core-nodes/src/exporters/otlp_http_exporter/README.md) | `http.tls` | Client | No |
| [OTAP exporter](../crates/core-nodes/src/exporters/otap_exporter/README.md) | `tls` | Client | No |
| [HTTPS proxy](proxy-support.md) for the OTLP/gRPC and OTAP exporters | `proxy.tls` | Client | Reads files for each new proxy connection |
| [ClickHouse exporter](../crates/contrib-nodes/src/exporters/clickhouse_exporter/README.md#tls--mtls) | `tls` | Client | No |
| [OAuth2 client auth extension](../crates/contrib-extensions/src/oauth2_client_auth/README.md#token-endpoint-tls) | `tls` | Client | No |
| [OpAMP controller extension](opamp.md#tlsmtls-behaviour) | `tls` | Client | No |
| [Admin API client](../crates/admin-api/README.md) | `with_tls(...)` in Rust code | Client | No |
| [`dfctl`](../crates/ctl/README.md#connect-to-a-remote-engine-with-tls) | Flags such as `--ca-file` | Client | No |

<!-- markdownlint-enable MD013 -->

Components marked "No" read the files once, at startup. To use new files,
restart the process or reconfigure the pipeline that contains the component.

The Kafka, MySQL, PostgreSQL, SQL Server, and Windows Event Forwarding
components have their own `tls` settings. This page does not apply to them.

## Architecture

All servers use the same TLS code, so their settings and reload work the same
way. The one exception is `handshake_timeout`, described in
[Server Settings](#server-settings).

Clients share the settings but not all of the code. The OTLP/gRPC, OTAP, and
ClickHouse exporters share one certificate loader. Each other client has its
own, which is why clients support different options.

A server uses its files during the handshake, before it reads any telemetry:

```text
Client connects
      |
      v
Handshake
  1. Server presents its certificate      <- cert_file, key_file
  2. Server verifies the client (mTLS)    <- client_ca_file
      |
      v
Receiver reads telemetry
```

Certificates are kept in memory. A reload has three steps:

1. **Detect** that a file changed.
2. **Load** the new files and check them, while connections continue to use the
   certificates in memory.
3. **Swap** the new certificates in. If step 2 fails, nothing is swapped.

Handshakes never wait for files to load. What starts a reload depends on the
file:

- **Server certificate and key:** a new connection.
- **Client CA on a server:** a background thread.
- **OTLP/gRPC exporter files:** a timer. After the swap, the exporter opens new
  connections. Requests already in progress finish on the old ones.

For implementation details, see the comments in
[tls_utils.rs](../crates/otap/src/tls_utils.rs) (servers and shared loading) and
[client_tls_reload.rs](../crates/otap/src/client_tls_reload.rs) (OTLP/gRPC
exporter reload).

## Common Settings

Servers and clients both use these fields for their own certificate. A client
needs one only for mTLS.

| Field | Description |
| --- | --- |
| `cert_file` | Path to the PEM certificate, followed by any intermediate certificates. |
| `key_file` | Path to the PEM private key. |
| `cert_pem`, `key_pem` | The same values as inline text. Never reloaded. |
| `strict_identity_validation` | Check this certificate before using it. Default `false`. See [Strict Identity Validation](#strict-identity-validation). |

- Set both the certificate and the key, either as files or inline. If you set
  both forms, the files are used.
- Files read through the shared TLS file loader can be at most 4 MiB. The Admin
  API client, including `dfctl`, does not enforce this limit.
- TLS 1.2 and 1.3 are supported. The version and cipher suites cannot be
  configured.
- **Unknown fields inside `tls` are ignored without an error.** Check the
  spelling of field names.

## Server Settings

Without a `tls` block, a server accepts plaintext. With one, it must have a
certificate and key, or startup fails.

<!-- markdownlint-disable MD013 -->

| Field | Default | Description |
| --- | --- | --- |
| `client_ca_file` | none | Path to the PEM CA certificates used to verify clients. Turns on mTLS. |
| `client_ca_pem` | none | The same value as inline text. Ignored if `client_ca_file` is set. |
| `include_system_ca_certs_pool` | `false` | Also accept clients whose certificate was issued by a CA that the operating system trusts. Turns on mTLS. |
| `handshake_timeout` | `10s` | Close the connection if the handshake takes longer. Not applied by the OTLP receiver's HTTP protocol. |
| `reload_interval` | `5m` | How often to check files for changes. See [Reload on Servers](#reload-on-servers). |
| `watch_client_ca` | `false` | Reload `client_ca_file` as soon as it changes, instead of at `reload_interval`. |

<!-- markdownlint-enable MD013 -->

Example with mTLS:

```yaml
tls:
  cert_file: /etc/otel/tls/tls.crt
  key_file: /etc/otel/tls/tls.key
  client_ca_file: /etc/otel/client-ca/ca.crt
```

- With mTLS on, clients without a certificate from a trusted CA are rejected.
- The operating system usually trusts many public CAs. With
  `include_system_ca_certs_pool: true`, a certificate from any of them is
  accepted.
- If a client sends a list of supported protocols (ALPN), the list must include
  `h2` (HTTP/2). Otherwise the server rejects the connection.
- Certificate revocation lists (CRLs) are not checked. To stop accepting a
  client certificate before it expires, stop trusting the CA that issued it.
- Each OTLP/gRPC or OTAP receiver instance handles up to 64 handshakes at the
  same time. More connections wait until one finishes.

## Client Settings

<!-- markdownlint-disable MD013 -->

| Field | Default | Description |
| --- | --- | --- |
| `ca_file` | none | Path to the PEM CA certificates used to verify the server. |
| `ca_pem` | none | The same value as inline text. If you set both, both are trusted. |
| `include_system_ca_certs_pool` | `true` | Also trust the CAs that the operating system trusts. If `false`, set `ca_file` or `ca_pem`. |
| `server_name_override` | endpoint host | Name that the server certificate must contain. |
| `insecure` | `false` | Do not use TLS. An `http://` endpoint already does this. |
| `insecure_skip_verify` | `false` | Use TLS without verifying the server certificate. Use only for testing. |
| `reload_interval` | `5m` | Has no effect on clients. See [Reload on Clients](#reload-on-clients). |

<!-- markdownlint-enable MD013 -->

Example with a private CA and mTLS:

```yaml
tls:
  ca_file: /etc/otel/tls/ca.crt
  include_system_ca_certs_pool: false
  cert_file: /etc/otel/tls/tls.crt
  key_file: /etc/otel/tls/tls.key
```

**To use TLS, the endpoint must start with `https://`** (`wss://` for OpAMP).
With an `http://` endpoint, some clients ignore the `tls` block and send
plaintext, as the next table shows.

An `https://` endpoint works without a `tls` block and trusts the operating
system's CAs. OpAMP always needs a `tls` block for `wss://`.

Clients differ in these cases. "Error" means that the client does not start or
does not connect.

<!-- markdownlint-disable MD013 -->

| Client | `tls` block with `http://` | `insecure: true` with `https://` | `server_name_override` | `insecure_skip_verify: true` |
| --- | --- | --- | --- | --- |
| OTLP/gRPC and OTAP exporters | **Sends plaintext** | Error, or uses TLS if `ca_file` or `ca_pem` is set | Supported | Error |
| OTLP/HTTP exporter | **Sends plaintext** | Uses TLS and logs a warning | Error | Supported |
| OAuth2 client auth extension | **Sends plaintext** | Error | Error | Supported |
| HTTPS proxy | **Sends plaintext** to the proxy | Error | Supported | Error |
| ClickHouse exporter | Error | Error | Supported | Error |
| OpAMP controller extension | Error | Error | Error | Error |
| Admin API client | Error | Error | Error | Supported |
| `dfctl` | Error | No flag | No flag | Supported |

<!-- markdownlint-enable MD013 -->

## Strict Identity Validation

Set `strict_identity_validation: true` to check a component's own certificate,
the first one in `cert_file` or `cert_pem`, before it is used. The check runs
at startup and on each reload.

```yaml
tls:
  cert_file: /etc/otel/tls/tls.crt
  key_file: /etc/otel/tls/tls.key
  strict_identity_validation: true
```

With the option on, the certificate is rejected if:

- it is not yet valid, or has expired.
- it uses X.509 version 1 or 2.
- its key usage does not allow digital signatures.
- its extended key usage does not allow server authentication (for servers) or
  client authentication (for clients).
- the private key does not match it, or the match cannot be confirmed.
- for clients, the key file or `key_pem` contains more than one private key.

A certificate without key usage or extended key usage is accepted.

When the certificate is rejected:

- At startup, the component does not start.
- On reload, the new files are not used, and the current certificate stays in
  use.

With the option off (the default), a certificate with the date, X.509 version,
or usage problems above is still used, and the
`tls.identity.strict_validation_failed` event is logged. A private key that
does not match is handled as before: servers handle it as described in
[Server certificate and key](#server-certificate-and-key), and the exporters
reject it.

The HTTPS proxy, the OAuth2 client auth extension, and the OpAMP controller
extension did not check their certificate before this option existed. With the
option off, they continue without rejecting it, and log the
`tls.client_identity.validation_failed` event for each certificate and key pair
that fails these checks, including a key that does not match. Each pair is
logged once while it is among the 256 most recently used pairs in the process.
The TLS library can still reject a key that does not match when the client or
proxy connection is set up.

The option does not change how the other side's certificate is verified. A
certificate that expires while in use is not removed. Replace certificates
before they expire.

All servers and clients in the [Components](#components) table support this
option, except the Admin API client and `dfctl`. The Admin API client fails
with an error if the option is `true`. `dfctl` has no flag for it.

## Reload on Servers

A server reloads changed TLS files without a restart. A successful reload
applies to subsequent full TLS handshakes, not to open connections. If a reload
fails, the server keeps using the previous TLS material.

<!-- markdownlint-disable MD013 -->

| Files | When they are checked | What triggers a reload |
| --- | --- | --- |
| `cert_file`, `key_file` | On a new connection, at most once per `reload_interval` | The modification time of either file changed |
| `client_ca_file`, with `watch_client_ca: false` | Every `reload_interval` | The modification time, in whole seconds, is newer |
| `client_ca_file`, with `watch_client_ca: true` | When its directory changes | The content changed |

<!-- markdownlint-enable MD013 -->

Set `reload_interval` to `1s` or more. Smaller values can cause constant
checking. `null` means `5m`; it does not turn reload off. For certificates that
are replaced often, use an interval shorter than the time between the new
certificate being written and the old one expiring.

There is no independent watcher for changes to the operating system's CA list.
When `client_ca_file` is configured with
`include_system_ca_certs_pool: true`, reloading that client CA also rebuilds the
verifier with the current system CAs. Otherwise, restart the engine to pick up
changes to the system CA list.

### Server certificate and key

- A full handshake that triggers a reload still uses the old certificate. Later
  full handshakes use the new one once the reload succeeds. Replace
  certificates before they expire.
- At startup, the server logs a warning if `cert_file` and `key_file` do not
  match, but starts anyway. Handshakes using that pair may fail. With
  `strict_identity_validation: true`, the server does not start.
- During reload, the server rejects a mismatched pair and keeps using the
  previous pair. Replace both files in one step, as Kubernetes does.
- The log events are `tls.cert_reloaded` and `tls.cert_reload_failed`.

### Client CA

Reloading `client_ca_file` does not clear the TLS session cache. A client
resuming a session may not have its certificate checked against the updated CA
list. If removing a trusted CA must take effect immediately, restart the engine
after updating the CA file. This clears cached sessions and closes open
connections.

With `watch_client_ca: false`:

- If you restore an older file, run `touch` on it. Otherwise its old modification
  time hides the change.
- If a new file is invalid, it is not read again until its modification time
  changes.
- The log events are `tls.poll_watcher.reload_success` and
  `tls.poll_watcher.reload_failed`.

With `watch_client_ca: true`:

- Changes are loaded within about one second. If the file is missing or invalid,
  the server retries after 1 second, then waits twice as long each time, up to
  60 seconds.
- The log events are `tls.file_watcher.reload_success` and
  `tls.file_watcher.reload_failed`.

Only the directory that contains `client_ca_file` is watched. Keep
`watch_client_ca: false` if the file is:

- a symbolic link to a file in another directory. Files at the top level of a
  Kubernetes volume are links too, but they work.
- in a subdirectory of a Kubernetes volume.
- on a network file system, which may not report changes made by other machines.

## Reload on Clients

Only the OTLP/gRPC exporter can reload files. It is off by default. To turn it
on:

```yaml
tls:
  ca_file: /etc/otel/tls/ca.crt
  reload:
    mode: poll
    interval: 5m
```

See [TLS certificate reload](../crates/core-nodes/src/exporters/otlp_grpc_exporter/README.md#tls-certificate-reload)
in the exporter docs. Other clients ignore `reload` without an error. Reload for
other exporters is tracked in
[#4165](https://github.com/open-telemetry/otel-arrow/issues/4165).

## Kubernetes Secret and ConfigMap Volumes

Kubernetes writes updated files to a new directory, then points the `..data`
link at it:

```text
/etc/otel/tls/tls.crt -> ..data/tls.crt
/etc/otel/tls/tls.key -> ..data/tls.key
/etc/otel/tls/..data  -> ..2026_01_01_00_00_00.123/
```

An update between reading the certificate and reading the key could produce a
pair that does not match. These components avoid that by reading all the listed
files from the same directory:

- Servers: `cert_file` and `key_file`.
- OTLP/gRPC, OTAP, and ClickHouse exporters: `ca_file`, `cert_file`, and
  `key_file`.

When you mount TLS files:

- Put the certificate and its key in the same volume. Separate volumes are
  updated at different times.
- Do not use `subPath`. Kubernetes does not update `subPath` mounts.
- Expect a delay. Kubernetes first has to update the volume, and then the
  component has to check it.

## Troubleshooting

Failed handshakes are logged as follows:

| Receiver | Log event |
| --- | --- |
| OTLP/gRPC, OTAP | `tls.handshake.failed`, `tls.handshake.timeout` |
| Syslog/CEF | `syslog_cef_receiver.tls.handshake.failed` |
| OTLP/HTTP | Not logged |

Check that a certificate was issued by the expected CA. If there are
intermediate certificates, add `-untrusted intermediates.crt`:

```bash
openssl verify -CAfile ca.crt tls.crt
```

Check the dates, host names, and allowed uses of a certificate:

```bash
openssl x509 -in tls.crt -noout -dates \
  -ext subjectAltName,keyUsage,extendedKeyUsage
```

Check that a certificate and key match. Both commands must print the same public
key:

```bash
openssl x509 -in tls.crt -noout -pubkey
openssl pkey -in tls.key -pubout
```

Test a connection to a receiver. For mTLS, also add `-cert client.crt` and
`-key client.key`:

```bash
openssl s_client -connect localhost:4317 -servername localhost \
  -CAfile ca.crt -alpn h2
```

`Verify return code: 0 (ok)` means that the server certificate is trusted. With
TLS 1.3, the server can still reject the client certificate after this line, so
also check the receiver log.
