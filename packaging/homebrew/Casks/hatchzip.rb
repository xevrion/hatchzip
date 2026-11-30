# The desktop app from the release dmg, for the tap xevrion/homebrew-tap.
# The dmg also carries the command line tool and its man page inside the app
# (see packaging/macos/build-dmg.sh), so they are linked onto PATH too.
cask "hatchzip" do
  arch arm: "aarch64", intel: "x86_64"

  version "0.1.12"
  sha256 arm:   "957fd4ee1e28d069cca655f55f5aea948d197401d63e75308d19cdc64e237ea2",
         intel: "4d37d16ff3ad2021edefec5c14c94b563f920963f108182540187eccfed8cbbc"

  url "https://github.com/xevrion/hatchzip/releases/download/v#{version}/HatchZip-#{arch}.dmg"
  name "HatchZip"
  desc "Extract huge archives in place, needing free space only for the contents"
  homepage "https://hatchzip.dev/"

  livecheck do
    url :url
    strategy :github_latest
  end

  depends_on macos: :big_sur

  app "HatchZip.app"
  binary "#{appdir}/HatchZip.app/Contents/MacOS/hatchzip"
  binary "#{appdir}/HatchZip.app/Contents/MacOS/hatchzip", target: "hz"
  manpage "#{appdir}/HatchZip.app/Contents/Resources/man/man1/hatchzip.1"

  # The Finder Quick Actions live outside the app and would stay in Finder,
  # doing nothing, after the app is gone.
  uninstall_preflight do
    system_command "#{appdir}/HatchZip.app/Contents/MacOS/hatchzip-gui",
                   args:         ["--unregister-shell"],
                   must_succeed: false
  end
  uninstall delete: "~/Library/Services/hatchzip-*.workflow"

  zap trash: [
    "~/Library/Application Support/HatchZip",
    "~/Library/Preferences/io.github.xevrion.hatchzip.plist",
    "~/Library/Saved Application State/io.github.xevrion.hatchzip.savedState",
    "~/Library/Services/hatchzip-*.workflow",
  ]
end
