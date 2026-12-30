# syntax=docker/dockerfile:1

# The server, with the admin pages in it, as one static binary:
#
#   docker build -t visaldb .
#   docker run -d --name visaldb --stop-timeout 60 -v visaldb:/data \
#     -p 127.0.0.1:5432:5432 -p 127.0.0.1:5480:5480 -e VISALDB_PASSWORD=secret visaldb
#
# The first time, that makes the user postgres, an admin. Without VISALDB_PASSWORD the server
# chooses the password, and `docker logs visaldb` shows it. It also makes a certificate, so
# clients connect with sslmode=require, and the admin pages are at https://localhost:5480, where
# the browser warns, as nobody vouches for that certificate.
#
# A config is only for more, such as S3 or another certificate:
#
#   docker run ... -v ./visaldb.json:/etc/visaldb.json:ro visaldb serve /etc/visaldb.json
#
# In it, "files" (or "local_path" of "s3") has to be /data. "listen" has to be "0.0.0.0:5432",
# and that of "admin" "0.0.0.0:5480": at 127.0.0.1, only the container itself could connect.
# With S3 it needs the volume too: the newest commits are only in the log there.
#
# The server never writes the config. A setting that the admin pages change is in
# /data/.settings.json, which counts over the config.
#
# The server may wait 10 seconds for statements that run, and then writes the log into segments.
# Docker kills it after 10 seconds, unless --stop-timeout says more.

FROM node:26-alpine AS admin
WORKDIR /build/admin
COPY admin/package.json admin/pnpm-lock.yaml admin/pnpm-workspace.yaml ./
# The version of pnpm is the packageManager of package.json.
RUN npm install -g "$(node -p 'require("./package.json").packageManager')" \
    && pnpm install --frozen-lockfile
COPY admin ./
RUN pnpm build

# On Alpine the target is musl, whose binaries are static.
FROM rust:1-alpine AS server
# For aws-lc and mimalloc, which are written in C.
RUN apk add --no-cache cmake make musl-dev perl
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY s3 s3
COPY cli cli
# The server has the SQL reference in it, for agents that ask what works.
COPY docs/sql.md docs/sql.md
COPY --from=admin /build/admin/dist admin/dist
# How many crates are built at once. Fewer need less memory. Empty is one for each processor.
ARG JOBS=
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/cli/target \
    cd cli \
    && cargo build --locked --profile dist --features admin-ui ${JOBS:+-j "$JOBS"} \
    && cp target/dist/visaldb /visaldb \
    && mkdir /data

# Has the certificates that HTTPS to S3 needs, and no shell.
FROM gcr.io/distroless/static-debian13:nonroot
COPY --from=server /visaldb /usr/local/bin/visaldb
# A new volume gets the owner of the directory, so that the server can write to it.
COPY --from=server --chown=nonroot:nonroot /data /data
VOLUME /data
EXPOSE 5432 5480
ENTRYPOINT ["visaldb"]
CMD ["serve", "/data", "--listen", "0.0.0.0:5432", "--admin-listen", "0.0.0.0:5480"]
