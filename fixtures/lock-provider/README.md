# lock provider stand-alone fixture

This directory holds a stand-alone program that depends only on the `rsext4` crate. It formats a
memory disk, mounts it, creates `/known-inode`, looks the inode up, and reads its contents back.
The host build runs that sequence with the standard library, and the bare-metal builds link for
x86_64 and riscv64.

The program prints `RSEXT4_LOCK_PROVIDER_MOUNT_AND_INODE_READ_PASSED` when it completes.

## Commands

Run the host build:

```sh
cargo run --manifest-path fixtures/lock-provider/Cargo.toml --release --no-default-features --features host
```

Add the two bare-metal targets:

```sh
rustup target add x86_64-unknown-none riscv64imac-unknown-none-elf
```

Build the x86_64 final link:

```sh
RUSTFLAGS="-C link-arg=-T$PWD/fixtures/lock-provider/linker-x86_64.ld -C link-arg=--gc-sections -C relocation-model=static" \
  cargo build --manifest-path fixtures/lock-provider/Cargo.toml --release --target x86_64-unknown-none --no-default-features
```

Build the riscv64 final link:

```sh
RUSTFLAGS="-C link-arg=-T$PWD/fixtures/lock-provider/linker-riscv64.ld -C link-arg=--gc-sections -C relocation-model=static" \
  cargo build --manifest-path fixtures/lock-provider/Cargo.toml --release --target riscv64imac-unknown-none-elf --no-default-features
```

Run the riscv64 image under `qemu-system-riscv64`:

```sh
sh fixtures/lock-provider/run-riscv-qemu.sh
```

From this directory, `sh run-riscv-qemu.sh` runs the same script. The riscv64 run needs
`qemu-system-riscv64` with its OpenSBI firmware; `QEMU_SYSTEM_RISCV64` names the emulator program
or its absolute path (default `qemu-system-riscv64`), and `QEMU_TIMEOUT_SECONDS` sets the timeout
in seconds (default 30).

The x86_64 build proves the final link only. The host build and the riscv64 QEMU run prove the
format, mount and inode read.
