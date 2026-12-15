# The command line tool from the prebuilt release tarballs, for the tap
# xevrion/homebrew-tap. The desktop app is the cask in ../Casks.
#
# The release build includes UnRAR's C++ source for RAR support, under its
# own license, so LICENSE-UNRAR goes into the keg next to the MIT and Apache
# texts. No libstdc++ dependency: on Linux the binary is static (musl, with
# libstdc++ linked in), and on macOS it uses the system's libc++.
class Hatchzip < Formula
  desc "Extract huge archives in place, needing free space only for the contents"
  homepage "https://hatchzip.dev"
  license any_of: ["MIT", "Apache-2.0"]

  livecheck do
    url :stable
    strategy :github_latest
  end

  on_macos do
    on_arm do
      url "https://github.com/xevrion/hatchzip/releases/download/v0.2.0/hatchzip-aarch64-macos.tar.gz"
      sha256 "b63b61191735422ace0dd61558330c6854e073088a7621b13a580dcc7f43a8df"
    end
    on_intel do
      url "https://github.com/xevrion/hatchzip/releases/download/v0.2.0/hatchzip-x86_64-macos.tar.gz"
      sha256 "3812a08f73ec1b872c13ba931b1a9aaaa607efec1970a46b8e1d11fbc621a830"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/xevrion/hatchzip/releases/download/v0.2.0/hatchzip-aarch64-linux.tar.gz"
      sha256 "4275544693c335f0d07e0f2c0449dad1f9581b2dbbedc7e4eb926cd340209f3d"
    end
    on_intel do
      url "https://github.com/xevrion/hatchzip/releases/download/v0.2.0/hatchzip-x86_64-linux.tar.gz"
      sha256 "8c9ce5036576707a752e3adc8555ca3a148eb3e0378ea1843b63550019d9d8a8"
    end
  end

  def install
    bin.install "hatchzip"
    prefix.install "LICENSE-MIT", "LICENSE-APACHE", "LICENSE-UNRAR"
    bin.install_symlink "hatchzip" => "hz"
    man1.install "man/hatchzip.1"
    man1.install_symlink "hatchzip.1" => "hz.1"
    bash_completion.install "completions/hatchzip.bash" => "hatchzip"
    zsh_completion.install "completions/_hatchzip"
    fish_completion.install "completions/hatchzip.fish"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/hatchzip --version")

    # A real extraction: the file comes out and the archive is gone.
    (testpath/"hello.txt").write "hatched\n"
    system "tar", "-cf", "test.tar", "hello.txt"
    rm "hello.txt"
    system bin/"hz", "extract", "--yes", "--keep-free", "0", "test.tar"
    assert_equal "hatched\n", (testpath/"test/hello.txt").read
    refute_path_exists testpath/"test.tar"
  end
end
