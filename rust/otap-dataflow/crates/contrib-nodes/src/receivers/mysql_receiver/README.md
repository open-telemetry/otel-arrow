# MySQL configuration preparation

This stage provides side-effect-free configuration preparation behind the
opt-in `mysql` feature. It validates explicit connection and verified-TLS
settings, shared polling/checkpoint budgets, and watermark shapes. Diagnostics
and Debug output redact operator-provided values. Preparation does not open
files, connect to MySQL, or validate SQL safety.

There is no executable receiver or registered runtime factory in this stage.
The existing published dependencies remain unchanged; no Git driver pin is
required for configuration preparation.

The [standalone TLS fixture](fixtures/tls/README.md) provides a separate
real-server preflight and offline Python helper tests. It does not qualify a
receiver implementation.
