# syntax=docker/dockerfile:1
# The two images behind compose.yaml. The context holds what a release already
# built, for each architecture: bin/<amd64|arm64>/{oored,oore,oore-web} and
# web-dist. See `make docker-images`.
FROM debian:bookworm-slim AS base
RUN apt-get update \
  && apt-get install -y --no-install-recommends \
    ca-certificates curl git jq openssh-client openssl tini \
  && rm -rf /var/lib/apt/lists/* \
  && useradd --create-home --uid 1000 oore \
  && install -d -o oore -g oore /data /join
ENV OORE_CONTAINER=1

FROM base AS server
ARG TARGETARCH
COPY --chmod=0755 bin/$TARGETARCH/oored bin/$TARGETARCH/oore bin/$TARGETARCH/oore-web /opt/oore/bin/
COPY web-dist /opt/oore/web-dist
COPY --chmod=0755 scripts/server.sh scripts/link /opt/oore/bin/
ENV PATH=/opt/oore/bin:$PATH \
  OORED_DATA_DIR=/data \
  OORE_SETUP_STATE_FILE=/data/oore.db \
  OORE_CONFIG_FILE=/data/cli.json \
  OORE_DAEMON_URL=http://127.0.0.1:8787 \
  OORE_PUBLIC_URL=http://localhost:4173
USER oore
# Which release this is, for the Updates page.
ARG RELEASE=
ARG CHANNEL=
RUN if [ -n "$RELEASE" ]; then \
    mkdir ~/.oore && cd ~/.oore \
    && echo "$RELEASE" > VERSION && echo "$CHANNEL" > CHANNEL \
    && echo oore-ci/oore.build > GITHUB_REPO; \
  fi
VOLUME /data
EXPOSE 4173
HEALTHCHECK --interval=10s --timeout=5s --start-period=30s \
  CMD curl -fsS http://127.0.0.1:4173/healthz >/dev/null
ENTRYPOINT ["tini", "--", "server.sh"]

# npm, and yarn and pnpm in the version an app's package.json asks for.
FROM node:24-bookworm-slim AS node
RUN corepack enable

# Java 21 for the apps that ask for it, such as Capacitor's.
FROM eclipse-temurin:21-jdk AS java21

# Flutter and the Android SDK are not in the image: Google's terms allow each
# person to download the SDK, not us to pass it on. They land in the home
# directory's volume when first needed and stay there.
FROM base AS runner
ARG TARGETARCH
RUN apt-get update \
  && apt-get install -y --no-install-recommends \
    build-essential openjdk-17-jdk-headless unzip xz-utils zip \
  && rm -rf /var/lib/apt/lists/*
COPY --from=node /usr/local/bin/ /usr/local/bin/
COPY --from=node /usr/local/lib/node_modules/ /usr/local/lib/node_modules/
COPY --from=java21 /opt/java/openjdk/ /opt/java/21/
COPY --chmod=0755 bin/$TARGETARCH/oore /opt/oore/bin/
COPY --chmod=0755 scripts/runner.sh scripts/flutter /opt/oore/bin/
RUN ln -s flutter /opt/oore/bin/dart
ENV PATH=/opt/oore/bin:/home/oore/tools/android/cmdline-tools/latest/bin:/home/oore/tools/android/platform-tools:$PATH \
  ANDROID_HOME=/home/oore/tools/android \
  GRADLE_USER_HOME=/home/oore/tools/gradle \
  PUB_CACHE=/home/oore/tools/pub \
  COREPACK_ENABLE_DOWNLOAD_PROMPT=0 \
  OORE_DAEMON_URL=http://127.0.0.1:8787
USER oore
VOLUME /home/oore
ENTRYPOINT ["tini", "--", "runner.sh"]
