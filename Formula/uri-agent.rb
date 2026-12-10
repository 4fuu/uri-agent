class UriAgent < Formula
  desc "Text-only coding agent with traditional tools and codemode"
  homepage "https://github.com/4fuu/uri-agent"
  version "2026.1210.1"
  license "MIT"
  depends_on arch: :arm64

  on_macos do
    url "https://github.com/4fuu/uri-agent/releases/download/v2026.1210.1/uat-2026.1210.1-aarch64-apple-darwin.tar.gz"
    sha256 "0676704324adcd5fa6158f3d08d9f45025732b9b8194795b8c20dc28e5246582"
  end

  def install
    libexec.install Dir["*"]
    bin.install_symlink libexec/"uat"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/uat --version")
  end
end
