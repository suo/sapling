# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.


class ScenarioFailure(Exception):
    """The system under test did not behave as required."""


class Skip(Exception):
    """The scenario cannot run with the inputs given; the reason says why."""


class HarnessError(Exception):
    """The harness itself could not do its job (bad input, broken tooling)."""
