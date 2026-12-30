class Hyper0xAde < Formula
  desc "Terminals and coding agents that keep running"
  homepage "https://app.hyper0x.org"
  version "0.1.54"
  license "Apache-2.0"

  on_macos do
    url "https://github.com/hyper-0x/h0x-ADE-Releases/releases/download/v#{version}/h0x-ade-macos-aarch64.tar.gz"
    sha256 "ffbb9a5c125696aaa12736012ca85118a21f7d41f86ea1b4abb1cea91e7f71ad"

    depends_on arch: :arm64
  end

  on_linux do
    on_arm do
      url "https://github.com/hyper-0x/h0x-ADE-Releases/releases/download/v#{version}/h0x-ade-linux-aarch64.tar.gz"
      sha256 "0d779251848b5fc96bb5d71211944a09ca3b5b7bf9a408c2e53ebcd0c572c26f"
    end
    on_intel do
      url "https://github.com/hyper-0x/h0x-ADE-Releases/releases/download/v#{version}/h0x-ade-linux-x86_64.tar.gz"
      sha256 "ed8dcfe81fa131c887cf7d600f661486ac669f741159dcab1d450c3480c06e7e"
    end
  end

  # Each archive holds one folder, and Homebrew starts inside it.
  def install
    if OS.mac?
      (libexec/"HyperOx.app").install Dir["*"]
      bin.install_symlink libexec/"HyperOx.app/Contents/MacOS/HyperOx" => "h0x-ade"
    else
      # The app updates itself only when this file is beside it; here brew does.
      rm "h0x-ade.svg"
      libexec.install Dir["*"]
      bin.install_symlink libexec/"h0x-ade"
    end
  end

  def caveats
    text = <<~EOS
      Start Hyper-0x ADE with: h0x-ade
      It needs h0x-core and offers to install it when it opens.
      brew uninstall leaves h0x-core, settings and sessions in place.
    EOS
    on_macos do
      text += <<~EOS
        This app is ad-hoc signed and not notarized by Apple.
        To have it in your Applications folder:
          ln -s "#{opt_libexec}/HyperOx.app" ~/Applications/HyperOx.app
      EOS
    end
    text
  end
end
