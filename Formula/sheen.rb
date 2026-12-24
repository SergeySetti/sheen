# Made by .github/workflows/release.yml from .github/sheen.rb.in.
class Sheen < Formula
  desc "Turn messy data dumps into clean Parquet, then inspect and search them"
  homepage "https://github.com/SergeySetti/sheen"
  version "0.2.1"
  license any_of: ["MIT", "Apache-2.0"]

  on_macos do
    on_arm do
      url "https://github.com/SergeySetti/sheen/releases/download/v0.2.1/sheen-v0.2.1-aarch64-apple-darwin.tar.gz"
      sha256 "86e73e379ca845ad5bd25a8d72457c5c40f9c888aafb93ade25e9eb02a29b8c1"
    end
    on_intel do
      url "https://github.com/SergeySetti/sheen/releases/download/v0.2.1/sheen-v0.2.1-x86_64-apple-darwin.tar.gz"
      sha256 "f9fadd664ca1f3bc9056250781afae79370a2e92dbc3e57f33c7ab937762dd35"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/SergeySetti/sheen/releases/download/v0.2.1/sheen-v0.2.1-aarch64-unknown-linux-musl.tar.gz"
      sha256 "01276733b82e18412e2405d4570434858366a0828495cc22b7c6ccca1943fa90"
    end
    on_intel do
      url "https://github.com/SergeySetti/sheen/releases/download/v0.2.1/sheen-v0.2.1-x86_64-unknown-linux-musl.tar.gz"
      sha256 "f805be18e94999208b5c8872b0e21601d9806334a6da55e8717a73a3ecafc628"
    end
  end

  def install
    bin.install "sheen"
  end

  test do
    (testpath/"a.csv").write "id,name\n1,Ann\n2,Bob\n"
    system bin/"sheen", "convert", "a.csv"
    assert_path_exists testpath/"a.parquet"
  end
end
