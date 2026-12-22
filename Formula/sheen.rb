# Made by .github/workflows/release.yml from .github/sheen.rb.in.
class Sheen < Formula
  desc "Turn messy data dumps into clean Parquet, then inspect and search them"
  homepage "https://github.com/SergeySetti/sheen"
  version "0.1.1"
  license any_of: ["MIT", "Apache-2.0"]

  on_macos do
    on_arm do
      url "https://github.com/SergeySetti/sheen/releases/download/v0.1.1/sheen-v0.1.1-aarch64-apple-darwin.tar.gz"
      sha256 "502273db2d99b196b37d02487853f52556cfacb053daecfb6859b35ca58ddbe5"
    end
    on_intel do
      url "https://github.com/SergeySetti/sheen/releases/download/v0.1.1/sheen-v0.1.1-x86_64-apple-darwin.tar.gz"
      sha256 "bf4a8385c7d7ea14ff73a0f66325980158d7f68e3127a35bfc3496cb28b46242"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/SergeySetti/sheen/releases/download/v0.1.1/sheen-v0.1.1-aarch64-unknown-linux-musl.tar.gz"
      sha256 "9923436e2acbd23e6130385a534cee8194d2cabb710eadaf9c1f54c33f3acb86"
    end
    on_intel do
      url "https://github.com/SergeySetti/sheen/releases/download/v0.1.1/sheen-v0.1.1-x86_64-unknown-linux-musl.tar.gz"
      sha256 "5185136a46e42cf88cb4bde2558be40950fd9a8a548f98b1813a4958dce1aa9d"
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
