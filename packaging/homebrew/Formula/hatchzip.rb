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
      url "https://github.com/xevrion/hatchzip/releases/download/v0.1.14/hatchzip-aarch64-macos.tar.gz"
      sha256 "17870d8bc7bf92a2eb6b93ac102ee7723b01795485aca9a8b8e8475a9a48ef2f"
    end
    on_intel do
      url "https://github.com/xevrion/hatchzip/releases/download/v0.1.14/hatchzip-x86_64-macos.tar.gz"
      sha256 "cb1cf41a96b846dacff9bcf50d47f409f7d7e9e6316fd0ca2cc3a83f4b98ea4c"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/xevrion/hatchzip/releases/download/v0.1.14/hatchzip-aarch64-linux.tar.gz"
      sha256 "b79b9bcc96669cbfa0e36c625549e391141e90da6770bd907ec6fc099ecbf7a6"
    end
    on_intel do
      url "https://github.com/xevrion/hatchzip/releases/download/v0.1.14/hatchzip-x86_64-linux.tar.gz"
      sha256 "20475dc318a501c9e0d7f93a182fd9c4197ab869033382458cb41e105c0713a6"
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
