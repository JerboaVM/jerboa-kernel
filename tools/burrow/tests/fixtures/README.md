# TFS file systems for the converter's tests

Both were made with the C kernel's own programs, run as they are built
from `jerboa/kernel` (aarch64, the tree of Jerboa v0.64.0), and are stored without the
zeros they end in: a test puts them back up to 8 MiB.

- `made-by-the-c-mkfs.tfs`: a volume, its `mkfs` with the label `seeds`, fed a manifest
  with `hello.txt`, `empty`, `dir/sub/data.bin` (70000 bytes, byte `n` is
  `n * 7 % 256`), the link `dir/up` to `../hello.txt`, and `program`,
  `arguments` and `environment`.
- `written-by-the-c-kernel.tfs`: the root partition of an 8 MiB image
  after the C kernel ran `user/history /work` in it under QEMU: files
  grown, cut, renamed, replaced and removed, a file with a hole, two
  names for one file, symbolic links, a unix socket, a thousand small
  files left of three thousand. `/work/MANIFEST` is the program's own
  list of what it left: kind, size, FNV-1a of the bytes, path.

To make them again: build the C kernel and its tools, make the image with
its `mkfs` (`-b boot-stub.img -k kernel.img -s 8m`, the manifest naming
`history` as the program with the argument `/work`), boot it once:

```
qemu-system-aarch64 -machine virt,gic-version=3,highmem=on -accel hvf \
  -cpu host -kernel kernel.img -m 512 -smp 2 -display none -serial stdio \
  -monitor none -no-reboot -drive file=IMAGE,format=raw,if=none,id=root \
  -device virtio-blk-pci,drive=root -device virtio-rng-pci
```

and cut the image from the start of its root partition (byte 4198912 in
this one; the second entry of the table in its first block).
