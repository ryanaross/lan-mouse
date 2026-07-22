#!/usr/bin/env bash
# Build the lan-mouse menu-bar indicator into a LSUIElement .app bundle,
# install it to ~/Applications, and set up a LaunchAgent to start it at login.
#
# Usage: ./mac-indicator/build.sh
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
app_name="LanMouseIndicator"
bundle_id="de.feschber.LanMouseIndicator"
app_dir="$HOME/Applications/$app_name.app"
macos_dir="$app_dir/Contents/MacOS"
agent="$HOME/Library/LaunchAgents/$bundle_id.plist"

echo "compiling ..."
mkdir -p "$macos_dir"
swiftc -O "$here/lan-mouse-indicator.swift" -o "$macos_dir/$app_name"

echo "writing Info.plist ..."
cat > "$app_dir/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleExecutable</key>
	<string>$app_name</string>
	<key>CFBundleIdentifier</key>
	<string>$bundle_id</string>
	<key>CFBundleName</key>
	<string>$app_name</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>LSUIElement</key>
	<true/>
	<key>NSPrincipalClass</key>
	<string>NSApplication</string>
</dict>
</plist>
PLIST

echo "installing LaunchAgent ..."
cat > "$agent" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>$bundle_id</string>
	<key>ProgramArguments</key>
	<array>
		<string>$macos_dir/$app_name</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<true/>
	<key>ProcessType</key>
	<string>Interactive</string>
</dict>
</plist>
PLIST

echo "reloading agent ..."
launchctl bootout "gui/$(id -u)/$bundle_id" 2>/dev/null || true
launchctl bootstrap "gui/$(id -u)" "$agent"

echo "done: $app_dir"
echo "the icon should now be in the menu bar."
