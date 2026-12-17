# Contributing

This guide contains some information for first time contributors.

## Architecture

There are currently four crates to know about:

- `goldboot`
  - The client: a CLI and GUI that talk to a registry over HTTP and write
    images to disks
- `goldboot-registry`
  - The daemon: builds images in virtual machines, stores them, and serves
    them. All OS definitions and the build machinery live here
- `goldboot-image`
  - Implements the goldboot image format
- `goldboot-macros`
  - Procedural macros to simplify the OS definitions in `goldboot-registry`

## The metallurgy metaphor

Although end-users could mostly ignore it, the internals of `goldboot` use
vocabulary appropriated from the field of metallurgy.

### Element

An image element takes an image source and refines it according to built-in
rules.

For example, the `ArchLinux` element knows how to take Arch Linux install media
(in the form of an ISO) and install it in an automated manner.

### Building

Building is the process that takes image sources and produces a final goldboot
image containing all customizations.

Under the hood, the registry builds images by spawning a Qemu virtual machine
and running an element's install procedure against it (via SSH or VNC). Once
the virtual machine is fully provisioned, its shutdown and the underlying
storage (.qcow2) is converted into a final goldboot image (.gb).

### Alloys

An alloy is a multi-boot image that consists of more than one element: the
elements of a `goldboot.ron` that share a `name`.

### Steps

Steps run around the image build. A _PreStep_ runs on the registry host before
the VM boots (for example, rendering a templated config file in the uploaded
context directory). A _PostStep_ runs over SSH against the installed system after the
build completes — for example, the shell PostStep runs shell commands on the
image, which can be useful in many cases.

### Casting

If we followed the metaphor strictly, then _casting_ would be a synonym for
_building_, but we decided instead to make it be the process of applying an
image to a device.

## Supporting new operating systems

If `goldboot` doesn't already support your operating system, it should be
possible to add it relatively easily.

Start by finding an OS similar to yours in the `goldboot_registry::builder::os`
module, then follow "Adding a new OS" in [AGENTS.md](AGENTS.md), which
describes how to develop the install procedure against a live VM.

## OS maintenance

OS support often need constant maintenance as new upstream releases are made and
old ones are retired. Typically this involves adding new versions and marking
some as deprecated, but occasionally upstream changes may cause breakages for
us.

For example, we have a struct that tracks Alpine releases which needs to be
updated about twice per year:

```rust
#[derive(Clone, Serialize, Deserialize, Debug, EnumIter)]
pub enum AlpineRelease {
    Edge,
    #[serde(rename = "v3.17")]
    V3_17,
    #[serde(rename = "v3.16")]
    V3_16,
    #[serde(rename = "v3.15")]
    V3_15,
    #[deprecated]
    #[serde(rename = "v3.14")]
    V3_14,
}
```

## Testing

TODO
