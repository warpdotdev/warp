FROM ubuntu:24.04

# Opt into the agent entrypoint's non-root rollout gate (see warp-agent-docker's README).
ENV WARP_AGENT_NONROOT=1

ENV RUSTUP_HOME=/usr/local/rustup
ENV CARGO_HOME=/usr/local/cargo
ENV TFENV_ROOT=/usr/local/tfenv
ENV PATH=/usr/local/cargo/bin:/usr/local/go/bin:/usr/local/tfenv/bin:$PATH

# This set of packages is adapted from ./script/bootstrap in warp-internal and warp-server.
# It doesn't include *everything* (ex. no wgslfmt), but is enough to build and test Warp.

# Install system-level packages. These are needed to build on Linux, and/or to run integration tests.
RUN set -eux; \
  apt-get update; \
  apt-get install -y --no-install-recommends \
    pkg-config git build-essential libclang-dev curl unzip zsh fish vim locales sudo gnupg2 \
    protobuf-compiler libprotobuf-dev \
    fontconfig zlib1g libasound2-dev \
    libx11-6 libxcb1 libxi6 libxcursor1 libxkbcommon-x11-0 \
    libwayland-client0 libwayland-egl1 \
    mesa-vulkan-drivers libegl1 \
    libsqlite3-dev libmysqlclient-dev \
    ca-certificates \
    openssh-client netcat-openbsd lsof \
    xvfb

# Keep the PGDG trust root in the repository so key changes require review.
COPY docker/agent-dev/pgdg.asc /etc/apt/keyrings/pgdg.asc

