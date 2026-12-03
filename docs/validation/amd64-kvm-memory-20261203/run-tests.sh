#!/bin/sh
set -eu
cd "$(dirname "$0")"
sha256sum -c SHA256SUMS
run_case() {
  "$@" --list | awk '/: test$/{found=1} END{exit !found}'
  "$@" --test-threads=1
}
./amd64-kvm-smoke smoke.bin
./amd64-kvm-runtime smoke.bin runtime-user.elf
