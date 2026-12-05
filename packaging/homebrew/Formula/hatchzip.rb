# The command line tool from the prebuilt release tarballs, for the tap
# xevrion/homebrew-tap. The desktop app is the cask in ../Casks.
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
      url "https://github.com/xevrion/hatchzip/releases/download/v0.1.13/hatchzip-aarch64-macos.tar.gz"
      sha256 "9f1e69e54997e720c31de2edea9ac86312cfe44393081df0bee38c6c285efe39"
    end
    on_intel do
      url "https://github.com/xevrion/hatchzip/releases/download/v0.1.13/hatchzip-x86_64-macos.tar.gz"
      sha256 "03452bbf00d95c1511a001a684e7d1cbde2cb815c41faa34cd5557b3cad5c5df"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/xevrion/hatchzip/releases/download/v0.1.13/hatchzip-aarch64-linux.tar.gz"
      sha256 "86fa98ece4c1336180c5f188cc207f4a7e7407494e434e354ae3cc0fae171b3e"
    end
    on_intel do
      url "https://github.com/xevrion/hatchzip/releases/download/v0.1.13/hatchzip-x86_64-linux.tar.gz"
      sha256 "fefc5b1d895112a988251af66c172662eda36ac31d820de5d5cc80893faae994"
    end
  end

  def install
    bin.install "hatchzip"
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
