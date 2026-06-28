#!/bin/bash
set -e

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m'

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CONFIG_DIR="$HOME/.config/sharktopus"
LEGACY_CONFIG_DIR="$HOME/.hazel_replacement"
LAUNCHD_DIR="$HOME/Library/LaunchAgents"
OLD_PLIST_NAME="com.user.hazel-replacement.plist"
OLD_PLIST_DEST="$LAUNCHD_DIR/$OLD_PLIST_NAME"
PLIST_NAME="com.user.sharktopus.plist"
PLIST_TEMPLATE="$SCRIPT_DIR/com.user.sharktopus.plist.template"
PLIST_DEST="$LAUNCHD_DIR/$PLIST_NAME"

echo -e "${BLUE}╔════════════════════════════════════════════════════════════╗${NC}"
echo -e "${BLUE}║            Sharktopus (Rust) - Installation                  ║${NC}"
echo -e "${BLUE}╚════════════════════════════════════════════════════════════╝${NC}"
echo

echo -e "${YELLOW}→ Building sharktopus (cargo build --release)...${NC}"
cd "$SCRIPT_DIR"
cargo build --release
echo -e "${GREEN}  ✓ Build complete${NC}"

SHARKTOPUS_BIN="$HOME/.local/bin/sharktopus"
echo -e "${YELLOW}→ Installing binary to ~/.local/bin...${NC}"
mkdir -p "$HOME/.local/bin"
cp "$SCRIPT_DIR/target/release/sharktopus" "$SHARKTOPUS_BIN"
echo -e "${GREEN}  ✓ Binary at: $SHARKTOPUS_BIN${NC}"

if [[ ":$PATH:" != *":$HOME/.local/bin:"* ]]; then
    echo -e "${YELLOW}  NOTE: ~/.local/bin is not in your PATH.${NC}"
    echo -e "${YELLOW}  Restart your shell, or run: export PATH=\"\$HOME/.local/bin:\$PATH\"${NC}"
fi

echo -e "${YELLOW}→ Setting up configuration...${NC}"
mkdir -p "$CONFIG_DIR"

if [ -f "$LEGACY_CONFIG_DIR/config.yaml" ] && [ ! -f "$CONFIG_DIR/rules.json" ]; then
    echo -e "${YELLOW}  → Migrating legacy config...${NC}"
    "$SHARKTOPUS_BIN" migrate
    echo -e "${GREEN}  ✓ Migrated legacy config to $CONFIG_DIR/rules.json${NC}"
elif [ ! -f "$CONFIG_DIR/rules.json" ]; then
    "$SHARKTOPUS_BIN" list-rules > /dev/null 2>&1 || true
    echo -e "${GREEN}  ✓ Created fresh config at $CONFIG_DIR/rules.json${NC}"
else
    echo -e "${YELLOW}  → Existing config found, keeping it${NC}"
fi

echo -e "${YELLOW}→ Removing old Hazel Replacement service (if present)...${NC}"
if launchctl list 2>/dev/null | grep -q "com.user.hazel-replacement"; then
    launchctl unload "$OLD_PLIST_DEST" 2>/dev/null || true
    echo -e "${GREEN}  ✓ Stopped old service${NC}"
fi
if [ -f "$OLD_PLIST_DEST" ]; then
    rm -f "$OLD_PLIST_DEST"
    echo -e "${GREEN}  ✓ Removed old plist${NC}"
fi

echo -e "${YELLOW}→ Installing Sharktopus launchd service...${NC}"
if launchctl list 2>/dev/null | grep -q "com.user.sharktopus"; then
    launchctl unload "$PLIST_DEST" 2>/dev/null || true
fi

mkdir -p "$LAUNCHD_DIR"

if [ -f "$PLIST_TEMPLATE" ]; then
    sed -e "s|__SHARKTOPUS_BIN__|$SHARKTOPUS_BIN|g" \
        -e "s|__HOME__|$HOME|g" \
        "$PLIST_TEMPLATE" > "$PLIST_DEST"
    chmod 644 "$PLIST_DEST"
    echo -e "${GREEN}  ✓ Installed plist to $PLIST_DEST${NC}"
else
    echo -e "${RED}  ✗ Template not found: $PLIST_TEMPLATE${NC}"
    exit 1
fi

echo -e "${YELLOW}→ Starting service...${NC}"
launchctl load "$PLIST_DEST"

sleep 2
if launchctl list 2>/dev/null | grep -q "com.user.sharktopus"; then
    echo -e "${GREEN}  ✓ Service started successfully${NC}"
else
    echo -e "${RED}  ✗ Service failed to start. Check logs at:${NC}"
    echo -e "${RED}    $CONFIG_DIR/stderr.log${NC}"
    exit 1
fi

echo
echo -e "${GREEN}╔════════════════════════════════════════════════════════════╗${NC}"
echo -e "${GREEN}║                 Installation Complete!                      ║${NC}"
echo -e "${GREEN}╚════════════════════════════════════════════════════════════╝${NC}"
echo
echo -e "The service is now running and will start automatically at login."
echo
echo -e "${BLUE}Config:${NC}    $CONFIG_DIR/rules.json"
echo -e "${BLUE}Log:${NC}       $CONFIG_DIR/stdout.log / stderr.log"
echo -e "${BLUE}Binary:${NC}    $SHARKTOPUS_BIN"
echo
echo -e "${YELLOW}Useful commands:${NC}"
echo -e "  sharktopus status          Check service status"
echo -e "  sharktopus list-rules      List all rules"
echo -e "  sharktopus add-rule ...    Add a new rule"
echo -e "  sharktopus toggle          Toggle service on/off"
echo -e "  sharktopus rules           Open config in editor"
