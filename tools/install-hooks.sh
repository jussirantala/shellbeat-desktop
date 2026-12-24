#!/bin/sh
# Point git at the hooks that live in this repository.
# Run this once after cloning: tools/install-hooks.sh

set -e

cd "$(dirname "$0")/.."

# Make sure the hooks are executable even if the file mode was lost.
chmod +x .githooks/pre-commit 2>/dev/null || true

git config core.hooksPath .githooks
echo "install-hooks.sh: git core.hooksPath set to .githooks"
