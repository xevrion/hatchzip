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
      url "https://github.com/xevrion/hatchzip/releases/download/v0.1.12/hatchzip-aarch64-macos.tar.gz"
      sha256 "94225d985236d329e3b0e83e7ba9c8f4360363a8f817a8555501eea4ba32ae48"
    end
    on_intel do
      url "https://github.com/xevrion/hatchzip/releases/download/v0.1.12/hatchzip-x86_64-macos.tar.gz"
      sha256 "281912cfc2246be9eae6abc3ffe2dd7ab379ebb5548bbb949413a310de6cb33d"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/xevrion/hatchzip/releases/download/v0.1.12/hatchzip-aarch64-linux.tar.gz"
      sha256 "25dc5cdd1221128645c598fd358106afbad8c99f86c9310507449e42c154b567"
    end
    on_intel do
      url "https://github.com/xevrion/hatchzip/releases/download/v0.1.12/hatchzip-x86_64-linux.tar.gz"
      sha256 "105f07cd83a0356fc6b84bd2949bbd82084c9cc7e31d9fb04ae3b909addb4783"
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
