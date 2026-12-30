class UriAgent < Formula
  desc "Text-only coding agent with traditional tools and codemode"
  homepage "https://github.com/4fuu/uri-agent"
  version "2026.1230.0"
  license "LicenseRef-MITNC-1.0"
  depends_on arch: :arm64

  on_macos do
    url "https://github.com/4fuu/uri-agent/releases/download/v2026.1230.0/uat-2026.1230.0-aarch64-apple-darwin.tar.gz"
    sha256 "323983b663a9f8d7865079b262117ec60888d3245c0c9c464b92c828f648ca08"
  end

  def install
    libexec.install Dir["*"]
    bin.install_symlink libexec/"uat"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/uat --version")
  end
end
