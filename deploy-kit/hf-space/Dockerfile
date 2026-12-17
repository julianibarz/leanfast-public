# lefttosolve.com Lean checking server (leanfast + lts-api gateway + lts-check) as a Hugging Face Docker Space.
# Reproduces the production VM of deploy-kit/hetzner/install.sh (base + toolchain + bootstrap + finish) in one image,
# with systemd replaced by start.sh. Everything fetched here is public and pinned (commit or sha256).
#
# Build arguments (on a Space, Space variables are passed as build arguments too):
#   LEANFAST_SOURCE   build (default): leanfast release built from the public source (linux/make-release.sh)
#                     url:   download a prebuilt release archive: LEANFAST_TGZ_URL + LEANFAST_TGZ_SHA256
#                     local: (testing) the archive from a named build context:
#                            docker build --build-context lfrelease=DIR_WITH_THE_TGZ --build-arg LEANFAST_SOURCE=local
#   LF_CONCURRENCY, LF_THREAD_BUDGET, LF_MEMORY_{SOFT,HARD,ABORT,IDLE_RESTART}_GB   leanfastd sizing, written into its
#                     root-owned configuration (the server refuses a configuration its own user could change, so
#                     these cannot be runtime variables). Defaults: production's (64 GB VM).
ARG BASE_IMAGE=ubuntu:24.04
ARG LEANFAST_SOURCE=build
ARG LEANFAST_VERSION=0.2.0-rc9w-lake-noret
ARG LFPUB_REPO=https://github.com/julianibarz/leanfast-public
ARG LFPUB_COMMIT=733ae4312c170fc68344037e956a76c4ab42130d

