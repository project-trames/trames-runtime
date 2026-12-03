#!/bin/sh
set -eu
cd "$(dirname "$0")"
sha256sum -c linux-SHA256SUMS
./linux-tests abi:: --test-threads=1
./linux-tests image_resource_tests::amd64_stack --test-threads=1
./linux-tests vdso::tests:: --test-threads=1
