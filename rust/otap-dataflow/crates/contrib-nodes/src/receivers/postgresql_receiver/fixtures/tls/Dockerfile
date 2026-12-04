# Copyright The OpenTelemetry Authors
# SPDX-License-Identifier: Apache-2.0

FROM postgres:15.20@sha256:868b5ee219026c0f34c99d696d4494ccb3705cf1a18bed1e0b9de64d9c011ccd

COPY init.sql /docker-entrypoint-initdb.d/10-receiver-fixture.sql
COPY start-postgres.sh /usr/local/bin/start-postgres-tls

RUN sed -i 's/\r$//' /usr/local/bin/start-postgres-tls \
    /docker-entrypoint-initdb.d/10-receiver-fixture.sql \
    && chmod 0755 /usr/local/bin/start-postgres-tls

ENTRYPOINT ["/usr/local/bin/start-postgres-tls"]
