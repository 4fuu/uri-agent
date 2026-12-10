class UriAgent < Formula
  desc "Text-only coding agent with traditional tools and codemode"
  homepage "https://github.com/4fuu/uri-agent"
  version "2026.1210.0"
  license "MIT"
  depends_on arch: :arm64

  on_macos do
    url "https://github.com/4fuu/uri-agent/releases/download/v2026.1210.0/uat-2026.1210.0-aarch64-apple-darwin.tar.gz"
    sha256 "e571b0329fe5989915b3f78e03a0a2b31760103c11aad4da905d05977f3cf25f"
  end

  def install
    libexec.install Dir["*"]
    bin.install_symlink libexec/"uat"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/uat --version")
  end
end
