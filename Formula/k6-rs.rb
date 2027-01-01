class K6Rs < Formula
  desc "Run JavaScript load tests with a Rust runtime and partial k6 compatibility"
  homepage "https://github.com/huskercane/k6-rs"
  version "0.5.0"
  license "AGPL-3.0-only"

  on_macos do
    on_arm do
      url "https://github.com/huskercane/k6-rs/releases/download/v#{version}/k6-rs-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "af62dbcd83d2bfcc8b46ff09c139ca763873922fe4aa349e3aec4934a23eb558"
    end
    on_intel do
      url "https://github.com/huskercane/k6-rs/releases/download/v#{version}/k6-rs-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "48a8f6ea41ded6114565b194e821a871b825fe04a00b0dc3b7fe4870858affbe"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/huskercane/k6-rs/releases/download/v#{version}/k6-rs-v#{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "c6b2d6f87c8e4fc6b2be4f17645eb936de07adbbd2023e8dd8aadfd9e78c9e93"
    end
    on_intel do
      url "https://github.com/huskercane/k6-rs/releases/download/v#{version}/k6-rs-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "c9ee5f392889c88c5b8458d924fa5a3e7c54f1fe788e859a633aed34af0d4d6d"
    end
  end

  def install
    bin.install "k6-rs"
  end

  test do
    (testpath/"test.js").write <<~JS
      export const options = { vus: 1, iterations: 1 };
      export default function () { console.log("k6-rs is running"); }
    JS
    assert_match "k6-rs is running", shell_output("#{bin}/k6-rs run test.js")
  end
end
