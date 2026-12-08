#!/bin/bash
cd "$(dirname "$0")/.."
qemu-system-x86_64 -smp 2 -m 1G -cdrom nos.iso -serial file:nos.log -s -vga std \
    -device virtio-net-pci,netdev=net0,disable-legacy=on,disable-modern=off \
    -netdev user,id=net0,hostfwd=tcp::2222-:22
