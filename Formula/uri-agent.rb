class UriAgent < Formula
  desc "Text-only coding agent with traditional tools and codemode"
  homepage "https://github.com/4fuu/uri-agent"
  version "2026.1230.1"
  license "LicenseRef-MITNC-1.0"
  depends_on arch: :arm64

  on_macos do
    url "https://github.com/4fuu/uri-agent/releases/download/v2026.1230.1/uat-2026.1230.1-aarch64-apple-darwin.tar.gz"
    sha256 "09fb85823fc4aa7eac21349d9515828215e80b4586599119f43eb20d050a6f66"
  end

  def install
    libexec.install Dir["*"]
    bin.install_symlink libexec/"uat"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/uat --version")
  end
end
