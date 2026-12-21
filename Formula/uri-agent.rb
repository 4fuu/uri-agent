class UriAgent < Formula
  desc "Text-only coding agent with traditional tools and codemode"
  homepage "https://github.com/4fuu/uri-agent"
  version "2026.1216.0"
  license "LicenseRef-MITNC-1.0"
  depends_on arch: :arm64

  on_macos do
    url "https://github.com/4fuu/uri-agent/releases/download/v2026.1216.0/uat-2026.1216.0-aarch64-apple-darwin.tar.gz"
    sha256 "60d8b9ad72a91ea0d7b9a35e26bf1f2f203da03b0178a6e4ee18073c7679326f"
  end

  def install
    libexec.install Dir["*"]
    bin.install_symlink libexec/"uat"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/uat --version")
  end
end
