#!/bin/sh
set -eu

DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
cd "$DIR"

TARGET_DIR=${CARGO_TARGET_DIR:-"$DIR/target"}
RUSTFLAGS="-C link-arg=-T$DIR/linker-riscv64.ld -C link-arg=--gc-sections -C relocation-model=static"
export RUSTFLAGS
CARGO_TARGET_DIR="$TARGET_DIR" cargo build --manifest-path "$DIR/Cargo.toml" --release --target riscv64imac-unknown-none-elf --no-default-features
IMAGE="$TARGET_DIR/riscv64imac-unknown-none-elf/release/rsext4-lock-provider-fixture"

OUTPUT=$(mktemp)
trap 'rm -f "$OUTPUT"' EXIT

STATUS=0
timeout --foreground "${QEMU_TIMEOUT_SECONDS:-30}s" "${QEMU_SYSTEM_RISCV64:-qemu-system-riscv64}" -machine virt -m 512M -smp 1 -nographic -bios default -kernel "$IMAGE" >"$OUTPUT" 2>&1 || STATUS=$?
cat "$OUTPUT"

if [ "$STATUS" -ne 0 ] || ! grep -q 'RSEXT4_LOCK_PROVIDER_MOUNT_AND_INODE_READ_PASSED' "$OUTPUT"; then
    exit 1
fi
