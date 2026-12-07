# Homebrew cask for sandcastle: the app, with the CLI linked onto the PATH.
#
# This file is the template. The live copy belongs in a tap repository
# (github.com/cburkhal/homebrew-tap, Casks/sandcastle.rb), so that
#   brew install --cask cburkhal/tap/sandcastle
# works. For each release, set `version` and `sha256` (printed by the release
# workflow) in the tap's copy.
cask "sandcastle" do
  version "<version>"
  sha256 "<sha256 of the dmg>"

  url "https://github.com/cburkhal/sandcastle/releases/download/v#{version}/sandcastle_#{version}_aarch64.dmg"
  name "sandcastle"
  desc "AI coding agents on macOS, each in its own Apple container VM, with no keys inside"
  homepage "https://github.com/cburkhal/sandcastle"

  depends_on arch: :arm64
  depends_on macos: :tahoe

  app "sandcastle.app"
  binary "#{appdir}/sandcastle.app/Contents/MacOS/sandcastle"

  zap trash: [
    "~/.config/sandcastle",
    "~/Library/Application Support/sandcastle",
  ]

  caveats <<~EOS
    Open sandcastle once: its setup list installs Apple's `container` (not in
    Homebrew) and builds the box image.
    Keys stay in the macOS Keychain by default. For keys in Bitwarden, also
    `brew install bitwarden-cli`.
    Do not also install the formula cburkhal/tap/sandcastle: both provide the
    `sandcastle` command.
    `brew uninstall` leaves the box image, networks and volumes in `container`,
    and the line `anchor "sandcastle/*"` in /etc/pf.conf.
  EOS
end
