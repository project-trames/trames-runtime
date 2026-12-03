#!/bin/sh
set -eu
cd "$(dirname "$0")"
sha256sum -c SHA256SUMS
./execution-tests --test-threads=1
./elf-tests --test-threads=1
./kernel-tests --test-threads=1
./amd64-kvm-smoke smoke.bin