# ---------------------------------------------------------------------------------------------------------------------
FROM ${BASE_IMAGE} AS base
ENV DEBIAN_FRONTEND=noninteractive LANG=C.UTF-8 LC_ALL=C.UTF-8
RUN apt-get update -q && apt-get install -yq --no-install-recommends \
      ca-certificates curl git jq python3 bubblewrap sqlite3 procps util-linux tini zstd xz-utils \
    && rm -rf /var/lib/apt/lists/*

# ---------------------------------------------------------------------------------------------------------------------
# the public source at its pinned commit (scripts, gateway binary; and the leanfast source for LEANFAST_SOURCE=build)
FROM base AS lfsrc
ARG LFPUB_REPO
ARG LFPUB_COMMIT
RUN git init -q /src && git -C /src fetch -q --depth 1 "$LFPUB_REPO" "$LFPUB_COMMIT" && git -C /src checkout -q FETCH_HEAD \
    && [ "$(git -C /src rev-parse HEAD)" = "$LFPUB_COMMIT" ]

# ---------------------------------------------------------------------------------------------------------------------
# leanfast release, three ways (only the stage named by LEANFAST_SOURCE is built)
FROM lfsrc AS leanfast-build
ARG LEANFAST_VERSION
ARG RUSTUP_INIT_SHA256=20a06e644b0d9bd2fbdbfd52d42540bdde820ea7df86e92e533c073da0cdd43c
ARG ELAN_SHA256=0e8250aa2be86c7af929ade68db617af9edc8b9ccf6eaf5ece228250d0d032e2
ARG LEAN_TGZ_SHA256=890afd185370f85666025b883914ab4f4b339136f8c96167b69cfb62aecaf235
RUN apt-get update -q && apt-get install -yq --no-install-recommends build-essential binutils && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo ELAN_HOME=/opt/elan PATH=/opt/cargo/bin:/opt/elan/bin:$PATH
RUN set -eux; cd /tmp \
    && curl -fsSL -o rustup-init https://static.rust-lang.org/rustup/archive/1.28.2/x86_64-unknown-linux-gnu/rustup-init \
    && echo "$RUSTUP_INIT_SHA256  rustup-init" | sha256sum -c - && chmod +x rustup-init \
    && ./rustup-init -y --no-modify-path --profile minimal --default-toolchain 1.97.0 && rm rustup-init \
    && curl -fsSL -o elan.tgz https://github.com/leanprover/elan/releases/download/v4.4.0/elan-x86_64-unknown-linux-gnu.tar.gz \
    && echo "$ELAN_SHA256  elan.tgz" | sha256sum -c - && tar xzf elan.tgz && ./elan-init -y --default-toolchain none --no-modify-path \
    && rm -f elan.tgz elan-init && T=/opt/elan/toolchains/leanprover--lean4---v4.33.1 \
    && curl -fsSL -o lean.tar.zst https://github.com/leanprover/lean4/releases/download/v4.33.1/lean-4.33.1-linux.tar.zst \
    && echo "$LEAN_TGZ_SHA256  lean.tar.zst" | sha256sum -c - \
    && mkdir -p $T && tar --zstd -xf lean.tar.zst -C $T --strip-components=1 && rm lean.tar.zst
RUN set -eux; cd /src \
    && LF_STATIC_LEAN=1 LF_JOBS="$(nproc)" LEAN_SYSROOT=/opt/elan/toolchains/leanprover--lean4---v4.33.1 \
       linux/make-release.sh "$LEANFAST_VERSION" /out \
    && rm -rf /out/.build /out/.stage-* && ls /out/"$LEANFAST_VERSION"/bin

FROM base AS leanfast-url
ARG LEANFAST_TGZ_URL
ARG LEANFAST_TGZ_SHA256
RUN set -eux; [ -n "$LEANFAST_TGZ_URL" ] && [ -n "$LEANFAST_TGZ_SHA256" ]; curl -fsSL -o /tmp/r.tgz "$LEANFAST_TGZ_URL" \
    && echo "$LEANFAST_TGZ_SHA256  /tmp/r.tgz" | sha256sum -c - && mkdir /out && tar xzf /tmp/r.tgz -C /out && rm /tmp/r.tgz

FROM base AS leanfast-local
ARG LEANFAST_VERSION
ARG LEANFAST_TGZ_SHA256=9b4f27641e890696a27cfd223a56a0d56deb9357358db41f9237f7a669f00ebf
COPY --from=lfrelease ${LEANFAST_VERSION}.tgz /tmp/r.tgz
RUN echo "$LEANFAST_TGZ_SHA256  /tmp/r.tgz" | sha256sum -c - && mkdir /out && tar xzf /tmp/r.tgz -C /out && rm /tmp/r.tgz

FROM leanfast-${LEANFAST_SOURCE} AS leanfast

# ---------------------------------------------------------------------------------------------------------------------
FROM base AS final
ARG LEANFAST_VERSION
ARG ELAN_SHA256=0e8250aa2be86c7af929ade68db617af9edc8b9ccf6eaf5ece228250d0d032e2
# formal-conjectures commit of the workspace: must equal rootfs/srv/lts/fc_rev (checked below)
ARG FC_REV=9097e2f90e66d2f6244209cb1c07f7120d17ec53

# the one runtime user: uid 1000 (the Space runs as uid 1000), named lts as on the VM. (ubuntu:24.04 ships "ubuntu"
# with uid 1000: removed.) Production's three users (lf, ltsapi, lts) collapse into this one: see README, Security.
RUN (userdel -r ubuntu 2>/dev/null || true) && groupadd -g 1000 lts && useradd -m -u 1000 -g 1000 -s /bin/bash lts

# /mnt/oma: elan (sha256-pinned, no curl|sh) + Lean v4.33.1 + formal-conjectures at FC_REV + Mathlib cache + FC's own
# libraries built; root's and read-only to lts (install.sh toolchain, then chown root). The heavy layer.
ENV ELAN_HOME=/mnt/oma/elan
ARG LEAN_TGZ_SHA256=890afd185370f85666025b883914ab4f4b339136f8c96167b69cfb62aecaf235
# MATHLIB_FROM_SOURCE=1: go on when `lake exe cache get` fails: Mathlib is then compiled (measured: ~7 CPU-hours,
# 2.5 h on 4 cores; FC needs nearly all of it)
ARG MATHLIB_FROM_SOURCE=0
# >>> oma (test/make-test-dockerfile.sh swaps this block for a bind mount of a prebuilt /mnt/oma)
RUN set -eux; mkdir -p /mnt/oma; cd /tmp \
    && curl -fsSL -o elan.tgz https://github.com/leanprover/elan/releases/download/v4.4.0/elan-x86_64-unknown-linux-gnu.tar.gz \
    && echo "$ELAN_SHA256  elan.tgz" | sha256sum -c - && tar xzf elan.tgz \
    && ./elan-init -y --default-toolchain none --no-modify-path && rm -f elan.tgz elan-init \
    && T=/mnt/oma/elan/toolchains/leanprover--lean4---v4.33.1 \
    && curl -fsSL -o lean.tar.zst https://github.com/leanprover/lean4/releases/download/v4.33.1/lean-4.33.1-linux.tar.zst \
    && echo "$LEAN_TGZ_SHA256  lean.tar.zst" | sha256sum -c - \
    && mkdir -p $T && tar --zstd -xf lean.tar.zst -C $T --strip-components=1 && rm lean.tar.zst && $T/bin/lean --version \
    && chown -R root:root /mnt/oma/elan && chmod -R a+rX,go-w /mnt/oma/elan
RUN set -eux; export PATH=/mnt/oma/elan/bin:$PATH \
    && git init -q /mnt/oma/fc && git -C /mnt/oma/fc remote add origin https://github.com/google-deepmind/formal-conjectures \
    && cd /mnt/oma/fc && git fetch -q --depth 1 origin "$FC_REV" && git checkout -q FETCH_HEAD \
    && grep -qx 'leanprover/lean4:v4.33.1' lean-toolchain \
    && { lake exe cache get || [ "$MATHLIB_FROM_SOURCE" = 1 ]; } \
    && lake build FormalConjecturesUtil FormalConjecturesForMathlib \
    && rm -rf /root/.cache \
    && chown -R root:root /mnt/oma/fc && chmod -R a+rX,go-w /mnt/oma/fc \
    && chown root:root /mnt/oma && chmod 755 /mnt/oma
# (each layer fixes only the files it made: a recursive chown of /mnt/oma/elan here would copy its 2.5 GB again)
# <<< oma

# the production scripts and gateway, byte for byte from the pinned public commit (sha256 list in rootfs)
COPY rootfs/opt/lts-space/upstream.sha256 /opt/lts-space/upstream.sha256
RUN --mount=type=bind,from=lfsrc,source=/src,target=/src set -eux \
    && (cd /src && sha256sum -c /opt/lts-space/upstream.sha256) \
    && install -d -o root -g root -m 755 /srv/lts /srv/lts/bin /opt/leanfast /etc/leanfast \
    && for f in lts-check lts-kill lts-fcsync lts-snap lts-prebuild lts-timing.py lts-state-migrate lts-state-rollback; do \
         install -o root -g root -m 755 /src/lts-api/deploy/$f /srv/lts/bin/$f; done \
    && install -o root -g root -m 755 /src/lts-api/bin/lts-api /srv/lts/bin/lts-api \
    && install -o root -g root -m 755 /src/lts-api/deploy/lts-prebuild-feed /usr/local/sbin/lts-prebuild-feed

# the leanfast release in /opt/leanfast, root's, read-only, sums checked
COPY --from=leanfast /out/${LEANFAST_VERSION} /opt/leanfast/${LEANFAST_VERSION}
RUN set -eux; chown -R root:root /opt/leanfast && chmod -R a+rX,a-w /opt/leanfast/${LEANFAST_VERSION} \
    && (cd /opt/leanfast/${LEANFAST_VERSION} && sha256sum -c --quiet SHA256SUMS)

# root's configuration (install.sh base + finish), the directories lts writes, the flip links
COPY rootfs/etc/ /tmp/rootfs/etc/
COPY rootfs/srv/ /tmp/rootfs/srv/
COPY rootfs/home/ /tmp/rootfs/home/
COPY rootfs/opt/lts-space/bootstrap.sh /tmp/rootfs/opt/lts-space/bootstrap.sh
RUN set -eux; R=/tmp/rootfs V=${LEANFAST_VERSION} TC=/mnt/oma/elan/toolchains/leanprover--lean4---v4.33.1 \
    && [ "$(tr -d '[:space:]' < $R/srv/lts/fc_rev)" = "$FC_REV" ] && [ "$(git -c safe.directory='*' -C /mnt/oma/fc rev-parse HEAD)" = "$FC_REV" ] \
    && [ "$(cat $R/srv/lts/leanfast_rel)" = "/opt/leanfast/$V" ] \
    && for f in lean_path lean_path_fcmain parity_checksh fc_rev leanfast_rel; do install -o root -g root -m 644 $R/srv/lts/$f /srv/lts/$f; done \
    && install -o root -g root -m 755 $R/etc/leanfast/leanfastd-ro $R/etc/leanfast/leanfastd-run-ro /etc/leanfast/ \
    && install -d -o root -g root -m 755 /etc/leanfast/$V /var/lib/leanfast /var/lib/leanfast/config /var/lib/leanfast/config/$V \
    && install -o root -g root -m 644 $R/etc/leanfast/$V/env $R/etc/leanfast/$V/leanfast.json /etc/leanfast/$V/ \
    && install -o root -g root -m 644 $R/etc/leanfast/$V/env $R/etc/leanfast/$V/leanfast.json /var/lib/leanfast/config/$V/ \
    && ln -sfn $TC /etc/leanfast/$V/toolchain && ln -sfn $TC /var/lib/leanfast/config/$V/toolchain \
    && install -d -o lts -g lts -m 755 /srv/lts/state /srv/lts/oma.git \
    && install -d -o lts -g lts -m 700 /srv/lts/state/work /srv/lts/state/fcwant /srv/lts/api /srv/lts/api/work /srv/lts/timing /srv/lts/timing/raw \
    && for l in fcmain fcmain.lock fcsync.lock fcwant omamain prebuild.heavy prebuild.log prebuild.skip prebuild.unit.log work; do ln -sfn state/$l /srv/lts/$l; done \
    && install -d -o lts -g lts -m 755 /var/lib/leanfast/state /var/lib/leanfast/state/store /var/lib/leanfast/state/log \
    && install -d -o lts -g lts -m 700 /var/lib/leanfast/state/run \
    && install -d -o root -g root -m 755 /var/lib/leanfast/state/store/crash /var/lib/leanfast/state/store/commands /opt/lts-space/empty \
    && install -d -o lts -g lts -m 750 /run/leanfast \
    && install -d -o lts -g lts -m 755 /run/lts-space \
    && install -o lts -g lts -m 644 $R/home/lts/gitconfig /home/lts/.gitconfig \
    && install -o root -g root -m 755 $R/opt/lts-space/bootstrap.sh /opt/lts-space/ \
    && rm -rf /tmp/rootfs

# The first workspace and snapshot (install.sh bootstrap), made now as lts so that a start is warm: formal-conjectures
# sources + FC's build + the merged libraries' lean_lib entries, a blob-less clone of open-math-agents, lts-fcsync.
# start.sh runs the same script and only fetches main when the image's snapshot is there already.
# BOOTSTRAP_AT_BUILD=0 leaves all of it to the first start (minutes).
ARG BOOTSTRAP_AT_BUILD=1
ARG LTS_OMA_CLONE_TIMEOUT_S=1800
USER lts
RUN if [ "$BOOTSTRAP_AT_BUILD" = 1 ]; then HOME=/home/lts /opt/lts-space/bootstrap.sh; fi
USER root
# leanfastd sizing (production's values by default; scale up on a larger machine). Both copies (server: /etc/leanfast,
# client: /var/lib/leanfast/config) get the same values.
ARG LF_CONCURRENCY=10
ARG LF_THREAD_BUDGET=10
ARG LF_MEMORY_SOFT_GB=28
ARG LF_MEMORY_HARD_GB=34
ARG LF_MEMORY_ABORT_GB=40
ARG LF_MEMORY_IDLE_RESTART_GB=24
RUN set -eux; for c in /etc/leanfast/${LEANFAST_VERSION}/leanfast.json /var/lib/leanfast/config/${LEANFAST_VERSION}/leanfast.json; do \
      sed -i -E -e "s/^(  \"concurrency\": )[0-9]+,/\1${LF_CONCURRENCY},/" -e "s/^(  \"thread_budget\": )[0-9]+,/\1${LF_THREAD_BUDGET},/" \
        -e "s/^(  \"memory_soft_gb\": )[0-9.]+,/\1${LF_MEMORY_SOFT_GB},/" -e "s/^(  \"memory_hard_gb\": )[0-9.]+,/\1${LF_MEMORY_HARD_GB},/" \
        -e "s/^(  \"memory_abort_gb\": )[0-9.]+,/\1${LF_MEMORY_ABORT_GB},/" -e "s/^(  \"memory_idle_restart_gb\": )[0-9.]+,/\1${LF_MEMORY_IDLE_RESTART_GB},/" "$c"; \
      grep -E '"(concurrency|thread_budget|memory_(soft|hard|abort|idle_restart)_gb)"' "$c"; done

# start.sh (replaces systemd) and its shims, root's
COPY --chown=root:root --chmod=755 rootfs/opt/lts-space/start.sh rootfs/opt/lts-space/as-lts rootfs/opt/lts-space/guards.sh /opt/lts-space/
COPY --chown=root:root --chmod=755 rootfs/opt/lts-space/shims/ /opt/lts-space/shims/
COPY --chown=root:root --chmod=755 rootfs/opt/lts-space/sandbox/ /opt/lts-space/sandbox/
# (the Space runs the image as uid 1000 anyway; this makes a plain `docker run` do the same)
USER 1000
ENV HOME=/home/lts PATH=/mnt/oma/elan/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
EXPOSE 7860
ENTRYPOINT ["/opt/lts-space/start.sh"]
