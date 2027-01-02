<p align="center">
	<img src="https://raw.githubusercontent.com/goldboot/goldboot/master/.github/images/goldboot-256.png" />
</p>

![License](https://img.shields.io/github/license/goldboot/goldboot)
![build](https://github.com/goldboot/goldboot/actions/workflows/test.yml/badge.svg)
[![Discord](https://img.shields.io/discord/981695209492606986)](https://discord.gg/Vzr7gT5dsd)
![GitHub repo size](https://img.shields.io/github/repo-size/cilki/goldboot)
[![Turbine](https://turbine.goldboot.org/xmr/balance)](https://turbine.goldboot.org)
![Stars](https://img.shields.io/github/stars/goldboot/goldboot?style=social)

<hr>

People usually don't reinstall their OS from scratch very often. When they do,
chaos ensues the moment they reach that pristine desktop or terminal. Settings
get changed, applications are installed, bloatware is removed, files are
downloaded here and there. The system is generally altered from its original
state into a new "customized" state by a manual flurry of mouse clicks and key
presses.

This standard approach is like _mutable infrastructure_, meaning you mutate the
state of your system repeatedly until it eventually suits your needs. And when
something goes awry, you have to make the necessary changes to get it back in
line.

For most people, mutable infrastructure works out fine until something major
breaks or they have to migrate to a new computer altogether. In these cases,
they probably end up starting over from scratch and reapply their changes again
(and probably slightly differently this time).

Sophisticated computer elites probably practice _immutable infrastructure_.
Meaning that, every time they boot their system, its state begins almost
identically to the time before. Any changes that are made during the course of
runtime vanish on reboot. This approach has some real benefits, but requires
quite a bit of effort from the user.

`goldboot` is a tool that builds machine images for real hardware that can help
you achieve something close to immutable infrastructure without creating a lot
of extra work for yourself.

In the `goldboot` approach, you create a declarative configuration file for each
machine that you want to deploy. Using this configuration, `goldboot` builds an
image either on your local machine or on a CI platform like Github Actions. The
resulting image can be deployed to real hardware via a USB drive or through PXE
boot.

**Warning: this tool is totally unfinshed and should be used for testing only!
Proceed at your own risk!**

<hr>
<p align="center">
	<img src="https://raw.githubusercontent.com/goldboot/goldboot/master/.github/images/overview.png" />
</p>

`goldboot` is approximately what you would get if
[`docker`](https://www.docker.com) and [`packer`](https://www.packer.io) were
mixed together. Instead of building containers or virtual machines, `goldboot`
builds images for real hardware.

These machine images (also known as _golden images_) contain your operating
system(s), applications, software patches, and configuration all rolled into one
easily deployable package.

Like Docker, `goldboot` is split into a client and a daemon. The daemon
(`goldboot-registry`) builds images in virtual machines and stores them; the
`goldboot` command talks to it over HTTP to start builds, manage images, and
pull them onto real hardware. Every command that involves images needs a running
registry.

## Installation

<details>
<summary>Docker</summary>

![Docker Pulls](https://img.shields.io/docker/pulls/cilki/goldboot)
![Docker Image Size](https://img.shields.io/docker/image-size/cilki/goldboot)
![Docker Stars](https://img.shields.io/docker/stars/cilki/goldboot)

#### Install from DockerHub

The client and the [registry](#registry) are separate images:

```sh
# The registry, reachable from this machine only
docker run --detach --name goldboot-registry \
  --device /dev/kvm \
  --publish 127.0.0.1:3000:3000 \
  --volume goldboot-registry:/var/lib/goldboot-registry \
  cilki/goldboot-registry

# The client, in the current directory
alias goldboot="docker run --rm -it --network host -v .:/root cilki/goldboot"
```

The GUI needs your display. On Wayland:

```sh
docker run --rm --network host \
  --env WAYLAND_DISPLAY --env XDG_RUNTIME_DIR=/tmp \
  --volume "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY:/tmp/$WAYLAND_DISPLAY" \
  cilki/goldboot
```

The registry's image doesn't have Ansible, which configs with Ansible steps
need.

#### Build the images

```sh
docker build -t cilki/goldboot .
docker build -t cilki/goldboot-registry --target goldboot-registry .
```

</details>

<details>
<summary>Crates.io</summary>

![Crates.io Total Downloads](https://img.shields.io/crates/d/goldboot)

#### Install from crates.io

```sh
cargo install goldboot
```

</details>

<details>
<summary>Arch Linux</summary>

![AUR Votes](https://img.shields.io/aur/votes/goldboot)
![AUR Version](https://img.shields.io/aur/version/goldboot)
![AUR Last Modified](https://img.shields.io/aur/last-modified/goldboot)

#### Install from the AUR

```sh
  cd /tmp
  curl https://aur.archlinux.org/cgit/aur.git/snapshot/goldboot.tar.gz | tar xf -
  makepkg -si
```

</details>

<details>
<summary>Nixpkgs</summary>

#### Install from nixpkgs

</details>

```bash
nix-shell -p goldboot
```

<details>
<summary>Github Releases</summary>

![GitHub Downloads](https://img.shields.io/github/downloads/cilki/goldboot/total)

#### Install manually from Github releases

```sh
curl -o /usr/bin/goldboot https://github.com/cilki/goldboot/releases/download/goldboot-v0.0.7/goldboot_<platform>
chmod +x /usr/bin/goldboot
```

##### Dependencies

```sh
apt-get install -y libudev1 libfontconfig1
```

</details>

<details>
<summary>Github Actions</summary>

#### Running on Github actions

Building golden images with CI is common practice, so there's also a
[Github action](https://github.com/cilki/goldboot-action) to make it easy:

```yml
steps:
  - name: Checkout
    uses: actions/checkout@v4

  - name: Build goldboot image
    uses: cilki/goldboot-action@main
    with:
      config-path: goldboot.json
      output-path: image.gb

  - name: Save image artifact
    uses: actions/upload-artifact@v3
    with:
      name: my_image.gb
      path: image.gb
```

</details>

## Registry

`goldboot-registry` is the daemon that builds, stores, and serves `goldboot`
images. It intentionally does **not** terminate TLS and does **not** perform any
authentication of its own — both jobs belong to a reverse proxy like nginx,
which is already battle-tested and far more flexible (LDAP, mTLS, oauth2-proxy,
IP allowlists, etc.).

### Running the server

```sh
goldboot-registry \
  --bind 127.0.0.1:3000 \
  --data-dir /var/lib/goldboot-registry
```

Builds run on the registry's host, so it needs QEMU (`qemu-system-*` and
`qemu-img`), UEFI firmware for each architecture it builds (usually shipped with
QEMU or in the distribution's `ovmf`/`edk2-ovmf` and `aavmf`/`edk2-aarch64`
packages), and, for reasonable build times, access to `/dev/kvm`.

> [!WARNING] Anyone who can reach the registry's API can run virtual machines on
> its host and, through build pre-steps, arbitrary commands. It binds to
> loopback by default; only expose it through a proxy that authenticates.

### Pointing the client at it

`goldboot` looks for a registry at `http://127.0.0.1:3000` unless told
otherwise:

```sh
goldboot --registry registry.example.com image list

# or
export GOLDBOOT_REGISTRY=registry.example.com
```

An image reference that names a host (`registry.example.com/archlinux:v1`) uses
that registry instead.

### nginx in front of it

```nginx
map $http_upgrade $connection_upgrade {
    default upgrade;
    ''      close;
}

server {
    listen 443 ssl http2;
    server_name registry.example.com;

    ssl_certificate     /etc/letsencrypt/live/registry.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/registry.example.com/privkey.pem;

    client_max_body_size 32G;

    auth_basic           "goldboot registry";
    auth_basic_user_file /etc/nginx/goldboot.htpasswd;

    location / {
        proxy_pass         http://127.0.0.1:3000;
        proxy_set_header   Host              $host;
        proxy_set_header   X-Forwarded-For   $remote_addr;
        proxy_request_buffering off;   # stream large image uploads
        proxy_read_timeout 30m;

        # Test VM consoles are WebSockets
        proxy_http_version 1.1;
        proxy_set_header   Upgrade           $http_upgrade;
        proxy_set_header   Connection        $connection_upgrade;
    }
}
```

Create the htpasswd file with bcrypt-hashed passwords:

```sh
htpasswd -B -c /etc/nginx/goldboot.htpasswd alice
```

### Authentication

The `goldboot` client speaks HTTPS by default (type `http://` explicitly to opt
out) and can send HTTP Basic Auth credentials when the proxy requires them:

```sh
goldboot image list --registry registry.example.com \
  --username alice --password "$PASS"
```

Credentials can also be supplied via environment variables, which is the
recommended way to run inside CI:

```sh
export GOLDBOOT_REGISTRY_USERNAME=alice
export GOLDBOOT_REGISTRY_PASSWORD=secret
goldboot image list
```

### Moving images between registries

Images are built directly into the registry. To copy one elsewhere, pull it into
a `.gb` file and push that file to the other registry:

```sh
goldboot image pull archlinux:v1 --output archlinux.gb
goldboot image push archlinux.gb --registry registry.example.com
```

If your proxy uses a self-signed TLS certificate (homelab, internal CA), drop
the CA bundle at `~/.config/goldboot/registry-cas.pem` and the client will trust
it without disabling certificate verification.

### Install media that can't be downloaded

Some install media (Windows, for example) has no stable download link. Upload it
to the registry's ISO library and reference it from a config by name and tag:

```sh
goldboot iso push Win11_24H2_English_x64.iso windows-11:24h2-amd64
goldboot iso list
```

```ron
iso: Iso(url: "registry:windows-11:24h2-amd64", checksum: Some("sha256:...")),
```

`goldboot iso push` and `goldboot iso info` print the exact line to use.

### PXE netboot

The registry can netboot machines directly, even ones without a disk: say which
machines an image is for in its OS config, by their MAC addresses, e.g.
`netboot: Netboot(macs: ["52:54:00:*"])`. The registry serves them a bootable UKI
(kernel + initrd + cmdline in a single EFI binary) over TFTP, and the image's root
filesystem over NVMe/TCP. See the
[goldboot-registry README](goldboot-registry/README.md#pxe-netboot) for setup
details and a dnsmasq example.

## Examples

The [goldboot-examples](https://github.com/cilki/goldboot-examples) repo
contains example configurations of all supported OS types and system
architectures. They are built on a weekly schedule against the latest version of
`goldboot`.

| Linux                                                                                                | Windows                                                                                        | macos                                                                                 | BSD                                                                                       | Other                                                                                     |
| ---------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------- |
| AlmaLinux ![x86_64](https://github.com/cilki/goldboot-examples/workflows/AlmaLinux/badge.svg)        | Windows 10 ![x86_64](https://github.com/cilki/goldboot-examples/workflows/Windows10/badge.svg) | macOS ![x86_64](https://github.com/cilki/goldboot-examples/workflows/Macos/badge.svg) | FreeBSD ![x86_64](https://github.com/cilki/goldboot-examples/workflows/FreeBsd/badge.svg) | Plan 9 ![x86_64](https://github.com/cilki/goldboot-examples/workflows/Plan9/badge.svg)    |
| Alpine ![x86_64](https://github.com/cilki/goldboot-examples/workflows/Alpine/badge.svg)              |                                                                                                |                                                                                       |                                                                                           | ReactOS ![i386](https://github.com/cilki/goldboot-examples/workflows/ReactOs/badge.svg) |
| Arch Linux ![x86_64](https://github.com/cilki/goldboot-examples/workflows/ArchLinux/badge.svg)       |                                                                                                |                                                                                       |                                                                                           |                                                                                           |
| CentOS Stream ![x86_64](https://github.com/cilki/goldboot-examples/workflows/CentosStream/badge.svg) |                                                                                                |                                                                                       |                                                                                           |                                                                                           |
| Debian ![x86_64](https://github.com/cilki/goldboot-examples/workflows/Debian/badge.svg)              |                                                                                                |                                                                                       |                                                                                           |                                                                                           |
| Devuan ![x86_64](https://github.com/cilki/goldboot-examples/workflows/Devuan/badge.svg)              |                                                                                                |                                                                                       |                                                                                           |                                                                                           |
| Fedora ![x86_64](https://github.com/cilki/goldboot-examples/workflows/Fedora/badge.svg)              |                                                                                                |                                                                                       |                                                                                           |                                                                                           |
| Gentoo ![x86_64](https://github.com/cilki/goldboot-examples/workflows/Gentoo/badge.svg)              |                                                                                                |                                                                                       |                                                                                           |                                                                                           |
| Kali ![x86_64](https://github.com/cilki/goldboot-examples/workflows/Kali/badge.svg)                  |                                                                                                |                                                                                       |                                                                                           |                                                                                           |
| openSUSE ![x86_64](https://github.com/cilki/goldboot-examples/workflows/OpenSuse/badge.svg)          |                                                                                                |                                                                                       |                                                                                           |                                                                                           |
| Oracle Linux ![x86_64](https://github.com/cilki/goldboot-examples/workflows/OracleLinux/badge.svg)   |                                                                                                |                                                                                       |                                                                                           |                                                                                           |
| Rocky Linux ![x86_64](https://github.com/cilki/goldboot-examples/workflows/RockyLinux/badge.svg)     |                                                                                                |                                                                                       |                                                                                           |                                                                                           |
| Ubuntu ![x86_64](https://github.com/cilki/goldboot-examples/workflows/Ubuntu/badge.svg)              |                                                                                                |                                                                                       |                                                                                           |                                                                                           |
| Void Linux ![x86_64](https://github.com/cilki/goldboot-examples/workflows/VoidLinux/badge.svg)       |                                                                                                |                                                                                       |                                                                                           |                                                                                           |

## Example walkthrough

Let's build a basic Arch Linux image to prove we're _real_ Linux users.

First, create a directory to hold our configuration (which can later be tracked
in version control):

```sh
mkdir Test && cd Test
```

Make sure a registry is running (see [Registry](#registry)), then initialize the
directory and choose `ArchLinux` to start with:

```sh
goldboot init \
  --name Test \
  --os ArchLinux
```

This will create `goldboot.ron` which contains configuration options that can be
tweaked to suit your needs. For example:

```ron
ArchLinux(
    name: "Test",
    arch: Amd64,
    minimum_size: "20 GiB",
    users: [
        UnixUser(username: "root", password: Plaintext("root")),
    ],
)
```

There are many ways to customize the image, but for now just build it:

```sh
goldboot build .
```

A `goldboot.ron` can define more than one image: write a list of elements, each
with the `name` of the image it's built into. `goldboot build .` builds all of
them, and `goldboot build --name Test .` only the one called `Test`. Elements
that share a name are combined into a single multiboot image.

The directory given to `goldboot build` (`.` when there's none) is the _context
directory_: what the registry gets to build from, minus the files git ignores,
in submodules too. The build doesn't start if git can't tell which those are.
The config is the `goldboot.ron` at the top of it, or any other file in it that
`-f` names, which lets a config use files outside its own directory:

```sh
goldboot build -f hosts/web/goldboot.ron
```

Links are followed, so the registry gets the files they lead to. Links to
nothing, links to a directory they're in, and sockets are left out, with a
message that says so.

Paths in a config are relative to the config, wherever it is.

While a build runs, its log scrolls above a status line with its progress, time
and CPU usage. The progress is estimated from the last successful build of the
same image, so a first build has none. Press Ctrl-C to detach: the build keeps
running on the registry, and goldboot prints the command that picks it up again
(`goldboot vm logs --follow`). `goldboot build --detach` doesn't follow the
build at all, and `goldboot vm abort` stops one.

The registry runs the build and stores the resulting image, which shows up in
`goldboot image list`. To deploy the image to the local machine, install
goldboot along with the image to your boot partition:

```sh
goldboot install --include Test
```

If your EFI system partition is mounted somewhere else, such as `/boot/efi`, say
so with `--dest`. If it doesn't have enough space, you can alternatively install
to a USB drive with an EFI system partition by setting `--dest` to where it's
mounted.

Now you should be able to boot into goldboot. It starts with a menu of the
systems on your disks; press F10 there to deploy an image:

<p align="center">
	<img src="https://raw.githubusercontent.com/goldboot/goldboot/master/.github/images/select_image.png" />
</p>

Select the source image and target disk and off you go. The disk can be the one
that has the image on it, as long as the image (compressed) fits in memory.

## Configuring `goldboot.ron` the easy way

Goldboot comes with an LSP server to make editing `goldboot.ron` easier.

The quickest way to it is `goldboot edit .`, which opens the config in `$VISUAL`
or `$EDITOR`. In Helix and Neovim the LSP is set up for that session, with
nothing to configure. `goldboot edit` is also how [secrets](#secrets) are
encrypted.

To get it when you open the file yourself, or in another editor, configure your
editor to use `goldboot lsp` as an LSP server for files named `goldboot.ron`.

### Helix

```toml
[language-server]
goldboot-lsp = { command = "goldboot", args = ["lsp"] }

[[language]]
name = "ron"
auto-format = true
scope = "source.ron"
injection-regex = "ron"
file-types = ["ron", { glob = "goldboot.ron" }]
comment-token = "//"
block-comment-tokens = { start = "/*", end = "*/" }
indent = { tab-width = 4, unit = "    " }
roots = ["Cargo.toml"]
language-servers = ["goldboot-lsp"]
```

### Secrets

A field of type `Secret` (such as `value` in the `secrets` of a `NixOs` element)
holds a value that stays encrypted in the config file. Type it in as plaintext:

```ron
secrets: [
    NixSecret(path: "/var/lib/secrets/root", value: Plaintext("$6$...")),
],
```

Then open the config with `goldboot edit`, which is how secrets are encrypted
and how encrypted ones are changed:

```sh
goldboot edit .
```

It opens the config in `$VISUAL` or `$EDITOR` with every secret in plaintext,
and when the editor exits, saves it with every secret encrypted with a
passphrase:

```ron
secrets: [
    NixSecret(path: "/var/lib/secrets/root", value: Encrypted("YWdlLWVuY3J5cHRpb24ub3Jn...")),
],
```

All of a config's secrets share one passphrase. `goldboot edit` asks for it,
unless `--passphrase-file` names a file that holds it or `$GOLDBOOT_PASSPHRASE`
is set, and asks for a new one the first time a config gets a secret. Secrets
you didn't change keep their ciphertext, so only the ones you edited show up in
a diff.

`goldboot build` takes the passphrase the same way, decrypts the config, and
uploads it to the registry in plaintext: the registry never sees the passphrase,
and the config on disk stays encrypted. Keep the connection to the registry on
HTTPS. The registry keeps the uploaded config only for the duration of the
build.

A secret is a regular [age](https://age-encryption.org) file in base64, so
`base64 -d | age --decrypt` reads one too.

### NixOS flakes

A `NixOs` element installs the `configuration.nix` next to the config, or, when
it has a `flake`, one of the NixOS configurations of a flake:

```ron
NixOs(
    name: "web",
    flake: "../..#web",
    boot_label: "NIXBOOT",
    root_label: "NIXROOT",
)
```

`flake` is the directory of the flake, relative to the config, and the name of
one of its `nixosConfigurations`. All of the flake has to be in the context
directory, so the config above is built from the directory of the flake:

```sh
goldboot build -f hosts/web/goldboot.ron
```

The system is installed with `nixos-install --flake`, at the inputs in the
flake's `flake.lock`, and nothing is written to `/etc/nixos`. No
`hardware-configuration.nix` is generated either, so the flake has to mount the
filesystems of the image by their labels, which are `boot` and `nixos` unless
`boot_label` and `root_label` say otherwise:

```nix
fileSystems."/" = {
  device = "/dev/disk/by-label/NIXROOT";
  fsType = "ext4";
};
fileSystems."/boot" = {
  device = "/dev/disk/by-label/NIXBOOT";
  fsType = "vfat";
};
```

With `partition_layout: UefiLuks(passphrase: "...")`, it has to open the
encrypted partition too, which is labeled `luks`:

```nix
boot.initrd.luks.devices.root.device = "/dev/disk/by-label/luks";
```

The flake ends up in the Nix store of the image, where every user can read it.
The config itself is left out of it, because its secrets are in plaintext
during a build.
