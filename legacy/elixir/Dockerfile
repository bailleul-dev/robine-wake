# Robine Wake demo: the real server with emulated hardware, on one port.
# The product app (priv/web, built by `make expo-web`) and the 3D room are
# served side by side at /demo. See README "Demo mode".
#
# Built from the repository root, which holds the web build, the sounds and the
# room the demo serves:
#
#   docker build -f legacy/elixir/Dockerfile -t robine-wake-demo .
#
# `--build-context web=<dir>` replaces the embedded web app (assets/web).
#
#   docker run -p 8080:8080 -e ROBINE_DEMO_ACCESS_CODE=... -v robine-demo:/app/data robine-wake-demo
#
# The runtime image must use the same Debian release as the builder (the
# release ships the builder's ERTS).

ARG BUILDER_IMAGE=elixir:1.20.2-otp-29
ARG RUNTIME_IMAGE=debian:trixie-slim

# The web app embedded in the release.
FROM scratch AS web
COPY assets/web /

FROM ${BUILDER_IMAGE} AS build

RUN apt-get update && apt-get install -y --no-install-recommends build-essential git ca-certificates libmnl-dev \
  && rm -rf /var/lib/apt/lists/*

ENV MIX_ENV=prod MIX_TARGET=host
# Building linux/amd64 on an Apple Silicon Mac runs this stage under Rosetta,
# where the BEAM JIT's dual-mapped code pages are not supported and the VM
# crashes at startup (prim_tty NIF). A single mapping fixes it; harmless on a
# native amd64 builder, and it does not reach the runtime stage.
ENV ERL_FLAGS="+JMsingle true"
WORKDIR /src

RUN mix local.hex --force && mix local.rebar --force && mix archive.install hex nerves_bootstrap --force

COPY legacy/elixir/mix.exs legacy/elixir/mix.lock ./
# Mix loads every path dependency to fetch deps for all targets, even the
# rpi3 system that the host target never compiles: its project needs VERSION.
COPY legacy/elixir/nerves_system_rpi3/mix.exs legacy/elixir/nerves_system_rpi3/VERSION nerves_system_rpi3/
COPY legacy/elixir/nerves_system_rpi0/mix.exs legacy/elixir/nerves_system_rpi0/VERSION nerves_system_rpi0/
COPY legacy/elixir/config config
RUN mix deps.get --only prod && mix deps.compile

COPY legacy/elixir/lib lib
COPY legacy/elixir/lib_host lib_host
# priv/web and priv/sounds are links to assets/ in the repository.
COPY assets/sounds priv/sounds
COPY --from=web / priv/web
COPY legacy/elixir/rel rel
RUN mix release robine_wake_demo

FROM ${RUNTIME_IMAGE}

RUN apt-get update && apt-get install -y --no-install-recommends libstdc++6 openssl libncurses6 locales ca-certificates \
  && rm -rf /var/lib/apt/lists/* \
  && sed -i '/en_US.UTF-8/s/^# //' /etc/locale.gen && locale-gen

ENV LANG=en_US.UTF-8 LC_ALL=en_US.UTF-8 \
    ROBINE_DEMO=1 PORT=8080 ROBINE_ROOM_DIR=/app/room

WORKDIR /app
RUN useradd --system --home /app robine && mkdir -p /app/data /app/tmp && chown -R robine /app

COPY --from=build --chown=robine /src/_build/prod/rel/robine_wake_demo ./
COPY --chown=robine hardware/robine_enclosure/soundbar/viewer room

USER robine
VOLUME /app/data
EXPOSE 8080
CMD ["/app/bin/robine_wake_demo", "start"]
