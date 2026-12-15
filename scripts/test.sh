#!/bin/sh
# Tests. Fast, no network, no Messages, no model.
set -eu
ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$ROOT"
export IBRIDGE_LOG_STDERR=0
# No test may reach Messages, the reaction helper, or a model. A test that forgets its doubles
# fails here instead of texting somebody an hour later.
export IBRIDGE_TEST_GUARD=1
exec cargo test "$@"
