FROM alpine:latest

ARG TARGETOS
ARG TARGETARCH
ARG TARGETVARIANT

# Builds run in QEMU virtual machines on the registry itself. These packages
# also provide the UEFI firmware (and its descriptors) the build VMs boot;
# swtpm emulates the TPM Windows 11 requires.
RUN apk add --no-cache qemu-img qemu-system-aarch64 qemu-system-arm qemu-system-x86_64 swtpm

COPY ${TARGETOS}-${TARGETARCH}${TARGETVARIANT}/goldboot-registry /usr/bin/goldboot-registry
RUN chmod +x /usr/bin/goldboot-registry

WORKDIR /root
ENTRYPOINT ["/usr/bin/goldboot-registry"]

# The registry binds to loopback by default, which is unreachable from outside
# a container. Which host interfaces the port is published on stays up to
# whoever runs the container.
CMD ["--bind", "0.0.0.0:3000"]
