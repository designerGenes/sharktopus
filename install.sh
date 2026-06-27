#!/bin/bash
set -euo pipefail

PROJECT_DIR="/Users/jadennation/dev/01_active_projects/sharktopus"
INSTALL_ROOT="/Users/jadennation/.local"

cargo install --path "$PROJECT_DIR" --root "$INSTALL_ROOT" --force
sharktopus migrate || true

echo "Installed sharktopus via cargo."
echo "Binary: $(command -v sharktopus)"
echo "Config: $HOME/.config/sharktopus/rules.json"