# Use PostgreSQL 17 to match warp-server's staging and production major version.
# The package creates 17/main without starting it during the build. To use it:
#   sudo pg_ctlcluster 17 main start
#   sudo -u postgres createuser -s "$(whoami)" && sudo -u postgres createdb "$(whoami)"
RUN set -eux; \
  printf '%s\n' \
    'Types: deb' \
    'URIs: https://apt.postgresql.org/pub/repos/apt' \
    'Suites: noble-pgdg' \
    'Components: main' \
    'Signed-By: /etc/apt/keyrings/pgdg.asc B97B0AFCAA1A47F044F244A07FCC7D46ACCC4CF8' \
    > /etc/apt/sources.list.d/pgdg.sources; \
  apt-get update; \
  apt-get install -y --no-install-recommends \
    libpq-dev postgresql-17 postgresql-client-17 postgresql-17-pgvector; \
  rm -f /etc/apt/sources.list.d/pgdg.sources /etc/apt/keyrings/pgdg.asc; \
  rm -rf /var/lib/apt/lists/*

# Install rustup. The pinned Rust toolchain is installed below from rust-toolchain.toml.
RUN set -eux; \
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal; \
  chmod -R a+w $RUSTUP_HOME $CARGO_HOME; \
  rustup --version; \
  cargo --version; \
  rustc --version

# Install go and go command-line tools we use.
RUN set -eux; \
  dpkgArch="$(dpkg --print-architecture)"; ARCH="${dpkgArch##*-}"; \
  curl --proto '=https' --tlsv1.2 -fsSLO https://go.dev/dl/go1.26.5.linux-$ARCH.tar.gz; \
  tar -C /usr/local -xzf go1.26.5.linux-$ARCH.tar.gz; \
  go version; \
  go env -w "GOPRIVATE=github.com/warpdotdev/*"; \
  CGO_ENABLED=0 go install -tags='no_clickhouse no_libsql no_mssql no_mysql no_sqlite3 no_vertica no_ydb' github.com/pressly/goose/v3/cmd/goose@v3.24.1; \
  echo "Installed goose"; \
  go install github.com/vektra/mockery/v2@v2.53.5; \
  echo "Installed mockery"; \
  go install google.golang.org/protobuf/cmd/protoc-gen-go@v1.36.6; \
  echo "Installed protoc-gen-go"; \
  go install google.golang.org/grpc/cmd/protoc-gen-go-grpc@v1.2.0; \
  echo "Installed protoc-gen-go-grpc"; \
  rm go1.26.5.linux-$ARCH.tar.gz

# Install golangci-lint. It refuses to load a config that targets a newer Go
# release than the one golangci-lint itself was built with, so this pin has to
# keep up with the Go toolchain above.
RUN curl -sSfL https://raw.githubusercontent.com/golangci/golangci-lint/HEAD/install.sh | sh -s -- -b /usr/local/go/bin v2.15.0 \
    && golangci-lint --version

# Preinstall the static tokenizers library so Go cgo builds that link
# -ltokenizers resolve it from the default search path. A checkout that ships its
# own copy still wins, since cgo passes its -L first. Keep the pin in step with
# what consuming builds expect.
RUN set -eux; \
  tokenizers_version=v1.27.0; \
  case "$(dpkg --print-architecture)" in \
    amd64) tokenizers_asset='libtokenizers.linux-x86_64.tar.gz';; \
    arm64) tokenizers_asset='libtokenizers.linux-arm64.tar.gz';; \
    *) echo "no libtokenizers release for $(dpkg --print-architecture)" >&2; exit 1;; \
  esac; \
  tokenizers_tmp="$(mktemp -d)"; \
  curl --proto '=https' --tlsv1.2 -fsSL \
    "https://github.com/daulet/tokenizers/releases/download/$tokenizers_version/$tokenizers_asset" \
    -o "$tokenizers_tmp/libtokenizers.tar.gz"; \
  tar -xzf "$tokenizers_tmp/libtokenizers.tar.gz" -C "$tokenizers_tmp"; \
  install -m 0644 "$tokenizers_tmp/libtokenizers.a" /usr/local/lib/libtokenizers.a; \
  rm -rf "$tokenizers_tmp"

# Install Node
# Adapted from https://github.com/nodejs/docker-node/blob/eda40f3c41d33cb595232cb7000ab31af1ce2f02/25/bookworm/Dockerfile#L8-L17
RUN set -eux; \
    ARCH= ; dpkgArch="$(dpkg --print-architecture)"; \
    case "${dpkgArch##*-}" in \
      amd64) ARCH='x64';; \
      arm64) ARCH='arm64';; \
    esac; \
    curl --proto '=https' --tlsv1.2 -fsSLO --compressed "https://nodejs.org/dist/v25.0.0/node-v25.0.0-linux-$ARCH.tar.xz"; \
    tar -xJf node-v25.0.0-linux-$ARCH.tar.xz -C /usr/local --strip-components=1 --no-same-owner; \
    rm node-v25.0.0-linux-$ARCH.tar.xz; \
    ln -s /usr/local/bin/node /usr/local/bin/nodejs; \
    node --version; \
    npm --version; \
    npm install -g corepack; \
    corepack enable

# Ensure the correct Rust toolchain is installed
COPY ./rust-toolchain.toml ./setup/rust-toolchain.toml
RUN set -eux; \
  cd ./setup; \
  rustup toolchain install; \
  rustup default "$(rustup show active-toolchain | cut -d' ' -f1)"

# Install all dependencies needed to build, run, and test Warp
COPY ./script ./setup/script
RUN apt-get update && cd ./setup && ./script/linux/install_test_deps

# Add the Google Cloud SDK repository and install:
# - The gcloud CLI
# - The GKE gcloud auth plugin
# These are mostly used for verifying Terraform changes.
RUN set -eux; \
  install -d -m 0755 /usr/share/keyrings; \
  curl -fsSL https://packages.cloud.google.com/apt/doc/apt-key.gpg \
    | gpg --batch --yes --dearmor -o /usr/share/keyrings/cloud.google.gpg; \
  echo "deb [signed-by=/usr/share/keyrings/cloud.google.gpg] https://packages.cloud.google.com/apt cloud-sdk main" \
    > /etc/apt/sources.list.d/google-cloud-sdk.list; \
  apt-get update; \
  apt-get install -y --no-install-recommends google-cloud-cli google-cloud-cli-gke-gcloud-auth-plugin; \
  rm -rf /var/lib/apt/lists/*; \
  gke-gcloud-auth-plugin --version

# Install Terraform via tfenv. We preinstall the currently-pinned version, but
# if the version pinned in our repo changes, it will get reinstalled on demand.
# We should keep this up-to-date to avoid unnecessary reinstalls.
#
# tfenv itself is pinned to release tag v3.2.2 for build reproducibility.
RUN set -eux; \
  git clone --depth=1 --branch v3.2.2 https://github.com/tfutils/tfenv.git /usr/local/tfenv; \
  tfenv install 1.15.5; \
  tfenv use 1.15.5; \
  terraform version

# Tools needed to run and test the oz-local local development stack
# (warp-server/script/oz-local): a local Postgres + Redis backing store, the
# Docker CLI/daemon for the docker worker backend, a JRE for the GCP Pub/Sub
# emulator, and small Go/Rust binaries used by the stack's process supervisor
# and dev hot-reload.
RUN set -eux; \
  apt-get update; \
  apt-get install -y --no-install-recommends \
    docker.io \
    postgresql postgresql-contrib postgresql-16-pgvector \
    redis-server \
    openjdk-17-jre-headless google-cloud-cli-pubsub-emulator \
    jq; \
  rm -rf /var/lib/apt/lists/*

# process-compose: supervises the oz-local stack's processes.
RUN set -eux; \
  curl -fsSL https://raw.githubusercontent.com/F1bonacc1/process-compose/main/scripts/get-pc.sh \
    | sh -s -- -d -b /usr/local/bin; \
  process-compose version

# watchexec: powers warp-server's script/server hot-reload.
RUN set -eux; \
  dpkgArch="$(dpkg --print-architecture)"; \
  case "$dpkgArch" in \
    amd64) WATCHEXEC_ARCH=x86_64-unknown-linux-gnu ;; \
    arm64) WATCHEXEC_ARCH=aarch64-unknown-linux-gnu ;; \
  esac; \
  curl -fsSL "https://github.com/watchexec/watchexec/releases/download/v2.3.2/watchexec-2.3.2-$WATCHEXEC_ARCH.tar.xz" -o /tmp/watchexec.tar.xz; \
  mkdir -p /tmp/watchexec-extract; \
  tar -xJf /tmp/watchexec.tar.xz -C /tmp/watchexec-extract; \
  cp "$(find /tmp/watchexec-extract -name watchexec -type f | head -1)" /usr/local/bin/watchexec; \
  chmod +x /usr/local/bin/watchexec; \
  rm -rf /tmp/watchexec.tar.xz /tmp/watchexec-extract; \
  watchexec --version

# Temporal CLI: runs oz-local's local Temporal dev server for agent dispatch.
RUN set -eux; \
  curl -sSf https://temporal.download/cli.sh | sh; \
  ln -s /root/.temporalio/bin/temporal /usr/local/bin/temporal; \
  temporal --version

# Coding Agent CLIs (optional, makes image significantly larger)
ARG INSTALL_CODING_AGENTS=false
RUN if [ "$INSTALL_CODING_AGENTS" = "true" ]; then \
      npm install -g \
        @anthropic-ai/claude-code \
        @openai/codex \
        @google/gemini-cli && \
      curl -fsSL https://cli.github.com/packages/githubcli-archive-keyring.gpg \
        | dd of=/usr/share/keyrings/githubcli-archive-keyring.gpg 2>/dev/null && \
      chmod go+r /usr/share/keyrings/githubcli-archive-keyring.gpg && \
      echo "deb [arch=$(dpkg --print-architecture) signed-by=/usr/share/keyrings/githubcli-archive-keyring.gpg] https://cli.github.com/packages stable main" \
        > /etc/apt/sources.list.d/github-cli.list && \
      apt-get update && apt-get install -y --no-install-recommends gh && \
      rm -rf /var/lib/apt/lists/* && \
      echo "Installed coding agent CLIs:" && \
      claude --version && \
      codex --version && \
      gemini --version && \
      gh --version && \
      echo "All CLIs verified" ; \
    fi
