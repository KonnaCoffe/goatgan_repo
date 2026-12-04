# Goatgan Repo container image (docs/architecture.md 8.6): the released Linux binary
# with the Linux package's default configuration.
#
# Build context: a folder holding `goatgan` (the Linux x86_64 binary) and
# `goatgan.yaml` (packaging/linux/goatgan.yaml). release.yml builds it like this:
#   mkdir ctx && cp target/release/goatgan packaging/linux/goatgan.yaml ctx/
#   docker build -f packaging/docker/Dockerfile -t goatgan ctx

FROM debian:12-slim AS dirs
RUN mkdir -p /var/lib/goatgan /etc/goatgan

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=dirs --chown=65532:65532 /var/lib/goatgan /var/lib/goatgan
COPY --from=dirs /etc/goatgan /etc/goatgan
COPY --chmod=755 goatgan /usr/bin/goatgan
COPY --chmod=644 goatgan.yaml /etc/goatgan/goatgan.yaml
# GOATGAN_INSTALL=container: no OS service to install, and updates come as a newer image.
ENV GOATGAN_INSTALL=container \
    GOATGAN_CONFIG=/etc/goatgan/goatgan.yaml
USER 65532:65532
VOLUME /var/lib/goatgan
EXPOSE 8081
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s --retries=3 \
    CMD ["/usr/bin/goatgan", "healthcheck"]
ENTRYPOINT ["/usr/bin/goatgan"]
CMD ["run"]
