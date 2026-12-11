# Template. The release workflow fills in the version and checksums and pushes it to
# itsundoable/homebrew-tap as Formula/undo.rb.
class Undo < Formula
  desc "Savepoints and undo for your whole app: code, database and env files"
  homepage "https://undoable.dev"
  license "Apache-2.0"
  version "@VERSION@"

  on_macos do
    on_arm do
      url "https://github.com/itsundoable/undo-cli/releases/download/v@VERSION@/undo-aarch64-apple-darwin.tar.gz"
      sha256 "@SHA_MAC_ARM@"
    end
    on_intel do
      url "https://github.com/itsundoable/undo-cli/releases/download/v@VERSION@/undo-x86_64-apple-darwin.tar.gz"
      sha256 "@SHA_MAC_INTEL@"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/itsundoable/undo-cli/releases/download/v@VERSION@/undo-aarch64-unknown-linux-musl.tar.gz"
      sha256 "@SHA_LINUX_ARM@"
    end
    on_intel do
      url "https://github.com/itsundoable/undo-cli/releases/download/v@VERSION@/undo-x86_64-unknown-linux-musl.tar.gz"
      sha256 "@SHA_LINUX_INTEL@"
    end
  end

  def install
    bin.install "undo"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/undo --version")
  end
end
