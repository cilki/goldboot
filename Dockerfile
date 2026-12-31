# Builds both images, the client by default:
#
#   docker build -t cilki/goldboot .
#   docker build -t cilki/goldboot-registry --target goldboot-registry .
#
# They're separate because QEMU makes the registry several times the size of the
# client.
FROM nixos/nix:latest AS nix-base

COPY ./etc /etc

# Build inside the pinned dev shell so the binaries link against the same
# libraries the runtime stages install.
FROM nix-base AS build
WORKDIR /build
COPY nix/ ./nix/
COPY shell.nix ./
RUN nix-shell shell.nix --run true
COPY . .
# Not in one cargo command, which would build the client's GUI into the registry
RUN nix-shell shell.nix --run "cargo build --release --locked -p goldboot \
    && cargo build --release --locked -p goldboot-registry" \
  && install -Dm755 -t /out/bin target/release/goldboot target/release/goldboot-registry

FROM nix-base AS goldboot-registry

# The profile isn't root's own (/root/.nix-profile) in either image, because a
# volume mounted on /root would hide it.
COPY nix/ /work/nix/
RUN nix-env -p /nix/var/nix/profiles/goldboot -if /work/nix/profile.nix -A goldboot-registry \
  && nix-collect-garbage -d \
  && rm -rf /root/.cache/nix /nix/var/log/nix /work

COPY --from=build /out/bin/goldboot-registry /usr/local/bin/goldboot-registry

ENV PATH=/nix/var/nix/profiles/goldboot/bin:/usr/local/bin:$PATH

# Fails if the profile lacks something the registry is linked against or runs
RUN goldboot-registry --version \
  && qemu-system-x86_64 --version \
  && qemu-system-aarch64 --version \
  && qemu-img --version \
  && swtpm --version \
  && e2fsck -V \
  && command -v tune2fs

WORKDIR /root

# Images, the ISO library, and build state
VOLUME /var/lib/goldboot-registry

# The HTTP API, and TFTP and NVMe/TCP for --pxe
EXPOSE 3000 69/udp 4420

ENTRYPOINT ["/usr/local/bin/goldboot-registry"]

# The registry binds to loopback by default, which is unreachable from outside
# a container. Which host interfaces the port is published on stays up to
# whoever runs the container.
CMD ["--bind", "0.0.0.0:3000"]

FROM nix-base AS goldboot

COPY nix/ /work/nix/
RUN nix-env -p /nix/var/nix/profiles/goldboot -if /work/nix/profile.nix -A goldboot \
  && nix-collect-garbage -d \
  && rm -rf /root/.cache/nix /nix/var/log/nix /work

COPY --from=build /out/bin/goldboot /usr/local/bin/goldboot

ENV PATH=/nix/var/nix/profiles/goldboot/bin:/usr/local/bin:$PATH

# A context directory mounted from the host usually belongs to another user.
# git refuses to work in it then, and `goldboot build` would upload the files
# that git ignores.
ENV GIT_CONFIG_COUNT=1 \
    GIT_CONFIG_KEY_0=safe.directory \
    GIT_CONFIG_VALUE_0=*

# Fails if the profile lacks something the client is linked against or runs
RUN goldboot --version \
  && git --version \
  && partx --version \
  && command -v e2fsck \
  && command -v resize2fs \
  && command -v resize.f2fs \
  && command -v ntfsresize

WORKDIR /root
ENTRYPOINT ["/usr/local/bin/goldboot"]
