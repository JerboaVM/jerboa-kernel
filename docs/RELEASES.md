# Releases

A tag `vX.Y.Z` on `main`, equal to the workspace's `version` in
`Cargo.toml`, publishes a GitHub release of
`JerboaVM/jerboa-kernel` built from that commit
(`.github/workflows/release.yml`). The release is made only after the suite
passes for the tagged commit on KVM under QEMU and Firecracker, in the
release profile, with `--strict`.

The names below are a contract: Jerboa's CI and Spark's CI download them by
name. A change to a name, a format or what an asset holds is a new major
version of this document and is announced in `CHANGELOG.md`.

## Assets

`X.Y.Z` is the version without the `v`.

| Asset | What it is |
|---|---|
| `jerboa-kernel-X.Y.Z-x86_64.boot` | The kernel for x86_64: an ELF that a VMM loads (PVH entry), without debug sections. What Jerboa boots. |
| `jerboa-kernel-X.Y.Z-aarch64.boot` | The same for ARM64 (entry through a device tree). |
| `jerboa-kernel-X.Y.Z-x86_64.elf` | The same kernel with its debug sections: for `gdb` and `cargo xtask symbolize`. Its loadable segments are those of the `.boot`. |
| `jerboa-kernel-X.Y.Z-aarch64.elf` | The same for ARM64. |
| `jerboa-kernel-X.Y.Z-programs-x86_64.tar.gz` | The suite's test programs for x86_64, static Linux binaries, one file per program at the top of the archive (`hello-std`, `threads`, `net`, …, `go-hello`; the list is `PROGRAMS` in `xtask/src/main.rs`). `dynamic` is linked against glibc and needs the loader and libraries of a glibc 2.41 system in its image. |
| `jerboa-kernel-X.Y.Z-programs-aarch64.tar.gz` | The same for ARM64. |
| `burrow-X.Y.Z-linux-x86_64` | `burrow`, the host tool that builds, checks, reads and converts Burrow images, static (musl). |
| `burrow-X.Y.Z-linux-aarch64` | The same for ARM64 Linux. |
| `burrow-X.Y.Z-darwin-aarch64` | The same for macOS on Apple silicon. |
| `burrow-X.Y.Z-windows-x86_64.exe` | The same for Windows. |
| `release.json` | `{"version", "tag", "commit", "assets": {name: sha256}}`: the commit the release was built from and the digest of every other asset. |
| `SHA256SUMS` | `sha256sum` lines for every asset, `release.json` included. |

Every asset also has a build provenance attestation from GitHub: the
workflow, the commit and the run that made it.

## Verifying

A consumer pins the version **and** the digests it expects, in its own
repository, and checks both before using a byte:

```sh
v=0.1.0
signer=JerboaVM/jerboa-kernel     # AitorConS/jerboa-kernel for 0.1.0
gh release download "v$v" -R JerboaVM/jerboa-kernel \
  -p "jerboa-kernel-$v-x86_64.boot" -p SHA256SUMS
sha256sum -c --ignore-missing SHA256SUMS                 # the file is the one listed
grep " jerboa-kernel-$v-x86_64.boot\$" SHA256SUMS        # and the listed digest is the pinned one
gh attestation verify "jerboa-kernel-$v-x86_64.boot" \
  --owner "${signer%%/*}" \
  --signer-workflow "$signer/.github/workflows/release.yml"  # built by this repository's workflow
```

The repository moved from `AitorConS` to `JerboaVM` after 0.1.0. GitHub
keeps an attestation under the owner that made it, so 0.1.0's are found
with `--owner AitorConS` and not under the new name; `--signer-workflow`
still names the one repository and workflow whose certificate is
accepted. Later releases are signed as `JerboaVM/jerboa-kernel`.

`SHA256SUMS` alone proves nothing: whoever can replace an asset can
replace it. The pinned digest in the consumer's repository is what is
trusted; the attestation adds that the bytes came from this repository's
release workflow at the commit in `release.json`.

## Who consumes what

| Consumer | Assets | Pinned in |
|---|---|---|
| Jerboa (daemon and its CI) | `jerboa-kernel-X.Y.Z-{x86_64,aarch64}.boot`, `burrow-X.Y.Z-*` | `kernel/rust-kernel.lock` in the `jerboa` repository |
| Spark's CI | the source at the tag, or the `.boot` and `programs` assets | `tests/kernel.rev` in Spark |

### Spark

`cargo xtask test --vmm spark` builds the kernel and the programs from
source and needs the repository. Spark's CI checks out
`JerboaVM/jerboa-kernel` at the pinned tag (or commit), checks that the
commit is the one in that release's `release.json` when it pins a release,
and runs, on a Linux runner with KVM:

```sh
JK_SPARK=/path/to/spark cargo xtask test --strict --vmm spark --arch x86_64
```

A lighter test without the suite (`tests/nested-kvm/run.sh` in Spark) takes
the `.boot` as `JKERNEL` and the unpacked `programs` archive as `JPROGS`.

## Versions

`0.y.z` while the kernel does not replace the C kernel: a minor version may
change the boot contract with the VMM, a patch does not. The kernel that a
version of Jerboa needs is the one its `kernel/rust-kernel.lock` names; the
daemon checks nothing more than what the contract in `contract/` says.
