# syntax=docker/dockerfile:1
# SPDX-License-Identifier: GPL-3.0-or-later
#
# MaximaPool with Maxima built from source for several Lisps.
# Build from the repository root:
#   docker build -f packaging/docker/Dockerfile -t maximapool .
# Build arguments:
#   MAXIMA_VERSIONS  space-separated Maxima versions, each installed as
#                    /opt/maxima-<version> (default: 5.49.0)
#   MAXIMA_LISPS     Lisps to build each version for, as Debian package
#                    names: sbcl, clisp, ecl, gcl (default: sbcl clisp).
#                    GCL calls personality(), which Docker's default seccomp
#                    profile refuses: it needs seccomp=unconfined (or a
#                    profile allowing personality) to build and to run.
# See packaging/README.md for running it and the isolation flags.

ARG DEBIAN=trixie

# The server, built with Debian's own rustc (the minimum supported Rust).
FROM debian:${DEBIAN} AS server
RUN apt-get update \
 && apt-get install -y --no-install-recommends rustc cargo build-essential ca-certificates \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p mp-server \
 && install -m 0755 target/release/maximapool /usr/local/bin/maximapool

# Maxima from source, one installation per version with every Lisp.
FROM debian:${DEBIAN} AS maxima
ARG MAXIMA_VERSIONS="5.49.0"
ARG MAXIMA_LISPS="sbcl clisp"
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl build-essential \
      texinfo perl python3 ${MAXIMA_LISPS} \
 && rm -rf /var/lib/apt/lists/*
# GCL must run in ANSI mode to build Maxima.
ENV GCL_ANSI=t
RUN case " ${MAXIMA_LISPS} " in *" gcl "*) \
      gcl -batch -eval '(si::bye 0)' || { \
        echo "GCL cannot run here: Docker's default seccomp profile refuses its personality() calls." >&2; \
        echo "Build without gcl in MAXIMA_LISPS, or with a builder that allows them (see packaging/README.md)." >&2; \
        exit 1; };; \
    esac
# Tarballs in packaging/docker/sources/ are used instead of downloading.
COPY packaging/docker/sources/ /sources/
RUN set -eux; \
    for v in ${MAXIMA_VERSIONS}; do \
      if [ -f /sources/maxima-${v}.tar.gz ]; then \
        cp /sources/maxima-${v}.tar.gz /tmp/maxima.tar.gz; \
      else \
        curl -fsSL --retry 5 --retry-all-errors --retry-delay 10 -o /tmp/maxima.tar.gz \
          "https://sourceforge.net/projects/maxima/files/Maxima-source/${v}-source/maxima-${v}.tar.gz/download"; \
      fi; \
      mkdir /tmp/maxima; \
      tar -xzf /tmp/maxima.tar.gz -C /tmp/maxima --strip-components=1; \
      cd /tmp/maxima; \
      flags=""; for l in ${MAXIMA_LISPS}; do flags="$flags --enable-$l"; done; \
      ./configure --prefix=/opt/maxima-${v} $flags; \
      make; \
      make install; \
      cd /; rm -rf /tmp/maxima /tmp/maxima.tar.gz; \
      /opt/maxima-${v}/bin/maxima --list-avail; \
    done

FROM debian:${DEBIAN}-slim
ARG MAXIMA_VERSIONS="5.49.0"
ARG MAXIMA_LISPS="sbcl clisp"
# The Lisp runtimes run the saved images; gnuplot draws STACK's plots.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ${MAXIMA_LISPS} gnuplot-nox \
 && rm -rf /var/lib/apt/lists/*
ENV GCL_ANSI=t
COPY --from=maxima /opt /opt
COPY --from=server /usr/local/bin/maximapool /usr/local/bin/maximapool
COPY packaging/docker/maximapool.toml /etc/maximapool/maximapool.toml
RUN set -eux; \
    for v in ${MAXIMA_VERSIONS}; do \
      printf '\n[[maxima]]\npath = "/opt/maxima-%s/bin/maxima"\n' "$v" >> /etc/maximapool/maximapool.toml; \
    done; \
    mkdir -p /etc/maximapool/endpoints /var/lib/maximapool /run/maximapool; \
    chmod 0711 /var/lib/maximapool /run/maximapool

# Built images live here; keep it on a volume so restarts reuse them.
VOLUME /var/lib/maximapool
EXPOSE 8080
# The server must be PID 1 itself (no --init): it reaps orphans on its own.
ENTRYPOINT ["/usr/local/bin/maximapool"]
CMD ["serve"]
HEALTHCHECK --interval=30s --timeout=5s CMD ["/usr/local/bin/maximapool", "status"]
