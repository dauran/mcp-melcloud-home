#!/usr/bin/env bash
# Build the release binary and pack it as a Claude Desktop extension (.mcpb).
# Output: target/mcp-melcloud-home.mcpb (double-click it to install).
set -euo pipefail

cd "$(dirname "$0")/.."

cargo build --release

stage=target/mcpb
rm -rf "$stage"
mkdir -p "$stage/server"
cp mcpb/manifest.json "$stage/"
cp target/release/mcp-melcloud-home "$stage/server/"

npx -y @anthropic-ai/mcpb@2 validate "$stage/manifest.json"
npx -y @anthropic-ai/mcpb@2 pack "$stage" target/mcp-melcloud-home.mcpb

echo "→ target/mcp-melcloud-home.mcpb"
