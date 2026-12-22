# syntax=docker/dockerfile:1

# The binary is static and carries the dashboard, the migrations and the CA
# list, so the image only adds a shell and the `wget` of the health check.
# `scripts/build-linux.sh` leaves the binaries in `dist/linux-{amd64,arm64}`.

FROM busybox:1.37-musl

ARG TARGETARCH
COPY dist/linux-${TARGETARCH}/floway /usr/local/bin/floway

ENV NODE_ENV=production
ENV PORT=8788
ENV HOST=0.0.0.0
ENV FLOWAY_DB_PATH=/data/floway.db
ENV FLOWAY_FILES_DIR=/data/files

RUN mkdir -p /data/files

VOLUME ["/data"]
EXPOSE 8788

CMD ["floway"]
