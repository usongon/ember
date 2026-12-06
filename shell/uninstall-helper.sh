#!/bin/bash
# Native authorization has succeeded before either service is stopped.
set -euo pipefail
source "$(dirname "$0")/install-helper.sh"
configure "$@"
transaction uninstall
