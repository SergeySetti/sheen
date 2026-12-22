# Made by .github/workflows/release.yml from .github/sheen.rb.in.
class Sheen < Formula
  desc "Turn messy data dumps into clean Parquet, then inspect and search them"
  homepage "https://github.com/SergeySetti/sheen"
  version "0.1.0"
  license any_of: ["MIT", "Apache-2.0"]

  on_macos do
    on_arm do
      url "https://github.com/SergeySetti/sheen/releases/download/v0.1.0/sheen-v0.1.0-aarch64-apple-darwin.tar.gz"
      sha256 "5a6bf4d16ee3c835f367978b01cbcf59f58b99e701e9f26077fd47eae574198d"
    end
    on_intel do
      url "https://github.com/SergeySetti/sheen/releases/download/v0.1.0/sheen-v0.1.0-x86_64-apple-darwin.tar.gz"
      sha256 "b12744e8c48544daf0882fa5840e5802576fefd7144dc3e4e645d6778b3478fd"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/SergeySetti/sheen/releases/download/v0.1.0/sheen-v0.1.0-aarch64-unknown-linux-musl.tar.gz"
      sha256 "68a8db0e2d69a4bf1a788c9e15d3eb89b480c8470f14b118ca0a0877d7db8733"
    end
    on_intel do
      url "https://github.com/SergeySetti/sheen/releases/download/v0.1.0/sheen-v0.1.0-x86_64-unknown-linux-musl.tar.gz"
      sha256 "2c0e8e3d3d911241a9730e96919bd0a057cf1953cb613b6c66c9c19fbbf8c4db"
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
