#!/bin/bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

# Check the alert rules and run their tests with promtool.
#
# Usage: rules.sh
#
# Environment:
#   PROMTOOL_IMAGE     a Prometheus container image, for example
#                      docker.io/prom/prometheus:v3.5.0; promtool is run from
#                      it, without network access. When unset, promtool must
#                      be on PATH.
#   CONTAINER_RUNTIME  podman (the default) or docker

set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RULES="$(dirname "$HERE")/prometheus"
CHECKS='promtool check rules alerts.yml && promtool test rules alerts_test.yml'

if [[ -n "${PROMTOOL_IMAGE:-}" ]]; then
  # The files go in through stdin, so nothing needs to be mounted.
  tar -C "$RULES" -c alerts.yml alerts_test.yml \
    | "${CONTAINER_RUNTIME:-podman}" run --rm -i --network none --entrypoint sh "$PROMTOOL_IMAGE" \
      -c "mkdir /tmp/rules && cd /tmp/rules && tar -x && $CHECKS"
else
  command -v promtool >/dev/null || {
    echo "promtool is not on PATH; set PROMTOOL_IMAGE to run it from a container" >&2
    exit 2
  }
  (cd "$RULES" && eval "$CHECKS")
fi
