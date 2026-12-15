# The desktop app from the release dmg, for the tap xevrion/homebrew-tap.
# The dmg also carries the command line tool and its man page inside the app
# (see packaging/macos/build-dmg.sh), so they are linked onto PATH too.
# Both programs include UnRAR's C++ source; its license, LICENSE-UNRAR, ships
# with LICENSE-MIT and LICENSE-APACHE in HatchZip.app/Contents/Resources, and
# the C++ runtime is the system's libc++, so nothing else is needed.
cask "hatchzip" do
  arch arm: "aarch64", intel: "x86_64"

  version "0.2.0"
  sha256 arm:   "2b2c0f76903197f1b8093945f87237b23555ebb9555cd87c71eda9135fc616a2",
         intel: "9f93fba307f892394007bf7b40fcc6ba91e7b8654300ca32490a6649a06a4f20"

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
