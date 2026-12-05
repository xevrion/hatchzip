# The desktop app from the release dmg, for the tap xevrion/homebrew-tap.
# The dmg also carries the command line tool and its man page inside the app
# (see packaging/macos/build-dmg.sh), so they are linked onto PATH too.
cask "hatchzip" do
  arch arm: "aarch64", intel: "x86_64"

  version "0.1.13"
  sha256 arm:   "f22f334d20a7418e1f8695bbf71286dc3b80484bcb00b8fc5c17ebb7a9285847",
         intel: "a83a2b2b0417c43c4032d377d5c696d74c157421c28a50bce1165e4e959a0b88"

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
