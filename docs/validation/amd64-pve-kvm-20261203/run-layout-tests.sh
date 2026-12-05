#!/bin/sh
set -eu
cd "$(dirname "$0")"
sha256sum -c linux-SHA256SUMS
run_case() {
  "$@" --list | awk '/: test$/{found=1} END{exit !found}'
  "$@" --test-threads=1
}
run_case ./linux-tests image::resource_tests::amd64_stack
run_case ./linux-tests vdso::amd64_tests::
