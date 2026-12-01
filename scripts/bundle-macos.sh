#!/usr/bin/env zsh
# Build "iOS App Refresher.app" (macOS). The refresher CLI is bundled next to
# the app binary, so the daily schedule keeps working from /Applications.
#
#   ./scripts/bundle-macos.sh            → target/release/bundle/iOS App Refresher.app
#   ./scripts/bundle-macos.sh --install  → also copy it to /Applications
set -euo pipefail

ROOT="${0:A:h:h}"
NAME="iOS App Refresher"
APP="$ROOT/target/release/bundle/$NAME.app"
export PATH="$HOME/.cargo/bin:$PATH"

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)
echo "• building release binaries ($VERSION)…"
cargo build --release --quiet --manifest-path "$ROOT/Cargo.toml" -p refresher -p refresher-app

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$ROOT/target/release/ios-app-refresher" "$APP/Contents/MacOS/"
cp "$ROOT/target/release/refresher" "$APP/Contents/MacOS/"
cp "$ROOT/app/icons/icon.icns" "$APP/Contents/Resources/AppIcon.icns"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>$NAME</string>
  <key>CFBundleDisplayName</key><string>$NAME</string>
  <key>CFBundleIdentifier</key><string>com.theprojects.ios-app-refresher</string>
  <key>CFBundleExecutable</key><string>ios-app-refresher</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST

# Ad-hoc signature so Apple Silicon runs the bundle; it is only for this Mac.
codesign --force --deep --sign - "$APP" >/dev/null
echo "✓ $APP"

if [[ "${1:-}" == "--install" ]]; then
  rm -rf "/Applications/$NAME.app"
  cp -R "$APP" /Applications/
  echo "✓ installed /Applications/$NAME.app"
fi
