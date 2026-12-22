# Made by .github/workflows/release.yml from .github/sheen.rb.in.
class Sheen < Formula
  desc "Turn messy data dumps into clean Parquet, then inspect and search them"
  homepage "https://github.com/SergeySetti/sheen"
  version "0.2.0"
  license any_of: ["MIT", "Apache-2.0"]

  on_macos do
    on_arm do
      url "https://github.com/SergeySetti/sheen/releases/download/v0.2.0/sheen-v0.2.0-aarch64-apple-darwin.tar.gz"
      sha256 "ccc2d2ea3687672313fc22bee25064238136013a2027b396421db81db3dcac41"
    end
    on_intel do
      url "https://github.com/SergeySetti/sheen/releases/download/v0.2.0/sheen-v0.2.0-x86_64-apple-darwin.tar.gz"
      sha256 "25ac0fcefe2887dac431ea7b84e516b456ba9101747c63b0143ead8351565ba5"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/SergeySetti/sheen/releases/download/v0.2.0/sheen-v0.2.0-aarch64-unknown-linux-musl.tar.gz"
      sha256 "494e180e98e82f12801732fcc7c694612ddc90053cabcb0322c130270207eb04"
    end
    on_intel do
      url "https://github.com/SergeySetti/sheen/releases/download/v0.2.0/sheen-v0.2.0-x86_64-unknown-linux-musl.tar.gz"
      sha256 "942060904e28247935be40357020bc0a371b64b9aede2cf1fa62a90b24e95705"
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
