# Homebrew formula for aule, installing the prebuilt release binaries.
#
# This is a template: scripts/update-homebrew.sh fills in the version and the
# sha256 of each tarball from a release's SHA256SUMS. Copy the result to
# Formula/aule.rb in a tap repository (see RELEASING.md).
class Aule < Formula
  desc "Keeps ephemeral self-hosted GitHub Actions runners ready on your machines"
  homepage "https://github.com/reka18/aule"
  version "@VERSION@"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/reka18/aule/releases/download/v#{version}/aule-#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "@SHA256_AARCH64_APPLE_DARWIN@"
    end
    on_intel do
      url "https://github.com/reka18/aule/releases/download/v#{version}/aule-#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "@SHA256_X86_64_APPLE_DARWIN@"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/reka18/aule/releases/download/v#{version}/aule-#{version}-aarch64-unknown-linux-musl.tar.gz"
      sha256 "@SHA256_AARCH64_UNKNOWN_LINUX_MUSL@"
    end
    on_intel do
      url "https://github.com/reka18/aule/releases/download/v#{version}/aule-#{version}-x86_64-unknown-linux-musl.tar.gz"
      sha256 "@SHA256_X86_64_UNKNOWN_LINUX_MUSL@"
    end
  end

  def install
    bin.install "aule"
  end

  def caveats
    <<~EOS
      Add a pool of runners and start aulë as a system service:
        sudo #{opt_bin}/aule init
      After an upgrade, on a machine that already runs aulë:
        sudo #{opt_bin}/aule init --repair
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/aule --version")
  end
end
